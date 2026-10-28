#![forbid(unsafe_code)]

mod marks;
mod mountinfo;
mod reader;
mod stats;

pub use stats::FanotifyStats;

use crate::domain::MapSegment;
use crate::error::Error;
use crate::observation::{
    ObservationEvent, ObservationOrigin, ObservationSource, SourceOutput, SourceStats,
};
use nix::sys::fanotify::{EventFFlags, Fanotify, InitFlags};
use reader::{EventBuffer, reader_loop};
use stats::FanotifyCounters;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{info, warn};

/// Upper bound on waiting for the first mount enumeration.
///
/// `try_new` waits here because if the daemon ran its first tick before enumeration finished,
/// it would miss every event on file systems that are not marked yet. On the other hand,
/// startup should not hang waiting for procfs or FUSE to respond, so the wait is bounded.
const FIRST_ENUMERATE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct FanotifyWatcher {
    /// The group, kept to clear its ignore marks at each drain.
    fan: Arc<Fanotify>,
    buffer: Arc<Mutex<EventBuffer>>,
    counters: Arc<FanotifyCounters>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    marker: Option<JoinHandle<()>>,
}

impl FanotifyWatcher {
    pub fn try_new() -> Option<Arc<Self>> {
        let fan = match Fanotify::init(
            // Without FAN_UNLIMITED_QUEUE the queue overflows at the default 16384 events.
            // Overflowed events become holes in the observations and the accuracy metrics lose
            // part of their denominator. It needs CAP_SYS_ADMIN, but fanotify itself needs the
            // same privilege, so this is no additional requirement.
            InitFlags::FAN_CLOEXEC
                | InitFlags::FAN_CLASS_NOTIF
                | InitFlags::FAN_NONBLOCK
                | InitFlags::FAN_UNLIMITED_QUEUE,
            EventFFlags::O_RDONLY | EventFFlags::O_CLOEXEC | EventFFlags::O_LARGEFILE,
        ) {
            Ok(f) => f,
            Err(err) => {
                warn!(?err, "fanotify init failed (need CAP_SYS_ADMIN)");
                return None;
            }
        };

        // The marker thread handles all marks. Marking `/` directly here would create one mark
        // that the marker's MarkState does not know about, and the record kept for following
        // unmounts would drift from the actual set of marks. The superblock backing `/` is
        // picked up unconditionally by the third rule of `select_mark_targets`, so nothing is
        // missed.
        let fan = Arc::new(fan);
        let buffer = Arc::new(Mutex::new(EventBuffer::default()));
        let counters = Arc::new(FanotifyCounters::default());
        let stop = Arc::new(AtomicBool::new(false));

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<usize>(1);

        let marker = {
            let fan = Arc::clone(&fan);
            let stop = Arc::clone(&stop);
            let counters = Arc::clone(&counters);
            match std::thread::Builder::new()
                .name("fanotify-marker".into())
                .spawn(move || marks::marker_loop(fan, stop, counters, ready_tx))
            {
                Ok(h) => h,
                Err(err) => {
                    warn!(?err, "failed to spawn fanotify marker thread");
                    return None;
                }
            }
        };

        // Wait until the first marks are placed. The marker thread keeps running even after a
        // timeout, so marks placed late are fine.
        let marked = match ready_rx.recv_timeout(FIRST_ENUMERATE_TIMEOUT) {
            Ok(count) => count,
            Err(_) => {
                warn!(
                    timeout = ?FIRST_ENUMERATE_TIMEOUT,
                    "first fanotify mount enumeration did not finish in time; continuing"
                );
                0
            }
        };

        if marked == 0 {
            // With no marks at all, starting the reader would deliver no events. Treating this
            // as fanotify being unsupported keeps the branching in the caller
            // (`ProcfsScanner`) simpler than holding on to a useless thread.
            warn!("no filesystems could be marked for fanotify; disabling fanotify watcher");
            stop.store(true, Ordering::Relaxed);
            let _ = marker.join();
            return None;
        }

        let reader = {
            let fan = Arc::clone(&fan);
            let buffer = Arc::clone(&buffer);
            let counters = Arc::clone(&counters);
            let reader_stop = Arc::clone(&stop);
            match std::thread::Builder::new()
                .name("fanotify-reader".into())
                .spawn(move || reader_loop(fan, buffer, counters, reader_stop))
            {
                Ok(h) => h,
                Err(err) => {
                    warn!(?err, "failed to spawn fanotify reader thread");
                    stop.store(true, Ordering::Relaxed);
                    let _ = marker.join();
                    return None;
                }
            }
        };

        info!(marked_mounts = marked, "fanotify watcher started");
        Some(Arc::new(Self {
            fan,
            buffer,
            counters,
            stop,
            reader: Some(reader),
            marker: Some(marker),
        }))
    }

