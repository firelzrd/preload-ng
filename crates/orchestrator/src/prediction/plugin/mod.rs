#![forbid(unsafe_code)]

//! Prediction model backed by an external process.
//!
//! [`protocol`] is the contract and [`model`] the daemon-side implementation. The transport
//! (child process, NDJSON, stopping by process group) is the same as for observation plugins.

mod model;
pub mod protocol;

pub use model::{PluginModel, PluginModelConfig, PredictorStatus};
pub use protocol::{DaemonMessage, PROTOCOL_VERSION, PluginMessage};
