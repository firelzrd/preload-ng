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

    /// 版違いを 1 回だけ警告する。
    ///
    /// 不一致は握り潰さない。一部フィールドが既定値で埋まったまま表示されると、
    /// 古い値を現状と誤読する。毎行やるとログが埋まるので 1 回だけ（画面には
    /// 常時表示される）。
    fn warn_on_schema_mismatch(&mut self, daemon: u32) {
        if daemon == orchestrator::STATUS_SCHEMA_VERSION || self.warned_schema {
            return;
        }
        self.warned_schema = true;
        warn!(
            daemon,
            client = orchestrator::STATUS_SCHEMA_VERSION,
            "status schema version mismatch; some fields may be missing"
        );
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

            // 版を先に見る。
            //
            // `StatusSnapshot` 側には `#[serde(default)]` を付けてあるので、フィールドが
            // 減ったくらいではパースは壊れない。それでも型そのものを変えられた行は
            // 落ちる。それを「1 行壊れていた」として捨てると、TUI は最初の 1 行を
            // 待ったまま固まる（画面には "waiting for the first snapshot" が出るだけ）。
            // 版が違っているなら、版違いだと分かる形で見せる。
            let reported_version = serde_json::from_str::<serde_json::Value>(&line)
                .ok()
                .and_then(|value| {
                    value
                        .get("schema_version")
                        .and_then(|version| version.as_u64())
                        .map(|version| version as u32)
                });

            match serde_json::from_str::<StatusSnapshot>(&line) {
                Ok(snapshot) => {
                    self.warn_on_schema_mismatch(snapshot.schema_version);
                    return Some(snapshot);
                }
                Err(err) => {
                    if let Some(daemon) = reported_version {
                        if daemon != orchestrator::STATUS_SCHEMA_VERSION {
                            self.warn_on_schema_mismatch(daemon);
                            continue;
                        }
                    }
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

    /// 相手が知らないフィールドを欠いた行を送ってきても読めること。
    ///
    /// `StatusSnapshot` に `#[serde(default)]` が無いと、フィールドを 1 つ消しただけで
    /// 全行がパース失敗になり、TUI は "waiting for the first snapshot" のまま固まる。
    #[tokio::test]
    async fn a_snapshot_missing_fields_still_parses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");
        let sparse = format!(
            "{{\"schema_version\":{},\"scan_id\":7,\"app_version\":\"0.0.1\"}}\n",
            orchestrator::STATUS_SCHEMA_VERSION
        );
        let foreign = "{\"schema_version\":999,\"scan_id\":9}\n".to_string();
        let server = serve_lines(path.clone(), vec![sparse, foreign]).await;

        let mut source = SocketSource::connect(&path).await.expect("connect");
        let snapshot = source.next().await.expect("欠けた行でも読める");
        assert_eq!(snapshot.scan_id, 7);
        assert_eq!(snapshot.app_version, "0.0.1");
        assert_eq!(snapshot.counts, orchestrator::Counts::default());
        assert!(snapshot.top_exes.is_empty());
        assert!(!source.warned_schema, "版が合っているなら警告しない");

        // 版が違っていても捨てずに返す。表示はして、警告を 1 回出す。
        let other = source.next().await.expect("版違いも返す");
        assert_eq!(other.scan_id, 9);
        assert!(source.warned_schema, "版違いを警告すること");

        let _ = server.await;
    }

    /// 型まで違う行が版違いで送られてきたとき、版違いとして扱う。
    ///
    /// パース失敗を「壊れた 1 行」として黙って捨てると、原因が版違いでも
    /// 分からない。ここでは警告を出したうえで次の行へ進む。
    #[tokio::test]
    async fn an_unparsable_line_from_another_version_is_reported_as_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");
        let wrong_shape = "{\"schema_version\":999,\"counts\":\"not-an-object\"}\n".to_string();
        let server = serve_lines(path.clone(), vec![wrong_shape, line(2)]).await;

        let mut source = SocketSource::connect(&path).await.expect("connect");
        assert_eq!(
            source.next().await.expect("次の行は読める").scan_id,
            2,
            "読み取れない行は飛ばして次へ進む"
        );
        assert!(source.warned_schema, "版違いを「壊れた行」に混ぜない");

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