    pub fn drain(&self, time: u64) -> Vec<ObservationEvent> {
        let buf = {
            let mut guard = match self.buffer.lock() {
                Ok(b) => b,
                Err(poisoned) => poisoned.into_inner(),
            };
            // A new cycle: files seen in the last one must be reported again on their first
            // open. Clearing the ignore marks under the buffer lock, which the reader holds
            // while it adds them, means no mark from the last cycle survives into this one.
            reader::clear_ignore_marks(&self.fan);
            let generation = guard.generation.wrapping_add(1);
            let buf = std::mem::take(&mut *guard);
            guard.generation = generation;
            buf
        };

        let mut events = Vec::with_capacity(buf.exes.len() + buf.maps.len());

        for (path, pid) in buf.exes {
            // Only an open was seen. This exe is not necessarily still running.
            events.push(ObservationEvent::ExeSeen {
                path,
                pid,
                origin: ObservationOrigin::FileOpen,
            });
        }

        for ((exe_path, file_path), fm) in buf.maps {
            let mut segment = MapSegment::from_arc(file_path, 0, fm.size, time);
            segment.device = fm.device;
            segment.inode = fm.inode;
            segment.executable = fm.executable;
            events.push(ObservationEvent::MapSeen {
                exe_path,
                map: segment,
                origin: ObservationOrigin::FileOpen,
            });
        }

        events
    }

    /// Snapshot of the current counters and buffer lengths.
    pub fn stats(&self) -> FanotifyStats {
        use std::sync::atomic::Ordering::Relaxed;

        let (buffered_exes, buffered_maps) = self
            .buffer
            .lock()
            .map(|b| (b.exes.len(), b.maps.len()))
            .unwrap_or((0, 0));

        FanotifyStats {
            marked_mounts: self.counters.marked_mounts.load(Relaxed),
            queue_overflows: self.counters.queue_overflows.load(Relaxed),
            events_seen: self.counters.events_seen.load(Relaxed),
            events_dropped: self.counters.events_dropped.load(Relaxed),
            buffered_exes,
            buffered_maps,
        }
    }
}

impl std::fmt::Debug for FanotifyWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stats = self.stats();
        f.debug_struct("FanotifyWatcher")
            .field("marked_mounts", &stats.marked_mounts)
            .field("buffered_exes", &stats.buffered_exes)
            .field("buffered_maps", &stats.buffered_maps)
            .field("queue_overflows", &stats.queue_overflows)
            .field("active", &!self.stop.load(Ordering::Relaxed))
            .finish()
    }
}

impl Drop for FanotifyWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.marker.take() {
            let _ = handle.join();
        }
    }
}

/// Thin layer that presents [`FanotifyWatcher`] as an observation source.
///
/// The watcher itself keeps running in the background, so collecting only takes over what has
/// accumulated. It does not walk the whole system each time the way a procfs scan does.
pub struct FanotifySource {
    watcher: Arc<FanotifyWatcher>,
    emitted: u64,
}

impl FanotifySource {
    pub fn new(watcher: Arc<FanotifyWatcher>) -> Self {
        Self {
            watcher,
            emitted: 0,
        }
    }

    /// Creates the source if fanotify is available in this environment, `None` otherwise.
    pub fn try_new() -> Option<Self> {
        FanotifyWatcher::try_new().map(Self::new)
    }
}

impl ObservationSource for FanotifySource {
    fn collect(&mut self, time: u64, _scan_id: u64) -> Result<SourceOutput, Error> {
        let events = self.watcher.drain(time);
        self.emitted = self.emitted.saturating_add(events.len() as u64);
        Ok(SourceOutput::from_events(events))
    }

    fn name(&self) -> &str {
        "fanotify"
    }

    fn stats(&self) -> Option<SourceStats> {
        let raw = self.watcher.stats();
        Some(
            SourceStats {
                name: "fanotify".to_string(),
                events_emitted: self.emitted,
                // Queue overflows are holes in the observations. Report them as first-class
                // drops.
                events_dropped: raw.queue_overflows.saturating_add(raw.events_dropped),
                detail: Default::default(),
            }
            .with_detail("marked_mounts", raw.marked_mounts as u64)
            .with_detail("queue_overflows", raw.queue_overflows)
            .with_detail("events_seen", raw.events_seen)
            .with_detail("buffered_exes", raw.buffered_exes as u64)
            .with_detail("buffered_maps", raw.buffered_maps as u64),
        )
    }
}

