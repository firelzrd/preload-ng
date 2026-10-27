#![deny(unsafe_code)]

mod cli;
mod priority;
mod signals;
mod status_server;

use clap::Parser;
use cli::{Cli, Command};
use config::{Config, ModelKind};
use orchestrator::{
    ControlEvent, PreloadEngine, ReloadBundle, Services,
    clock::SystemClock,
    observation::{
        CompositeScanner, DefaultAdmissionPolicy, DefaultModelUpdater, FanotifySource,
        ObservationSource, PluginConfig, PluginSource, ProcfsSource,
    },
    persistence::{InstanceLock, NoopRepository, SqliteRepository},
    prediction::{DeltaModel, MarkovModel, PluginModel, PluginModelConfig, PredictionModel},
    prefetch::{GreedyPrefetchPlanner, NoopPrefetcher, PrefetchRegistry, Prefetcher},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;
use tui::{ControlHandle, EmbeddedSource, LogBuffer, SocketSource, TuiCommand};

/// 状態パスが決まらなかったときに出す警告。
///
/// in-memory は「学習した内容を保存しない」を意味する。沈黙して学習を失わせる
/// 構成にしないため、`StateDirectory=`（systemd）を第一の対処として明示的に勧める。
/// 文言は `main.rs` 下のテストで照合する。
const NO_STATE_PATH_WARNING: &str = "no persistence path resolved (HOME not set?); \
    using in-memory state only — learned model state will NOT be saved. \
    Set StateDirectory=preload-ng in the systemd unit (the daemon then uses \
    /var/lib/preload-ng/state.db), or export HOME / XDG_CACHE_HOME, \
    or set [persistence] state_path";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // `top` はデーモンを起動しない。優先度も下げないし設定も読まない。
    if let Some(Command::Top { socket }) = &cli.command {
        init_tracing(cli.verbose, None);
        return run_top(socket.clone()).await;
    }

    // TUI モードでは ratatui が端末を占有するので、stdout へ書くレイヤは挿さない。
    // 代わりにリングバッファへ溜め、ログ pane に出す。
    let logs = cli.tui.then(LogBuffer::new);
    init_tracing(cli.verbose, logs.clone());

    priority::lower_process_priority();
    let config = load_config_from_cli(&cli)?;

    // 二重起動ガード。状態の保存は「全部 DELETE してから書き直し」なので、同じ
    // 状態 DB を二つのインスタンスが使うと、後から保存した側の学習結果だけが
    // 残り、もう一方が覚えた分は黙って消える。先客がいるなら後から来たほうを
    // 明確なエラーで止める（握りつぶして続行、はしない）。
    //
    // `--no-persist` は状態に触らない。`--once` は保存せずに 1 tick するだけ
    // なので、どちらもロックしない。ベンチマークやテストが同じ DB を読むために
    // 本体のデーモンと並走することがある。
    let _instance_lock = if cli.no_persist || cli.once {
        None
    } else if let Some(path) = &config.persistence.state_path {
        let lock = InstanceLock::acquire(path)?;
        info!(lock = %lock.path().display(), "single-instance lock acquired");
        Some(lock)
    } else {
        None
    };

    let repo = if cli.no_persist {
        Box::new(NoopRepository) as Box<dyn orchestrator::persistence::StateRepository>
    } else if let Some(path) = &config.persistence.state_path {
        let repo = SqliteRepository::new(path.clone()).await?;
        Box::new(repo) as Box<dyn orchestrator::persistence::StateRepository>
    } else {
        warn!("{}", NO_STATE_PATH_WARNING);
        Box::new(NoopRepository) as Box<dyn orchestrator::persistence::StateRepository>
    };

    let reload_bundle = build_reload_bundle(config.clone(), cli.no_prefetch);

    let services = Services {
        scanner: Box::new(build_scanner(&config)),
        admission: reload_bundle.admission,
        updater: reload_bundle.updater,
        model: reload_bundle.model,
        planner: reload_bundle.planner,
        prefetcher: reload_bundle.prefetcher,
        repo,
        clock: Box::new(SystemClock),
    };

    let mut engine = PreloadEngine::load(config.clone(), services).await?;

    if cli.once {
        let report = engine.tick().await?;
        info!(?report, "tick completed");
        return Ok(());
    }

    let cancel = CancellationToken::new();
    let status_rx = engine.status_rx();

    // status ソケットは失敗しても致命的ではない。状態が見えないだけで prefetch
    // は動くので、起動そのものは止めない。
    let status_task = if config.system.status_socket {
        match cli
            .status_socket
            .clone()
            .or_else(status_server::default_socket_path)
        {
            Some(path) => status_server::spawn(path, status_rx.clone(), cancel.clone()).await,
            None => {
                warn!("no runtime directory available; status socket disabled");
                None
            }
        }
    } else {
        None
    };

    let (control_tx, control_rx) = mpsc::unbounded_channel();
    install_signal_handlers(cli.clone(), control_tx.clone());
    // TUI 付きでも入れる。画面を出していても `systemctl stop` は届くし、
    // そのとき保存されないのは同じ問題。
    signals::install_shutdown(cancel.clone());

    let result = if cli.tui {
        run_with_tui(
            engine,
            cli.clone(),
            cancel.clone(),
            control_rx,
            control_tx,
            status_rx,
            logs,
        )
        .await
    } else {
        engine.run_until(cancel.clone(), control_rx).await?;
        Ok(())
    };

    cancel.cancel();
    if let Some(task) = status_task {
        let _ = task.await;
    }
    result
}

