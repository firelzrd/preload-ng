#![forbid(unsafe_code)]

use crate::domain::MapKey;
use crate::prediction::ModelState;
use std::path::PathBuf;
use std::time::SystemTime;

/// Version of the saved format.
///
/// In 2, the model-specific columns (the `markovs` table, `exe_maps.prob`) were replaced by
/// [`ModelState`]. A version 1 DB cannot be read.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone)]
pub struct StoresSnapshot {
    pub meta: SnapshotMeta,
    pub state: StateSnapshot,
}

#[derive(Debug, Clone)]
pub struct SnapshotMeta {
    pub schema_version: u32,
    pub app_version: Option<String>,
    pub created_at: Option<SystemTime>,
}

/// Everything that is saved.
///
/// **The observation ledger and the model state are kept apart.** The former has the same
/// shape whichever model is in use; the latter's shape is decided by the model. Markov-only
/// columns used to sit directly here, and a different model had nowhere to put its state.
#[derive(Debug, Clone, Default)]
pub struct StateSnapshot {
    pub model_time: u64,
    pub last_accounting_time: u64,
    pub exes: Vec<ExeRecord>,
    pub maps: Vec<MapRecord>,
    pub exe_maps: Vec<ExeMapRecord>,
    /// State whose shape the prediction model decided itself. Empty means nothing to save.
    pub model: ModelState,
}

#[derive(Debug, Clone)]
pub struct ExeRecord {
    pub path: PathBuf,
    pub total_running_time: u64,
    pub last_seen_time: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct MapRecord {
    pub path: PathBuf,
    pub offset: u64,
    pub length: u64,
    pub update_time: u64,
}

/// An edge meaning "this exe uses this map".
///
/// It carries no weight. There used to be a `prob: f32`, but [`crate::stores::ExeMapIndex`]
/// cannot hold values on edges, so it was a column that was always written as 1.0 and
/// discarded on read. Weights belong to the model, so if needed they are represented on the
/// [`ModelState`] side.
#[derive(Debug, Clone)]
pub struct ExeMapRecord {
    pub exe_path: PathBuf,
    pub map_key: MapKey,
}
