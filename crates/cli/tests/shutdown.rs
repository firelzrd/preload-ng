#![forbid(unsafe_code)]

//! A stop signal saves the state.
//!
//! Regression test. Only SIGINT (Ctrl-C) used to be watched, so the SIGTERM sent by
//! `systemctl stop` and reboots did not enter the shutdown path, and the default
//! `system.autosave` (1 hour) worth of learning was lost entirely. It does not reproduce
//! as long as the daemon is stopped by hand from a terminal.
//!
//! Starts the real binary and sends real signals. Installing the handlers is decided by
//! how `main` is assembled, so poking only the library side would not verify it.

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Autosave is effectively off (the default 1 hour). If a save happened, it is thanks to the stop
/// path.
const CONFIG: &str = "\
[model]
cycle = 1

[system]
doscan = true
fanotify = false
status_socket = false

[persistence]
save_on_shutdown = true
";

/// Sends the signal to make it exit, and returns whether records remained in the DB.
fn state_rows_after(signal: Signal) -> i64 {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("config.toml");
    let db = dir.path().join("state.db");
    std::fs::write(&config, CONFIG).expect("write config");

    let mut child = Command::new(env!("CARGO_BIN_EXE_cli"))
        .arg("-c")
        .arg(&config)
        .arg("-s")
        .arg(&db)
        .arg("--no-prefetch")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let pid = Pid::from_raw(child.id() as i32);

    // Wait for at least 1 tick. The DB file existing is not enough
    // (migrations alone create it), so wait on time.
    std::thread::sleep(Duration::from_secs(3));

    kill(pid, signal).expect("signal the daemon");

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait().expect("wait") {
            Some(_) => break,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("daemon did not exit after {signal:?}");
            }
        }
    }

    let output = Command::new("sqlite3")
        .arg(&db)
        .arg("SELECT count(*) FROM exes;")
        .output()
        .expect("run sqlite3");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

#[test]
fn sigterm_saves_state_before_exiting() {
    if Command::new("sqlite3").arg("-version").output().is_err() {
        eprintln!("skipping: sqlite3 is not available");
        return;
    }
    let rows = state_rows_after(Signal::SIGTERM);
    assert!(
        rows > 0,
        "SIGTERM did not save the state (exes={rows}). Stopping or restarting the service \
         loses the learning"
    );
}

#[test]
fn sigint_saves_state_before_exiting() {
    if Command::new("sqlite3").arg("-version").output().is_err() {
        eprintln!("skipping: sqlite3 is not available");
        return;
    }
    let rows = state_rows_after(Signal::SIGINT);
    assert!(rows > 0, "SIGINT did not save the state (exes={rows})");
}