/// エンジンを別タスクで回しつつ、前面で TUI を描く。
///
/// TUI が終了したらエンジンも畳む。逆にエンジンが落ちた場合は `watch` の Sender が
/// 消えて `EmbeddedSource::next` が `None` を返すので、TUI 側も自然に抜ける。
async fn run_with_tui(
    mut engine: PreloadEngine,
    cli: Cli,
    cancel: CancellationToken,
    control_rx: mpsc::UnboundedReceiver<ControlEvent>,
    control_tx: mpsc::UnboundedSender<ControlEvent>,
    status_rx: tokio::sync::watch::Receiver<orchestrator::StatusSnapshot>,
    logs: Option<LogBuffer>,
) -> anyhow::Result<()> {
    let engine_cancel = cancel.clone();
    let engine_task =
        tokio::spawn(async move { engine.run_until(engine_cancel, control_rx).await });

    // TUI の操作意図を ControlEvent へ翻訳する。Reload は設定の読み直しと
    // サービス構築を伴い、それは CLI 側の責務なので TUI からは意図だけが届く。
    let (tui_tx, mut tui_rx) = mpsc::unbounded_channel::<TuiCommand>();
    let bridge_cli = cli.clone();
    tokio::spawn(async move {
        while let Some(command) = tui_rx.recv().await {
            let event = match command {
                TuiCommand::Save => ControlEvent::SaveNow,
                TuiCommand::Reload => match load_config_from_cli(&bridge_cli) {
                    Ok(config) => ControlEvent::Reload(Box::new(build_reload_bundle(
                        config,
                        bridge_cli.no_prefetch,
                    ))),
                    Err(err) => {
                        warn!(?err, "failed to reload config");
                        continue;
                    }
                },
            };
            if control_tx.send(event).is_err() {
                break;
            }
        }
    });

    let source = EmbeddedSource::new(status_rx, Some(ControlHandle::new(tui_tx)));
    let logs = logs.unwrap_or_default();

    let ui_result = tui::run(source, logs).await;

    // 利用者が抜けたらデーモンも畳む。`--tui` は「見ながら動かす」ためのモードで、
    // 画面を閉じた後も裏で走り続けるのは意図に反する。
    cancel.cancel();
    match engine_task.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err.into()),
        Err(err) => return Err(anyhow::anyhow!("engine task panicked: {err}")),
    }
    ui_result.map_err(Into::into)
}

