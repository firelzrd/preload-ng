#![forbid(unsafe_code)]

//! Treats an external process as an observation source.
//!
//! The daemon starts the plugin as a child process and keeps reading NDJSON from its stdout.
//! `collect()` only takes what has accumulated, which gives it the same shape as
//! `FanotifySource`.
//!
//! # It does not stop when the plugin crashes
//!
//! Plugins are third-party code and are assumed to crash. When the child dies it is
//! restarted with exponential backoff, and meanwhile `collect()` returns nothing. The daemon
//! keeps running on the other sources. One monitor stopping and prefetch stopping are
//! separate accidents, and the former is not escalated into the latter.

use super::protocol::{Hello, PROTOCOL_VERSION, PluginMessage, PluginOrigin, to_event};
use crate::error::Error;
use crate::observation::{
    ObservationOrigin, ObservationSource, ScanWarning, SourceOutput, SourceStats,
};
use crate::plugin_io::{BoundedLines, Line};
use std::io::{BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Restart backoff. A lower bound so that a plugin that keeps crashing does not burn CPU,
/// and an upper bound so that recovery is never given up.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Upper bound on the number of events taken in one `collect`.
///
/// Prevents a runaway plugin from eating up memory in one tick. Anything beyond it is
/// counted as dropped.
const MAX_BUFFERED: usize = 100_000;

/// Upper bound on the length of one line (stdout and stderr).
///
/// One message carries at most two paths, and `PATH_MAX` is 4096. This bound keeps memory
/// from growing with a plugin that keeps writing without sending a newline; lines that
/// exceed it are discarded and counted as dropped.
const MAX_LINE: usize = 64 * 1024;

/// Upper bound on the warnings taken in one `collect`.
///
/// Warnings accumulate in a buffer separate from events, so [`MAX_BUFFERED`] does not apply.
/// Anything beyond it is counted as `warnings_dropped`.
const MAX_WARNINGS: usize = 64;

#[derive(Debug, Clone)]
pub struct PluginConfig {
    /// The command to start.
    pub command: std::path::PathBuf,
    pub args: Vec<String>,
    /// The user (uid, gid) to drop to before exec. `None` means the same privileges as the
    /// daemon.
    ///
    /// The daemon runs as root + `CAP_SYS_ADMIN`, and not running third-party code with the
    /// same privileges is one of the main reasons to keep it out of process.
    pub drop_to: Option<(u32, u32)>,
}

#[derive(Debug, Default)]
struct Counters {
    events_emitted: AtomicU64,
    events_dropped: AtomicU64,
    restarts: AtomicU64,
    /// Cumulative warnings received (including discarded ones).
    warnings: AtomicU64,
    /// Warnings discarded beyond [`MAX_WARNINGS`].
    warnings_dropped: AtomicU64,
    /// Events that arrived before `ready` and were discarded. Also included in
    /// `events_dropped`.
    events_before_ready: AtomicU64,
    /// The origin the plugin claimed. Undetermined until `Ready` is received.
    origin_is_file_open: AtomicBool,
    ready: AtomicBool,
}

#[derive(Default)]
struct Buffer {
    messages: Vec<PluginMessage>,
    warnings: Vec<String>,
}

pub struct PluginSource {
    name: String,
    config: PluginConfig,
    buffer: Arc<Mutex<Buffer>>,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    /// The running child process. Shared so that it can be killed on shutdown.
    ///
    /// The stop flag alone is not enough. The reader thread is blocked reading the child's
    /// stdout and does not return until the child ends. Killing the child so that its stdout
    /// closes is the only sure way to wake the reader. Without this, daemon shutdown would
    /// wait for as long as the plugin lives.
    child: Arc<Mutex<Option<Child>>>,
    reader: Option<JoinHandle<()>>,
}

impl PluginSource {
    /// Start the plugin.
    ///
    /// Failing to start is not an `Err`. One plugin not running does not stop the daemon
    /// from starting. It is retried after backoff.
    pub fn spawn(name: impl Into<String>, config: PluginConfig) -> Self {
        let name = name.into();
        let buffer = Arc::new(Mutex::new(Buffer::default()));
        let counters = Arc::new(Counters::default());
        let stop = Arc::new(AtomicBool::new(false));

        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));

        let reader = {
            let name = name.clone();
            let config = config.clone();
            let buffer = Arc::clone(&buffer);
            let counters = Arc::clone(&counters);
            let stop = Arc::clone(&stop);
            let child = Arc::clone(&child);
            std::thread::Builder::new()
                .name(format!("plugin-{name}"))
                .spawn(move || supervise(name, config, buffer, counters, stop, child))
                .ok()
        };

        if reader.is_none() {
            warn!(plugin = %name, "failed to spawn the supervisor thread");
        }

        Self {
            name,
            config,
            buffer,
            counters,
            stop,
            child,
            reader,
        }
    }

    fn origin(&self) -> ObservationOrigin {
        if self.counters.origin_is_file_open.load(Ordering::Relaxed) {
            ObservationOrigin::FileOpen
        } else {
            ObservationOrigin::ProcMaps
        }
    }
}

