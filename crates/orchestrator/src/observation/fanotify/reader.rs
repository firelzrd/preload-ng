#![forbid(unsafe_code)]

use super::stats::FanotifyCounters;
use crate::observation::executable::is_executable;
use nix::sys::fanotify::Fanotify;
use rustc_hash::FxHashMap;
use std::os::fd::AsRawFd;
use std::os::linux::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tracing::{trace, warn};

#[derive(Debug, Clone, Copy)]
pub(super) struct FileMeta {
    pub(super) size: u64,
    pub(super) device: u64,
    pub(super) inode: u64,
    /// Whether the file is an executable (`observation::executable`).
    pub(super) executable: bool,
}

#[derive(Default)]
pub(super) struct EventBuffer {
    pub(super) maps: FxHashMap<(Arc<Path>, Arc<Path>), FileMeta>,
    pub(super) exes: FxHashMap<Arc<Path>, u32>,
}

/// Extracts a path usable for observation from the readlink result of `/proc/<pid>/fd/<n>`.
///
/// readlink on a deleted file returns `"/path/to/file (deleted)"`. Putting that string into an
/// observation event as is would feed a nonexistent path into the model, which then fails on
/// every prefetch and triggers a stale purge. This removal is what the Observation contract in
/// ADR-0001 ("Paths are sanitized (no deleted/prelink noise)") requires, and the same rule as
/// `ProcfsScanner::sanitize_path` is applied here.
///
/// No filtering (prefix / minsize) happens here. ADR-0001 makes the AdmissionPolicy the only
/// place where filters are enforced; if the reader had its own prefix list, it would be an
/// invisible filter that configuration cannot override.
pub(super) fn sanitize_observed_path(path: &Path) -> Option<Arc<Path>> {
    if !path.has_root() {
        return None;
    }
    let path_str = path.to_str()?;
    if path_str.contains("(deleted)") {
        return None;
    }
    let trimmed = path_str.split(".#prelink#.").next()?;
    if trimmed.is_empty() {
        return None;
    }
    Some(Arc::from(Path::new(trimmed)))
}

pub(super) fn reader_loop(
    fan: Arc<Fanotify>,
    buffer: Arc<Mutex<EventBuffer>>,
    counters: Arc<FanotifyCounters>,
    stop: Arc<AtomicBool>,
) {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::fmt::Write as FmtWrite;

    let self_pid = std::process::id() as i32;
    use std::os::fd::AsFd;
    let mut poll_fds = [PollFd::new(fan.as_fd(), PollFlags::POLLIN)];
    // Reusable string to avoid per-event heap allocations for proc paths.
    let mut proc_path = String::with_capacity(48);

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let events = match fan.read_events() {
            Ok(events) => events,
            Err(nix::errno::Errno::EAGAIN) => {
                // Wait for readability instead of busy-sleeping.
                let _ = poll(&mut poll_fds, PollTimeout::from(100u16));
                continue;
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(err) => {
                warn!(?err, "fanotify read_events failed");
                break;
            }
        };

        for event in &events {
            let Some(fd) = event.fd() else {
                // An event without an fd is a queue overflow notification (FAN_NOFD). Whatever
                // is dropped here leaves a hole in the observations, so always count it.
                counters.record_overflow();
                continue;
            };

            counters.record_event();

            let pid = event.pid();
            if pid == self_pid || pid <= 0 {
                continue;
            }

            let raw_fd = fd.as_raw_fd();

            // Resolve file path from fd (reuse buffer to avoid alloc).
            proc_path.clear();
            let _ = write!(proc_path, "/proc/self/fd/{raw_fd}");
            let Some(file_path) = read_link_sanitized(&proc_path) else {
                counters.record_dropped();
                continue;
            };

            // Only regular files with nonzero size.
            let meta = match std::fs::metadata(&file_path) {
                Ok(m) => m,
                Err(_) => {
                    counters.record_dropped();
                    continue;
                }
            };
            if !meta.is_file() || meta.len() == 0 {
                continue;
            }
            // Read from the fd that came with the event. Since the file is not reopened, the
            // opened object can be inspected even if the path has been replaced. Reading a
            // fanotify fd raises no new events, and the content was just opened, so it is in
            // the page cache.
            let executable = fd
                .try_clone_to_owned()
                .map(|owned| is_executable(&std::fs::File::from(owned), &file_path))
                .unwrap_or(false);
            let file_meta = FileMeta {
                size: meta.len(),
                device: meta.st_dev(),
                inode: meta.st_ino(),
                executable,
            };

            // Resolve exe path of the opening process (reuse buffer).
            proc_path.clear();
            let _ = write!(proc_path, "/proc/{pid}/exe");
            let Some(exe_path) = read_link_sanitized(&proc_path) else {
                counters.record_dropped();
                continue;
            };

            let mut buf = match buffer.lock() {
                Ok(b) => b,
                Err(poisoned) => poisoned.into_inner(),
            };
            buf.exes.entry(exe_path.clone()).or_insert(pid as u32);
            buf.maps.entry((exe_path, file_path)).or_insert(file_meta);
        }
    }

    trace!("fanotify reader loop exited");
}

fn read_link_sanitized(proc_path: &str) -> Option<Arc<Path>> {
    let target: PathBuf = std::fs::read_link(proc_path).ok()?;
    sanitize_observed_path(&target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_rejects_deleted_paths() {
        assert!(sanitize_observed_path(Path::new("/usr/lib/libc.so.6 (deleted)")).is_none());
    }

    #[test]
    fn sanitize_rejects_relative_paths() {
        // readlink from fanotify should give absolute paths, but this ensures that non-path
        // notations such as pipe: or socket: never get into the model.
        assert!(sanitize_observed_path(Path::new("pipe:[12345]")).is_none());
        assert!(sanitize_observed_path(Path::new("anon_inode:[eventfd]")).is_none());
    }

    #[test]
    fn sanitize_strips_prelink_suffix() {
        let got = sanitize_observed_path(Path::new("/usr/lib/libc.so.6.#prelink#.abc123"));
        assert_eq!(got.as_deref(), Some(Path::new("/usr/lib/libc.so.6")));
    }

    #[test]
    fn sanitize_passes_through_plain_paths() {
        let got = sanitize_observed_path(Path::new("/usr/bin/firefox"));
        assert_eq!(got.as_deref(), Some(Path::new("/usr/bin/firefox")));
    }

    #[test]
    fn sanitize_rejects_path_that_is_only_a_prelink_marker() {
        assert!(sanitize_observed_path(Path::new(".#prelink#.x")).is_none());
    }
}
