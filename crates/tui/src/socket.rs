//! [`StatusSource`] that reads the state from the running daemon's status socket.
//!
//! What feeds `preload-ng top`. The protocol is NDJSON (one snapshot per line).

use crate::source::{ControlHandle, StatusSource};
use orchestrator::StatusSnapshot;
use std::io;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::net::UnixStream;
use tracing::warn;

/// Cap on one line. A safeguard so that a broken peer cannot make it read forever and exhaust
/// memory.
///
/// A snapshot contains the top 32 exe paths, so it fits in a few tens of KiB.
/// 1 MiB leaves ample headroom.
const MAX_LINE_BYTES: u64 = 1024 * 1024;

pub struct SocketSource {
    lines: Lines<BufReader<tokio::io::Take<UnixStream>>>,
    path: PathBuf,
    warned_schema: bool,
}

impl SocketSource {
    /// Connects to the socket.
    ///
    /// The reason for failure (does not exist / no permission) is passed on to the user as is
    /// by the caller. "Cannot connect" alone does not say whether the daemon is not running
    /// or permission is missing.
    pub async fn connect(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let stream = UnixStream::connect(&path).await?;
        Ok(Self {
            lines: BufReader::new(tokio::io::AsyncReadExt::take(stream, MAX_LINE_BYTES)).lines(),
            path,
            warned_schema: false,
        })
    }

    /// Warns about a version mismatch only once.
    ///
    /// A mismatch is not swallowed. If some fields are shown filled with defaults, old values
    /// get misread as the current state. Doing it on every line floods the log, so only once
    /// (the screen shows it all the time).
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

    /// The explanation shown to the user when the connection failed.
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
                // Disconnected. The daemon exited, or the connection was cut because writes got
                // stuck.
                Ok(None) => return None,
                Err(err) => {
                    warn!(?err, "status socket read failed");
                    return None;
                }
            };

            if line.is_empty() {
                continue;
            }

            // Check the version first.
            //
            // `StatusSnapshot` has `#[serde(default)]`, so losing a few fields does not break
            // parsing. Lines where a type itself changed still fail, though. Discarding those
            // as "one broken line" leaves the TUI stuck waiting for the first line (the screen
            // only shows "waiting for the first snapshot").
            // If the version differs, show it in a way that makes the mismatch clear.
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
                    if let Some(daemon) = reported_version
                        && daemon != orchestrator::STATUS_SCHEMA_VERSION
                    {
                        self.warn_on_schema_mismatch(daemon);
                        continue;
                    }
                    // One broken line is no reason to close the whole connection. Wait for the next
                    // line.
                    warn!(?err, "failed to parse status snapshot; skipping line");
                    continue;
                }
            }
        }
    }

    fn control(&self) -> Option<&ControlHandle> {
        // Over the socket it is read-only. There is no path for writing back, so it must
        // not look controllable.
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
        assert!(source.next().await.is_none(), "ends when the writer closes");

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
            "one broken line does not close the whole connection"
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
            "there is no path for sending commands, so it must not look as if they can be sent"
        );
        assert_eq!(source.describe(), path.display().to_string());

        let _ = server.await;
    }

    /// A line that lacks fields the peer does not know about can still be read.
    ///
    /// Without `#[serde(default)]` on `StatusSnapshot`, removing a single field makes every
    /// line fail to parse, and the TUI stays stuck at "waiting for the first snapshot".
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
        let snapshot = source
            .next()
            .await
            .expect("a line with missing fields can still be read");
        assert_eq!(snapshot.scan_id, 7);
        assert_eq!(snapshot.app_version, "0.0.1");
        assert_eq!(snapshot.counts, orchestrator::Counts::default());
        assert!(snapshot.top_exes.is_empty());
        assert!(!source.warned_schema, "no warning when the version matches");

        // Even with a different version, return it rather than discard it. Show it, and warn once.
        let other = source
            .next()
            .await
            .expect("a version mismatch is returned too");
        assert_eq!(other.scan_id, 9);
        assert!(source.warned_schema, "warns about the version mismatch");

        let _ = server.await;
    }

    /// A line from a different version whose types differ too is treated as a version mismatch.
    ///
    /// Silently discarding a parse failure as "one broken line" hides the cause even when it is
    /// a version mismatch. Here it warns and then moves on to the next line.
    #[tokio::test]
    async fn an_unparsable_line_from_another_version_is_reported_as_a_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");
        let wrong_shape = "{\"schema_version\":999,\"counts\":\"not-an-object\"}\n".to_string();
        let server = serve_lines(path.clone(), vec![wrong_shape, line(2)]).await;

        let mut source = SocketSource::connect(&path).await.expect("connect");
        assert_eq!(
            source
                .next()
                .await
                .expect("the next line can be read")
                .scan_id,
            2,
            "an unreadable line is skipped and it moves on"
        );
        assert!(
            source.warned_schema,
            "a version mismatch is not lumped in with \"broken lines\""
        );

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
            "\"cannot connect\" alone does not tell the cause: {message}"
        );
    }
}
