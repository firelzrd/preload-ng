#![deny(unsafe_code)]

mod cli;
mod priority;
mod signals;
mod status_server;

use clap::Parser;
use cli::{Cli, Command};
use config::Config;
use orchestrator::{
    ControlEvent, PreloadEngine, ReloadBundle, Services,
    clock::SystemClock,
    observation::{
        CompositeScanner, DefaultAdmissionPolicy, DefaultModelUpdater, FanotifySource,
        ObservationSource, PluginConfig, PluginSource, ProcfsSource,
    },
    persistence::{InstanceLock, NoopRepository, SqliteRepository},
    prediction::{MarkovModel, PluginModel, PluginModelConfig, PredictionModel},
    prefetch::{GreedyPrefetchPlanner, NoopPrefetcher, PrefetchRegistry, Prefetcher},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;
use tui::{ControlHandle, EmbeddedSource, LogBuffer, SocketSource, TuiCommand};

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
        warn!("no persistence path resolved (HOME not set?); using in-memory state only");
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

    if let Some(path) = cli.state.clone().or(config.persistence.state_path.clone()) {
        config.persistence.state_path = Some(path);
    }

    if config.persistence.state_path.is_none() {
        config.persistence.state_path = default_state_path();
    }

    Ok(config)
}

/// Resolve the default state database path via XDG Base Directory.
fn default_state_path() -> Option<std::path::PathBuf> {
    let cache_dir = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))?;
    Some(cache_dir.join("preload-ng").join("state.db"))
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
/// プラグインが指定されていれば、内蔵の Markov モデルを退避先として包む。
/// 応答が来ない tick は退避先が使われ、その事実は status に出る。永続化される
/// のも退避先の状態で、プラグインは自分の状態を自分で持つ。
fn build_model(config: &Config) -> Box<dyn PredictionModel + Send> {
    let markov = Box::new(MarkovModel::new(config));
    let Some(spec) = &config.system.predictor else {
        return markov;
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
            return markov;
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
        "using an external predictor (falling back to markov when it does not answer)"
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
        markov,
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
