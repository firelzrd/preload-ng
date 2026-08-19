#![forbid(unsafe_code)]

//! 外部プロセスによる観測プラグイン。
//!
//! [`protocol`] が契約、[`source`] がデーモン側の実装。

pub mod protocol;
mod source;

pub use protocol::{Hello, PROTOCOL_VERSION, PluginMessage, PluginOrigin};
pub use source::{PluginConfig, PluginSource};
