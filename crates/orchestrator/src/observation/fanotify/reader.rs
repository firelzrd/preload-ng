#![forbid(unsafe_code)]

use super::stats::FanotifyCounters;
use crate::observation::executable::is_executable_fd;
use nix::sys::fanotify::Fanotify;
use rustc_hash::FxHashMap;
use std::os::fd::AsRawFd;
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

/// A file as the reader resolved it: its path and metadata.
type SeenFile = (Arc<Path>, FileMeta);

#[derive(Default)]
pub(super) struct EventBuffer {
    pub(super) maps: FxHashMap<(Arc<Path>, Arc<Path>), FileMeta>,
    pub(super) exes: FxHashMap<Arc<Path>, u32>,
    /// Counts drains (cycles). The reader forgets what it learned about files when it changes.
    pub(super) generation: u64,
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
    use std::os::fd::AsFd;

    let self_pid = std::process::id() as i32;
    let mut poll_fds = [PollFd::new(fan.as_fd(), PollFlags::POLLIN)];
    // Reusable string to avoid per-event heap allocations for proc paths.
    let mut proc_path = String::with_capacity(48);
    // What this cycle already found out about each file, by device and inode: its path and
    // metadata, or `None` if it is not usable. A compiler opens the same headers thousands of
    // times a cycle; the readlink and the read of the first bytes are needed once.
    let mut files: FxHashMap<(u64, u64), Option<SeenFile>> = FxHashMap::default();
    let mut generation = 0u64;
    let mut ignore = IgnoreMarks::new();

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
        // The exe of each opening process, for this batch. A batch is read in one go, so a pid
        // being reused within it is not a concern.
        let mut exes: FxHashMap<i32, Option<Arc<Path>>> = FxHashMap::default();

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

            // Only regular files with nonzero size. `fstat` on the descriptor that came with
            // the event, not `stat` on its path: no second path walk.
            let Ok(stat) = nix::sys::stat::fstat(fd) else {
                counters.record_dropped();
                continue;
            };
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_size <= 0 {
                continue;
            }
            let key = (stat.st_dev, stat.st_ino);

            let mut buf = match buffer.lock() {
                Ok(b) => b,
                Err(poisoned) => poisoned.into_inner(),
            };
            if buf.generation != generation {
                generation = buf.generation;
                files.clear();
            }

            let known = match files.get(&key) {
                Some(known) => known.clone(),
                None => {
                    // Resolve the file path from the fd (reuse buffer to avoid alloc).
                    proc_path.clear();
                    let _ = write!(proc_path, "/proc/self/fd/{}", fd.as_raw_fd());
                    let resolved = read_link_sanitized(&proc_path).map(|file_path| {
                        // Read from the fd that came with the event. Since the file is not
                        // reopened, the opened object is inspected even if the path has been
                        // replaced. Reading a fanotify fd raises no new events, and the content
                        // was just opened, so it is in the page cache.
                        let executable = is_executable_fd(fd, &file_path);
                        let meta = FileMeta {
                            size: stat.st_size as u64,
                            device: stat.st_dev,
                            inode: stat.st_ino,
                            executable,
                        };
                        (file_path, meta)
                    });
                    // A file that is not an executable is not learned from opens, and once it
                    // has been seen this cycle, further opens tell nothing new: have the
                    // kernel drop them before it even makes an event. The marks are cleared
                    // when the cycle is drained, under this same lock, so none carries over.
                    if let Some((_, meta)) = &resolved
                        && !meta.executable
                    {
                        ignore.add(&fan, fd);
                    }
                    files.insert(key, resolved.clone());
                    resolved
                }
            };
            let Some((file_path, file_meta)) = known else {
                counters.record_dropped();
                continue;
            };

            // Resolve the exe of the opening process (reuse buffer), once per batch.
            let exe_path = exes
                .entry(pid)
                .or_insert_with(|| {
                    proc_path.clear();
                    let _ = write!(proc_path, "/proc/{pid}/exe");
                    read_link_sanitized(&proc_path)
                })
                .clone();
            let Some(exe_path) = exe_path else {
                counters.record_dropped();
                continue;
            };

            buf.exes.entry(exe_path.clone()).or_insert(pid as u32);
            buf.maps.entry((exe_path, file_path)).or_insert(file_meta);
        }
    }

    trace!("fanotify reader loop exited");
}

/// Ignore marks: per-inode marks that make the kernel drop `FAN_OPEN` for a file before it
/// creates an event.
///
/// They are evictable (`FAN_MARK_EVICTABLE`, Linux 5.19), so a mark never pins an inode in
/// memory: a recursive grep opening millions of distinct files leaves no trail of pinned
/// inodes, and a mark whose inode the kernel evicts just goes away (the next open is then
/// reported again). Without evictable marks they are not used at all.
pub(super) struct IgnoreMarks {
    flags: Option<nix::sys::fanotify::MarkFlags>,
}

impl IgnoreMarks {
    fn new() -> Self {
        use nix::sys::fanotify::MarkFlags;
        Self {
            flags: Some(
                MarkFlags::FAN_MARK_ADD
                    | MarkFlags::FAN_MARK_IGNORE
                    | MarkFlags::FAN_MARK_EVICTABLE,
            ),
        }
    }

    fn add(&mut self, fan: &Fanotify, fd: std::os::fd::BorrowedFd<'_>) {
        use nix::sys::fanotify::{MarkFlags, MaskFlags};
        let Some(flags) = self.flags else {
            return;
        };
        match fan.mark(flags, MaskFlags::FAN_OPEN, fd, None::<&Path>) {
            Ok(()) => {}
            // `FAN_MARK_IGNORE` is Linux 6.0; before it the same is the ignored mask.
            Err(nix::errno::Errno::EINVAL) if flags.contains(MarkFlags::FAN_MARK_IGNORE) => {
                self.flags = Some(
                    MarkFlags::FAN_MARK_ADD
                        | MarkFlags::FAN_MARK_IGNORED_MASK
                        | MarkFlags::FAN_MARK_IGNORED_SURV_MODIFY
                        | MarkFlags::FAN_MARK_EVICTABLE,
                );
                self.add(fan, fd);
            }
            Err(err) => {
                // Older than 5.19, or not allowed: do without. Never fall back to marks that
                // pin inodes.
                warn!(
                    ?err,
                    "fanotify ignore marks unavailable; every open is reported"
                );
                self.flags = None;
            }
        }
    }
}

/// Removes every ignore mark (all inode marks of the group; the filesystem marks stay).
pub(super) fn clear_ignore_marks(fan: &Fanotify) {
    use nix::sys::fanotify::{MarkFlags, MaskFlags};
    let _ = fan.mark(
        MarkFlags::FAN_MARK_FLUSH,
        MaskFlags::empty(),
        nix::fcntl::AT_FDCWD,
        None::<&Path>,
    );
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
