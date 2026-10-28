#![forbid(unsafe_code)]

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config error: {0}")]
    Config(#[from] config::Error),

    #[error("procfs error: {0}")]
    Procfs(#[from] procfs::ProcError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("sqlx error: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("json error: {0}")]
    Json(String),

    /// The model produced a row in a shape the store does not accept.
    #[error("model row shape: {0}")]
    ModelRowShape(String),

    #[error("invalid path: {0}")]
    InvalidPath(PathBuf),

    #[error("missing exe: {0}")]
    ExeMissing(PathBuf),

    #[error("missing map: {0:?}")]
    MapMissing(PathBuf),

    /// An earlier instance is already running against the same state DB.
    ///
    /// Saving is "DELETE everything -> INSERT everything", so two side by side erase each
    /// other's learned state. Rather than silently running both, the later one stops with a
    /// clear error.
    #[error(
        "another preload-ng instance is already running ({holder}, it holds {}); \
         refusing to start a second one because both would overwrite the same state database",
        .lock.display()
    )]
    AlreadyRunning { lock: PathBuf, holder: String },
}
