#![forbid(unsafe_code)]

//! 外部プロセスによる予測器プラグイン。
//!
//! [`protocol`] が契約、[`predictor`] がデーモン側の実装。輸送の形
//! （子プロセス・NDJSON・プロセスグループごとの停止）は観測プラグインと同じ。

mod predictor;
pub mod protocol;

pub use predictor::{PluginPredictor, PluginPredictorConfig, PredictorStatus};
pub use protocol::{DaemonMessage, PROTOCOL_VERSION, PluginMessage};
