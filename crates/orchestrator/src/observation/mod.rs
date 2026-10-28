#![forbid(unsafe_code)]

mod admission;
mod composite;
mod event;
pub(crate) mod executable;
pub mod fanotify;
mod model_updater;
pub mod plugin;
mod procfs_source;
mod source;

pub use admission::{
    AdmissionDecision, AdmissionPolicy, AdmissionPolicyStats, Completeness, DefaultAdmissionPolicy,
    RejectReason,
};
pub use composite::CompositeScanner;
pub use event::{Observation, ObservationEvent, ObservationOrigin, ScanWarning};
pub use fanotify::{FanotifySource, FanotifyStats, FanotifyWatcher};
pub use model_updater::{DefaultModelUpdater, ModelDelta, ModelUpdater};
pub use plugin::{PluginConfig, PluginSource};
pub use procfs_source::ProcfsSource;
pub use source::{ObservationSource, SourceOutput, SourceStats};

use crate::error::Error;

pub trait Scanner: Send + Sync {
    /// Scan the system and return an ordered observation event stream.
    fn scan(&mut self, time: u64, scan_id: u64) -> Result<Observation, Error>;

    /// Per-source statistics. Implementations that have none return an empty list.
    ///
    /// Gaps in monitoring (queue overflows and so on) leave holes in the denominator of the
    /// accuracy metrics, so they must be shown where they can be seen next to the accuracy
    /// numbers.
    fn source_stats(&self) -> Vec<SourceStats> {
        Vec::new()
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
