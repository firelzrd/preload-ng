#![forbid(unsafe_code)]

mod delta;
pub mod markov;
mod model;
pub mod plugin;
mod types;

pub use delta::DeltaModel;
pub use markov::{EdgeKey, EdgeRef, EdgeRefMut, MarkovGraph, MarkovModel};
pub use model::{ModelContext, ModelRow, ModelState, PredictionModel, derive_map_scores};
pub use plugin::{PluginModel, PluginModelConfig, PredictorStatus};
pub use types::{MapScores, Prediction, PredictionSummary, RankedGroup};
