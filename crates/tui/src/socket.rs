//! 稼働中デーモンの status ソケットから状態を読む [`StatusSource`]。
//!
//! `preload-ng top` の供給元。プロトコルは NDJSON（1 行 1 スナップショット）。

use crate::source::{ControlHandle, StatusSource};
use orchestrator::StatusSnapshot;
use std::io;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::net::UnixStream;
use tracing::warn;

/// 1 行の上限。壊れた相手から無限に読み続けてメモリを食い潰さないための保険。
///
/// スナップショットは上位 32 件の exe パスを含むので、数十 KiB には収まる。
/// 1 MiB は十分な余裕を見た値。
const MAX_LINE_BYTES: u64 = 1024 * 1024;

pub struct SocketSource {
    lines: Lines<BufReader<tokio::io::Take<UnixStream>>>,
    path: PathBuf,
    warned_schema: bool,
}

impl SocketSource {
    /// ソケットへ接続する。
    ///
    /// 失敗の理由（存在しない／権限がない）は呼び出し側でそのまま利用者へ出す。
    /// 「接続できません」だけでは、デーモンが動いていないのか権限が足りないのか
    /// 分からない。
    pub async fn connect(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let stream = UnixStream::connect(&path).await?;
        Ok(Self {
            lines: BufReader::new(tokio::io::AsyncReadExt::take(stream, MAX_LINE_BYTES)).lines(),
            path,
            warned_schema: false,
        })
    }

    /// 接続できなかったときに利用者へ出す説明。
    pub fn explain_failure(path: &Path, err: &io::Error) -> String {
        match err.kind() {
            io::ErrorKind::NotFound => format!(
                "no status socket at {}. Is preload-ng running, and was it built with the \
                 status socket enabled ([system] status_socket)?",
                path.display()
            ),
            io::ErrorKind::PermissionDenied => format!(
                "permission denied opening {}. The socket is owned by the user running the \
                 daemon; run `preload-ng top` as that user (or as root).",
                path.display()
            ),
            io::ErrorKind::ConnectionRefused => format!(
                "{} exists but nothing is listening. The daemon likely exited without cleaning \
                 up; it will replace the file on next start.",
                path.display()
            ),
            _ => format!("failed to connect to {}: {err}", path.display()),
        }
    }
}

impl StatusSource for SocketSource {
    async fn next(&mut self) -> Option<StatusSnapshot> {
        loop {
            let line = match self.lines.next_line().await {
                Ok(Some(line)) => line,
                // 接続断。デーモンが終了したか、書き込みが詰まって切られた。
                Ok(None) => return None,
                Err(err) => {
                    warn!(?err, "status socket read failed");
                    return None;
                }
            };

            if line.is_empty() {
                continue;
            }

            match serde_json::from_str::<StatusSnapshot>(&line) {
                Ok(snapshot) => {
                    // 不一致は握り潰さない。一部フィールドが既定値で埋まったまま
                    // 表示されると、古い値を現状と誤読する。警告は 1 回だけ出し、
                    // 毎行ログを埋めないようにする（画面には常時表示される）。
                    if !self.warned_schema
                        && snapshot.schema_version != orchestrator::STATUS_SCHEMA_VERSION
                    {
                        self.warned_schema = true;
                        warn!(
                            daemon = snapshot.schema_version,
                            client = orchestrator::STATUS_SCHEMA_VERSION,
                            "status schema version mismatch; some fields may be missing"
                        );
                    }
                    return Some(snapshot);
                }
                Err(err) => {
                    // 1 行壊れていても接続ごと畳む必要はない。次の行を待つ。
                    warn!(?err, "failed to parse status snapshot; skipping line");
                    continue;
                }
            }
        }
    }

    fn control(&self) -> Option<&ControlHandle> {
        // ソケット経由は読み取り専用。書き戻す経路を用意していないので、
        // 操作できるように見せてはいけない。
        None
    }

    fn describe(&self) -> String {
        self.path.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    async fn serve_lines(path: PathBuf, payloads: Vec<String>) -> tokio::task::JoinHandle<()> {
        let listener = UnixListener::bind(&path).expect("bind");
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            for payload in payloads {
                if stream.write_all(payload.as_bytes()).await.is_err() {
                    return;
                }
            }
            let _ = stream.flush().await;
        })
    }

    fn line(scan_id: u64) -> String {
        let snapshot = StatusSnapshot {
            scan_id,
            ..Default::default()
        };
        format!("{}\n", serde_json::to_string(&snapshot).unwrap())
    }

    #[tokio::test]
    async fn reads_ndjson_snapshots_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");
        let server = serve_lines(path.clone(), vec![line(1), line(2), line(3)]).await;

        let mut source = SocketSource::connect(&path).await.expect("connect");
        assert_eq!(source.next().await.unwrap().scan_id, 1);
        assert_eq!(source.next().await.unwrap().scan_id, 2);
        assert_eq!(source.next().await.unwrap().scan_id, 3);
        assert!(source.next().await.is_none(), "書き手が閉じたら終端");

        let _ = server.await;
    }

    #[tokio::test]
    async fn a_corrupt_line_does_not_end_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");
        let server = serve_lines(
            path.clone(),
            vec![line(1), "{not json\n".to_string(), line(2)],
        )
        .await;

        let mut source = SocketSource::connect(&path).await.expect("connect");
        assert_eq!(source.next().await.unwrap().scan_id, 1);
        assert_eq!(
            source.next().await.unwrap().scan_id,
            2,
            "壊れた 1 行で接続ごと畳まない"
        );

        let _ = server.await;
    }

    #[tokio::test]
    async fn socket_source_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");
        let server = serve_lines(path.clone(), vec![line(1)]).await;

        let source = SocketSource::connect(&path).await.expect("connect");
        assert!(
            source.control().is_none(),
            "操作を送る経路がないので、送れるように見せてはいけない"
        );
        assert_eq!(source.describe(), path.display().to_string());

        let _ = server.await;
    }

    #[tokio::test]
    async fn missing_socket_is_explained() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.sock");

        let err = match SocketSource::connect(&path).await {
            Err(err) => err,
            Ok(_) => panic!("connecting to a nonexistent socket must fail"),
        };
        let message = SocketSource::explain_failure(&path, &err);
        assert!(
            message.contains("Is preload-ng running"),
            "「繋がりません」だけでは原因が分からない: {message}"
        );
    }
}
