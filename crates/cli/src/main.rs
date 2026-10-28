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

/// The warning printed when no state path could be resolved.
///
/// In-memory means "learned state is not saved". To avoid a setup that silently loses
/// learning, it explicitly recommends `StateDirectory=` (systemd) as the first remedy.
/// The wording is checked by the tests at the bottom of `main.rs`.
const NO_STATE_PATH_WARNING: &str = "no persistence path resolved (HOME not set?); \
    using in-memory state only — learned model state will NOT be saved. \
    Set StateDirectory=preload-ng in the systemd unit (the daemon then uses \
    /var/lib/preload-ng/state.db), or export HOME / XDG_CACHE_HOME, \
    or set [persistence] state_path";

/// The hidden argument that runs this program as the `cachestat(2)` probe child (see
/// [`orchestrator::prefetch::decide_cachestat`]).
const PROBE_CACHESTAT: &str = "--probe-cachestat";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Before anything else: the probe child does one system call and exits.
    if std::env::args().nth(1).as_deref() == Some(PROBE_CACHESTAT) {
        std::process::exit(orchestrator::prefetch::cachestat_probe_exit_code());
    }
    let cli = Cli::parse();

    // `top` does not start the daemon. It neither lowers the priority nor reads the config.
    if let Some(Command::Top { socket }) = &cli.command {
        init_tracing(cli.verbose, None);
        return run_top(socket.clone()).await;
    }

    // In TUI mode ratatui owns the terminal, so no layer that writes to stdout is added.
    // Instead logs are collected in a ring buffer and shown in the log pane.
    let logs = cli.tui.then(LogBuffer::new);
    init_tracing(cli.verbose, logs.clone());

    priority::lower_process_priority();
    let config = load_config_from_cli(&cli)?;

    // Whether residency checks may use cachestat(2). Under the unit's seccomp filter only a
    // child can find out without the risk of the daemon itself being killed.
    orchestrator::prefetch::decide_cachestat(|| {
        std::env::current_exe()
            .and_then(|exe| {
                std::process::Command::new(exe)
                    .arg(PROBE_CACHESTAT)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
            })
            .is_ok_and(|status| status.success())
    });

    // Single-instance guard. Saving the state is "DELETE everything, then rewrite", so if
    // two instances use the same state DB, only the learning of the one that saved last
    // survives and what the other learned silently disappears. If someone is already
    // running, stop the newcomer with a clear error (do not swallow it and carry on).
    //
    // `--no-persist` does not touch the state. `--once` runs a single tick without
    // saving. Neither takes the lock. Benchmarks and tests sometimes run alongside the
    // main daemon to read the same DB.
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

    // A failing status socket is not fatal. The state just is not visible; prefetch
    // still works, so startup itself is not stopped.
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
    // Installed with the TUI too. `systemctl stop` still arrives while the screen is up,
    // and not saving at that point is the same problem.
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

/// Runs the engine in a separate task while drawing the TUI in the foreground.
///
/// When the TUI exits, the engine shuts down too. Conversely, if the engine dies, the `watch`
/// Sender goes away and `EmbeddedSource::next` returns `None`, so the TUI exits on its own.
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

    // Translate the TUI's intents into ControlEvents. Reload involves rereading the config
    // and building services, which is the CLI's job, so only the intent comes from the TUI.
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

    // When the user quits, the daemon shuts down too. `--tui` is a mode for "running it
    // while watching", and continuing in the background after the screen closes defeats that.
    cancel.cancel();
    match engine_task.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err.into()),
        Err(err) => return Err(anyhow::anyhow!("engine task panicked: {err}")),
    }
    ui_result.map_err(Into::into)
}

/// Connects to the running daemon's status socket and shows the TUI.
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
        // "Cannot connect" alone does not say whether the daemon is not running or
        // permission is missing. Give a remedy for each reason.
        Err(err) => anyhow::bail!("{}", SocketSource::explain_failure(&path, &err)),
    };

    tui::run(source, LogBuffer::new()).await?;
    Ok(())
}

/// Initialises tracing.
///
/// When `logs` is `Some`, logs go to a ring buffer instead of stdout. In TUI mode, writing
/// to stdout mixes with ratatui's drawing and breaks the screen, but dropping the logs
/// loses the clues to "why this number", so only the destination changes.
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

    // An explicit setting wins (CLI `--state` beats the config). Only without one does it fall
    // through to the default resolution `StateDirectory=` -> `XDG_CACHE_HOME` -> `HOME/.cache`.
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

