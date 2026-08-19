#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// リーダースレッドとマーカースレッドが更新する共有カウンタ。
///
/// 両スレッドとも所有者（`FanotifyWatcher`）より短命とは限らないため `Arc` で
/// 共有する。読み手は `FanotifyWatcher::stats()` だけで、値の整合性を厳密に
/// 揃える必要はない（表示用）ので `Relaxed` で足りる。
#[derive(Debug, Default)]
pub(super) struct FanotifyCounters {
    /// カーネルのイベントキューが溢れて捨てられた回数。
    ///
    /// 溢れは「監視対象は広いが読み出しが追いついていない」ことを意味し、
    /// 精度メトリクスの分母が欠けている可能性を示す。無言で捨てると
    /// 「fanotify は動いているのに精度が上がらない」の原因が追えない。
    pub(super) queue_overflows: AtomicU64,
    /// 受理したイベント総数（フィルタ前）。
    pub(super) events_seen: AtomicU64,
    /// パス解決や metadata 取得に失敗して捨てたイベント数。
    pub(super) events_dropped: AtomicU64,
    /// 現在マークできているファイルシステム数。
    pub(super) marked_mounts: AtomicUsize,
}

impl FanotifyCounters {
    pub(super) fn record_overflow(&self) {
        self.queue_overflows.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_event(&self) {
        self.events_seen.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn record_dropped(&self) {
        self.events_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn set_marked_mounts(&self, count: usize) {
        self.marked_mounts.store(count, Ordering::Relaxed);
    }
}

/// `FanotifyCounters` の読み取り時点のコピー。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanotifyStats {
    pub marked_mounts: usize,
    pub queue_overflows: u64,
    pub events_seen: u64,
    pub events_dropped: u64,
    pub buffered_exes: usize,
    pub buffered_maps: usize,
}
