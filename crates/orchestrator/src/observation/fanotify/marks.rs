#![forbid(unsafe_code)]

use super::mountinfo::{MarkTarget, NodevSet, base_fs_type, select_mark_targets};
use super::stats::FanotifyCounters;
use nix::errno::Errno;
use nix::fcntl::{OFlag, open};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::fanotify::{Fanotify, MarkFlags, MaskFlags};
use nix::sys::stat::{Mode, fstat};
use rustc_hash::FxHashSet;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tracing::{debug, info, trace, warn};

/// State held by the marker thread. Every key is a device number derived from the mountinfo
/// `major:minor`. When open fails, no `st_dev` is available, so this, not the result of `fstat`,
/// has to be the key.
#[derive(Debug, Default)]
pub(super) struct MarkState {
    marked: FxHashSet<u64>,
    attempted: FxHashSet<u64>,
}

impl MarkState {
    /// Returns the targets that have been neither marked nor failed yet.
    ///
    /// Narrowing them down before open avoids reopening every mount on each mount change.
    pub(super) fn pending<'a>(&self, targets: &'a [MarkTarget]) -> Vec<&'a MarkTarget> {
        targets
            .iter()
            .filter(|target| {
                !self.marked.contains(&target.expected_dev)
                    && !self.attempted.contains(&target.expected_dev)
            })
            .collect()
    }

    pub(super) fn record_marked(&mut self, dev: u64) {
        self.marked.insert(dev);
    }

    pub(super) fn record_failed(&mut self, dev: u64) {
        self.attempted.insert(dev);
    }

    /// Drops the records of devices that are not currently mounted.
    ///
    /// Unmounting destroys the superblock and its mark, so if the record were kept, a device
    /// plugged in again would never be marked. The same goes for failure records, so that a
    /// temporary failure does not become a permanent exclusion.
    ///
    /// # Known limitation (M5)
    /// The key is only the device number; mount_point and fs_type are not looked at. If, in the
    /// short interval between one file system being unmounted and the next enumeration, another
    /// file system reuses the same anonymous device (major 0 in `major:minor`), the new one can
    /// wrongly be treated as "already marked / already failed". The window lasts only until the
    /// next enumeration, but it is not zero in principle.
    pub(super) fn retain_present(&mut self, targets: &[MarkTarget]) {
        let present: FxHashSet<u64> = targets.iter().map(|t| t.expected_dev).collect();
        self.marked.retain(|dev| present.contains(dev));
        self.attempted.retain(|dev| present.contains(dev));
    }

    pub(super) fn marked_count(&self) -> usize {
        self.marked.len()
    }
}

/// Poll timeout for checking the stop flag. Also the upper bound on the debounce wait when dirty.
const POLL_TIMEOUT_MS: u16 = 500;

/// Minimum interval between enumerations.
///
/// Each mount change sets `dirty` through one POLLPRI (`mounts_poll` is self-clearing: it
/// lowers its own latch as it reports, so it does not stay raised). This interval is not "busy
/// loop prevention" but a debounce that thins out full mountinfo parses when many mount changes
/// happen in a short time, for example right after boot.
const MIN_ENUMERATE_INTERVAL: Duration = Duration::from_secs(1);

/// Backoff when poll returns an error. Keeps the loop from silently discarding the error and
/// spinning at 100% CPU.
const POLL_ERROR_BACKOFF: Duration = Duration::from_millis(500);

/// Time limit on opening a mount point.
///
/// With an unresponsive FUSE daemon `open` never returns, so waiting without a limit would stop
/// the marker thread forever. A mount that exceeds the limit is recorded as "failed" and not
/// retried until the mount configuration changes again.
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);

