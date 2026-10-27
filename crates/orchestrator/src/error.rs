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

    /// モデルが保管側の受け付けない形の行を出した。
    #[error("model row shape: {0}")]
    ModelRowShape(String),

    #[error("invalid path: {0}")]
    InvalidPath(PathBuf),

    #[error("missing exe: {0}")]
    ExeMissing(PathBuf),

    #[error("missing map: {0:?}")]
    MapMissing(PathBuf),

    /// 同じ状態 DB を使おうとして起動した先客がいる。
    ///
    /// 保存が「全 DELETE → 全 INSERT」なので、二つ並ぶと学習結果が相互に消える。
    /// 黙って両方動かすより、後から来たほうを明確なエラーで止める。
    #[error(
        "another preload-ng instance is already running ({holder}, it holds {}); \
         refusing to start a second one because both would overwrite the same state database",
        .lock.display()
    )]
    AlreadyRunning { lock: PathBuf, holder: String },
}
