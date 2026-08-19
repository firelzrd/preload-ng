#![forbid(unsafe_code)]

mod admission;
mod event;
pub mod fanotify;
mod model_updater;
mod procfs_scanner;

pub use admission::{
    AdmissionDecision, AdmissionPolicy, AdmissionPolicyStats, Completeness, DefaultAdmissionPolicy,
    RejectReason,
};
pub use event::{Observation, ObservationEvent, ObservationOrigin, ScanWarning};
pub use fanotify::{FanotifyStats, FanotifyWatcher};
pub use model_updater::{DefaultModelUpdater, ModelDelta, ModelUpdater};
pub use procfs_scanner::ProcfsScanner;

use crate::error::Error;

pub trait Scanner: Send + Sync {
    /// Scan the system and return an ordered observation event stream.
    fn scan(&mut self, time: u64, scan_id: u64) -> Result<Observation, Error>;

    /// fanotify の統計。fanotify を使わない実装は `None` を返す。
    ///
    /// 監視の穴（キュー溢れ）は精度メトリクスの分母を欠けさせるので、精度の数値と
    /// 並べて見えるところに出す必要がある。
    fn fanotify_stats(&self) -> Option<FanotifyStats> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct CandidateExe {
    pub path: std::sync::Arc<std::path::Path>,
    pub pid: u32,
    pub maps: Vec<crate::domain::MapSegment>,
    pub total_size: u64,
    pub rejected_maps: Vec<std::sync::Arc<std::path::Path>>,
}

impl CandidateExe {
    pub fn new(path: std::sync::Arc<std::path::Path>, pid: u32) -> Self {
        Self {
            path,
            pid,
            maps: Vec::new(),
            total_size: 0,
            rejected_maps: Vec::new(),
        }
    }
}
