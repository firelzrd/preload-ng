#![forbid(unsafe_code)]

//! 外部プロセスによる予測モデル。
//!
//! [`protocol`] が契約、[`model`] がデーモン側の実装。輸送の形
//! （子プロセス・NDJSON・プロセスグループごとの停止）は観測プラグインと同じ。

mod model;
pub mod protocol;

pub use model::{PluginModel, PluginModelConfig, PredictorStatus};
pub use protocol::{DaemonMessage, PROTOCOL_VERSION, PluginMessage};
