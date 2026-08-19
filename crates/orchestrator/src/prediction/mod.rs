#![forbid(unsafe_code)]

mod predictor;
mod types;

pub use predictor::{MarkovPredictor, Predictor, derive_map_scores};
pub use types::{Prediction, PredictionSummary};
