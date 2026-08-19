//! 稼働中デーモンの状態を Unix ソケットで公開する。
//!
//! `preload-ng top` が別プロセスから接続して同じ TUI を出せるようにするためのもの。
//! systemd 配下で動いているデーモンの状態は、これがないと外から一切見えない。
//!
//! プロトコルは NDJSON: 接続ごとに 1 タスクが `watch` を購読し、更新のたびに
//! [`StatusSnapshot`] を 1 行の JSON として書く。読み手は行単位で切って
//! パースするだけでよく、フレーミングの取り決めが要らない。

use orchestrator::StatusSnapshot;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// ソケットのパスを決める。
///
/// root なら `/run/preload-ng/status.sock`、それ以外は
/// `$XDG_RUNTIME_DIR/preload-ng/status.sock`。どちらも取れなければ `None` を返し、
/// 呼び出し側はソケットなしで運転を続ける（状態が見えないだけで、デーモンの
/// 本来の仕事には影響しない）。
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
    // `nix::unistd::geteuid` は cli の依存に入っているので、libc の直呼びは避ける。
    nix::unistd::geteuid().is_root()
}

/// ソケットを開いて待ち受けを開始する。
///
/// 戻り値のタスクはキャンセルされるまで走り続ける。
pub async fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        ensure_socket_dir(dir)?;
    }

    clear_stale_socket(path).await?;

    let listener = UnixListener::bind(path)?;
    // bind の後に設定する。bind 前にファイルは存在しないため。
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// ソケットを置くディレクトリを用意する。
///
/// **既存ディレクトリの権限は決して変更しない。**
///
/// 以前ここは `create_dir_all` のあと無条件に `chmod 0700` していた。ソケットの
/// パスは `--status-socket` で任意に指定でき、`parent()` はそのまま既存の共有
/// ディレクトリになりうる。root で動くデーモンに `--status-socket /tmp/x.sock` を
/// 渡すと `chmod 700 /tmp` が実行され、システム全体が壊れる。実際にこの開発機で
/// 起こした（`/tmp` が `drwx------` になり、X11 のソケットも systemd のユーザ単位も
/// 動かなくなった）。
///
/// 権限を決めてよいのは**自分が作ったディレクトリだけ**という原則に直した。
/// 既存のものは触らない。状態を他人に読ませない役目は、ソケット自体の 0600 が
/// 果たす（ディレクトリの 0700 は多層防御であって、単独の防壁ではない）。
///
/// `create_dir_all` ではなく `create_dir` を使うのは、綴りを誤ったパスを渡された
/// ときにディレクトリ階層を勝手に作り上げないため。既定のパス（`/run/preload-ng`、
/// `$XDG_RUNTIME_DIR/preload-ng`）はいずれも親が既に存在する。
fn ensure_socket_dir(dir: &Path) -> io::Result<()> {
    match std::fs::create_dir(dir) {
        Ok(()) => {
            // 自分で作ったものなので安全に設定できる。`mkdir(2)` のモードは
            // umask で削られるため、作成後に明示的に設定し直す。
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        }
        // 既にある。ここで権限を触ってはいけない。
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// 残骸のソケットファイルを片付ける。
///
/// 前回が異常終了するとファイルだけが残り、`bind` が `EADDRINUSE` になる。ただし
/// 本当に別のデーモンが動いている場合もあるので、無条件に消してはいけない。
/// 接続を試して、繋がるなら生きていると判断してエラーにする。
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
            // 誰も listen していない残骸。消して先へ進む。
            debug!(path = %path.display(), "removing stale status socket");
            std::fs::remove_file(path)?;
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// 接続を受け付け、各接続へスナップショットを流し続ける。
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
                        // accept の失敗で待ち受けごと畳むと、一過性の EMFILE で
                        // 状態が永久に見えなくなる。記録して次の接続を待つ。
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
    // 接続直後に現在値を 1 度送る。次の tick まで（既定 20 秒）空白の画面を
    // 見せないため。
    //
    // `borrow_and_update` が返すガードは `Send` ではないので、await をまたがせない。
    // 一度クローンしてからガードを落とす。
    let initial = rx.borrow_and_update().clone();
    write_snapshot(&mut stream, &initial).await?;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            changed = rx.changed() => {
                if changed.is_err() {
                    // エンジンが終了した。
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
    // 書き込みが詰まったクライアントはここでエラーになり、呼び出し側が接続を
    // 畳む。遅い読み手のためにバッファを溜め続けると、デーモン側のメモリが
    // 際限なく増える。
    stream.write_all(&line).await?;
    stream.flush().await
}

/// ソケットを開いて待ち受けタスクを起動する。失敗しても致命的ではない。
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
            // 状態が見えないだけで prefetch は動く。起動そのものは止めない。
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

        // 接続直後に現在値が来る。次の更新まで空白にしないため。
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
        // 回帰テスト。以前は親ディレクトリを無条件に 0700 にしていたため、
        // `--status-socket /tmp/x.sock` を root で指定すると `chmod 700 /tmp` に
        // なり、システム全体が壊れた。共有ディレクトリを模した 1777 を用意し、
        // bind 後も変わらないことを確かめる。
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();

        let before = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o7777;
        assert_eq!(before, 0o1777, "前提の確認");

        let _listener = bind(&shared.join("status.sock")).await.expect("bind");

        let after = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            after, 0o1777,
            "既存ディレクトリの権限を変えてはいけない（{after:o} になった）"
        );
    }

    #[tokio::test]
    async fn a_directory_we_create_is_private() {
        // 自分で作ったものには 0700 を設定してよい。
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("preload-ng");

        let _listener = bind(&ours.join("status.sock")).await.expect("bind");

        let mode = std::fs::metadata(&ours).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "作成したディレクトリは 0700");
    }

    #[tokio::test]
    async fn a_missing_grandparent_is_an_error_not_a_created_tree() {
        // 綴りを誤ったパスを渡されたときに階層を勝手に作らない。
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("no").join("such").join("place");

        let err = match bind(&deep.join("status.sock")).await {
            Err(err) => err,
            Ok(_) => panic!("親が無いパスで成功してはいけない"),
        };
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        assert!(!dir.path().join("no").exists(), "階層を作っていないこと");
    }

    #[tokio::test]
    async fn socket_and_directory_are_not_world_readable() {
        // 状態には実行中プロセスのパス一覧が含まれる。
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

    #[tokio::test]
    async fn stale_socket_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("status.sock");

        // listen していないソケットファイルを残骸として作る。
        {
            let listener = UnixListener::bind(&path).expect("first bind");
            drop(listener);
        }
        assert!(path.exists(), "残骸が残っている前提のテスト");

        // 誰も listen していないので、消して bind し直せる。
        let _listener = bind(&path).await.expect("rebind over stale socket");
    }

    #[tokio::test]
    async fn live_socket_is_reported_as_already_running() {
        // 二重起動を残骸と誤認して消すと、動いているデーモンの口を奪う。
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

        // 1 人目が即座に切断。
        let first = UnixStream::connect(&path).await.expect("connect");
        drop(first);
        tx.send(snapshot(2)).unwrap();

        // 2 人目は問題なく繋がる。
        let stream = UnixStream::connect(&path).await.expect("reconnect");
        let mut lines = BufReader::new(stream).lines();
        let line = lines.next_line().await.unwrap().expect("line");
        let snap: StatusSnapshot = serde_json::from_str(&line).expect("parse");
        assert_eq!(snap.scan_id, 2);

        cancel.cancel();
        let _ = server.await;
    }
}
