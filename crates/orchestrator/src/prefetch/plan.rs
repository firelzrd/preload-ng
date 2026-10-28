#![forbid(unsafe_code)]

use crate::domain::MapId;
use crate::domain::MapKey;
use rustc_hash::FxHashMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct PrefetchPlan {
    pub maps: Vec<MapId>,
    pub total_bytes: u64,
    pub budget_bytes: u64,
    /// Maps left out of the plan because they are known to be resident already.
    ///
    /// Needed so that accuracy measurement does not confuse "failed to warm"
    /// with "did not need warming". Without this distinction, residency
    /// checking, **a correct optimization, lowers its own recall**. In
    /// measurements the top misses became `libc.so.6` and `/etc/ld.so.cache`,
    /// and those had not failed to warm; they were confirmed resident.
    pub skipped_resident: Vec<MapId>,
    /// How the budget was computed, so that the prefetcher can recompute it while it reads
    /// and stop if memory has run short since. `None` reads the plan without checking.
    pub memory_policy: Option<config::MemoryPolicy>,
    /// How the prefetcher orders the maps of one segment (one share of the budget) for I/O
    /// efficiency. `maps` itself stays in score order: the order between segments is the
    /// score's, so a lower-scored map can only overtake a higher-scored one inside a segment,
    /// which is read whole anyway.
    pub sort: config::SortStrategy,
    /// The most one segment may hold, in bytes (`system.prefetch_segment_mib`). 0: no cap.
    pub segment_cap: u64,
}

impl PrefetchPlan {
    /// A plan that prefetches nothing.
    ///
    /// For early returns when no prediction or memstat is available. Scattering
    /// a three-field literal around invites missed fixes when a field is added.
    pub fn empty() -> Self {
        Self::default()
    }
}

#[derive(Debug, Default, Clone)]
pub struct PrefetchReport {
    pub num_maps: usize,
    /// Bytes that were in the plan.
    pub total_bytes: u64,
    /// Bytes that were not in the page cache and were actually fetched.
    ///
    /// The difference from `total_bytes` is the budget the planner spent on
    /// things "already loaded". The larger this difference, the more useful,
    /// still-cold maps are left out of the plan for lack of budget. It is a
    /// direct measure of the planner not looking at residency.
    pub fetched_bytes: u64,
    /// Bytes skipped because they were already resident.
    pub skipped_cached_bytes: u64,
    /// Maps whose pages were all resident.
    ///
    /// A hint for not re-checking them on the next tick. The check itself
    /// takes about 14us per map, so reopening every tick what is known to be
    /// loaded is not a negligible cost.
    pub fully_resident: Vec<MapId>,
    pub failures: Vec<MapKey>,
    /// Bytes actually read from disk (**per path**).
    ///
    /// Pages skipped by `mincore` are not included. Paths that read not a
    /// single byte are not listed (absent = 0 bytes).
    ///
    /// The aggregated [`fetched_bytes`](Self::fetched_bytes) does not tell
    /// "which paths were actually read". Accuracy measurement needs to isolate
    /// the actual reads for paths that missed, and that needs the per-path
    /// breakdown. Counting waste from the plan length (`total_bytes`)
    /// overstates it by three orders of magnitude (measured: nominal wasted
    /// 31.16 GB / actual disk read 7.2 MiB).
    pub fetched_per_path: FxHashMap<Arc<Path>, u64>,
    /// Maps of the plan not read because memory ran short while reading. They were neither
    /// warmed nor failed, so accuracy measurement must not count them as prefetched.
    pub not_reached: Vec<MapId>,
    /// How many times the budget was checked again while reading.
    pub memory_checks: u32,
}
