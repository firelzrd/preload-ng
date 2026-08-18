#![forbid(unsafe_code)]

use super::mountinfo::{MarkTarget, NodevSet, select_mark_targets};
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
use std::time::{Duration, Instant};
use tracing::{debug, info, trace, warn};

/// マーカースレッドが持つ状態。キーはすべて mountinfo の `major:minor` から
/// 求めたデバイス番号。open に失敗した場合は `st_dev` が得られないため、
/// `fstat` の結果ではなくこちらをキーにする必要がある。
#[derive(Debug, Default)]
pub(super) struct MarkState {
    marked: FxHashSet<u64>,
    attempted: FxHashSet<u64>,
}

impl MarkState {
    /// まだマークも失敗もしていないターゲットを返す。
    ///
    /// open の前に絞り込むことで、マウント変化のたびに全マウントを開き直さずに済む。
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

    /// 現在マウントされていないデバイスの記録を捨てる。
    ///
    /// アンマウントで superblock は破棄されマークも消えるので、記録を残したままだと
    /// 挿し直したデバイスが二度とマークされない。失敗記録についても同様で、
    /// 一時的な失敗が恒久的な除外にならないようにする。
    pub(super) fn retain_present(&mut self, targets: &[MarkTarget]) {
        let present: FxHashSet<u64> = targets.iter().map(|t| t.expected_dev).collect();
        self.marked.retain(|dev| present.contains(dev));
        self.attempted.retain(|dev| present.contains(dev));
    }

    pub(super) fn marked_count(&self) -> usize {
        self.marked.len()
    }
}

/// 停止フラグを見るための poll タイムアウト。
const POLL_TIMEOUT_MS: u16 = 500;
/// 列挙の最短間隔。新規オープン直後の POLLPRI が立ち続けても busy loop にしない。
const MIN_ENUMERATE_INTERVAL: Duration = Duration::from_secs(1);

/// マウントポイントを開く。
///
/// `O_PATH` はファイルシステムの open ハンドラを起動しないため、応答しない FUSE や
/// 死んだトランスポート上のファイルシステムでもブロックしない。カーネルが
/// `fanotify_mark` の dirfd に `O_PATH` を受理しない場合は呼び出し側が
/// `O_RDONLY` に切り替える。
fn open_mount(mount_point: &Path, use_o_path: bool) -> nix::Result<OwnedFd> {
    let mut flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    flags |= if use_o_path {
        OFlag::O_PATH
    } else {
        OFlag::O_RDONLY
    };
    open(mount_point, flags, Mode::empty())
}

/// 1 つのマウントにマークを張った結果。
///
/// over-mount を `Errno` で表すと本物の errno と区別がつかなくなるため、
/// 独立したバリアントにする。`OverMounted` は失敗として記録せず、覆いが外れたら
/// 次の列挙で再試行される。
#[derive(Debug)]
pub(super) enum MarkOutcome {
    Marked,
    OverMounted,
    Failed(Errno),
}

/// 1 つのマウントに `FAN_MARK_FILESYSTEM` を張る。
///
/// `use_o_path` は呼び出し間で持ち回る。`O_PATH` の dirfd が拒否されたら一度だけ
/// `O_RDONLY` に落として再試行し、以降はフラグを寝かせたままにする。
pub(super) fn mark_one(fan: &Fanotify, target: &MarkTarget, use_o_path: &mut bool) -> MarkOutcome {
    loop {
        let fd = match open_mount(&target.mount_point, *use_o_path) {
            Ok(fd) => fd,
            Err(err) => return MarkOutcome::Failed(err),
        };

        let stat = match fstat(fd.as_fd()) {
            Ok(stat) => stat,
            Err(err) => return MarkOutcome::Failed(err),
        };
        if stat.st_dev != target.expected_dev {
            // この地点は別のマウントに覆われていて、意図した superblock を開けていない。
            // 覆っている側は自分の mountinfo 行で処理される。
            trace!(
                path = %target.mount_point.display(),
                expected = target.expected_dev,
                actual = stat.st_dev,
                "mount point is over-mounted; skipping"
            );
            return MarkOutcome::OverMounted;
        }

        match fan.mark(
            MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
            MaskFlags::FAN_OPEN,
            fd.as_fd(),
            None::<&Path>,
        ) {
            Ok(()) => return MarkOutcome::Marked,
            Err(Errno::EBADF | Errno::EINVAL) if *use_o_path => {
                debug!("fanotify_mark rejected an O_PATH descriptor; falling back to O_RDONLY");
                *use_o_path = false;
                continue;
            }
            Err(err) => return MarkOutcome::Failed(err),
        }
    }
}

/// mountinfo を監視し、新しく現れたファイルシステムにマークを張り続ける。
pub(super) fn marker_loop(fan: Arc<Fanotify>, stop: Arc<AtomicBool>) {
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
            return;
        }
    };

    let nodev = NodevSet::from_proc();
    let mut state = MarkState::default();
    let mut use_o_path = true;
    let mut first_pass = true;
    let mut last_enumerate: Option<Instant> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let due = last_enumerate.is_none_or(|at| at.elapsed() >= MIN_ENUMERATE_INTERVAL);
        if due {
            enumerate_and_mark(&fan, &nodev, &mut state, &mut use_o_path, first_pass);
            first_pass = false;
            last_enumerate = Some(Instant::now());
        }

        let mut poll_fds = [PollFd::new(
            notify_fd.as_fd(),
            PollFlags::POLLPRI | PollFlags::POLLERR,
        )];
        let _ = poll(&mut poll_fds, PollTimeout::from(POLL_TIMEOUT_MS));
    }

    trace!("fanotify mount marker loop exited");
}

fn enumerate_and_mark(
    fan: &Fanotify,
    nodev: &NodevSet,
    state: &mut MarkState,
    use_o_path: &mut bool,
    first_pass: bool,
) {
    let mounts = match procfs::process::Process::myself().and_then(|p| p.mountinfo()) {
        Ok(mounts) => mounts,
        Err(err) => {
            warn!(?err, "failed to enumerate mountpoints for fanotify");
            return;
        }
    };

    let targets = select_mark_targets(&mounts.0, nodev);
    state.retain_present(&targets);

    let pending: Vec<MarkTarget> = state.pending(&targets).into_iter().cloned().collect();
    let mut added = 0usize;
    let mut failed = 0usize;

    for target in &pending {
        match mark_one(fan, target, use_o_path) {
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
                // 記録しないので、覆いが外れたら次の列挙で再試行される。
            }
            // 権限不足とマーク上限は運用者が対処できるので warn に上げる。
            // これが「外付けドライブが prefetch されない」という報告への唯一の手がかりになる。
            MarkOutcome::Failed(err @ (Errno::EPERM | Errno::ENOSPC)) => {
                state.record_failed(target.expected_dev);
                failed += 1;
                warn!(
                    ?err,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
            MarkOutcome::Failed(err) => {
                state.record_failed(target.expected_dev);
                failed += 1;
                debug!(
                    ?err,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
        }
    }

    if first_pass || added > 0 || failed > 0 {
        info!(
            targets = state.marked_count(),
            added, failed, "fanotify filesystem marks updated"
        );
    }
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

        // /home と /mnt/hung が消えた状態で列挙された
        let after_unmount = vec![target("/", 1)];
        state.retain_present(&after_unmount);
        assert_eq!(state.marked_count(), 1);

        // 挿し直された。失敗記録が消えているので再試行される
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
        // 2 が消えたので、再登場したら再びマーク対象になる
        assert_eq!(state.pending(&[target("/home", 2)]).len(), 1);
    }
}
