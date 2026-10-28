#![forbid(unsafe_code)]

//! Uses an external process as the prediction model.
//!
//! Each tick it sends a delta and waits for scores. **If no response arrives, it falls back to
//! the built-in model**, so a crashed plugin neither stops nor delays anything.
//!
//! # Fallback is always made visible
//!
//! If users do not notice that the plugin has died and the built-in Markov model is running,
//! they read the `bench accuracy` numbers believing they are evaluating their own model.
//! [`PredictorStatus`] carries "the configured name" and "the name that actually produced the
//! scores" separately, so the mismatch shows.
//!
//! # Send in `learn`, receive in `predict`
//!
//! Ticks are also the plugin's training material, so they keep being sent while
//! `dopredict = false` (prefetch stopped). Stopping them would leave a gap in the observations
//! of the plugin's model alone. Sometimes the answer to a sent tick is not collected, but that is
//! for our own reasons, so it is not counted in `stale_responses`.
//!
//! # The fallback learns too
//!
//! While the plugin is running, `learn` still goes through the built-in model. Falling back to a
//! cold model would defeat the point of the fallback. What gets persisted is also the fallback's
//! state; the plugin keeps its own state itself.
//!
//! # Writing does not wait either
//!
//! The tick is sent synchronously inside `learn`. A blocking write to a pipe stops once the
//! buffer (64 KiB on Linux) fills up if the other side does not read, so a single plugin that
//! stops reading its input would keep the tick from returning (measured: with a tick of 2000
//! running entries, the first `learn` never returned). stdin is non-blocking, unwritten data is
//! carried over, and if not a single byte is read over one cycle the plugin is shut down
//! (`stalls`).

use super::protocol::{
    DaemonMessage, PROTOCOL_VERSION, PluginMessage, ScoreVerdict, verify_scores,
};
use crate::domain::ExeKey;
use crate::plugin_io::{BoundedLines, Line};
use crate::prediction::model::{ModelContext, ModelState, PredictionModel, derive_map_scores};
use crate::prediction::types::Prediction;
use crate::stores::Stores;
use half::f16;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Upper bound on one line of the plugin's stdout.
///
/// `scores` has one entry per exe, so its lines are much longer than those of observation
/// plugins. With a measured model (a few thousand exes) they stay under 1 MiB. The bound keeps a
/// plugin that writes without ever sending a newline from growing memory; longer lines are
/// discarded.
const MAX_LINE: usize = 4 * 1024 * 1024;

/// Upper bound on queued messages received from the reader thread (number of messages).
///
/// When it fills up the reader stops reading and the plugin's writes block. Overflow is not
/// absorbed in the daemon's memory. The queue is drained every tick, so a healthy plugin never
/// gets this far.
const MAX_QUEUED: usize = 8;

/// Interval at which unwritten data is pushed while waiting for the response.
const FLUSH_INTERVAL: Duration = Duration::from_millis(10);

/// Upper bound on the interval between attempts when startup keeps failing (in ticks).
///
/// Startup happens synchronously inside the tick, and a plugin that never returns `ready` stops
/// the tick for `ready_timeout` every time. Each consecutive failure doubles the interval to
/// 1, 2, 4, ... ticks, capped here. With the default cycle (20 seconds) that is about once every
/// 10 minutes.
const MAX_SPAWN_INTERVAL: u32 = 32;

/// Startup settings for the prediction model plugin.
#[derive(Debug, Clone)]
pub struct PluginModelConfig {
    pub command: PathBuf,
    pub args: Vec<String>,
    /// User (uid, gid) to drop to before exec.
    pub drop_to: Option<(u32, u32)>,
    /// Upper bound on waiting for a response. The default is 1/4 of cycle.
    ///
    /// This bound keeps the prediction model from eating up the whole tick's budget; it is not a
    /// guide to how fast the plugin should respond.
    pub timeout: Duration,
    /// Upper bound on waiting for `ready` after startup.
    ///
    /// A **different quantity** from [`timeout`](Self::timeout). Waiting for a response is a
    /// budget spent every cycle, while waiting for startup happens only once, when the plugin has
    /// died. Sharing one value would make startup harder the tighter the response budget is:
    /// interpreted plugins can exceed the response budget with their imports alone.
    ///
    /// The default is the same as `timeout`. Making it longer stops the tick for that much longer
    /// (waiting for startup happens synchronously inside the tick).
    pub ready_timeout: Duration,
}

/// Which prediction model is actually running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PredictorStatus {
    /// Name of the model given in the configuration.
    pub configured: String,
    /// Name of the implementation that actually produced the scores in the most recent tick.
    ///
    /// If it differs from `configured`, a fallback is in effect. Consumers should make this
    /// stand out.
    pub active: String,
    /// Total number of fallbacks.
    pub fallbacks: u64,
    /// Total number of responses that did not arrive in time.
    pub timeouts: u64,
    /// Total number of responses discarded for answering a different tick than requested.
    pub stale_responses: u64,
    /// Total number of scores dropped for being out of range or relative paths.
    pub rejected_scores: u64,
    /// Total number of paths returned by the plugin that do not exist in the model.
    pub unknown_paths: u64,
    /// Total number of times a plugin was shut down for not reading its input for one cycle.
    pub stalls: u64,
}