/// Opens a mount point.
///
/// **`O_PATH` cannot be used.** When `filename == NULL`, `fanotify_mark(2)` resolves dirfd with
/// `fdget()` (`fs/notify/fanotify/fanotify_user.c:1017`), and `fdget()`, being
/// `__fget_light(fd, FMODE_PATH)` (`fs/file.c:1135`), rejects files with
/// `f_mode & FMODE_PATH` (`fs/file.c:1123`). So passing an fd opened with O_PATH makes
/// `fanotify_mark` always return `EBADF`. The rejection happens inside `fdget()`, not in
/// fanotify's own code, so it is easy to miss when reading only `fanotify_user.c`. Confirmed on
/// a real Linux 6.12 machine: `fanotify_mark(9, FAN_MARK_ADD|FAN_MARK_FILESYSTEM, FAN_OPEN,
/// 11, NULL) = -1 EBADF`.
///
/// An O_RDONLY directory open invokes the FUSE open handler, so with an unresponsive daemon it
/// can block indefinitely. To avoid that, the open is moved to a throwaway thread and given up
/// on after `OPEN_TIMEOUT`. The abandoned thread drops the `OwnedFd` when open returns and ends
/// on its own (it does not hold up process exit).
///
/// This time limit covers only open. `fstat` (`vfs_getattr` -> `i_op->getattr`) can also block
/// on FUSE when the attribute cache has expired, so `mark_one` skips the over-mount check for
/// fuse targets (C1).
fn open_mount_timed(mount_point: &Path, timeout: Duration) -> OpenOutcome {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_RDONLY;
    let path = mount_point.to_path_buf();
    let (tx, rx) = std::sync::mpsc::sync_channel::<nix::Result<OwnedFd>>(1);

    if std::thread::Builder::new()
        .name("fanotify-open".into())
        .spawn(move || {
            let _ = tx.send(open(path.as_path(), flags, Mode::empty()));
        })
        .is_err()
    {
        // When resources are so tight that a thread cannot be created, treat it as a failure
        // and bet on the next enumeration rather than fall back to a synchronous open and risk
        // blocking.
        return OpenOutcome::Failed(Errno::EAGAIN);
    }

    match rx.recv_timeout(timeout) {
        Ok(Ok(fd)) => OpenOutcome::Opened(fd),
        Ok(Err(err)) => OpenOutcome::Failed(err),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => OpenOutcome::TimedOut,
        // The sender went away without sending a value (panic). Treat it as a failure.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => OpenOutcome::Failed(Errno::EIO),
    }
}

enum OpenOutcome {
    Opened(OwnedFd),
    TimedOut,
    Failed(Errno),
}

/// Where `mark_one` failed.
///
/// Collapsing open / fstat / fanotify_mark into one `Failed(Errno)` makes it impossible to tell
/// which syscall an `EBADF` came from. Lacking this distinction, it actually took strace to find
/// the cause "an O_PATH fd was being passed to fanotify_mark".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkOp {
    Open,
    Fstat,
    Mark,
}

impl MarkOp {
    fn as_str(self) -> &'static str {
        match self {
            MarkOp::Open => "open",
            MarkOp::Fstat => "fstat",
            MarkOp::Mark => "fanotify_mark",
        }
    }
}

/// Result of placing a mark on one mount.
///
/// Representing over-mount as an `Errno` would make it indistinguishable from a real errno, so
/// it is a separate variant. `OverMounted` is not recorded as a failure, and is retried at the
/// next enumeration once the covering mount is gone.
#[derive(Debug)]
pub(super) enum MarkOutcome {
    Marked,
    OverMounted,
    /// open did not return within `OPEN_TIMEOUT`. Typical of an unresponsive FUSE.
    OpenTimedOut,
    Failed {
        op: MarkOp,
        errno: Errno,
    },
}