/// 稼働中デーモンの status ソケットに接続して TUI を出す。
async fn run_top(socket: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let path = match socket.or_else(status_server::default_socket_path) {
        Some(path) => path,
        None => anyhow::bail!(
            "cannot determine the status socket path: XDG_RUNTIME_DIR is unset. \
             Pass --socket PATH explicitly."
        ),
    };

    let source = match SocketSource::connect(&path).await {
        Ok(source) => source,
        // 「繋がりません」だけでは、デーモンが動いていないのか権限が足りないのか
        // 分からない。理由ごとに対処を出す。
        Err(err) => anyhow::bail!("{}", SocketSource::explain_failure(&path, &err)),
    };

    tui::run(source, LogBuffer::new()).await?;
    Ok(())
}

/// tracing を初期化する。
///
/// `logs` が `Some` のときは stdout へ書かず、リングバッファへ溜める。TUI モードで
/// stdout に書くと ratatui の描画と混ざって画面が壊れるが、ログを捨てると
/// 「なぜこの数字なのか」の手がかりが失われるため、行き先を替えるだけにする。
fn init_tracing(verbosity: u8, logs: Option<LogBuffer>) {
    let default_level = match verbosity {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));

    match logs {
        Some(buffer) => {
            tracing_subscriber::registry()
                .with(env_filter)
                .with(buffer.layer())
                .init();
        }
        None => {
            tracing_subscriber::registry()
                .with(env_filter)
                .with(tracing_subscriber::fmt::layer())
                .init();
        }
    }
}

/// Load configuration files and apply CLI overrides.
fn load_config_from_cli(cli: &Cli) -> anyhow::Result<Config> {
    let config_paths = cli.resolve_config_paths()?;
    let mut config = if config_paths.is_empty() {
        warn!("no config files found; falling back to defaults");
        Config::default()
    } else {
        Config::load_multiple(config_paths)?
    };

    // 明示的な指定が最優先（CLI `--state` は設定より強い）。明示が無いときだけ
    // `StateDirectory=` → `XDG_CACHE_HOME` → `HOME/.cache` の既定解決へ進む。
    let explicit_state = cli
        .state
        .clone()
        .or_else(|| config.persistence.state_path.clone());
    config.persistence.state_path = match explicit_state {
        Some(path) => Some(path),
        None => default_state_path(),
    };

    Ok(config)
}

/// 状態 DB のパスを「設定 → systemd → 環境変数」の順で決める純関数。
///
/// 優先順位（番号が小さいほど強い）:
///   1. 明示的な `state_path`（CLI `--state` または設定の `[persistence] state_path`）
///   2. systemd の `StateDirectory=` が与える `$STATE_DIRECTORY`
///   3. `$XDG_CACHE_HOME`
///   4. `$HOME/.cache`
///   5. どれからも決まらなければ `None`（呼び出し側が in-memory に落として警告する）
///
/// 環境変数を引数で受ける。`std::env` を読まないためテストがプロセス環境を
/// 汚さず、並列実行される他テストに干渉しない。
///
/// `StateDirectory=` が渡すのは `/var/lib/<name>` という**ディレクトリ**なので、
/// 現行既定のファイルパス `<dir>/preload-ng/state.db` と同じ形に組み立てるため
/// ここでは `<STATE_DIRECTORY の先頭>/state.db` を返す（末尾の読み替えはしない）。
fn resolve_state_path(
    explicit: Option<std::path::PathBuf>,
    state_directory: Option<&std::ffi::OsStr>,
    xdg_cache_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    if let Some(path) = explicit {
        return Some(path);
    }

    // systemd は `StateDirectory=` が設定されると `STATE_DIRECTORY` を
    // コロン区切りリストで生やす。先頭が unit 自身の状態ディレクトリ。
    // 空・相対パスは採用しない（現行挙動と同じく次の候補へ落ちる）。
    if let Some(dir) = state_directory
        .map(|raw| {
            raw.to_string_lossy()
                .split(':')
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .filter(|first| !first.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(dir.join("state.db"));
    }

    let cache_dir = xdg_cache_home
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| std::path::PathBuf::from(h).join(".cache")))?;
    Some(cache_dir.join("preload-ng").join("state.db"))
}

