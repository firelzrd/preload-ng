#![forbid(unsafe_code)]

//! Prediction models. One implementation owns training, inference and persistence.
//!
//! # Why the three are one
//!
//! Previously training lived in `ModelUpdater`, inference in `Predictor` and persistence in a
//! fixed schema. The Markov edges were kept in `Stores` and touched by both the training and
//! the inference side. Splitting them made sharing necessary, and the sharing made them
//! impossible to separate: a cycle.
//!
//! Replacing a model means nothing other than replacing, together, **what it remembers, how it
//! uses that and how it saves it**. With three separate abstractions, every replacement would
//! require fixing three places so that they stay consistent.
//!
//! # Call order
//!
//! Per tick, [`PredictionModel::learn`] comes first and [`PredictionModel::predict`] second.
//! `learn` is always called regardless of the `dopredict` setting: the model is not left to go
//! cold while prefetch is stopped.

use crate::domain::ExeId;
use crate::observation::ModelDelta;
use crate::prediction::{MapScores, Prediction, PredictorStatus};
use crate::stores::{Stores, slot};
use half::f16;
use rustc_hash::FxHashMap;
use std::path::PathBuf;

/// Prediction model.
///
/// `Sync` is not required. It takes `&mut self` and the engine owns it exclusively, so there is
/// no path that shares a reference across threads in the first place. Out-of-process models hold
/// the receiving end of a pipe (not `Sync`), so requiring it would mean wrapping a Mutex around
/// them for a bound that is never used. Only bounds that are actually needed are written.
pub trait PredictionModel: Send {
    /// Learns from observations. Called once per tick, before `predict`.
    ///
    /// Also called when `dopredict = false`. If learning stopped too while prefetch is stopped,
    /// the model on resumption would have a gap in its observations.
    fn learn(&mut self, ctx: ModelContext<'_>);

    /// Produces scores.
    ///
    /// Returns both exe and map scores. Deriving map scores is not fixed outside the trait
    /// because uniform weights ([`derive_map_scores`]) are **an assumption of the model**, not an
    /// algorithm-independent transform. `map = 1 - Π(1 - exe)` means "if the exe is needed, its
    /// maps are always needed too". A model with weighted edges can use its own formula here.
    ///
    /// A model without weights can use [`derive_map_scores`] as is.
    fn predict(&mut self, ctx: ModelContext<'_>) -> Prediction;

    /// State to persist. Nothing is saved if there are no rows.
    ///
    /// The key point is that it **names itself**, name and version. If the caller used
    /// [`Self::name`] as the storage key, an out-of-process model
    /// ([`crate::prediction::PluginModel`]) saving the state of its fallback would write
    /// built-in model rows under the name of the running plugin. When whoever wrote the rows names them, they cannot disagree.
    ///
    /// `ExeId` is a slotmap key and does not survive a restart, so rows are written by path.
    /// That is why `Stores` is passed.
    ///
    /// The default is "save nothing", which is fine for stateless models.
    fn save_state(&self, _stores: &Stores) -> ModelState {
        ModelState::default()
    }

    /// Restores from saved state.
    ///
    /// Name and version are checked **by the implementation** ([`ModelState::take_for`]). The
    /// caller cannot decide, because only the implementation knows under which name the rows
    /// should have been written.
    ///
    /// The default is "do nothing".
    fn load_state(&mut self, _state: ModelState, _stores: &Stores) {}

    /// Name for diagnostics.
    ///
    /// For out-of-process implementations it is the name of the implementation that actually
    /// produced the scores (it changes on fallback). **Not used as the persistence key**; that
    /// one is named by [`Self::save_state`].
    fn name(&self) -> &str;

    /// Number of items remembered. Shown in status.
    ///
    /// `None` means "not observable". Out-of-process models keep their own state, so the daemon
    /// cannot count it. Returning 0 would be indistinguishable from "an empty model", so what is
    /// unknown is reported as unknown.
    fn size(&self) -> Option<usize>;

    /// Only out-of-process implementations return a meaningful value.
    ///
    /// The outlet for making a fallback visible. If users cannot notice that the configured
    /// model and the implementation actually running differ, they read benchmark numbers
    /// believing they are evaluating their own model.
    fn status(&self) -> Option<PredictorStatus> {
        None
    }
}

/// Context for one tick. The same value is passed to both `learn` and `predict`.
///
/// It is a struct rather than a list of arguments because implementations that can read
/// `Stores` and those that cannot need different things, and more may be added. It also removes
/// any room for the caller to mix up positions.
///
/// `learn` and `predict` do not get separate types because they look at the same `Stores` of the
/// same tick. Separate types would mean maintaining two things with the same contents.
#[derive(Clone, Copy)]
pub struct ModelContext<'a> {
    /// Accumulated global state. Out-of-process implementations cannot read it.
    pub stores: &'a Stores,
    /// What changed in this tick.
    ///
    /// The only input from which implementations that cannot read `Stores` (out-of-process
    /// models) maintain their own state. Implementations that can read `&Stores` may ignore it.
    pub delta: &'a ModelDelta,
    /// Sequence number of this tick.
    ///
    /// Out-of-process implementations use it to match requests with responses. `model_time`
    /// cannot stand in for it, because when `cycle` is under one second `as_secs()` is 0 and
    /// `model_time` does not advance.
    pub scan_id: u64,
    /// Cycle length. Models use it to convert time, for example for decay.
    pub cycle: std::time::Duration,
}

/// One row persisted by a model.
///
/// The model decides the shape and the repository stores it. On the SQLite side it is the
/// single table `model_state(model_name, version, key_a, key_b, values_json)`, where `keys`
/// become `key_a` / `key_b` and `values` a JSON array of numbers.
///
/// Values are JSON rather than a BLOB so that the contents are readable when opened with
/// `sqlite3`. What the order within a row means is known only inside the model, but at least the
/// numbers can be checked by eye.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    /// Primary key. One for a unary model, two for a model over pairs.
    ///
    /// Storage does not accept three or more. This favours a shape that can be queried with
    /// `WHERE key_a = '/usr/bin/vim'`; needing more would require a table migration.
    pub keys: Vec<PathBuf>,
    /// Values. The model decides what their order means.
    ///
    /// f64 rather than f32 so that large integers such as seconds pass through. With f32 the
    /// step becomes coarser than one second at 2^24 seconds (about 194 days of model time).
    pub values: Vec<f64>,
}

