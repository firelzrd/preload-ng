#![forbid(unsafe_code)]

//! 二重起動ガード。
//!
//! 状態の保存は「`state` / `exes` / `maps` / `exe_maps` / `model_state` を全部
//! DELETE してから書き直す」一括トランザクション（`repo.rs`）で、追記やマージは
//! しない。だから同じ状態 DB を使うインスタンスが二つ動くと、後から保存した
//! 側の学習結果だけで残り、もう一方が覚えた分は黙って消える。
//!
//! 以前はこれを止めるものが何も無かった（リポジトリに flock も pidfile も
//! 無い）。status ソケットは bind に失敗しても warn を出すだけで動き続けるし、
//! busy_timeout も設定されていない。ここで止める。
//!
//! # なぜ flock か
//!
//! `flock(2)` は開いたファイル記述子に紐くロックで、プロセスが死ぬ（fd が
//! 閉じる）だけで解放される。pidfile のように「死体が残る」ことが無い。
//! `LOCK_NB` を付けるのは、先客がいるときに待たずに即座に諦ませるため。
//! 待たされると、systemd の再起動が固まるようなことになる。
//!
//! 状態 DB とは**別の**ファイルに取る。DB 本体にロックを掛けると、SQLite 側の
//! ロックと混ざって何が起きたか分からなくなる。

use crate::error::Error;
use nix::fcntl::{Flock, FlockArg};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// ロックの名前。状態 DB と同じディレクトリに置く。
const LOCK_FILE_NAME: &str = "preload-ng.lock";

/// 状態 DB を単一インスタンスに限定するロック。
///
/// 生きているあいだロックを握る。`Drop` で fd が閉じれば解放されるので、
/// クラッシュしてもロックは残らない。
#[derive(Debug)]
pub struct InstanceLock {
    /// 読まれることはなく、**生きていることが仕事** のフィールド。
    /// fd が開いているあいだだけ flock が保持され、`Drop` で閉じて解放する。
    _flock: Flock<File>,
    path: PathBuf,
}

impl InstanceLock {
    /// 状態 DB に対応するロックを取り、取れなければ `Error::AlreadyRunning`。
    ///
    /// `state_path` は DB のパスそのもの。ロックは同じディレクトリの
    /// `preload-ng.lock` に置く。
    pub fn acquire(state_path: &Path) -> Result<Self, Error> {
        let path = lock_path(state_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // ここで `truncate(true)` を付けると、ロックを握る前に先手の pid を
        // 消してしまう。切り詰めるのはロックを取った後の `write_pid` だけ。
        #[allow(clippy::suspicious_open_options)]
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;
        let mut flock = match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(flock) => flock,
            Err((_, nix::errno::Errno::EWOULDBLOCK)) => {
                let holder = holder_pid(&path);
                return Err(Error::AlreadyRunning { lock: path, holder });
            }
            Err((_, err)) => return Err(Error::Io(err.into())),
        };
        // 中身は診断専用。`ps` を叩かずに「誰が握っているか」が見えるようにする。
        // 書けないからといって起動を止めはしない。
        let _ = Self::write_pid(&mut flock);
        Ok(Self {
            _flock: flock,
            path,
        })
    }

    /// ロックファイルの場所。
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write_pid(flock: &mut Flock<File>) -> std::io::Result<()> {
        flock.set_len(0)?;
        flock.write_all(format!("{}\n", std::process::id()).as_bytes())?;
        flock.flush()?;
        flock.sync_all()
    }
}

/// 状態 DB のパスからロックファイルのパスを組み立てる。
pub fn lock_path(state_path: &Path) -> PathBuf {
    state_path.with_file_name(LOCK_FILE_NAME)
}

/// ロックファイルに書いてあった pid。読めなければ "pid unknown"。
fn holder_pid(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => match text.trim().parse::<u32>() {
            Ok(pid) => format!("pid {pid}"),
            Err(_) => "pid unknown".to_string(),
        },
        Err(_) => "pid unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_instance_on_the_same_state_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.db");

        let first = InstanceLock::acquire(&state).expect("the first instance gets the lock");
        assert!(
            lock_path(&state).exists(),
            "the lock file is left behind for inspection"
        );

        let err = InstanceLock::acquire(&state).expect_err("a second one must be refused");
        let text = err.to_string();
        assert!(matches!(err, Error::AlreadyRunning { .. }), "got {err:?}");
        assert!(text.contains("another preload-ng instance"), "{text}");
        assert!(text.contains("state database"), "{text}");
        assert!(
            text.contains(&format!("pid {}", std::process::id())),
            "先手の pid が書いてある: {text}"
        );

        // 握っているほうが死ぬと、次は通る。死体として残らないこと。
        drop(first);
        let again = InstanceLock::acquire(&state).expect("the lock is released on drop");
        assert_eq!(again.path(), lock_path(&state));
    }

    #[test]
    fn different_states_do_not_block_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let _a = InstanceLock::acquire(&dir.path().join("one/state.db")).unwrap();
        let _b = InstanceLock::acquire(&dir.path().join("two/state.db")).unwrap();
    }

    #[test]
    fn the_lock_path_sits_next_to_the_state() {
        assert_eq!(
            lock_path(Path::new("/var/lib/preload-ng/state.db")),
            PathBuf::from("/var/lib/preload-ng/preload-ng.lock")
        );
    }
}
