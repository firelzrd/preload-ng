#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// An observer plugin launched as an external process.
///
/// ```toml
/// [[system.plugin]]
/// name = "pinned"
/// command = "/usr/libexec/preload-ng/pinned.py"
/// args = ["/etc/preload-ng/pinned.list"]
/// user = "nobody"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSpec {
    /// The name shown in diagnostics. Appears in logs and status as the source name.
    pub name: String,

    /// The command to launch. Use an absolute path.
    pub command: PathBuf,

    #[serde(default)]
    pub args: Vec<String>,

    /// The user name to drop privileges to before exec.
    ///
    /// preload-ng runs resident as root + `CAP_SYS_ADMIN`. Not running third-party code
    /// with the same privileges is one of the main reasons plugins live out of process,
    /// so set this if the monitoring does not need root.
    #[serde(default)]
    pub user: Option<String>,
}

/// A predictor plugin launched as an external process.
///
/// ```toml
/// [system.predictor]
/// command = "/usr/libexec/preload-ng/recency.py"
/// user = "nobody"
/// timeout_ms = 5000
/// ```
///
/// Unlike observer plugins (`[[system.plugin]]`), this is singular: only one predictor can be
/// chosen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictorSpec {
    pub command: PathBuf,

    #[serde(default)]
    pub args: Vec<String>,

    /// The user name to drop privileges to before exec.
    #[serde(default)]
    pub user: Option<String>,

    /// Upper bound on the wait for a response (milliseconds). Defaults to 1/4 of `cycle`.
    ///
    /// This is a cap that keeps the predictor from eating the whole tick budget, not a target
    /// response time for the plugin. A tick that exceeds it falls back to the built-in predictor.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}