/// 設定に明示が無いときの既定パス。環境変数を読むだけの薄い皮で、
/// 実際の順序決定は `resolve_state_path()` が行う。
fn default_state_path() -> Option<std::path::PathBuf> {
    resolve_state_path(
        None,
        std::env::var_os("STATE_DIRECTORY").as_deref(),
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// 設定に従って観測の情報源を組み立てる。
///
/// procfs と fanotify は対等な情報源で、どちらか一方だけの構成も成立する。
/// `doscan = false` + `fanotify = true` は「プロセス走査はせず、open の監視だけ
/// する」という意味を持つようになった（以前はこの組み合わせで観測そのものが
/// 飛ばされ、fanotify が動いていてもイベントが捨てられていた）。
fn build_scanner(config: &Config) -> CompositeScanner {
    let mut sources: Vec<Box<dyn ObservationSource>> = Vec::new();

    if config.system.doscan {
        sources.push(Box::new(ProcfsSource::new()));
    }

    if config.system.fanotify {
        match FanotifySource::try_new() {
            Some(source) => sources.push(Box::new(source)),
            // try_new が理由をログに出している。ここで重ねて言わない。
            None => info!("fanotify unavailable; continuing without open monitoring"),
        }
    }

    for spec in &config.system.plugin {
        let drop_to = match resolve_user(spec.user.as_deref()) {
            Ok(drop_to) => drop_to,
            Err(err) => {
                // 権限を落とせないなら起動しない。指定を無視して root のまま
                // 走らせるのは、設定を書いた人の意図と正反対になる。
                warn!(
                    plugin = %spec.name,
                    user = ?spec.user,
                    %err,
                    "not starting plugin: could not resolve the user to drop to"
                );
                continue;
            }
        };
        info!(
            plugin = %spec.name,
            command = %spec.command.display(),
            drops_privileges = drop_to.is_some(),
            "starting observation plugin"
        );
        sources.push(Box::new(PluginSource::spawn(
            spec.name.clone(),
            PluginConfig {
                command: spec.command.clone(),
                args: spec.args.clone(),
                drop_to,
            },
        )));
    }

    CompositeScanner::new(sources)
}

/// ユーザ名を (uid, gid) へ解決する。
///
/// 指定が無ければ `None`（デーモンと同じ特権のまま）。名前が引けなければエラーに
/// する。「落とせなかったので root のまま動かす」のは設定の意図と正反対なので、
/// 呼び出し側はこれを見てプラグインの起動を諦める。
fn resolve_user(user: Option<&str>) -> anyhow::Result<Option<(u32, u32)>> {
    let Some(name) = user else {
        return Ok(None);
    };
    let entry = nix::unistd::User::from_name(name)?
        .ok_or_else(|| anyhow::anyhow!("no such user: {name}"))?;
    Ok(Some((entry.uid.as_raw(), entry.gid.as_raw())))
}

/// Construct runtime services for a new configuration snapshot.
fn build_reload_bundle(config: Config, no_prefetch: bool) -> ReloadBundle {
    ReloadBundle {
        admission: Box::new(DefaultAdmissionPolicy::new(&config)),
        updater: Box::new(DefaultModelUpdater::new(&config)),
        model: build_model(&config),
        planner: Box::new(GreedyPrefetchPlanner::new(&config)),
        prefetcher: build_prefetcher(&config, no_prefetch),
        config,
    }
}

/// 設定に従って予測モデルを組み立てる。
///
/// 内蔵モデルは `model.kind` で選ぶ。プラグインが指定されていれば、その内蔵
/// モデルを退避先として包む。応答が来ない tick は退避先が使われ、その事実は
/// status に出る。永続化されるのも退避先の状態で、プラグインは自分の状態を
/// 自分で持つ。
fn build_model(config: &Config) -> Box<dyn PredictionModel + Send> {
    let builtin: Box<dyn PredictionModel + Send> = match config.model.kind {
        ModelKind::Markov => Box::new(MarkovModel::new(config)),
        ModelKind::Delta => Box::new(DeltaModel::new(config)),
    };
    let Some(spec) = &config.system.predictor else {
        return builtin;
    };

    let drop_to = match resolve_user(spec.user.as_deref()) {
        Ok(drop_to) => drop_to,
        Err(err) => {
            // 権限を落とせないなら起動しない。指定を無視して root のまま
            // 走らせるのは、設定を書いた人の意図と正反対になる。
            warn!(
                user = ?spec.user,
                %err,
                "not using the predictor plugin: could not resolve the user to drop to"
            );
            return builtin;
        }
    };

    // 既定は cycle の 1/4。tick 全体の予算を予測モデルが食い潰さないための上限。
    let timeout = spec
        .timeout_ms
        .map(std::time::Duration::from_millis)
        .unwrap_or(config.model.cycle / 4);

    info!(
        command = %spec.command.display(),
        ?timeout,
        drops_privileges = drop_to.is_some(),
        fallback = builtin.name(),
        "using an external predictor (falling back to the built-in model when it does not answer)"
    );

    Box::new(PluginModel::new(
        PluginModelConfig {
            command: spec.command.clone(),
            args: spec.args.clone(),
            drop_to,
            timeout,
            // 起動待ちも同じ値。長くすると、その分だけ tick が止まる。
            ready_timeout: timeout,
        },
        builtin,
    ))
}

/// 設定に従って prefetch バックエンドを選ぶ。
///
/// 名前の解決は [`PrefetchRegistry`] が行う。第三者のクレートを足す場合は、
/// ここで `registry.register_strategy(..)` を呼べば組み込みと同列に並ぶ。
///
/// 解決に失敗したら prefetch を止める（`NoopPrefetcher`）。黙って別の
/// バックエンドに差し替えると、設定に書いたものが動いているつもりのまま
/// 別物が動くことになる。
fn build_prefetcher(config: &Config, no_prefetch: bool) -> Box<dyn Prefetcher + Send + Sync> {
    if no_prefetch {
        return Box::new(NoopPrefetcher);
    }

    let concurrency = match config.system.prefetch_concurrency {
        Some(0) => return Box::new(NoopPrefetcher),
        Some(value) => value,
        // `None` は TOML からは作れない。`System` はコンテナに `#[serde(default)]`
        // が付いていて、キーを省略すると `System::default()` の `Some(1)` が
        // 入る（docs/config.example.toml と GUIDE.md も同じ説明）。ここが
        // 通るのはプログラムから `System` を組み立てたときだけで、そのときだけ
        // 「このマシンのコア数」に退避する。
        None => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
    };

    let registry = PrefetchRegistry::with_builtins();
    match registry.build(&config.system.prefetch_backend, concurrency) {
        Ok(prefetcher) => {
            // 解決後の名前を出す。`auto` のとき設定値は「何が動いているか」を
            // 答えないので、実装が名乗る名前のほうを報告する。
            info!(
                backend = prefetcher.name(),
                requested = %config.system.prefetch_backend,
                concurrency,
                "prefetcher selected"
            );
            prefetcher
        }
        Err(err) => {
            warn!(%err, "prefetching disabled");
            Box::new(NoopPrefetcher)
        }
    }
}

/// Install signal handlers for runtime control (reload, dump, save).
fn install_signal_handlers(cli: Cli, control_tx: mpsc::UnboundedSender<ControlEvent>) {
    #[cfg(unix)]
    {
        let reload_tx = control_tx.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut hup = match signal(SignalKind::hangup()) {
                Ok(stream) => stream,
                Err(err) => {
                    warn!(?err, "failed to install SIGHUP handler");
                    return;
                }
            };
            while hup.recv().await.is_some() {
                match load_config_from_cli(&cli) {
                    Ok(config) => {
                        let bundle = build_reload_bundle(config, cli.no_prefetch);
                        if reload_tx
                            .send(ControlEvent::Reload(Box::new(bundle)))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        warn!(?err, "failed to reload config");
                    }
                }
            }
        });

        let usr_tx = control_tx.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut usr1 = match signal(SignalKind::user_defined1()) {
                Ok(stream) => stream,
                Err(err) => {
                    warn!(?err, "failed to install SIGUSR1 handler");
                    return;
                }
            };
            while usr1.recv().await.is_some() {
                if usr_tx.send(ControlEvent::DumpStatus).is_err() {
                    break;
                }
            }
        });

        tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let mut usr2 = match signal(SignalKind::user_defined2()) {
                Ok(stream) => stream,
                Err(err) => {
                    warn!(?err, "failed to install SIGUSR2 handler");
                    return;
                }
            };
            while usr2.recv().await.is_some() {
                if control_tx.send(ControlEvent::SaveNow).is_err() {
                    break;
                }
            }
        });
    }

    #[cfg(not(unix))]
    {
        let _ = (cli, control_tx);
    }
}