pub struct PluginModel {
    config: PluginModelConfig,
    fallback: Box<dyn PredictionModel>,
    /// The running plugin. `None` means startup is attempted at the next tick.
    running: Option<RunningPlugin>,
    /// A tick that was sent but whose answer has not been received yet.
    ///
    /// Set in `learn` and cleared in `predict`. In ticks where `predict` is not called
    /// (`dopredict = false`) it stays set and is carried over to the next `learn`, where it is
    /// silently discarded as "an answer we did not go and collect ourselves".
    pending: Option<u64>,
    status: PredictorStatus,
    /// Reason for the last startup failure.
    ///
    /// Startup is attempted every tick, so a `warn!` each time would flood the log with the same
    /// line. It goes to `warn!` only when the reason changes. With `debug!` alone, nobody would
    /// notice that dropping privileges failed and the plugin never started.
    last_spawn_error: Option<String>,
    /// Number of consecutive startup failures. Reset to 0 once startup succeeds.
    spawn_failures: u32,
    /// Number of ticks to skip before the next startup attempt.
    spawn_skips: u32,
}

struct RunningPlugin {
    child: Child,
    outbox: Outbox,
    /// Messages from the reader thread.
    rx: Receiver<PluginMessage>,
    name: String,
    /// Start time of `/proc/<pid>` seen at startup.
    ///
    /// A PID alone cannot tell that "the process with that PID now is the one we started": PIDs
    /// are reused once reaped. With the start time attached, a later attempt to kill it can tell
    /// whether the PID has turned into a different process.
    start_time: Option<u64>,
}

impl PluginModel {
    pub fn new(config: PluginModelConfig, fallback: Box<dyn PredictionModel>) -> Self {
        let configured = config
            .command
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "plugin".to_string());
        Self {
            status: PredictorStatus {
                configured,
                active: fallback.name().to_string(),
                ..Default::default()
            },
            config,
            fallback,
            running: None,
            pending: None,
            last_spawn_error: None,
            spawn_failures: 0,
            spawn_skips: 0,
        }
    }

    pub fn status(&self) -> PredictorStatus {
        self.status.clone()
    }

    /// Substitutes the built-in model.
    fn fall_back(&mut self, ctx: ModelContext<'_>, reason: &str) -> Prediction {
        self.status.fallbacks += 1;
        self.status.active = self.fallback.name().to_string();
        debug!(reason, "predictor fell back to the built-in implementation");
        self.fallback.predict(ctx)
    }

    /// Starts the plugin if it is not running.
    fn ensure_running(&mut self) {
        if self.running.is_some() {
            return;
        }
        if self.spawn_skips > 0 {
            self.spawn_skips -= 1;
            return;
        }
        match spawn(&self.config) {
            Ok(plugin) => {
                info!(plugin = %plugin.name, "predictor plugin started");
                self.running = Some(plugin);
                self.last_spawn_error = None;
                self.spawn_failures = 0;
            }
            Err(err) => {
                // The longer the failures go on, the longer the interval
                // (`MAX_SPAWN_INTERVAL`). Right after the first failure, the next tick tries
                // again. When a running plugin dies, failures are counted again from 0, so it is
                // restarted immediately.
                self.spawn_failures = self.spawn_failures.saturating_add(1);
                let interval = 1u32
                    .checked_shl(self.spawn_failures - 1)
                    .unwrap_or(u32::MAX)
                    .min(MAX_SPAWN_INTERVAL);
                self.spawn_skips = interval - 1;
                let reason = err.to_string();
                if self.last_spawn_error.as_deref() == Some(reason.as_str()) {
                    debug!(%reason, "predictor plugin could not be started");
                } else {
                    warn!(%reason, "predictor plugin could not be started; using the built-in predictor");
                    self.last_spawn_error = Some(reason);
                }
            }
        }
    }

    /// Discards queued messages.
    ///
    /// An answer from a previous tick that arrived late would be mistaken for this tick's
    /// answer. However, what is left in `pending` (the answer to a tick for which `predict` was
    /// not called) was only not collected for our own reasons, so it is not counted as the
    /// plugin's fault.
    fn drain(&mut self) {
        let unconsumed = self.pending.take();
        let mut stale = 0u64;
        if let Some(plugin) = self.running.as_mut() {
            while let Ok(message) = plugin.rx.try_recv() {
                match message {
                    PluginMessage::Scores { scan_id, .. } => {
                        if Some(scan_id) != unconsumed {
                            stale += 1;
                        }
                    }
                    PluginMessage::Warning { message } => {
                        warn!(plugin = %plugin.name, "{message}");
                    }
                    PluginMessage::Ready { .. } => {}
                }
            }
        }
        self.status.stale_responses += stale;
    }

    /// Sends the tick. Returns `true` if it was sent.
    ///
    /// "Sent" does not mean fully written. Unwritten data is pushed between waits in
    /// `await_scores` and in the next `send_tick`.
    fn send_tick(&mut self, ctx: &ModelContext<'_>) -> bool {
        enum Outcome {
            Sent,
            /// Still working through the previous tick, which is not fully written yet.
            Behind,
            Stalled,
            Failed(io::Error),
        }

        let outcome = {
            let Some(plugin) = self.running.as_mut() else {
                return false;
            };
            let outbox = &mut plugin.outbox;
            match outbox.flush() {
                Err(err) => Outcome::Failed(err),
                // Not a single byte was read over one cycle. It is not reading its input.
                Ok(0) if !outbox.is_empty() => Outcome::Stalled,
                // Queuing behind unwritten data would grow without bound. This tick is not sent.
                Ok(_) if !outbox.is_empty() => Outcome::Behind,
                Ok(_) => match outbox.push(&build_tick(ctx)).and_then(|()| outbox.flush()) {
                    Ok(_) => Outcome::Sent,
                    Err(err) => Outcome::Failed(err),
                },
            }
        };

        match outcome {
            Outcome::Sent => true,
            Outcome::Behind => {
                debug!("predictor plugin has not read the previous tick yet; skipping this one");
                false
            }
            Outcome::Stalled => {
                self.status.stalls += 1;
                warn!("predictor plugin stopped reading its input; restarting it");
                self.stop_plugin();
                false
            }
            Outcome::Failed(err) => {
                warn!(?err, "failed to send tick to the predictor plugin");
                // Setting `running = None` alone does not reap the child. A child dropped while
                // alive later piles up as a zombie, and its grandchildren become orphans.
                self.stop_plugin();
                false
            }
        }
    }

    /// Stops and reaps the plugin and empties `running`.
    ///
    /// Shutting down by merely setting the `Option` to `None` is forbidden. A neglected `Child`
    /// stays behind as a zombie after it exits, and with a plugin that keeps restarting they
    /// pile up.
    fn stop_plugin(&mut self) {
        if let Some(plugin) = self.running.take() {
            reap(plugin);
        }
    }

    /// Waits for the answer to the sent tick. `None` if it could not be obtained.
    fn await_scores(&mut self, scan_id: u64) -> Option<Vec<(PathBuf, f32)>> {
        if self.pending != Some(scan_id) {
            return None;
        }
        self.pending = None;

        let timeout = self.config.timeout;
        let deadline = Instant::now() + timeout;
        let died = 'wait: {
            loop {
                let plugin = self.running.as_mut()?;
                let mut remaining = deadline.saturating_duration_since(Instant::now());
                // Push any unwritten data between waits. Even if the tick is larger than the
                // pipe buffer, a plugin that is reading receives all of it within the deadline.
                if !plugin.outbox.is_empty() {
                    if let Err(err) = plugin.outbox.flush() {
                        warn!(?err, "failed to send tick to the predictor plugin");
                        break 'wait true;
                    }
                    if !plugin.outbox.is_empty() {
                        remaining = remaining.min(FLUSH_INTERVAL);
                    }
                }
                match plugin.rx.recv_timeout(remaining) {
                    Ok(PluginMessage::Scores { scan_id: got, exes }) => {
                        match verify_scores(scan_id, got, exes) {
                            ScoreVerdict::Accepted { exes, rejected } => {
                                self.status.rejected_scores += rejected as u64;
                                return Some(exes);
                            }
                            ScoreVerdict::StaleScanId { .. } => {
                                self.status.stale_responses += 1;
                                continue;
                            }
                        }
                    }
                    Ok(PluginMessage::Warning { message }) => {
                        warn!(plugin = %plugin.name, "{message}");
                        continue;
                    }
                    Ok(PluginMessage::Ready { .. }) => continue,
                    Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
                    Err(RecvTimeoutError::Timeout) => {
                        self.status.timeouts += 1;
                        // The plugin is not shut down. If it is merely slow it may make it in
                        // time at the next tick, and restarting costs more.
                        return None;
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        warn!("predictor plugin exited");
                        break 'wait true;
                    }
                }
            }
        };
        if died {
            // The receiver or the pipe is closed = the child has exited or no longer listens.
            // It still has to be reaped, or a zombie is left behind.
            self.stop_plugin();
        }
        None
    }
}

