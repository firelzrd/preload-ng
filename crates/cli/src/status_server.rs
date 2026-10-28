//! Publishes the running daemon's state over a Unix socket.
//!
//! This lets `preload-ng top` connect from another process and show the same TUI.
//! Without it, the state of a daemon running under systemd is not visible from outside at all.
//!
//! The protocol is NDJSON: for each connection one task subscribes to the `watch` and, on
//! every update, writes a [`StatusSnapshot`] as one line of JSON. The reader only has to split
//! on lines and parse, with no framing convention needed.

use orchestrator::StatusSnapshot;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Decides the socket path.
///
/// `/run/preload-ng/status.sock` for root, otherwise
/// `$XDG_RUNTIME_DIR/preload-ng/status.sock`. If neither is available it returns `None`,
/// and the caller keeps running without a socket (the state is just not visible; the
/// daemon's actual job is not affected).
pub fn default_socket_path() -> Option<PathBuf> {
    let base = if is_root() {
        PathBuf::from("/run")
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())?
    };
    Some(base.join("preload-ng").join("status.sock"))
}

fn is_root() -> bool {
    // `nix::unistd::geteuid` is already a cli dependency, so avoid calling libc directly.
    nix::unistd::geteuid().is_root()
}

/// Opens the socket and starts listening.
///
/// The returned task keeps running until it is cancelled.
pub async fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        ensure_socket_dir(dir)?;
    }

    clear_stale_socket(path).await?;

    let listener = UnixListener::bind(path)?;
    // Set after bind, because the file does not exist before bind.
    let egid = nix::unistd::getegid();
    let mode = socket_mode(nix::unistd::geteuid(), egid);
    if mode & 0o060 != 0 {
        // The group a file gets can be the directory's (setgid), so name it.
        std::os::unix::fs::chown(path, None, Some(egid.as_raw()))?;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

/// The socket's mode: 0600, or 0660 for a root daemon whose group was set to something else.
///
/// The snapshot lists the paths of running executables, so it is never world-readable. A
/// root process runs with group root unless it was told otherwise, and the only way it is
/// told otherwise is on purpose: `Group=preload-ng` in the shipped unit, which exists so
/// that members of that group can run `preload-ng top`. That intent is honoured here, at
/// bind time. It used to be left to an `ExecStartPost` in the unit, which gave up after
/// 5 seconds while loading the state database delays the bind by 15, so the socket stayed
/// 0600 and `top` was refused to the group it was meant for.
///
/// A daemon run as an ordinary user keeps 0600: its group is often shared (`users`), and
/// nobody asked for it to be opened.
fn socket_mode(euid: nix::unistd::Uid, egid: nix::unistd::Gid) -> u32 {
    if euid.is_root() && egid.as_raw() != 0 {
        0o660
    } else {
        0o600
    }
}

/// Prepares the directory that holds the socket.
///
/// **Never changes the permissions of an existing directory.**
///
/// This used to run `chmod 0700` unconditionally after `create_dir_all`. The socket
/// path can be set freely with `--status-socket`, and `parent()` can then be an existing
/// shared directory. Passing `--status-socket /tmp/x.sock` to a daemon running as root
/// ran `chmod 700 /tmp` and broke the whole system. It actually happened on this
/// development machine (`/tmp` became `drwx------`, and both the X11 sockets and the
/// systemd user units stopped working).
///
/// It now follows the rule that permissions may be set **only on directories it created**.
/// Existing ones are left alone. Keeping the state from other users is the job of the
/// socket's own 0600 (the directory's 0700 is defence in depth, not a barrier on its own).
///
/// `create_dir` is used instead of `create_dir_all` so that a misspelled path does not
/// conjure up a directory hierarchy. The default paths (`/run/preload-ng`,
/// `$XDG_RUNTIME_DIR/preload-ng`) all have a parent that already exists.
fn ensure_socket_dir(dir: &Path) -> io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => {
            // It was created here, so setting it is safe. The mode of `mkdir(2)` is
            // reduced by the umask, so set it again explicitly after creating.
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        }
        // Already exists. Its permissions must not be touched here.
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// Cleans up a leftover socket file.
///
/// If the previous run ended abnormally, only the file remains and `bind` fails with
/// `EADDRINUSE`. But another daemon may really be running, so it must not be removed
/// unconditionally. Try to connect; if that succeeds, it is alive and this is an error.
async fn clear_stale_socket(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }

    match UnixStream::connect(path).await {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "another preload-ng is already listening on {}",
                path.display()
            ),
        )),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
            // A leftover nobody is listening on. Remove it and move on.
            debug!(path = %path.display(), "removing stale status socket");
            std::fs::remove_file(path)?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Accepts connections and keeps streaming snapshots to each one.