#[cfg(test)]
mod state_path_tests {
    //! 状態パス解決のテスト。
    //!
    //! `resolve_state_path()` は環境変数を引数で受ける純関数なので、ここで
    //! `std::env::set_var()` は使わない。プロセス環境を汚さないため、
    //! 他テストと並列実行しても干渉しない。

    use super::{NO_STATE_PATH_WARNING, resolve_state_path};
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    /// base `038eef4` 時点の `default_state_path()` を、環境変数を注入する形に
    /// 書き直した基準実装。`STATE_DIRECTORY` を見ない旧挙動との照合に使う。
    fn legacy_state_path(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
        let cache_dir = xdg
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home.map(|h| PathBuf::from(h).join(".cache")))?;
        Some(cache_dir.join("preload-ng").join("state.db"))
    }

    // (a) `StateDirectory=` は `/var/lib/<name>` という**ディレクトリ**を渡す。
    //     現行既定と同じ「ファイルパス」に組み立てると `<dir>/state.db`。
    #[test]
    fn state_directory_resolves_to_dir_plus_state_db() {
        let dir = os("/var/lib/preload-ng");
        assert_eq!(
            resolve_state_path(None, Some(dir.as_os_str()), None, None),
            Some(PathBuf::from("/var/lib/preload-ng/state.db"))
        );
    }

    // systemd は `STATE_DIRECTORY` をコロン区切りリストにすることがある。先頭を使う。
    #[test]
    fn state_directory_uses_the_first_entry_of_the_colon_list() {
        let dirs = os("/var/lib/preload-ng:/var/lib/other");
        assert_eq!(
            resolve_state_path(None, Some(dirs.as_os_str()), None, None),
            Some(PathBuf::from("/var/lib/preload-ng/state.db"))
        );
    }

    // 末尾の読み替えはしない: `state.db` を足すだけ。`preload-ng` サブディレクトリは挟まない。
    #[test]
    fn state_directory_appends_only_state_db() {
        let dir = os("/var/lib/preload-ng");
        let got = resolve_state_path(None, Some(dir.as_os_str()), None, None).unwrap();
        assert_eq!(got.file_name().unwrap(), "state.db");
        assert_eq!(got.parent().unwrap(), PathBuf::from("/var/lib/preload-ng"));
        assert_ne!(
            got,
            PathBuf::from("/var/lib/preload-ng/preload-ng/state.db")
        );
    }

    // (b) 明示指定（CLI `--state` → 設定の `[persistence] state_path`）は
    //     `STATE_DIRECTORY` に勝つ。本番の `config.toml` と `ExecStart=--state` は
    //     この経路で動くので、移植後も状態パスは `/var/lib/preload-ng/state.db` のまま。
    #[test]
    fn explicit_state_path_beats_state_directory() {
        let explicit = PathBuf::from("/etc/preload-ng/custom.db");
        let dir = os("/var/lib/preload-ng");
        let xdg = os("/tmp/xdg-cache");
        let home = os("/root");
        assert_eq!(
            resolve_state_path(
                Some(explicit.clone()),
                Some(dir.as_os_str()),
                Some(xdg.as_os_str()),
                Some(home.as_os_str())
            ),
            Some(explicit)
        );
    }

    // (c) `STATE_DIRECTORY` 未設定なら従来と同一（`XDG_CACHE_HOME` → `HOME/.cache`）。
    #[test]
    fn without_state_directory_xdg_cache_home_wins_over_home() {
        let xdg = os("/tmp/xdg-cache");
        let home = os("/root");
        assert_eq!(
            resolve_state_path(None, None, Some(xdg.as_os_str()), Some(home.as_os_str())),
            Some(PathBuf::from("/tmp/xdg-cache/preload-ng/state.db"))
        );
    }

    #[test]
    fn without_state_directory_falls_back_to_home_cache() {
        let home = os("/root");
        assert_eq!(
            resolve_state_path(None, None, None, Some(home.as_os_str())),
            Some(PathBuf::from("/root/.cache/preload-ng/state.db"))
        );
    }

    // 絶対パスでない `XDG_CACHE_HOME` は旧実装どおり無視して `HOME` へ落ちる。
    #[test]
    fn relative_xdg_cache_home_is_ignored_as_before() {
        let xdg = os("relative/cache");
        let home = os("/root");
        assert_eq!(
            resolve_state_path(None, None, Some(xdg.as_os_str()), Some(home.as_os_str())),
            Some(PathBuf::from("/root/.cache/preload-ng/state.db"))
        );
    }

    // (c 補強) `STATE_DIRECTORY` が「未設定 / 空 / 相対」のとき、旧挙動と
    //     **完全一致**することを入力の全組み合わせで照合する。
    #[test]
    fn unusable_state_directory_keeps_base_behaviour_exactly() {
        let cases: [(Option<&str>, Option<&str>); 10] = [
            (None, None),
            (None, Some("/root")),
            (Some("/tmp/xdg"), Some("/root")),
            (Some("/tmp/xdg"), None),
            (Some("relative/xdg"), Some("/root")),
            (Some("relative/xdg"), Some("relative/home")),
            (Some(""), Some("/root")),
            (Some("/tmp/xdg"), Some("")),
            (Some(""), None),
            (Some("/tmp/xdg"), Some("/srv/home")),
        ];
        let relative = os("var/lib/preload-ng");
        let empty = os("");
        for (xdg, home) in cases {
            let xdg_os = xdg.map(os);
            let home_os = home.map(os);
            let xdg_ref = xdg_os.as_deref();
            let home_ref = home_os.as_deref();
            let base = legacy_state_path(xdg_ref, home_ref);
            // 未設定: `STATE_DIRECTORY` を渡さない構成は旧実装そのもの。
            assert_eq!(
                resolve_state_path(None, None, xdg_ref, home_ref),
                base,
                "unset STATE_DIRECTORY (xdg={xdg:?} home={home:?})"
            );
            // 相対: 採用せず旧挙動。
            assert_eq!(
                resolve_state_path(None, Some(relative.as_os_str()), xdg_ref, home_ref),
                base,
                "relative STATE_DIRECTORY (xdg={xdg:?} home={home:?})"
            );
            // 空: 採用せず旧挙動。
            assert_eq!(
                resolve_state_path(None, Some(empty.as_os_str()), xdg_ref, home_ref),
                base,
                "empty STATE_DIRECTORY (xdg={xdg:?} home={home:?})"
            );
        }
    }

    // (d) HOME 未設定かつ `STATE_DIRECTORY` も無い → `None`（呼び出し側が in-memory 化）。
    #[test]
    fn no_home_and_no_state_directory_resolves_to_none() {
        assert_eq!(resolve_state_path(None, None, None, None), None);
    }

    // 同じ状況の警告文が `StateDirectory=` を勧めていること。沈黙して学習を
    // 失わせる構成にしないための検査。
    #[test]
    fn in_memory_warning_recommends_state_directory() {
        assert!(
            NO_STATE_PATH_WARNING.contains("StateDirectory=preload-ng"),
            "warning must recommend StateDirectory=: {NO_STATE_PATH_WARNING}"
        );
        assert!(NO_STATE_PATH_WARNING.contains("in-memory state only"));
        assert!(NO_STATE_PATH_WARNING.contains("will NOT be saved"));
    }
}
