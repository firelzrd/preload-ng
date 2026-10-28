#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Shared counters updated by the reader thread and the marker thread.
///
/// Neither thread is guaranteed to be shorter-lived than the owner (`FanotifyWatcher`), so the
/// counters are shared through an `Arc`. The only reader is `FanotifyWatcher::stats()`, and the
/// values need not be strictly consistent with each other (they are for display), so `Relaxed`
/// is enough.
#[derive(Debug, Default)]
pub(super) struct FanotifyCounters {
    /// Number of times the kernel event queue overflowed and events were dropped.
    ///
    /// An overflow means "the watched set is wide but reading is not keeping up", and signals
    /// that the denominator of the accuracy metrics may be missing events. Dropping them
    /// silently would make "fanotify is running but accuracy does not improve" impossible to
    /// trace.
    pub(super) queue_overflows: AtomicU64,
    /// Total number of accepted events (before filtering).
    pub(super) events_seen: AtomicU64,
    /// Number of events dropped because path resolution or reading metadata failed.
    pub(super) events_dropped: AtomicU64,
    /// Number of file systems currently marked.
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

/// Snapshot of `FanotifyCounters` at the time it is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanotifyStats {
    pub marked_mounts: usize,
    pub queue_overflows: u64,
    pub events_seen: u64,
    pub events_dropped: u64,
    pub buffered_exes: usize,
    pub buffered_maps: usize,
}
