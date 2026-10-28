#![forbid(unsafe_code)]

//! Guard against running twice.
//!
//! Saving the state is a single transaction that "DELETEs all of `state` / `exes` / `maps` /
//! `exe_maps` / `model_state` and then writes them back" (`repo.rs`); it does not append or
//! merge. So if two instances run against the same state DB, only the learned state of
//! whichever saved last survives, and what the other one learned silently disappears.
//!
//! Nothing used to stop this (the repository has neither flock nor a pidfile). The status
//! socket only logs a warning and keeps running if bind fails, and busy_timeout is not set
//! either. This is where it is stopped.
//!
//! # Why flock
//!
//! `flock(2)` is a lock tied to an open file descriptor, and it is released just by the
//! process dying (the fd closing). Unlike a pidfile, nothing "dead is left behind".
//! `LOCK_NB` is used so that, when an earlier instance holds the lock, the newcomer gives up
//! immediately instead of waiting. Being made to wait leads to things like a systemd restart
//! hanging.
//!
//! The lock is taken on a file **separate** from the state DB. Locking the DB itself would
//! get mixed up with SQLite's own locking, and it would be impossible to tell what happened.

use crate::error::Error;
use nix::fcntl::{Flock, FlockArg};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Name of the lock. It is placed in the same directory as the state DB.
const LOCK_FILE_NAME: &str = "preload-ng.lock";

/// A lock that restricts the state DB to a single instance.
///
/// Holds the lock while alive. It is released when `Drop` closes the fd, so the lock is not
/// left behind even after a crash.
#[derive(Debug)]
pub struct InstanceLock {
    /// Never read; a field whose **job is to be alive**.
    /// The flock is held only while the fd is open, and `Drop` closes and releases it.
    _flock: Flock<File>,
    path: PathBuf,
}

impl InstanceLock {
    /// Take the lock for the state DB, or `Error::AlreadyRunning` if it cannot be taken.
    ///
    /// `state_path` is the path of the DB itself. The lock goes in `preload-ng.lock` in the
    /// same directory.
    pub fn acquire(state_path: &Path) -> Result<Self, Error> {
        let path = lock_path(state_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Adding `truncate(true)` here would erase the earlier holder's pid before the lock
        // is held. Only `write_pid`, after the lock is taken, truncates.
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
        // The contents are for diagnostics only, so "who holds it" is visible without
        // running `ps`. Failing to write does not stop startup.
        let _ = Self::write_pid(&mut flock);
        Ok(Self {
            _flock: flock,
            path,
        })
    }

    /// Location of the lock file.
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

/// Build the lock file path from the state DB path.
pub fn lock_path(state_path: &Path) -> PathBuf {
    state_path.with_file_name(LOCK_FILE_NAME)
}

/// The pid written in the lock file. "pid unknown" if it cannot be read.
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
            "the earlier holder's pid is written: {text}"
        );

        // Once the holder dies, the next one gets through. It must not remain as a dead lock.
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
