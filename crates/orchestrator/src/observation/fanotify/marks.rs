#![forbid(unsafe_code)]

use super::mountinfo::{MarkTarget, NodevSet, base_fs_type, select_mark_targets};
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
    ///
    /// # 既知の制約（M5）
    /// キーは device 番号のみで、mount_point や fs_type までは見ていない。ある
    /// ファイルシステムがアンマウントされてから次の列挙までの短い間に、別の
    /// ファイルシステムが同じ匿名デバイス（`major:minor` の major が 0）を再利用
    /// すると、新しい方が誤って「マーク済み／失敗済み」として扱われうる。窓は
    /// 次の列挙が起きるまでの間だけだが、原理的に 0 ではない。
    pub(super) fn retain_present(&mut self, targets: &[MarkTarget]) {
        let present: FxHashSet<u64> = targets.iter().map(|t| t.expected_dev).collect();
        self.marked.retain(|dev| present.contains(dev));
        self.attempted.retain(|dev| present.contains(dev));
    }

    pub(super) fn marked_count(&self) -> usize {
        self.marked.len()
    }
}

/// 停止フラグを見るための poll タイムアウト。dirty 時のデバウンス待ちの上限にも使う。
const POLL_TIMEOUT_MS: u16 = 500;

/// 列挙の最短間隔。
///
/// 1 回のマウント変化ごとに 1 回の POLLPRI で `dirty` が立つ（`mounts_poll` は
/// 報告と同時に自分のラッチを倒す自己クリア方式で、立ちっぱなしにはならない）。
/// この間隔は「busy loop 防止」ではなく、起動直後などに短時間で多数のマウント
/// 変化が起きた場合に mountinfo の全行パースを間引くためのデバウンス。
const MIN_ENUMERATE_INTERVAL: Duration = Duration::from_secs(1);

/// poll がエラーを返したときのバックオフ。エラーを黙って捨てて 100% CPU で
/// 回り続けることを防ぐ。
const POLL_ERROR_BACKOFF: Duration = Duration::from_millis(500);

/// マウントポイントを開く。
///
/// `O_PATH` はファイルシステムの open ハンドラを起動しないため、open 自体は
/// 応答しない FUSE でもブロックしない。`fanotify_mark` はこの dirfd をそのまま
/// 受理する（`fanotify_find_path`、`fs/notify/fanotify/fanotify_user.c` に
/// `FMODE_PATH` を弾く検査は存在しない）ので、O_RDONLY へのフォールバックは
/// 不要である（I4）。
///
/// ただし open がブロックしないからといって、この fd に対する以降の全操作が
/// 安全というわけではない。`fstat`（`vfs_getattr` → `i_op->getattr`）は open
/// ハンドラを経由しない O_PATH の恩恵を受けず、FUSE では属性キャッシュが切れて
/// いるとデーモンへの応答待ちで無期限にブロックしうる（C1）。そのため fuse 系
/// ターゲットに対する over-mount 検証（fstat）は呼び出し側（`mark_one`）で
/// スキップする。
fn open_mount(mount_point: &Path) -> nix::Result<OwnedFd> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_PATH;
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
/// ベース型が `fuse` または `fuseblk` のターゲットでは over-mount 検証（`fstat`）
/// を行わない。`fstat` は FUSE デーモンへの往復になりうるため、応答がなければ
/// マーカースレッドが無期限に停止する（C1）。この経路は `majmin` 由来の
/// `expected_dev` をそのまま信じてマークする。fuseblk は `/proc/filesystems`
/// に nodev なしで登録されるため必ずマーク対象になり、これは本機能が想定する
/// 外付けドライブ（ntfs-3g / exfat-fuse）そのものである。
pub(super) fn mark_one(fan: &Fanotify, target: &MarkTarget) -> MarkOutcome {
    let fd = match open_mount(&target.mount_point) {
        Ok(fd) => fd,
        Err(err) => return MarkOutcome::Failed(err),
    };

    let is_fuse = matches!(base_fs_type(&target.fs_type), "fuse" | "fuseblk");
    if !is_fuse {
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
    }

    match fan.mark(
        MarkFlags::FAN_MARK_ADD | MarkFlags::FAN_MARK_FILESYSTEM,
        MaskFlags::FAN_OPEN,
        fd.as_fd(),
        None::<&Path>,
    ) {
        Ok(()) => MarkOutcome::Marked,
        Err(err) => MarkOutcome::Failed(err),
    }
}

