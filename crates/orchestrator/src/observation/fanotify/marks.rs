#![forbid(unsafe_code)]

use super::mountinfo::MarkTarget;
use rustc_hash::FxHashSet;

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