impl PredictionModel for PluginModel {
    fn learn(&mut self, ctx: ModelContext<'_>) {
        // The fallback learns too. Falling back to a cold model would defeat the point.
        self.fallback.learn(ctx);

        self.ensure_running();
        self.drain();
        if self.send_tick(&ctx) {
            self.pending = Some(ctx.scan_id);
        }
    }

    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
        let Some(exes) = self.await_scores(ctx.scan_id) else {
            return self.fall_back(ctx, "no usable response");
        };
        let stores = ctx.stores;

        let mut exe_scores = FxHashMap::default();
        let mut unknown = 0u64;
        for (path, score) in exes {
            match stores.exes.id_by_key(&ExeKey::new(path)) {
                Some(id) => {
                    exe_scores.insert(id, f16::from_f32(score));
                }
                // An exe not in the model. Even if the plugin returns something it knows on its
                // own, it cannot be prefetched. Count it and drop it.
                None => unknown += 1,
            }
        }
        self.status.unknown_paths += unknown;
        self.status.active = self
            .running
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| self.status.configured.clone());

        // The plugin returns only exe scores. Propagation to maps uses the default formula.
        // This contract avoids sending `MapKey` (path + offset + length) over the wire; models
        // that want a weighted derivation are implemented on the built-in side.
        Prediction {
            map_scores: derive_map_scores(stores, &exe_scores),
            exe_scores,
        }
    }

    /// What gets persisted is **the fallback's state**.
    ///
    /// The plugin's model belongs to a separate process, and the daemon cannot see inside it.
    /// The fallback also names the saved name and version itself, so the built-in model's state
    /// stays readable as is even after the plugin is removed.
    fn save_state(&self, stores: &Stores) -> ModelState {
        self.fallback.save_state(stores)
    }

    fn load_state(&mut self, state: ModelState, stores: &Stores) {
        self.fallback.load_state(state, stores);
    }

    fn name(&self) -> &str {
        &self.status.active
    }

    /// `None` while the plugin is running.
    ///
    /// The plugin's state lives in a separate process and cannot be counted. Reporting the
    /// fallback's count would be read as "this is how much the current model remembers". Only
    /// while falling back is the fallback's count the right answer.
    fn size(&self) -> Option<usize> {
        if self.running.is_some() {
            None
        } else {
            self.fallback.size()
        }
    }

    fn status(&self) -> Option<PredictorStatus> {
        Some(self.status.clone())
    }
}

