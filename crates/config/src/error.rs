#![forbid(unsafe_code)]

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to parse TOML: {0}")]
    TomlDe(#[from] toml_edit::de::Error),

    #[error("failed to parse TOML document: {0}")]
    TomlParse(#[from] toml_edit::TomlError),

    #[error("failed to serialize TOML: {0}")]
    TomlSer(#[from] toml_edit::ser::Error),

    #[error("invalid path: {0}")]
    InvalidPath(PathBuf),

    /// `[model] cycle` is under 1 second. Each tick sleeps for `cycle` after it runs,
    /// so 0 (or something close to it) spins without rest and saturates one CPU core.
    /// Rejected at startup.
    #[error(
        "[model] cycle = {0} is below the 1 second minimum: the daemon sleeps for one cycle \
         between ticks, so a smaller cycle spins on a full core. Set cycle to at least 1 (seconds)."
    )]
    CycleTooSmall(String),
}