/// `last` と `now` の関係から、mountinfo を列挙すべきかどうかを判定する純関数。
///
/// `last` が `None`（まだ一度も列挙していない）なら常に true を返す。それ以外は
/// `MIN_ENUMERATE_INTERVAL` が経過しているかどうかで決まる。`Instant` は飽和演算の
/// `duration_since` を使うため、`now` が `last` より前でもパニックしない。
fn should_enumerate(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|at| now.duration_since(at) >= MIN_ENUMERATE_INTERVAL)
}

/// mountinfo を監視し、新しく現れたファイルシステムにマークを張り続ける。
///
/// 定常状態（マウント変化なし）では `/proc/self/mountinfo` への POLLPRI 待ちで
/// 眠るだけで、mountinfo の全行パースはマウント変化を検知したとき（またはまだ
/// 一度も列挙していないとき）にしか起きない（I1/I2）。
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
    let mut first_pass = true;
    let mut enumerate_failures: u32 = 0;
    // 初回は必ず列挙する。
    let mut dirty = true;
    let mut last_enumerate: Option<Instant> = None;
    let mut poll_failures: u32 = 0;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }

        if dirty && should_enumerate(last_enumerate, Instant::now()) {
            // 列挙が実際に完了した（procfs エラーで早期 return しなかった）ときだけ
            // first_pass を倒す。そうしないと初回サマリの info! が失われうる（M4）。
            if enumerate_and_mark(
                &fan,
                &nodev,
                &mut state,
                first_pass,
                &mut enumerate_failures,
            ) {
                first_pass = false;
            }
            last_enumerate = Some(Instant::now());
            dirty = false;
        }

        if dirty {
            // 既に dirty なので POLLPRI を待つ必要はない。ここで poll すると
            // mounts_poll は（open 直後を除き）常に即時 return するため空回りする。
            // POLLPRI は読むまで消えない自己クリアのラッチなので、眠っている間に
            // 取りこぼすことはない。残り時間だけ眠って stop フラグの確認に戻る。
            let elapsed = last_enumerate.map_or(Duration::ZERO, |at| at.elapsed());
            let remaining = MIN_ENUMERATE_INTERVAL.saturating_sub(elapsed);
            thread::sleep(remaining.min(Duration::from_millis(u64::from(POLL_TIMEOUT_MS))));
            continue;
        }

        // POLLIN は要求しない。mounts_poll は常に EPOLLIN | EPOLLRDNORM も返すため
        // 要求すると毎回即時 return してしまう。POLLERR は revents 専用（no-op な
        // ので要求からは外す。M1）で、判定側にだけ残す。
        let mut poll_fds = [PollFd::new(notify_fd.as_fd(), PollFlags::POLLPRI)];
        match poll(&mut poll_fds, PollTimeout::from(POLL_TIMEOUT_MS)) {
            Ok(0) => {
                // タイムアウト。stop フラグを見るためにループ先頭へ戻るだけ。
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

/// mountinfo を読み、マーク対象を選び、未処理のものにマークを試みる。
///
/// 戻り値は列挙が実際に完了したか（procfs の読み取りに成功したか）を表す。
/// `false` は procfs エラーによる早期 return を意味し、呼び出し側はこれを見て
/// `first_pass` を倒すかどうかを判断する（M4）。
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
            // 恒常的な失敗（/proc が読めない等）で毎サイクル warn が出ないよう、
            // 1 回目だけ warn、以降は debug に落とす（I3）。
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

    // `select_mark_targets` は dev で重複排除しない。同一 superblock を指す bind
    // mount が N 本あれば、この dev に対して open+mark を N 回発行し `added` も
    // N 加算される（`fan.mark` は冪等なので誤動作はしないが、`added` はイベント
    // 発行回数ではなく処理した mountinfo 行数だと理解すること。M3）。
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
                // 記録しないので、覆いが外れたら次の列挙で再試行される。
            }
            // ENOSPC（max_user_marks の枯渇）は他のファイルシステムがアンマウント
            // されれば解消しうる一過性の失敗なので、attempted には記録しない。
            // 次の列挙（マウント変化があったとき）で再試行される。
            MarkOutcome::Failed(err @ Errno::ENOSPC) => {
                failed += 1;
                warn!(
                    ?err,
                    path = %target.mount_point.display(),
                    fs_type = %target.fs_type,
                    "failed to mark filesystem for fanotify"
                );
            }
            // 権限不足は運用者が対処できるので warn に上げる。これが
            // 「外付けドライブが prefetch されない」という報告への唯一の手がかりになる。
            MarkOutcome::Failed(err @ Errno::EPERM) => {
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