/// Places `FAN_MARK_FILESYSTEM` on one mount.
///
/// For targets whose base type is `fuse` or `fuseblk`, the over-mount check (`fstat`) is
/// skipped. `fstat` can mean a round trip to the FUSE daemon, so with no response the marker
/// thread would stop indefinitely (C1). This path trusts the `expected_dev` derived from
/// `majmin` as is and marks. fuseblk is registered in `/proc/filesystems` without nodev, so it
/// is always a mark target, and it is exactly the external drives (ntfs-3g / exfat-fuse) this
/// feature is meant for.
pub(super) fn mark_one(fan: &Fanotify, target: &MarkTarget) -> MarkOutcome {
    let fd = match open_mount_timed(&target.mount_point, OPEN_TIMEOUT) {
        OpenOutcome::Opened(fd) => fd,
        OpenOutcome::TimedOut => return MarkOutcome::OpenTimedOut,
        OpenOutcome::Failed(errno) => {
            return MarkOutcome::Failed {
                op: MarkOp::Open,
                errno,
            };
        }
    };

    let is_fuse = matches!(base_fs_type(&target.fs_type), "fuse" | "fuseblk");
    if !is_fuse {
        let stat = match fstat(fd.as_fd()) {
            Ok(stat) => stat,
            Err(errno) => {
                return MarkOutcome::Failed {
                    op: MarkOp::Fstat,
                    errno,
                };
            }
        };
        if stat.st_dev != target.expected_dev {
            // This location is covered by another mount, and the intended superblock was not
            // opened. The covering mount is handled by its own mountinfo line.
            trace!(
                path = %target.mount_point.display(),
                expected = target.expected_dev,
                actual = stat.st_dev,
                "mount point is over-mounted; skipping"
            );
            return MarkOutcome::OverMounted;
        }
    }

    match fan.mark(
        MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
        MaskFlags::FAN_OPEN,
        fd.as_fd(),
        None::<&Path>,
    ) {
        Ok(()) => MarkOutcome::Marked,
        Err(errno) => MarkOutcome::Failed {
            op: MarkOp::Mark,
            errno,
        },
    }
}

/// Pure function that decides from `last` and `now` whether mountinfo should be enumerated.
///
/// If `last` is `None` (never enumerated yet) it always returns true. Otherwise it depends on
/// whether `MIN_ENUMERATE_INTERVAL` has elapsed. `Instant` uses the saturating
/// `duration_since`, so it does not panic even if `now` is before `last`.
fn should_enumerate(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|at| now.duration_since(at) >= MIN_ENUMERATE_INTERVAL)
}

/// Watches mountinfo and keeps placing marks on newly appearing file systems.
///
/// In the steady state (no mount changes) it only sleeps waiting for POLLPRI on
/// `/proc/self/mountinfo`; the full mountinfo parse happens only when a mount change is
/// detected (or when nothing has been enumerated yet) (I1/I2).
pub(super) fn marker_loop(
    fan: Arc<Fanotify>,
    stop: Arc<AtomicBool>,
    counters: Arc<FanotifyCounters>,
    ready: std::sync::mpsc::SyncSender<usize>,
) {
    // Sender used to tell `try_new` that the first enumeration has finished. Used only once.
    //
    // It must be sent even on the early-return path (mountinfo cannot be opened). Leaving
    // without sending would keep `try_new` waiting, and in environments where fanotify is
    // unusable the daemon's startup would stall until the timeout.
    let mut ready = Some(ready);
    let mut signal_ready = move |count: usize| {
        if let Some(tx) = ready.take() {
            let _ = tx.send(count);
        }
    };
    let notify_fd = match open(
        Path::new("/proc/self/mountinfo"),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            warn!(
                ?err,
                "failed to open /proc/self/mountinfo; mount marks will not follow changes"
            );
            signal_ready(0);
            return;
        }
    };

    let nodev = NodevSet::from_proc();
    let mut state = MarkState::default();
    let mut first_pass = true;
    let mut enumerate_failures: u32 = 0;
    // Always enumerate the first time.
    let mut dirty = true;
    let mut last_enumerate: Option<Instant> = None;
    let mut poll_failures: u32 = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        if dirty && should_enumerate(last_enumerate, Instant::now()) {
            // Lower first_pass only when the enumeration actually completed (did not return
            // early on a procfs error). Otherwise the first-pass summary info! can be lost (M4).
            if enumerate_and_mark(
                &fan,
                &nodev,
                &mut state,
                first_pass,
                &mut enumerate_failures,
            ) {
                first_pass = false;
            }
            // Publish the current value (still 0, or the previous value) even when the
            // enumeration failed. Showing a failure as "the mark count did not change" leads to
            // fewer misreadings of the state than leaving a stale value.
            counters.set_marked_mounts(state.marked_count());
            // Release the waiter once the first attempt is over, whether it succeeded or not,
            // so that startup does not stall in environments where procfs cannot be read.
            signal_ready(state.marked_count());
            last_enumerate = Some(Instant::now());
            dirty = false;
        }

        if dirty {
            // Already dirty, so there is no need to wait for POLLPRI. Polling here would spin,
            // because mounts_poll always returns immediately (except right after open). POLLPRI
            // is a self-clearing latch that stays set until read, so nothing is missed while
            // sleeping. Sleep only for the remaining time and go back to checking the stop flag.
            let elapsed = last_enumerate.map_or(Duration::ZERO, |at| at.elapsed());
            let remaining = MIN_ENUMERATE_INTERVAL.saturating_sub(elapsed);
            thread::sleep(remaining.min(Duration::from_millis(u64::from(POLL_TIMEOUT_MS))));
            continue;
        }

        // POLLIN is not requested. mounts_poll always returns EPOLLIN | EPOLLRDNORM as well, so
        // requesting it would return immediately every time. POLLERR is revents-only (a no-op,
        // so it is left out of the request; M1) and is kept only on the checking side.
        let mut poll_fds = [PollFd::new(notify_fd.as_fd(), PollFlags::POLLPRI)];
        match poll(&mut poll_fds, PollTimeout::from(POLL_TIMEOUT_MS)) {
            Ok(0) => {
                // Timeout. Just go back to the top of the loop to check the stop flag.
                poll_failures = 0;
            }
            Ok(_) => {
                poll_failures = 0;
                let revents = poll_fds[0].revents().unwrap_or_else(PollFlags::empty);
                if revents.intersects(PollFlags::POLLPRI | PollFlags::POLLERR) {
                    dirty = true;
                }
            }
            Err(Errno::EINTR) => {}
            Err(err) => {
                poll_failures += 1;
                if poll_failures == 1 {
                    warn!(
                        ?err,
                        "poll on /proc/self/mountinfo failed; mount marks may stop following changes"
                    );
                }
                thread::sleep(POLL_ERROR_BACKOFF);
            }
        }
    }

    trace!("fanotify mount marker loop exited");
}