pub async fn serve(
    listener: UnixListener,
    rx: watch::Receiver<StatusSnapshot>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let rx = rx.clone();
                        let cancel = cancel.clone();
                        tokio::spawn(async move {
                            if let Err(err) = push_snapshots(stream, rx, cancel).await {
                                debug!(?err, "status client disconnected");
                            }
                        });
                    }
                    Err(err) => {
                        // Tearing down the listener on an accept failure would make the state
                        // invisible for good after a transient EMFILE. Log it and wait for the next
                        // connection.
                        warn!(?err, "failed to accept status connection");
                    }
                }
            }
        }
    }
    debug!("status socket server stopped");
}

async fn push_snapshots(
    mut stream: UnixStream,
    mut rx: watch::Receiver<StatusSnapshot>,
    cancel: CancellationToken,
) -> io::Result<()> {
    // Send the current value once right after connecting, so the screen is not blank
    // until the next tick (20 seconds by default).
    //
    // The guard returned by `borrow_and_update` is not `Send`, so it must not be held across an
    // await. Clone once, then drop the guard.
    let initial = rx.borrow_and_update().clone();
    write_snapshot(&mut stream, &initial).await?;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            changed = rx.changed() => {
                if changed.is_err() {
                    // The engine has finished.
                    return Ok(());
                }
                let snapshot = rx.borrow_and_update().clone();
                write_snapshot(&mut stream, &snapshot).await?;
            }
        }
    }
}

async fn write_snapshot(stream: &mut UnixStream, snapshot: &StatusSnapshot) -> io::Result<()> {
    let mut line = serde_json::to_vec(snapshot)?;
    line.push(b'\n');
    // A client whose writes are stuck errors out here, and the caller closes the
    // connection. Buffering on and on for a slow reader would grow the daemon's memory
    // without bound.
    stream.write_all(&line).await?;
    stream.flush().await
}