impl std::fmt::Debug for FanotifySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FanotifySource")
            .field("watcher", &self.watcher)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CPU time (user + system, clock ticks) of this process's thread named `name`.
    fn thread_ticks(name: &str) -> Option<u64> {
        for task in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
            let comm = std::fs::read_to_string(task.path().join("comm")).ok()?;
            if comm.trim() == name {
                let stat = std::fs::read_to_string(task.path().join("stat")).ok()?;
                let after = stat.rsplit(')').next()?;
                let fields: Vec<&str> = after.split_whitespace().collect();
                // utime and stime are fields 14 and 15; `after` starts at field 3.
                let utime: u64 = fields.get(11)?.parse().ok()?;
                let stime: u64 = fields.get(12)?.parse().ok()?;
                return Some(utime + stime);
            }
        }
        None
    }

    /// Cost of handling one fanotify event: the reader thread's CPU time over the events it
    /// saw, while another thread opens the same 2,000 small files over and over (the shape of
    /// a compiler reading headers). Needs root:
    ///
    /// `sudo target/release/deps/orchestrator-* --ignored --nocapture --exact \
    ///   observation::fanotify::tests::cost_per_event`
    ///
    /// Every other open on the machine is seen too, so compare runs under similar load.
    #[test]
    #[ignore]
    fn cost_per_event() {
        let Some(watcher) = FanotifyWatcher::try_new() else {
            eprintln!("fanotify unavailable (root needed)");
            return;
        };
        // Not under /tmp: a tmpfs is not marked.
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let files: Vec<_> = (0..2000)
            .map(|i| {
                let path = dir.path().join(format!("header{i}.h"));
                std::fs::write(&path, b"#define X 1\n").unwrap();
                path
            })
            .collect();
        let ticks_per_second = 100.0;

        let mut drained = 0usize;
        for round in 0..3 {
            let before_events = watcher.stats().events_seen;
            let before_cpu = thread_ticks("fanotify-reader").unwrap_or(0);
            // From another process: the reader skips the daemon's own opens.
            let output = std::process::Command::new("python3")
                .arg("-c")
                .arg(
                    "import sys, time\n\
                     paths = sys.argv[1:]\n\
                     end = time.monotonic() + 5\n\
                     n = 0\n\
                     while time.monotonic() < end:\n\
                     \x20   for p in paths:\n\
                     \x20       open(p).close()\n\
                     \x20       n += 1\n\
                     print(n)\n",
                )
                .args(&files)
                .output()
                .expect("python3");
            let opens: u64 = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .unwrap_or(0);
            // Let the reader catch up, then drain as a cycle would.
            std::thread::sleep(std::time::Duration::from_millis(500));
            drained += watcher.drain(round).len();
            let events = watcher.stats().events_seen - before_events;
            let cpu = (thread_ticks("fanotify-reader").unwrap_or(0) - before_cpu) as f64
                / ticks_per_second;
            println!(
                "  round {round}: {opens} opens here, {events} events seen, reader cpu {cpu:.2} s, \
                 {:.2} us/event",
                cpu * 1e6 / events.max(1) as f64
            );
        }
        println!("  drained {drained} observations");
        watcher.stop.store(true, Ordering::Relaxed);
    }

    /// Opens `path` from another process, `times` times.
    fn open_elsewhere(path: &std::path::Path, times: u32) {
        let status = std::process::Command::new("python3")
            .arg("-c")
            .arg(format!(
                "import sys\nfor _ in range({times}): open(sys.argv[1]).close()"
            ))
            .arg(path)
            .status()
            .expect("python3");
        assert!(status.success());
    }

    fn reported(events: &[ObservationEvent], path: &std::path::Path) -> bool {
        events.iter().any(|event| {
            matches!(event, ObservationEvent::MapSeen { map, .. } if map.path.as_ref() == path)
        })
    }

    /// A file that is not an executable is reported once per cycle: repeated opens within a
    /// cycle are dropped in the kernel, and the next cycle reports it again. Needs root:
    ///
    /// `sudo target/release/deps/orchestrator-* --ignored --exact \
    ///   observation::fanotify::tests::a_non_executable_file_is_reported_once_per_cycle`
    #[test]
    #[ignore]
    fn a_non_executable_file_is_reported_once_per_cycle() {
        let Some(watcher) = FanotifyWatcher::try_new() else {
            eprintln!("fanotify unavailable (root needed)");
            return;
        };
        let dir = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        let path = dir.path().join("notes.txt");
        std::fs::write(&path, b"hello\n").unwrap();
        let settle = || std::thread::sleep(std::time::Duration::from_millis(300));

        watcher.drain(0);
        open_elsewhere(&path, 1);
        settle();
        let before = watcher.stats().events_seen;
        open_elsewhere(&path, 500);
        settle();
        let repeated = watcher.stats().events_seen - before;
        assert!(
            reported(&watcher.drain(1), &path),
            "the first open is reported"
        );
        // Other activity on the machine is counted too; 500 opens of this file must not be.
        assert!(repeated < 100, "{repeated} events for 500 repeated opens");

        open_elsewhere(&path, 1);
        settle();
        assert!(
            reported(&watcher.drain(2), &path),
            "the next cycle reports it again"
        );
        watcher.stop.store(true, Ordering::Relaxed);
    }
}