/// A pure function that picks the state DB path in the order "config -> systemd -> environment".
///
/// Precedence (a lower number wins):
///   1. An explicit `state_path` (CLI `--state` or `[persistence] state_path` in the config)
///   2. `$STATE_DIRECTORY`, set by systemd's `StateDirectory=`
///   3. `$XDG_CACHE_HOME`
///   4. `$HOME/.cache`
///   5. If none of these yields a path, `None` (the caller falls back to in-memory and warns)
///
/// Environment variables are taken as arguments. Because `std::env` is not read, tests do
/// not pollute the process environment or interfere with other tests running in parallel.
///
/// `StateDirectory=` passes a **directory**, `/var/lib/<name>`, so to build the same shape
/// as the current default file path `<dir>/preload-ng/state.db`, this returns
/// `<first entry of STATE_DIRECTORY>/state.db` (the tail is not rewritten).
fn resolve_state_path(
    explicit: Option<std::path::PathBuf>,
    state_directory: Option<&std::ffi::OsStr>,
    xdg_cache_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<std::path::PathBuf> {
    if let Some(path) = explicit {
        return Some(path);
    }

    // When `StateDirectory=` is set, systemd provides `STATE_DIRECTORY` as a
    // colon-separated list. The first entry is the unit's own state directory.
    // Empty and relative paths are not used (as before, it falls through to the next candidate).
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

/// The default path when the config sets none. A thin shell that only reads environment
/// variables; the actual ordering is decided by `resolve_state_path()`.
fn default_state_path() -> Option<std::path::PathBuf> {
    resolve_state_path(
        None,
        std::env::var_os("STATE_DIRECTORY").as_deref(),
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

/// Builds the observation sources according to the config.
///
/// procfs and fanotify are peer sources, and a setup with only one of them works.
/// `doscan = false` + `fanotify = true` now means "do not scan processes, only watch
/// opens" (previously this combination skipped observation altogether, and events
/// were thrown away even though fanotify was running).
fn build_scanner(config: &Config) -> CompositeScanner {
    let mut sources: Vec<Box<dyn ObservationSource>> = Vec::new();

    if config.system.doscan {
        sources.push(Box::new(ProcfsSource::new()));
    }

    if config.system.fanotify {
        match FanotifySource::try_new() {
            Some(source) => sources.push(Box::new(source)),
            // try_new logs the reason. Do not repeat it here.
            None => info!("fanotify unavailable; continuing without open monitoring"),
        }
    }

    for spec in &config.system.plugin {
        let drop_to = match resolve_user(spec.user.as_deref()) {
            Ok(drop_to) => drop_to,
            Err(err) => {
                // If privileges cannot be dropped, do not start. Ignoring the setting and
                // running as root is the exact opposite of what the config's author intended.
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

/// Resolves a user name to (uid, gid).
///
/// With no name given, `None` (same privileges as the daemon). If the name cannot be looked
/// up, it is an error. "Could not drop, so run as root" is the exact opposite of the config's
/// intent, so the caller gives up on starting the plugin when it sees this.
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

/// Builds the prediction model according to the config.
///
/// The built-in model is chosen with `model.kind`. If a plugin is configured, it wraps that
/// built-in model as the fallback. Ticks with no response use the fallback, and that fact
/// shows up in status. The fallback's state is also what gets persisted; the plugin keeps
/// its own state itself.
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
            // If privileges cannot be dropped, do not start. Ignoring the setting and
            // running as root is the exact opposite of what the config's author intended.
            warn!(
                user = ?spec.user,
                %err,
                "not using the predictor plugin: could not resolve the user to drop to"
            );
            return builtin;
        }
    };

    // Defaults to 1/4 of cycle. A cap that keeps the prediction model from eating the whole tick
    // budget.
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
            // The startup wait uses the same value. Making it longer stalls the tick by that much.
            ready_timeout: timeout,
        },
        builtin,
    ))
}

/// Picks the prefetch backend according to the config.
///
/// Name resolution is done by [`PrefetchRegistry`]. To add a third-party crate, call
/// `registry.register_strategy(..)` here and it sits alongside the built-in ones.
///
/// If resolution fails, prefetch is stopped (`NoopPrefetcher`). Silently swapping in another
/// backend would leave something else running while the user believes what they configured
/// is running.
fn build_prefetcher(config: &Config, no_prefetch: bool) -> Box<dyn Prefetcher + Send + Sync> {
    if no_prefetch {
        return Box::new(NoopPrefetcher);
    }

    let concurrency = match config.system.prefetch_concurrency {
        Some(0) => return Box::new(NoopPrefetcher),
        Some(value) => value,
        // `None` cannot come from TOML. The `System` container has `#[serde(default)]`,
        // so omitting the key gives `Some(1)` from `System::default()` (docs/config.example.toml
        // and GUIDE.md say the same). This path is reached only when `System` is built
        // programmatically, and only then does it fall back to
        // "the number of cores on this machine".
        None => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
    };

    let registry = PrefetchRegistry::with_builtins();
    match registry.build(&config.system.prefetch_backend, concurrency) {
        Ok(prefetcher) => {
            // Report the resolved name. With `auto` the configured value does not answer
            // "what is running", so report the name the implementation gives itself.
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
    //! Tests for state path resolution.
    //!
    //! `resolve_state_path()` is a pure function that takes environment variables as
    //! arguments, so `std::env::set_var()` is not used here. The process environment stays
    //! clean, so running in parallel with other tests causes no interference.

    use super::{NO_STATE_PATH_WARNING, resolve_state_path};
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    /// A reference implementation: `default_state_path()` as of base `038eef4`, rewritten to take
    /// injected environment variables. Used to compare with the old behaviour, which ignores
    /// `STATE_DIRECTORY`.
    fn legacy_state_path(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
        let cache_dir = xdg
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home.map(|h| PathBuf::from(h).join(".cache")))?;
        Some(cache_dir.join("preload-ng").join("state.db"))
    }

    // (a) `StateDirectory=` passes a **directory**, `/var/lib/<name>`.
    //     Built into a "file path" like the current default, it is `<dir>/state.db`.
    #[test]
    fn state_directory_resolves_to_dir_plus_state_db() {
        let dir = os("/var/lib/preload-ng");
        assert_eq!(
            resolve_state_path(None, Some(dir.as_os_str()), None, None),
            Some(PathBuf::from("/var/lib/preload-ng/state.db"))
        );
    }

    // systemd may make `STATE_DIRECTORY` a colon-separated list. The first entry is used.
    #[test]
    fn state_directory_uses_the_first_entry_of_the_colon_list() {
        let dirs = os("/var/lib/preload-ng:/var/lib/other");
        assert_eq!(
            resolve_state_path(None, Some(dirs.as_os_str()), None, None),
            Some(PathBuf::from("/var/lib/preload-ng/state.db"))
        );
    }

    // The tail is not rewritten: only `state.db` is appended. No `preload-ng` subdirectory is
    // inserted.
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

    // (b) An explicit setting (CLI `--state` -> `[persistence] state_path` in the config)
    //     beats `STATE_DIRECTORY`. The production `config.toml` and `ExecStart=--state` take
    //     this path, so after the port the state path stays `/var/lib/preload-ng/state.db`.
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

    // (c) With `STATE_DIRECTORY` unset, identical to before (`XDG_CACHE_HOME` -> `HOME/.cache`).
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

    // A non-absolute `XDG_CACHE_HOME` is ignored as in the old implementation, falling through to
    // `HOME`.
    #[test]
    fn relative_xdg_cache_home_is_ignored_as_before() {
        let xdg = os("relative/cache");
        let home = os("/root");
        assert_eq!(
            resolve_state_path(None, None, Some(xdg.as_os_str()), Some(home.as_os_str())),
            Some(PathBuf::from("/root/.cache/preload-ng/state.db"))
        );
    }

    // (c, reinforced) When `STATE_DIRECTORY` is "unset / empty / relative", check over every
    //     combination of inputs that the result **exactly matches** the old behaviour.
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
            // Unset: a setup that passes no `STATE_DIRECTORY` is the old implementation itself.
            assert_eq!(
                resolve_state_path(None, None, xdg_ref, home_ref),
                base,
                "unset STATE_DIRECTORY (xdg={xdg:?} home={home:?})"
            );
            // Relative: not used; old behaviour.
            assert_eq!(
                resolve_state_path(None, Some(relative.as_os_str()), xdg_ref, home_ref),
                base,
                "relative STATE_DIRECTORY (xdg={xdg:?} home={home:?})"
            );
            // Empty: not used; old behaviour.
            assert_eq!(
                resolve_state_path(None, Some(empty.as_os_str()), xdg_ref, home_ref),
                base,
                "empty STATE_DIRECTORY (xdg={xdg:?} home={home:?})"
            );
        }
    }

    // (d) HOME unset and no `STATE_DIRECTORY` either -> `None` (the caller goes in-memory).
    #[test]
    fn no_home_and_no_state_directory_resolves_to_none() {
        assert_eq!(resolve_state_path(None, None, None, None), None);
    }

    // The warning for the same situation recommends `StateDirectory=`. A check against
    // a setup that silently loses learning.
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
