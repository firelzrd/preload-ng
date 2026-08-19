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
        ObservationSource, ProcfsSource,
    },
    persistence::{NoopRepository, SqliteRepository},
    prediction::MarkovPredictor,
    prefetch::{
        ConcurrentPrefetcher, GreedyPrefetchPlanner, MadviseStrategy, NoopPrefetcher, Prefetcher,
        ReadStrategy, ReadaheadStrategy,
    },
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
        predictor: reload_bundle.predictor,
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
        signals::install_ctrl_c(cancel.clone());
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

    CompositeScanner::new(sources)
}

/// Construct runtime services for a new configuration snapshot.
fn build_reload_bundle(config: Config, no_prefetch: bool) -> ReloadBundle {
    ReloadBundle {
        admission: Box::new(DefaultAdmissionPolicy::new(&config)),
        updater: Box::new(DefaultModelUpdater::new(&config)),
        predictor: Box::new(MarkovPredictor::new(&config)),
        planner: Box::new(GreedyPrefetchPlanner::new(&config)),
        prefetcher: build_prefetcher(&config, no_prefetch),
        config,
    }
}

/// Select the prefetcher implementation based on configuration and CLI flags.
fn build_prefetcher(config: &Config, no_prefetch: bool) -> Box<dyn Prefetcher> {
    use config::PrefetchBackend;

    if no_prefetch {
        return Box::new(NoopPrefetcher);
    }

    let concurrency = match config.system.prefetch_concurrency {
        Some(0) => return Box::new(NoopPrefetcher),
        Some(value) => value,
        None => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
    };

    match config.system.prefetch_backend {
        PrefetchBackend::Readahead => {
            info!(concurrency, backend = "readahead", "prefetcher selected");
            Box::new(ConcurrentPrefetcher::new(ReadaheadStrategy, concurrency))
        }
        PrefetchBackend::Madvise => {
            info!(concurrency, backend = "madvise", "prefetcher selected");
            Box::new(ConcurrentPrefetcher::new(MadviseStrategy, concurrency))
        }
        PrefetchBackend::Read => {
            info!(concurrency, backend = "read", "prefetcher selected");
            Box::new(ConcurrentPrefetcher::new(ReadStrategy, concurrency))
        }
        PrefetchBackend::Auto => {
            // readahead が使えるならそれ。実測でページキャッシュの充填は
            // read と同じ 100% に達し、スループットは 4.4 倍速い。
            if ReadaheadStrategy::probe() {
                info!(
                    concurrency,
                    backend = "readahead",
                    "prefetcher auto-selected"
                );
                Box::new(ConcurrentPrefetcher::new(ReadaheadStrategy, concurrency))
            } else {
                // readahead(2) の無いカーネル。madvise も同じ fadvise 経路を通る
                // ので、そこが無いなら実際に読む read しか残らない。
                info!(
                    concurrency,
                    backend = "read",
                    "prefetcher auto-selected (fallback)"
                );
                Box::new(ConcurrentPrefetcher::new(ReadStrategy, concurrency))
            }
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
