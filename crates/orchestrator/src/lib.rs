#![deny(unsafe_code)]

pub mod clock;
pub mod domain;
pub mod engine;
pub mod error;
pub(crate) mod math;
pub mod metrics;
pub mod observation;
pub mod persistence;
pub(crate) mod plugin_io;
pub mod prediction;
pub mod prefetch;
pub mod status;
pub mod stores;

pub use engine::{
    ControlEvent, PreloadEngine, ReloadBundle, RuntimeFailures, Services, TickReport,
};
pub use observation::{
    AdmissionDecision, AdmissionPolicy, AdmissionPolicyStats, CandidateExe, Completeness,
    DefaultAdmissionPolicy, DefaultModelUpdater, FanotifyStats, FanotifyWatcher, ModelDelta,
    ModelUpdater, Observation, ObservationEvent, ObservationOrigin, ObservationSource,
    ProcfsSource, RejectReason, ScanWarning, Scanner, SourceOutput, SourceStats,
};
pub use observation::{CompositeScanner, FanotifySource, PluginConfig, PluginSource};
pub use persistence::{
    InstanceLock, NoopRepository, SqliteRepository, StateRepository, StoresSnapshot,
};
pub use prediction::{
    DeltaModel, MarkovModel, ModelContext, ModelRow, ModelState, PluginModel, PluginModelConfig,
    Prediction, PredictionModel, PredictionSummary, PredictorStatus, derive_map_scores,
};
pub use prefetch::{
    ConcurrentPrefetcher, FetchStrategy, GreedyPrefetchPlanner, MadviseStrategy, NoopPrefetcher,
    PrefetchPlan, PrefetchPlanner, PrefetchRegistry, PrefetchReport, Prefetcher, ReadStrategy,
    ReadaheadStrategy, RegistryError, ResidencyCache,
};

pub use clock::{Clock, SystemClock};
pub use domain::{Exe, ExeId, ExeKey, MapId, MapKey, MapSegment, MarkovState, MemStat};
pub use metrics::{AccuracyConfig, AccuracyTracker, AccuracyView, PrefetchRecord};
pub use status::{
    Counts, MemoryView, PrefetchView, STATUS_SCHEMA_VERSION, ScoredExe, ScoredMap, StatusSnapshot,
    TickTimings,
};
pub use stores::{Forgotten, Stores};