impl std::fmt::Debug for PluginModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginModel")
            .field("status", &self.status)
            .field("running", &self.running.is_some())
            .finish()
    }
}

impl Drop for PluginModel {
    fn drop(&mut self) {
        self.stop_plugin();
    }
}

/// Stops and reaps the running plugin.
fn reap(plugin: RunningPlugin) {
    reap_child(plugin.child, plugin.start_time);
}

/// Stops and reaps a child process together with its process group.
///
/// For the same reason as observation plugins (see `observation::plugin::source::reap`).
/// Killing only the direct child leaves a shell wrapper's grandchild holding the pipe.
///
/// However, **killpg is fired only when it can be confirmed that the process is still our
/// child**. `killpg(pgid)` reaches every member of the group led by `pgid`, so if that PID has
/// turned into a different process, an unrelated process group would be killed.
fn reap_child(mut child: Child, start_time: Option<u64>) {
    let pid = child.id();
    if group_is_still_ours(pid, start_time) {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
    }
    // Insurance in case sending to the group did not work. The PID of an unreaped child is not
    // reused, so `kill` on our own child should be safe. Sent independently of the check above.
    let _ = child.kill();
    // Without reaping, a zombie is left behind. They pile up with a plugin that keeps restarting.
    let _ = child.wait();
}

/// Start time from `/proc/<pid>/stat` (clock ticks since boot).
///
/// `None` if the process does not exist. A PID alone cannot confirm identity, because reaped
/// PIDs are reused. With the start time attached, a different process that took over the same
/// PID can be told apart.
fn process_start_time(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The second field (comm) can contain spaces and parentheses. Splitting what follows the
    // last ')' is the usual way this file reads it.
    let tail = stat.rsplit_once(')')?.1;
    // Index 0 of tail is the third field (state). The start time is the 22nd field, so 19.
    tail.split_whitespace().nth(19)?.parse().ok()
}

/// Whether that PID is still "the very process we started".
///
/// `false` if the start time cannot be read (the process is gone). It is safer not to send
/// signals to a process that cannot be confirmed.
fn group_is_still_ours(pid: u32, recorded_start: Option<u64>) -> bool {
    match (recorded_start, process_start_time(pid)) {
        (Some(recorded), Some(current)) => {
            if recorded == current {
                return true;
            }
            warn!(
                pid,
                "this pid now belongs to a process started elsewhere; not signalling its process group"
            );
            false
        }
        _ => false,
    }
}

fn spawn(config: &PluginModelConfig) -> std::io::Result<RunningPlugin> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    if let Some((uid, gid)) = config.drop_to {
        // Drop gid first. Dropping uid first would remove the privilege to change gid.
        command.gid(gid).uid(uid);
    }

    let mut child = command.spawn()?;
    // Record the start time right after startup. It is checked later before firing killpg.
    let start_time = process_start_time(child.id());
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("predictor plugin stdin was not captured"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("predictor plugin stdout was not captured"))?;

    let mut outbox = Outbox::new(stdin)?;
    // A few dozen bytes into an empty pipe. Nothing is left unwritten.
    outbox.push(&DaemonMessage::hello())?;
    outbox.flush()?;

    // stderr goes to the daemon's log. If the plugin's diagnostics were lost, nothing beyond
    // "it does not work" could be found out.
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new()
            .name("predictor-plugin-err".into())
            .spawn(move || {
                for line in BoundedLines::new(BufReader::new(stderr), MAX_LINE) {
                    match line {
                        Ok(Line::Text(line)) => warn!(target: "predictor_plugin", "{line}"),
                        Ok(bad) => warn!(target: "predictor_plugin", ?bad, "(stderr line dropped)"),
                        Err(_) => break,
                    }
                }
            });
    }

    let (tx, rx) = std::sync::mpsc::sync_channel(MAX_QUEUED);
    std::thread::Builder::new()
        .name("predictor-plugin".into())
        .spawn(move || {
            for line in BoundedLines::new(BufReader::new(stdout), MAX_LINE) {
                let line = match line {
                    Ok(Line::Text(line)) => line,
                    // Keep reading even if one line is unusable. Treated like broken JSON.
                    Ok(bad) => {
                        debug!(?bad, "unusable line from the predictor plugin");
                        continue;
                    }
                    Err(_) => return,
                };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<PluginMessage>(&line) {
                    // Stop reading if the receiver is gone.
                    Ok(message) => {
                        if tx.send(message).is_err() {
                            return;
                        }
                    }
                    Err(err) => debug!(?err, "unparseable line from the predictor plugin"),
                }
            }
        })?;

    // Wait for ready. Waiting here detects a version mismatch before the first tick. If it does
    // not arrive, treat it as a startup failure.
    let name = match rx.recv_timeout(config.ready_timeout) {
        Ok(PluginMessage::Ready { name, protocol }) if protocol == PROTOCOL_VERSION => name,
        Ok(PluginMessage::Ready { protocol, .. }) => {
            reap_child(child, start_time);
            return Err(std::io::Error::other(format!(
                "predictor plugin speaks protocol {protocol}, daemon speaks {PROTOCOL_VERSION}"
            )));
        }
        Ok(other) => {
            reap_child(child, start_time);
            return Err(std::io::Error::other(format!(
                "predictor plugin sent {other:?} before ready"
            )));
        }
        Err(_) => {
            reap_child(child, start_time);
            return Err(std::io::Error::other(
                "predictor plugin did not become ready",
            ));
        }
    };

    Ok(RunningPlugin {
        child,
        outbox,
        rx,
        name,
        start_time,
    })
}

