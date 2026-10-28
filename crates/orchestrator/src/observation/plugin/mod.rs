#![forbid(unsafe_code)]

//! Observation plugins run as external processes.
//!
//! [`protocol`] is the contract, [`source`] is the daemon-side implementation.

pub mod protocol;
mod source;

pub use protocol::{Hello, PROTOCOL_VERSION, PluginMessage, PluginOrigin};
pub use source::{PluginConfig, PluginSource};