/// Reads mountinfo, selects the mark targets and tries to mark the ones not handled yet.
///
/// The return value tells whether the enumeration actually completed (whether reading procfs
/// succeeded). `false` means an early return on a procfs error, and the caller uses it to
/// decide whether to lower `first_pass` (M4).
fn enumerate_and_mark(
    fan: &Fanotify,
    nodev: &NodevSet,
    state: &mut MarkState,
    first_pass: bool,
    enumerate_failures: &mut u32,
) -> bool {
    let mounts = match procfs::process::Process::myself().and_then(|p| p.mountinfo()) {
        Ok(mounts) => mounts,
        Err(err) => {
            // So that a persistent failure (/proc unreadable, etc.) does not warn every cycle,
            // warn only the first time and drop to debug after that (I3).
            *enumerate_failures += 1;
            if *enumerate_failures == 1 {
                warn!(?err, "failed to enumerate mountpoints for fanotify");
            } else {
                debug!(?err, "failed to enumerate mountpoints for fanotify");
            }
            return false;
        }
    };

    if *enumerate_failures > 0 {
        info!(
            failures = *enumerate_failures,
            "mountpoint enumeration for fanotify recovered"
        );
        *enumerate_failures = 0;
    }

    let targets = select_mark_targets(&mounts.0, nodev);
    state.retain_present(&targets);

    let pending: Vec<MarkTarget> = state.pending(&targets).into_iter().cloned().collect();
    let mut added = 0usize;
    let mut failed = 0usize;

    // `select_mark_targets` does not deduplicate by dev. With N bind mounts pointing at the same
    // superblock, open+mark is issued N times for this dev and `added` grows by N (`fan.mark`
    // is idempotent, so nothing goes wrong, but read `added` as the number of mountinfo lines
    // processed, not the number of marks issued. M3).
    for target in &pending {
        match mark_one(fan, target) {
            MarkOutcome::Marked => {
                state.record_marked(target.expected_dev);
                added += 1;
                debug!(
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "fanotify filesystem mark added"
                );
            }
            MarkOutcome::OverMounted => {
                // Not recorded, so it is retried at the next enumeration once uncovered.
            }
            // An unresponsive file system is recorded as failed. Otherwise every enumeration
            // would wait OPEN_TIMEOUT seconds for it and delay marking the other mounts.
            MarkOutcome::OpenTimedOut => {
                state.record_failed(target.expected_dev);
                failed += 1;
                warn!(
                    timeout = ?OPEN_TIMEOUT,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "mount point did not respond to open; skipping until remount"
                );
            }
            // ENOSPC (max_user_marks exhausted) is a transient failure that can clear when other
            // file systems are unmounted, so it is not recorded in attempted. It is retried at
            // the next enumeration (when the mounts change).
            MarkOutcome::Failed {
                op,
                errno: errno @ Errno::ENOSPC,
            } => {
                failed += 1;
                warn!(
                    ?errno,
                    op = op.as_str(),
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
            // Missing privileges are something the operator can fix, so this is raised to warn.
            // It is the only clue for reports that "external drives are not prefetched".
            MarkOutcome::Failed {
                op,
                errno: errno @ Errno::EPERM,
            } => {
                state.record_failed(target.expected_dev);
                failed += 1;
                warn!(
                    ?errno,
                    op = op.as_str(),
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
            MarkOutcome::Failed { op, errno } => {
                state.record_failed(target.expected_dev);
                failed += 1;
                debug!(
                    ?errno,
                    op = op.as_str(),
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
        }
    }

    if first_pass || added > 0 || failed > 0 {
        info!(
            marked = state.marked_count(),
            added, failed, "fanotify filesystem marks updated"
        );
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn target(path: &str, dev: u64) -> MarkTarget {
        MarkTarget {
            mount_point: PathBuf::from(path),
            expected_dev: dev,
            fs_type: "ext4".to_owned(),
        }
    }

    #[test]
    fn all_targets_are_pending_initially() {
        let state = MarkState::default();
        let targets = vec![target("/", 1), target("/home", 2)];
        assert_eq!(state.pending(&targets).len(), 2);
    }

    #[test]
    fn marked_targets_are_not_pending_again() {
        let mut state = MarkState::default();
        let targets = vec![target("/", 1), target("/home", 2)];
        state.record_marked(1);
        let pending = state.pending(&targets);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expected_dev, 2);
        assert_eq!(state.marked_count(), 1);
    }

    #[test]
    fn failed_targets_are_not_retried() {
        let mut state = MarkState::default();
        let targets = vec![target("/mnt/hung", 3)];
        state.record_failed(3);
        assert!(state.pending(&targets).is_empty());
        assert_eq!(state.marked_count(), 0);
    }

    #[test]
    fn unmounted_devices_are_forgotten_so_remounts_are_marked_again() {
        let mut state = MarkState::default();
        state.record_marked(1);
        state.record_failed(3);

        // Enumerated with /home and /mnt/hung gone
        let after_unmount = vec![target("/", 1)];
        state.retain_present(&after_unmount);
        assert_eq!(state.marked_count(), 1);

        // Plugged in again. The failure record is gone, so it is retried
        let after_remount = vec![target("/", 1), target("/mnt/hung", 3)];
        let pending = state.pending(&after_remount);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].expected_dev, 3);
    }

    #[test]
    fn retain_present_drops_marked_devices_that_disappeared() {
        let mut state = MarkState::default();
        state.record_marked(1);
        state.record_marked(2);
        state.retain_present(&[target("/", 1)]);
        assert_eq!(state.marked_count(), 1);
        // 2 is gone, so it becomes a mark target again when it reappears
        assert_eq!(state.pending(&[target("/home", 2)]).len(), 1);
    }

    #[test]
    fn should_enumerate_is_always_true_without_prior_enumeration() {
        assert!(should_enumerate(None, Instant::now()));
    }

    #[test]
    fn should_enumerate_is_false_before_min_interval_elapses() {
        let base = Instant::now();
        let last = Some(base);
        let now = base + (MIN_ENUMERATE_INTERVAL - Duration::from_millis(1));
        assert!(!should_enumerate(last, now));
    }

    #[test]
    fn should_enumerate_is_true_at_or_after_min_interval() {
        let base = Instant::now();
        let last = Some(base);
        assert!(should_enumerate(last, base + MIN_ENUMERATE_INTERVAL));
        assert!(should_enumerate(
            last,
            base + MIN_ENUMERATE_INTERVAL + Duration::from_secs(1)
        ));
    }
}