/// The plugin's stdin. Writes do not block (see the top of the module).
struct Outbox {
    stdin: ChildStdin,
    /// Bytes not yet in the pipe.
    pending: Vec<u8>,
}

impl Outbox {
    fn new(stdin: ChildStdin) -> io::Result<Self> {
        use nix::fcntl::{FcntlArg, OFlag, fcntl};
        let flags = OFlag::from_bits_truncate(fcntl(&stdin, FcntlArg::F_GETFL)?);
        fcntl(&stdin, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        Ok(Self {
            stdin,
            pending: Vec::new(),
        })
    }

    fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Queues one line. Writing is done by [`flush`](Self::flush).
    fn push(&mut self, message: &DaemonMessage) -> io::Result<()> {
        serde_json::to_writer(&mut self.pending, message).map_err(io::Error::other)?;
        self.pending.push(b'\n');
        Ok(())
    }

    /// Writes as much as the pipe accepts and returns the number of bytes written.
    ///
    /// Returns partway if the pipe is full. `EPIPE` if the other side has closed its read end.
    fn flush(&mut self) -> io::Result<usize> {
        let mut written = 0;
        while written < self.pending.len() {
            match self.stdin.write(&self.pending[written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => written += n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        self.pending.drain(..written);
        Ok(written)
    }
}

/// Builds the delta to send.
fn build_tick(ctx: &ModelContext<'_>) -> DaemonMessage {
    let paths =
        |keys: &[ExeKey]| -> Vec<PathBuf> { keys.iter().map(|k| k.path().to_path_buf()).collect() };
    let ModelContext {
        stores,
        delta,
        scan_id,
        cycle,
    } = ctx;

    DaemonMessage::Tick {
        scan_id: *scan_id,
        model_time: stores.model_time,
        cycle_secs: cycle.as_secs(),
        running: stores
            .exes
            .iter()
            .filter(|(_, exe)| exe.running)
            .map(|(_, exe)| exe.key.path().to_path_buf())
            .collect(),
        started: paths(&delta.running_now),
        stopped: paths(&delta.stopped_now),
        new_exes: paths(&delta.new_exes),
        seen: paths(&delta.seen_exes),
    }
}

/// A receiver whose sender is gone. Tests use it to create "no response arrives".
#[cfg(test)]
fn dead_receiver() -> Receiver<PluginMessage> {
    let (tx, rx) = std::sync::mpsc::channel();
    drop(tx);
    rx
}

#[cfg(test)]
#[allow(dead_code)]
fn assert_send<T: Send>() {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ExeId, MapSegment};
    use crate::observation::ModelDelta;
    use crate::stores::Stores;
    use std::sync::mpsc::TryRecvError;

    /// Dummy that returns fixed scores. Used as the fallback.
    #[derive(Debug, Default)]
    struct Fixed {
        name: &'static str,
        score: f32,
        /// Number of times `learn` was called. Checks that the fallback learns too.
        learned: usize,
    }

    impl Fixed {
        fn new(name: &'static str, score: f32) -> Self {
            Self {
                name,
                score,
                learned: 0,
            }
        }
    }

    impl PredictionModel for Fixed {
        fn learn(&mut self, _ctx: ModelContext<'_>) {
            self.learned += 1;
        }
        fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction {
            let exe_scores: FxHashMap<ExeId, f16> = ctx
                .stores
                .exes
                .iter()
                .map(|(id, _)| (id, f16::from_f32(self.score)))
                .collect();
            Prediction {
                map_scores: derive_map_scores(ctx.stores, &exe_scores),
                exe_scores,
            }
        }
        fn name(&self) -> &str {
            self.name
        }
        fn size(&self) -> Option<usize> {
            Some(self.learned)
        }
    }

    /// Runs one tick and returns the prediction. `learn` first, `predict` second is the engine's
    /// contract, so tests call them that way too.
    fn tick(model: &mut PluginModel, ctx: ModelContext<'_>) -> Prediction {
        model.learn(ctx);
        model.predict(ctx)
    }

    fn stores_with(exes: &[&str]) -> Stores {
        let mut stores = Stores::default();
        for path in exes {
            let id = stores.ensure_exe(ExeKey::new(*path));
            let map = stores.ensure_map(MapSegment::new(format!("{path}.so"), 0, 4096, 0));
            stores.attach_map(id, map);
        }
        stores
    }

    /// Context for tests. A fixed `scan_id` of 1 is enough (only one tick is run).
    fn ctx<'a>(stores: &'a Stores, delta: &'a ModelDelta) -> ModelContext<'a> {
        ModelContext {
            stores,
            delta,
            scan_id: 1,
            cycle: Duration::from_secs(20),
        }
    }

    fn config(command: &str, timeout_ms: u64) -> PluginModelConfig {
        PluginModelConfig {
            command: PathBuf::from(command),
            args: Vec::new(),
            drop_to: None,
            timeout: Duration::from_millis(timeout_ms),
            // Startup gets a generous wait, separate from the response wait. Tests run in
            // parallel, so starting the shell can take a few hundred ms. Sharing this with the
            // response wait makes tests meant to check "no response arrives" fail with "startup
            // did not make it in time" (they actually did).
            ready_timeout: Duration::from_secs(10),
        }
    }

    /// Builds a plugin that passes the given body to the shell.
    ///
    /// The script is **not written to a file**. Exec'ing right after writing hits `ETXTBSY` in
    /// the window where another thread's `fork` has inherited the write fd. With tests running in
    /// parallel this happens, and tests meant to check "no response arrives" fail with "could
    /// not start" (it actually failed about once in 10 runs). Passing it to `sh -c` involves no
    /// file, so the race disappears altogether.
    fn script(_dir: &std::path::Path, body: &str) -> PluginModelConfig {
        let mut config = config("/bin/sh", 3000);
        config.args = vec!["-c".to_string(), body.to_string()];
        config.timeout = Duration::from_secs(3);
        config
    }

    #[test]
    fn a_missing_command_falls_back_without_failing() {
        // A plugin that does not work must not stop prediction.
        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(
            config("/nonexistent/predictor", 100),
            Box::new(Fixed::new("markov", 0.5)),
        );

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        assert_eq!(scores.len(), 1, "the fallback's scores come out");
        assert_eq!(predictor.status().fallbacks, 1);
        assert_eq!(predictor.status().active, "markov");
        assert_ne!(
            predictor.status().configured,
            predictor.status().active,
            "the mismatch is visible"
        );
    }

    #[test]
    fn a_plugin_that_cannot_start_is_retried_with_backoff() {
        // Startup happens synchronously inside the tick. So that a plugin that never returns
        // ready does not cost ready_timeout every tick, attempts are spaced further apart the
        // longer failures go on.
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();
        let mut predictor = PluginModel::new(
            config("/nonexistent/predictor", 100),
            Box::new(Fixed::new("markov", 0.5)),
        );

        // Attempts at ticks 1, 2, 4, 8, ... . 7 ticks give 3 attempts.
        for _ in 0..7 {
            tick(&mut predictor, ctx(&stores, &delta));
        }
        assert_eq!(predictor.spawn_failures, 3);
        assert_eq!(
            predictor.status().fallbacks,
            7,
            "skipped ticks are filled by the fallback too"
        );

        tick(&mut predictor, ctx(&stores, &delta));
        assert_eq!(predictor.spawn_failures, 4, "4th attempt at tick 8");
    }

    #[test]
    fn the_spawn_interval_stops_growing_at_its_ceiling() {
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();
        let mut predictor = PluginModel::new(
            config("/nonexistent/predictor", 100),
            Box::new(Fixed::new("markov", 0.5)),
        );
        predictor.spawn_failures = 40;
        tick(&mut predictor, ctx(&stores, &delta));
        assert_eq!(predictor.spawn_skips, MAX_SPAWN_INTERVAL - 1);
    }

    #[test]
    fn a_plugin_that_answers_is_used() {
        let dir = tempfile::tempdir().unwrap();
        // Reads hello, returns ready, and returns scores for each tick.
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
while read -r line; do
  id=$(echo "$line" | sed -n 's/.*"scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.75]]}"
done"#,
        );

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        assert_eq!(
            scores.get(&id).copied().map(f16::to_f32),
            Some(0.75),
            "the plugin's scores are used"
        );
        assert_eq!(predictor.status().fallbacks, 0);
        assert_eq!(predictor.status().active, "demo");
    }

    #[test]
    fn a_silent_plugin_times_out_and_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        // Returns ready but never answers ticks.
        let mut cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"slow","protocol":1}'
sleep 300"#,
        );
        cfg.timeout = Duration::from_millis(300);

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.25)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        assert_eq!(scores.get(&id).copied().map(f16::to_f32), Some(0.25));
        let status = predictor.status();
        assert_eq!(status.timeouts, 1, "status={status:?} model={predictor:?}");
        assert_eq!(status.fallbacks, 1, "status={status:?}");
    }

    /// A delta with `n` running entries. One tick's line exceeds the pipe buffer (64 KiB).
    fn big_delta(n: usize) -> ModelDelta {
        ModelDelta {
            running_now: (0..n)
                .map(|i| ExeKey::new(format!("/usr/lib/some/long/directory/name/binary-{i:06}")))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_plugin_that_stops_reading_does_not_block_the_tick() {
        // Regression test: with blocking writes to stdin, `learn` never returned once the pipe
        // buffer filled up for a plugin that does not read its input. So that a hang does not
        // freeze the whole test, it runs on a separate thread and is judged by time.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = script(
                dir.path(),
                r#"read _hello
echo '{"type":"ready","name":"deaf","protocol":1}'
exec sleep 300"#,
            );
            cfg.timeout = Duration::from_millis(200);
            let stores = stores_with(&["/usr/bin/a"]);
            let delta = big_delta(2000);
            let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

            let at = |scan_id| ModelContext {
                stores: &stores,
                delta: &delta,
                scan_id,
                cycle: Duration::from_secs(20),
            };
            tick(&mut predictor, at(1));
            let pid = predictor
                .running
                .as_ref()
                .expect("plugin is running")
                .child
                .id();
            tick(&mut predictor, at(2));
            let _ = done_tx.send((predictor.status(), pid, predictor.running.is_none()));
        });

        let (status, pid, stopped) = done_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("tick did not return (blocked writing to stdin)");
        assert_eq!(
            status.stalls, 1,
            "a plugin that does not read is shut down: {status:?}"
        );
        assert_eq!(
            status.fallbacks, 2,
            "both ticks are filled by the fallback: {status:?}"
        );
        assert!(stopped, "a shut-down plugin is not kept");
        assert!(!alive(pid), "pid {pid} survived");
    }

    #[test]
    fn a_tick_larger_than_the_pipe_buffer_still_reaches_a_reading_plugin() {
        // Unwritten data is pushed between waits for the response. A plugin that is reading is
        // not shut down.
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
while read -r line; do
  id=$(echo "$line" | sed -n 's/^{"type":"tick","scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.75]]}"
done"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = big_delta(2000);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let scores = tick(&mut predictor, ctx(&stores, &delta)).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        let status = predictor.status();
        assert_eq!(
            scores.get(&id).copied().map(f16::to_f32),
            Some(0.75),
            "the plugin's scores are used: {status:?}"
        );
        assert_eq!(status.stalls, 0);
        assert_eq!(status.fallbacks, 0);
    }

    #[test]
    fn an_overlong_line_from_the_plugin_is_skipped() {
        // A line over the limit is discarded, and the following response is received normally.
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            &format!(
                r#"read _hello
echo '{{"type":"ready","name":"demo","protocol":1}}'
head -c {} /dev/zero | tr '\0' a
echo
while read -r line; do
  id=$(echo "$line" | sed -n 's/.*"scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.75]]}}"
done"#,
                MAX_LINE + 1
            ),
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        let id = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        assert_eq!(
            scores.get(&id).copied().map(f16::to_f32),
            Some(0.75),
            "status={:?}",
            predictor.status()
        );
    }

    #[test]
    fn a_protocol_mismatch_is_refused_at_startup() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"future","protocol":99}'
sleep 300"#,
        );

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));

        let _ = tick(&mut predictor, ctx(&stores, &ModelDelta::default()));
        assert_eq!(
            predictor.status().active,
            "markov",
            "a plugin with a different version is not used"
        );
        assert!(predictor.status().fallbacks >= 1);
    }

    #[test]
    fn unknown_paths_are_counted_not_scored() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