/// A batch of persisted model state.
///
/// The default (empty) means "nothing to save". The repository writes nothing if there are no
/// rows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelState {
    /// Name of the model that wrote it.
    pub name: String,
    /// Version of the value layout. Bump it when the layout changes; old rows are then discarded
    /// on load. Forgetting to bump it makes them silently misread.
    pub version: u32,
    pub rows: Vec<ModelRow>,
}

impl ModelState {
    /// Extracts only the rows the current model may read.
    ///
    /// If the name or version differs, the rows are **discarded**. Values get their meaning from
    /// their position, so reading rows written by another model or in an old layout does not
    /// fail but yields wrong values. Relearning is better than breaking silently.
    pub fn take_for(self, name: &str, version: u32) -> Vec<ModelRow> {
        if self.name == name && self.version == version {
            return self.rows;
        }
        if !self.rows.is_empty() {
            tracing::info!(
                stored_model = %self.name,
                stored_version = self.version,
                current_model = %name,
                current_version = version,
                rows = self.rows.len(),
                "discarding persisted model state: it was written by a different model or layout"
            );
        }
        Vec::new()
    }
}

/// Default formula for deriving map scores from exe scores.
///
/// Folds `map_score = 1 - Π(1 - exe_score)` over all exes that use the map ("the probability
/// that at least one of them is needed").
///
/// **This is not a model-independent transform.** It assumes `P(map is needed | an exe using the
/// map is needed) = 1`. A model with edge weights `w` would use `1 - Π(1 - exe_score × w)`. The
/// current [`crate::stores::ExeMapIndex`] cannot hold values on edges, so the weight is always
/// 1, and under that assumption this formula is correct.
///
/// The formula is applied once per class of maps that share a set of exes
/// ([`crate::stores::ExeMapIndex`]), not once per map: a production state DB had 300,817 maps
/// in 928 classes, and deriving per map, through two hash lookups per edge and a fresh table
/// of 300,000 entries, took 37 ms a cycle. The exe scores are first laid out as a dense array
/// by slot number, so each class's product is a run of plain indexed loads.
pub fn derive_map_scores(stores: &Stores, exe_scores: &FxHashMap<ExeId, f16>) -> MapScores {
    // 1 - score, by exe slot. An exe the model did not score keeps 1 (score 0).
    let width = exe_scores
        .keys()
        .map(|id| slot(*id) as usize + 1)
        .max()
        .unwrap_or(0);
    let mut keep = vec![1.0f32; width];
    for (id, score) in exe_scores {
        keep[slot(*id) as usize] = 1.0 - score.to_f32();
    }

    let mut by_class = vec![f16::ZERO; stores.exe_maps.class_capacity()];
    for (id, class) in stores.exe_maps.classes() {
        let not_needed = product(&class.exe_slots, &keep);
        by_class[id as usize] = f16::from_f32((1.0 - not_needed).clamp(0.0, 1.0));
    }
    MapScores::from_classes(by_class)
}

/// `Π keep[slot]` over `slots`, with four independent partial products so that a long class
/// does not serialize on one multiply chain.
fn product(slots: &[u32], keep: &[f32]) -> f32 {
    let mut acc = [1.0f32; 4];
    let chunks = slots.chunks_exact(4);
    let rest = chunks.remainder();
    for chunk in chunks {
        for (lane, slot) in chunk.iter().enumerate() {
            acc[lane] *= keep.get(*slot as usize).copied().unwrap_or(1.0);
        }
    }
    for slot in rest {
        acc[0] *= keep.get(*slot as usize).copied().unwrap_or(1.0);
    }
    (acc[0] * acc[1]) * (acc[2] * acc[3])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(a: &str, values: &[f64]) -> ModelRow {
        ModelRow {
            keys: vec![PathBuf::from(a)],
            values: values.to_vec(),
        }
    }

    #[test]
    fn matching_name_and_version_keeps_the_rows() {
        let state = ModelState {
            name: "markov".into(),
            version: 1,
            rows: vec![row("/usr/bin/vim", &[1.0])],
        };
        assert_eq!(state.take_for("markov", 1).len(), 1);
    }

    #[test]
    fn a_different_model_name_discards_the_rows() {
        // Reading values written by another model as the current model's layout does not fail
        // but yields wrong values. Discarding them is correct.
        let state = ModelState {
            name: "recency".into(),
            version: 1,
            rows: vec![row("/usr/bin/vim", &[1.0])],
        };
        assert!(state.take_for("markov", 1).is_empty());
    }

    #[test]
    fn a_different_version_discards_the_rows() {
        let state = ModelState {
            name: "markov".into(),
            version: 1,
            rows: vec![row("/usr/bin/vim", &[1.0])],
        };
        assert!(state.take_for("markov", 2).is_empty());
    }
}
