#![forbid(unsafe_code)]

pub mod plugin;
mod predictor;
mod types;

pub use plugin::{PluginPredictor, PluginPredictorConfig, PredictorStatus};
pub use predictor::{MarkovPredictor, PredictionContext, Predictor, derive_map_scores};
pub use types::{Prediction, PredictionSummary};