impl ObservationSource for PluginSource {
    fn collect(&mut self, time: u64, _scan_id: u64) -> Result<SourceOutput, Error> {
        let (messages, plugin_warnings) = {
            let mut guard = match self.buffer.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            (
                std::mem::take(&mut guard.messages),
                std::mem::take(&mut guard.warnings),
            )
        };

        let origin = self.origin();
        let mut events = Vec::with_capacity(messages.len());
        let mut dropped = 0u64;

        for message in messages {
            match to_event(message, origin, time) {
                Some(event) => events.push(event),
                // What cannot be converted is counted as dropped. This shows situations such
                // as a plugin that keeps sending relative paths as a number.
                None => dropped += 1,
            }
        }

        let warnings = plugin_warnings
            .into_iter()
            .map(|message| ScanWarning::SourceFailed {
                source: self.name.clone(),
                reason: message,
            })
            .collect();

        self.counters
            .events_emitted
            .fetch_add(events.len() as u64, Ordering::Relaxed);
        if dropped > 0 {
            self.counters
                .events_dropped
                .fetch_add(dropped, Ordering::Relaxed);
        }

        Ok(SourceOutput { events, warnings })
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn stats(&self) -> Option<SourceStats> {
        let buffered = self.buffer.lock().map(|b| b.messages.len()).unwrap_or(0);
        Some(
            SourceStats {
                name: self.name.clone(),
                events_emitted: self.counters.events_emitted.load(Ordering::Relaxed),
                events_dropped: self.counters.events_dropped.load(Ordering::Relaxed),
                detail: Default::default(),
            }
            .with_detail("restarts", self.counters.restarts.load(Ordering::Relaxed))
            .with_detail("buffered", buffered as u64)
            .with_detail("warnings", self.counters.warnings.load(Ordering::Relaxed))
            .with_detail(
                "warnings_dropped",
                self.counters.warnings_dropped.load(Ordering::Relaxed),
            )
            .with_detail(
                "events_before_ready",
                self.counters.events_before_ready.load(Ordering::Relaxed),
            )
            .with_detail(
                "ready",
                u64::from(self.counters.ready.load(Ordering::Relaxed)),
            ),
        )
    }
}

impl std::fmt::Debug for PluginSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginSource")
            .field("name", &self.name)
            .field("command", &self.config.command)
            .field("ready", &self.counters.ready.load(Ordering::Relaxed))
            .field("restarts", &self.counters.restarts.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for PluginSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Kill the child so that its stdout closes. That is what wakes the reader thread.
        // In the opposite order (join first), it would not return until the child ended on
        // its own.
        reap(&self.child);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

/// Stop and reap the running child process, if there is one.
///
/// **The whole process group is killed.** Killing only the direct child is not enough. If
/// the plugin started another process (thin shell wrappers typically do), that grandchild
/// survives holding the write end of the same stdout pipe. The pipe does not close, so the
/// reader thread's `lines()` never sees EOF and `join` waits for as long as the grandchild
/// lives.
///
/// This actually got stuck: killing `sh -c 'echo ...; sleep 300'` left `sleep` behind, and
/// `Drop` did not return for 300 seconds. Daemon shutdown would be dragged along by the
/// plugin's lifetime.
fn reap(slot: &Arc<Mutex<Option<Child>>>) {
    let child = {
        let mut guard = match slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.take()
    };
    let Some(mut child) = child else {
        return;
    };

    // It was started with `process_group(0)`, so the pgid equals the child's pid.
    let pid = child.id() as i32;
    if pid > 0 {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        // Carry on even if it fails. Usually the group is just already gone.
        let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
    }
    // A fallback in case sending to the group did not work.
    let _ = child.kill();
    // Without reaping, a zombie is left. They pile up with a plugin that keeps restarting.
    let _ = child.wait();
}

/// Start the child process, and keep restarting it when it dies.
fn supervise(
    name: String,
    config: PluginConfig,
    buffer: Arc<Mutex<Buffer>>,
    counters: Arc<Counters>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
) {
    let mut backoff = BACKOFF_MIN;

    while !stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        match run_once(&name, &config, &buffer, &counters, &stop, &child) {
            Ok(()) => debug!(plugin = %name, "plugin exited"),
            Err(err) => warn!(plugin = %name, ?err, "plugin failed"),
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }

        counters.restarts.fetch_add(1, Ordering::Relaxed);
        counters.ready.store(false, Ordering::Relaxed);

        // If it ran for a while, treat it as a transient failure and reset the backoff.
        // Only those that keep crashing right after start should be throttled.
        if started.elapsed() >= BACKOFF_MAX {
            backoff = BACKOFF_MIN;
        }
        warn!(plugin = %name, ?backoff, "restarting plugin");

        // Wait in small slices so as to react quickly to a stop request.
        let deadline = Instant::now() + backoff;
        while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100).min(backoff));
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }

    debug!(plugin = %name, "plugin supervisor stopped");
}