/// Opens the socket and starts the listening task. Failure is not fatal.
pub async fn spawn(
    path: PathBuf,
    rx: watch::Receiver<StatusSnapshot>,
    cancel: CancellationToken,
) -> Option<tokio::task::JoinHandle<()>> {
    match bind(&path).await {
        Ok(listener) => {
            info!(path = %path.display(), "status socket listening");
            Some(tokio::spawn(serve(listener, rx, cancel)))
        }
        Err(err) => {
            // The state is just not visible; prefetch still works. Startup itself is not stopped.
            warn!(?err, path = %path.display(), "status socket unavailable");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn snapshot(scan_id: u64) -> StatusSnapshot {
        StatusSnapshot {
            scan_id,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn client_receives_current_value_then_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("status.sock");

        let (tx, rx) = watch::channel(snapshot(1));
        let cancel = CancellationToken::new();
        let listener = bind(&path).await.expect("bind");
        let server = tokio::spawn(serve(listener, rx, cancel.clone()));

        let stream = UnixStream::connect(&path).await.expect("connect");
        let mut lines = BufReader::new(stream).lines();

        // The current value arrives right after connecting, so there is no blank until the next
        // update.
        let first = lines.next_line().await.unwrap().expect("first line");
        let first: StatusSnapshot = serde_json::from_str(&first).expect("parse");
        assert_eq!(first.scan_id, 1);

        tx.send(snapshot(2)).unwrap();
        let second = lines.next_line().await.unwrap().expect("second line");
        let second: StatusSnapshot = serde_json::from_str(&second).expect("parse");
        assert_eq!(second.scan_id, 2);

        cancel.cancel();
        let _ = server.await;
    }

    #[tokio::test]
    async fn binding_never_changes_an_existing_directory() {
        // Regression test. The parent directory used to be set to 0700 unconditionally, so
        // giving `--status-socket /tmp/x.sock` as root ran `chmod 700 /tmp` and broke the
        // whole system. Prepare a 1777 directory that mimics a shared one and check that it
        // is unchanged after bind.
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();

        let before = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o7777;
        assert_eq!(before, 0o1777, "precondition");

        let _listener = bind(&shared.join("status.sock")).await.expect("bind");

        let after = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            after, 0o1777,
            "the permissions of an existing directory must not change (they became {after:o})"
        );
    }

    #[tokio::test]
    async fn a_directory_we_create_is_private() {
        // A directory it created itself may be set to 0700.
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("preload-ng");

        let _listener = bind(&ours.join("status.sock")).await.expect("bind");

        let mode = std::fs::metadata(&ours).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "a created directory is 0700");
    }

    #[tokio::test]
    async fn a_missing_grandparent_is_an_error_not_a_created_tree() {
        // A misspelled path must not conjure up a hierarchy.
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("no").join("such").join("place");

        let err = match bind(&deep.join("status.sock")).await {
            Err(err) => err,
            Ok(_) => panic!("must not succeed for a path whose parent is missing"),
        };
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        assert!(!dir.path().join("no").exists(), "no hierarchy was created");
    }

    #[tokio::test]
    async fn socket_and_directory_are_not_world_readable() {
        // The state includes the list of paths of running processes.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run").join("status.sock");

        let _listener = bind(&path).await.expect("bind");

        let sock_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(sock_mode, 0o600, "socket mode {sock_mode:o}");

        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "dir mode {dir_mode:o}");
    }

    /// Only a root daemon given another group opens the socket to that group.
    #[test]
    fn the_group_may_read_only_when_a_root_daemon_was_given_one() {
        use nix::unistd::{Gid, Uid};
        assert_eq!(
            socket_mode(Uid::from_raw(0), Gid::from_raw(0)),
            0o600,
            "root:root"
        );
        assert_eq!(
            socket_mode(Uid::from_raw(0), Gid::from_raw(963)),
            0o660,
            "Group="
        );
        assert_eq!(
            socket_mode(Uid::from_raw(1000), Gid::from_raw(1000)),
            0o600,
            "a user"
        );
        assert_eq!(
            socket_mode(Uid::from_raw(1000), Gid::from_raw(100)),
            0o600,
            "users"
        );
    }

    #[tokio::test]
    async fn stale_socket_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");

        // Create a socket file nobody listens on, as a leftover.
        {
            let listener = UnixListener::bind(&path).expect("first bind");
            drop(listener);
        }
        assert!(path.exists(), "the test assumes the leftover is there");

        // Nobody is listening, so it can be removed and bound again.
        let _listener = bind(&path).await.expect("rebind over stale socket");
    }

    #[tokio::test]
    async fn live_socket_is_reported_as_already_running() {
        // Mistaking a second instance for a leftover and removing it would steal the running
        // daemon's socket.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");

        let _first = bind(&path).await.expect("first bind");
        let err = bind(&path).await.expect_err("second bind must fail");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse, "{err}");
    }

    #[tokio::test]
    async fn server_survives_a_client_disconnecting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");

        let (tx, rx) = watch::channel(snapshot(1));
        let cancel = CancellationToken::new();
        let listener = bind(&path).await.expect("bind");
        let server = tokio::spawn(serve(listener, rx, cancel.clone()));

        // The first client disconnects immediately.
        let first = UnixStream::connect(&path).await.expect("connect");
        drop(first);
        tx.send(snapshot(2)).unwrap();

        // The second one connects without trouble.
        let stream = UnixStream::connect(&path).await.expect("reconnect");
        let mut lines = BufReader::new(stream).lines();
        let line = lines.next_line().await.unwrap().expect("line");
        let snap: StatusSnapshot = serde_json::from_str(&line).expect("parse");
        assert_eq!(snap.scan_id, 2);

        cancel.cancel();
        let _ = server.await;
    }
}