while read -r line; do
  id=$(echo "$line" | sed -n 's/.*"scan_id":\([0-9]*\).*/\1/p')
  [ -z "$id" ] && continue
  echo "{\"type\":\"scores\",\"scan_id\":$id,\"exes\":[[\"/usr/bin/a\",0.5],[\"/not/in/model\",0.9]]}"
done"#,
        );

        let stores = stores_with(&["/usr/bin/a"]);
        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.1)));

        let scores = tick(&mut predictor, ctx(&stores, &ModelDelta::default())).exe_scores;
        assert_eq!(scores.len(), 1, "paths not in the model are left out");
        assert_eq!(predictor.status().unknown_paths, 1);
    }

    #[test]
    fn the_tick_message_carries_the_delta_as_paths() {
        let mut stores = stores_with(&["/usr/bin/a", "/usr/bin/b"]);
        let a = stores.exes.id_by_key(&ExeKey::new("/usr/bin/a")).unwrap();
        stores.exes.get_mut(a).unwrap().running = true;
        stores.model_time = 140;

        let delta = ModelDelta {
            new_exes: vec![ExeKey::new("/usr/bin/c")],
            running_now: vec![ExeKey::new("/usr/bin/a")],
            stopped_now: vec![ExeKey::new("/usr/bin/b")],
            seen_exes: vec![ExeKey::new("/usr/bin/a"), ExeKey::new("/usr/bin/git")],
            ..Default::default()
        };

        let context = ModelContext {
            stores: &stores,
            delta: &delta,
            scan_id: 9,
            cycle: Duration::from_secs(20),
        };
        match build_tick(&context) {
            DaemonMessage::Tick {
                scan_id,
                model_time,
                running,
                started,
                stopped,
                new_exes,
                cycle_secs,
                seen,
            } => {
                assert_eq!(scan_id, 9);
                assert_eq!(model_time, 140);
                assert_eq!(cycle_secs, 20, "the cycle length is passed on");
                assert_eq!(running, vec![PathBuf::from("/usr/bin/a")]);
                assert_eq!(started, vec![PathBuf::from("/usr/bin/a")]);
                assert_eq!(stopped, vec![PathBuf::from("/usr/bin/b")]);
                assert_eq!(new_exes, vec![PathBuf::from("/usr/bin/c")]);
                // Short-lived programs visible only through fanotify are reported as used too.
                assert_eq!(
                    seen,
                    vec![PathBuf::from("/usr/bin/a"), PathBuf::from("/usr/bin/git")]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_dead_channel_reports_disconnected_rather_than_hanging() {
        // The reader thread has finished. Shut down without waiting for the timeout.
        let rx = dead_receiver();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(30)),
            Err(RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn try_recv_on_a_dead_channel_is_disconnected() {
        let rx = dead_receiver();
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    // ------------------------------------------------------------------
    // Reaping child processes (zombies, orphans, PID reuse)
    // ------------------------------------------------------------------

    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;

    /// Whether a child of this test process is still unreaped.
    ///
    /// If already reaped (or never a child) `ECHILD` is returned. If it remains as a zombie,
    /// `Exited` reaps it. If it remains alive, `StillAlive`.
    fn unreaped(pid: u32) -> bool {
        match waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG)) {
            Err(nix::errno::Errno::ECHILD) => false,
            Ok(WaitStatus::StillAlive) => true,
            Ok(_) => true,
            Err(err) => panic!("waitpid({pid}): {err}"),
        }
    }

    /// Whether a process with that PID still exists (zombies included).
    fn alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn the_start_time_of_a_live_process_is_readable() {
        // Misreading the 22nd field of `/proc/<pid>/stat` would make the check wrongly decide
        // "a different process" even for a live one and never fire killpg. This tests the
        // reading itself.
        let me = std::process::id();
        assert!(
            process_start_time(me).is_some(),
            "nothing can be verified if our own start time cannot be read"
        );
        assert_eq!(process_start_time(u32::MAX), None);
    }

    #[test]
    fn a_recycled_pid_is_never_signalled() {
        // The check itself, done before killpg: "is this the very process we started?"
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let start = process_start_time(pid).expect("a live child has a start time");
        assert!(
            group_is_still_ours(pid, Some(start)),
            "a live child of ours may be signalled"
        );
        assert!(
            !group_is_still_ours(pid, Some(start + 1)),
            "a different start time means a different process; must not signal"
        );
        assert!(
            !group_is_still_ours(pid, None),
            "no recorded start time (cannot be verified) means no signal"
        );

        let _ = child.kill();
        child.wait().unwrap();
        assert_eq!(
            process_start_time(pid),
            None,
            "the PID disappears once reaped"
        );
        assert!(
            !group_is_still_ours(pid, Some(start)),
            "no signal to a vanished PID (it may have been reused)"
        );
    }

    #[test]
    fn dropping_the_model_reaps_a_running_plugin() {
        // Regression test: `Drop` only let go of `running`, and live children were left
        // unreaped as zombies.
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
sleep 300"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();
        assert!(alive(pid));

        drop(predictor);

        assert!(!unreaped(pid), "pid {pid} is left unreaped");
        assert!(!alive(pid), "pid {pid} survived");
    }

    #[test]
    fn a_broken_pipe_reaps_the_plugin_instead_of_orphaning_it() {
        // Regression test: just setting `running = None` when `send_tick` fails throws away a
        // live child process.
        let dir = tempfile::tempdir().unwrap();
        // Close stdin shortly after returning ready. Writes after the close fail with
        // EPIPE.
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"demo","protocol":1}'
sleep 0.4
exec 0<&-
sleep 300"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();

        // Wait for the other side to close stdin (a bit longer than the script's 0.4 seconds).
        std::thread::sleep(Duration::from_millis(900));
        predictor.learn(ctx(&stores, &delta));

        assert!(
            predictor.running.is_none(),
            "shut down when the pipe breaks"
        );
        assert!(!unreaped(pid), "pid {pid} is left unreaped");
        assert!(!alive(pid), "pid {pid} survived");
    }

    #[test]
    fn a_plugin_that_exits_is_reaped_after_the_channel_closes() {
        // The child itself exited and the receiver was closed. It still has to be reaped.
        let dir = tempfile::tempdir().unwrap();
        let cfg = script(
            dir.path(),
            r#"read _hello
echo '{"type":"ready","name":"gone","protocol":1}'
read _tick"#,
        );
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();

        let prediction = predictor.predict(ctx(&stores, &delta));
        assert!(
            prediction.exe_scores.values().all(|s| s.to_f32() == 0.5),
            "no response, so the fallback's scores come out"
        );
        assert!(predictor.running.is_none());
        assert!(!unreaped(pid), "pid {pid} is left unreaped");
    }

    #[test]
    fn killpg_still_takes_the_whole_process_group() {
        // Tightening the check would be pointless if it made killpg stop working. This checks
        // that even the shell's grandchild (`sleep` in the same process group) goes away.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild.pid");
        let body = format!(
            r#"read _hello
echo '{{"type":"ready","name":"demo","protocol":1}}'
sleep 30 &
echo $! > {}
sleep 300"#,
            marker.display()
        );
        let cfg = script(dir.path(), &body);
        let stores = stores_with(&["/usr/bin/a"]);
        let delta = ModelDelta::default();

        let mut predictor = PluginModel::new(cfg, Box::new(Fixed::new("markov", 0.5)));
        predictor.learn(ctx(&stores, &delta));
        let pid = predictor
            .running
            .as_ref()
            .expect("plugin is running")
            .child
            .id();

        let mut grandchild = None;
        // `echo $! > file` creates the file and then writes it. Reading in between gives an
        // empty file, so a successful read alone does not end the loop (it once read the empty
        // file, gave up, and the test failed).
        for _ in 0..250 {
            grandchild = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok());
            if grandchild.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let grandchild = grandchild.expect("the plugin wrote its child's pid");

        drop(predictor);

        assert!(!alive(pid), "the child itself is still there");
        for _ in 0..50 {
            if !alive(grandchild) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("grandchild process {grandchild} survived (killpg is not working)");
    }
}