/// Start once and read until stdout ends.
fn run_once(
    name: &str,
    config: &PluginConfig,
    buffer: &Arc<Mutex<Buffer>>,
    counters: &Arc<Counters>,
    stop: &Arc<AtomicBool>,
    slot: &Arc<Mutex<Option<Child>>>,
) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Give it its own process group, so that the whole group can be killed on shutdown
        // (see `reap`). A side effect is that terminal signals no longer reach the plugin,
        // but that is desirable for a daemon's child.
        .process_group(0);

    if let Some((uid, gid)) = config.drop_to {
        // Drop the gid first. Dropping the uid first would lose the privilege to change the
        // gid.
        command.gid(gid).uid(uid);
    }

    let mut child = command.spawn()?;

    // Forward stderr to the daemon's log. If the plugin's diagnostics were lost, nothing
    // beyond "it does not work" could be known.
    if let Some(stderr) = child.stderr.take() {
        let name = name.to_string();
        let _ = std::thread::Builder::new()
            .name(format!("plugin-{name}-err"))
            .spawn(move || {
                for line in BoundedLines::new(BufReader::new(stderr), MAX_LINE) {
                    match line {
                        Ok(Line::Text(line)) => warn!(plugin = %name, "{line}"),
                        Ok(Line::TooLong) => {
                            warn!(plugin = %name, "(stderr line too long, dropped)")
                        }
                        Ok(Line::NotUtf8) => {
                            warn!(plugin = %name, "(stderr line not UTF-8, dropped)")
                        }
                        Err(_) => break,
                    }
                }
            });
    }

    if let Some(mut stdin) = child.stdin.take() {
        let hello =
            serde_json::to_string(&Hello::observation_source()).map_err(std::io::Error::other)?;
        writeln!(stdin, "{hello}")?;
        stdin.flush()?;
        // Close it explicitly, so that a plugin designed to wait for EOF before starting
        // still proceeds.
        drop(stdin);
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("plugin stdout was not captured"))?;

    // Share it before starting to read. A stop request arriving after this point can surely
    // kill it.
    {
        let mut guard = match slot.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = Some(child);
    }

    // If a stop request came before this point, `Drop` saw an empty `slot`, passed through,
    // and is waiting in `join`. Starting to read now, `join` would never return with a plugin
    // that writes nothing. `Drop` sets `stop` before taking `slot`, so after going through
    // the lock above it is surely visible here.
    if stop.load(Ordering::Relaxed) {
        reap(slot);
        return Ok(());
    }

    let result = read_messages(name, stdout, buffer, counters, stop);
    // None if Drop took it first. In that case it has already been reaped.
    reap(slot);
    result
}

fn read_messages(
    name: &str,
    stdout: impl std::io::Read,
    buffer: &Arc<Mutex<Buffer>>,
    counters: &Arc<Counters>,
    stop: &Arc<AtomicBool>,
) -> std::io::Result<()> {
    for line in BoundedLines::new(BufReader::new(stdout), MAX_LINE) {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let line = match line? {
            Line::Text(line) => line,
            // One unusable line does not tear down the whole connection. Count it like broken
            // JSON and move on.
            bad @ (Line::TooLong | Line::NotUtf8) => {
                counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                debug!(plugin = %name, ?bad, "unusable line from plugin");
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }

        let message: PluginMessage = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(err) => {
                // One broken line does not tear down the whole connection. Count it and move
                // on.
                counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                debug!(plugin = %name, ?err, "unparseable line from plugin");
                continue;
            }
        };

        match message {
            PluginMessage::Ready {
                name: reported,
                protocol,
                origin,
            } => {
                if protocol != PROTOCOL_VERSION {
                    // Do not accept a different version. If it seems readable but means
                    // something different, the accuracy metrics silently go wrong.
                    return Err(std::io::Error::other(format!(
                        "plugin speaks protocol {protocol}, daemon speaks {PROTOCOL_VERSION}"
                    )));
                }
                counters
                    .origin_is_file_open
                    .store(matches!(origin, PluginOrigin::FileOpen), Ordering::Relaxed);
                counters.ready.store(true, Ordering::Relaxed);
                info!(plugin = %name, reported = %reported, ?origin, "plugin ready");
            }
            PluginMessage::Warning { message } => {
                counters.warnings.fetch_add(1, Ordering::Relaxed);
                let mut guard = match buffer.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                if guard.warnings.len() >= MAX_WARNINGS {
                    counters.warnings_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                // Log it here. `ScanWarning` goes into `ObsEnd`, but no consumer reads it and
                // logs it. Only those within the cap are logged, so even a plugin that spams
                // warnings produces at most 64 log lines per cycle.
                warn!(plugin = %name, "{message}");
                guard.warnings.push(message);
            }
            // Before `ready` the origin is not decided. Accounting with a provisional origin
            // would let `file_open` events slip out of hit judgement, or the reverse.
            _ if !counters.ready.load(Ordering::Relaxed) => {
                counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                counters.events_before_ready.fetch_add(1, Ordering::Relaxed);
                debug!(plugin = %name, "event before ready; dropped");
            }
            event => {
                let mut guard = match buffer.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                // Do not let a runaway plugin eat up memory. Overflow is counted as dropped
                // so that it is visible as a number.
                if guard.messages.len() >= MAX_BUFFERED {
                    counters.events_dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                guard.messages.push(event);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observation::ObservationEvent;

    /// Build a plugin that prints the given lines and exits.
    ///
    /// The script is **not written to a file**. Exec'ing right after writing it hits
    /// `ETXTBSY` in the window where another thread's `fork` has inherited the write fd, so
    /// the first start fails and one restart is counted (a test checking `restarts == 0`
    /// failed). As in the predictor tests, it is passed to `sh -c` with no file in between.
    fn script_plugin(_dir: &std::path::Path, body: &str) -> PluginConfig {
        PluginConfig {
            command: std::path::PathBuf::from("/bin/sh"),
            args: vec!["-c".to_string(), body.to_string()],
            drop_to: None,
        }
    }

    /// Wait until the plugin becomes ready, or time runs out.
    fn wait_ready(source: &PluginSource, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if source.counters.ready.load(Ordering::Relaxed) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    fn wait_buffered(source: &PluginSource, want: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if source.buffer.lock().map(|b| b.messages.len()).unwrap_or(0) >= want {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_plugin_can_report_events() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib.so");
        std::fs::write(&lib, vec![0u8; 2048]).unwrap();

        let config = script_plugin(
            dir.path(),
            &format!(
                r#"echo '{{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}}'
echo '{{"type":"exe_seen","path":"/usr/bin/demo","pid":7}}'
echo '{{"type":"map_seen","exe":"/usr/bin/demo","path":"{}","size":2048}}'
sleep 30"#,
                lib.display()
            ),
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(
            wait_ready(&source, Duration::from_secs(5)),
            "ready did not arrive"
        );
        assert!(
            wait_buffered(&source, 2, Duration::from_secs(5)),
            "events did not arrive"
        );

        let output = source.collect(11, 1).expect("collect");
        assert_eq!(output.events.len(), 2);
        assert!(output.warnings.is_empty());

        // It claimed file_open in ready, so the origin is usable for hit judgement.
        let origins: Vec<_> = output
            .events
            .iter()
            .filter_map(|e| match e {
                ObservationEvent::MapSeen { origin, .. } => Some(*origin),
                _ => None,
            })
            .collect();
        assert_eq!(origins, vec![ObservationOrigin::FileOpen]);
    }

    #[test]
    fn the_declared_origin_decides_how_events_are_tagged() {
        // Events from a plugin that claimed proc_maps are not used for hit judgement.
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"proc_maps"}'
echo '{"type":"map_seen","exe":"/usr/bin/demo","path":"/lib/x.so","size":64}'
sleep 30"#,
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(wait_ready(&source, Duration::from_secs(5)));
        assert!(wait_buffered(&source, 1, Duration::from_secs(5)));

        let output = source.collect(0, 1).expect("collect");
        match &output.events[0] {
            ObservationEvent::MapSeen { origin, .. } => {
                assert_eq!(*origin, ObservationOrigin::ProcMaps)
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn a_warning_from_the_plugin_reaches_the_scan_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
echo '{"type":"warning","message":"ring buffer overflow"}'
sleep 30"#,
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(wait_ready(&source, Duration::from_secs(5)));

        // Warnings are not events, so they show up in warnings, not in the buffer length.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = source.collect(0, 1).expect("collect");
            if let Some(ScanWarning::SourceFailed { reason, .. }) = output.warnings.first() {
                assert_eq!(reason, "ring buffer overflow");
                break;
            }
            assert!(Instant::now() < deadline, "the warning did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_broken_line_is_counted_and_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
echo 'this is not json'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":1}'
sleep 30"#,
        );

        let source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "the following line arrives"
        );

        let stats = source.stats().expect("stats");
        assert!(
            stats.events_dropped >= 1,
            "the broken line is counted: {stats:?}"
        );
    }

    #[test]
    fn an_overlong_line_is_counted_and_reading_continues() {
        // Do not grow memory with a plugin that keeps writing without sending a newline. The
        // overlong line is discarded and counted, and following lines are read normally.
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            &format!(
                r#"echo '{{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}}'
head -c {} /dev/zero | tr '\0' a
echo
echo '{{"type":"exe_seen","path":"/usr/bin/demo","pid":1}}'
sleep 30"#,
                MAX_LINE + 1
            ),
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "the line after the overlong line did not arrive"
        );

        let stats = source.stats().expect("stats");
        assert_eq!(
            stats.events_dropped, 1,
            "the overlong line counts as one line: {stats:?}"
        );
        assert_eq!(source.collect(0, 1).expect("collect").events.len(), 1);
        assert_eq!(
            source.counters.restarts.load(Ordering::Relaxed),
            0,
            "the connection is not torn down"
        );
    }

    #[test]
    fn a_line_that_is_not_utf8_does_not_end_the_run() {
        // `lines()` used to return Err here, tearing down the connection and restarting.
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
printf '\377\376\n'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":1}'
sleep 30"#,
        );

        let source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "the line after the non-UTF-8 line did not arrive"
        );
        assert_eq!(source.counters.restarts.load(Ordering::Relaxed), 0);
        assert_eq!(source.stats().expect("stats").events_dropped, 1);
    }

    #[test]
    fn a_flood_of_warnings_is_capped_and_counted() {
        // Warnings accumulate separately from events, so the event cap does not apply.
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            &format!(
                r#"echo '{{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}}'
i=0
while [ $i -lt {} ]; do
  echo '{{"type":"warning","message":"w"}}'
  i=$((i + 1))
done
echo '{{"type":"exe_seen","path":"/usr/bin/demo","pid":1}}'
sleep 30"#,
                MAX_WARNINGS + 10
            ),
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(
            wait_buffered(&source, 1, Duration::from_secs(5)),
            "the event after the warnings did not arrive"
        );

        let output = source.collect(0, 1).expect("collect");
        assert_eq!(output.warnings.len(), MAX_WARNINGS);
        assert_eq!(
            source
                .stats()
                .expect("stats")
                .detail
                .get("warnings")
                .copied(),
            Some(MAX_WARNINGS as u64 + 10),
            "the count of received warnings includes the discarded ones"
        );
        assert_eq!(
            source
                .stats()
                .expect("stats")
                .detail
                .get("warnings_dropped")
                .copied(),
            Some(10)
        );
    }

    #[test]
    fn events_before_ready_are_dropped_and_counted() {
        // Before ready the origin is not decided. Do not account with a provisional origin.
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"exe_seen","path":"/usr/bin/early","pid":1}'
echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":2}'
sleep 30"#,
        );

        let mut source = PluginSource::spawn("demo", config);
        assert!(wait_buffered(&source, 1, Duration::from_secs(5)));

        let output = source.collect(0, 1).expect("collect");
        match output.events.as_slice() {
            [ObservationEvent::ExeSeen { path, .. }] => {
                assert_eq!(&**path, std::path::Path::new("/usr/bin/demo"))
            }
            other => panic!("only the events after ready remain: {other:?}"),
        }
        let stats = source.stats().expect("stats");
        assert_eq!(stats.events_dropped, 1, "{stats:?}");
        assert_eq!(stats.detail.get("events_before_ready").copied(), Some(1));
    }

    #[test]
    fn a_stop_requested_before_reading_does_not_wait_for_the_plugin() {
        // Regression test: if `Drop` looked at `slot` before the child was stored, the child
        // was not killed, the stdout of a plugin that writes nothing kept being read, and
        // `join` did not return. Reproduced by calling `run_once` directly with the stop
        // request already set.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().unwrap();
            let config = script_plugin(dir.path(), "exec sleep 300");
            let buffer = Arc::new(Mutex::new(Buffer::default()));
            let counters = Arc::new(Counters::default());
            let stop = Arc::new(AtomicBool::new(true));
            let slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
            let result = run_once("demo", &config, &buffer, &counters, &stop, &slot);
            let _ = done_tx.send((result.is_ok(), slot.lock().unwrap().is_none()));
        });

        let (ok, reaped) = done_rx.recv_timeout(Duration::from_secs(10)).expect(
            "run_once did not return (it started reading without checking the stop request)",
        );
        assert!(ok);
        assert!(reaped, "it returns after reaping the child");
    }

    #[test]
    fn a_protocol_mismatch_stops_the_run() {
        // If it seems readable but means something different, the accuracy metrics silently
        // go wrong.
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":99,"origin":"file_open"}'
echo '{"type":"exe_seen","path":"/usr/bin/demo","pid":1}'
sleep 30"#,
        );

        let source = PluginSource::spawn("demo", config);
        // A version mismatch counts as a failure, so a restart happens. It never becomes
        // ready.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if source.counters.restarts.load(Ordering::Relaxed) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            source.counters.restarts.load(Ordering::Relaxed) > 0,
            "a plugin with a different version is not accepted"
        );
        assert!(!source.counters.ready.load(Ordering::Relaxed));
    }

    #[test]
    fn a_plugin_that_exits_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'"#,
        );

        let source = PluginSource::spawn("demo", config);
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if source.counters.restarts.load(Ordering::Relaxed) >= 1 {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("it was not restarted");
    }

    #[test]
    fn a_command_that_does_not_exist_does_not_stop_the_daemon() {
        // One plugin not running does not stop the daemon from starting.
        let mut source = PluginSource::spawn(
            "absent",
            PluginConfig {
                command: std::path::PathBuf::from("/nonexistent/plugin"),
                args: Vec::new(),
                drop_to: None,
            },
        );

        let output = source.collect(0, 1).expect("collect succeeds");
        assert!(output.events.is_empty());
        assert!(source.stats().is_some());
    }

    #[test]
    fn dropping_the_source_stops_the_supervisor() {
        let dir = tempfile::tempdir().unwrap();
        let config = script_plugin(
            dir.path(),
            r#"echo '{"type":"ready","name":"demo","protocol":1,"origin":"file_open"}'
sleep 300"#,
        );

        let source = PluginSource::spawn("demo", config);
        assert!(wait_ready(&source, Duration::from_secs(5)));
        // Drop returning is itself the check. If it does not return, the test times out.
        drop(source);
    }
}
