#![forbid(unsafe_code)]

//! Demonstrates the single-instance guard.
//!
//! Saving the state is one transaction that "DELETEs everything, then rewrites", so if
//! two instances write the same state DB, only the learning of the one that saved last
//! survives. This checks that the later instance is stopped with a clear error, and that
//! once the first one dies the next one gets through (the lock is not left behind as a corpse).
//!
//! `--no-persist` and `--once` do not write the state, so they do not lock. That is shown
//! by `shutdown.rs` / `signals.rs` passing.

#![cfg(unix)]

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn write_config(path: &Path, state_path: &Path) -> io::Result<()> {
    fs::write(
        path,
        format!(
            "[model]\ncycle = 1\nminsize = 0\n\n[system]\n\
doscan = false\n\
dopredict = false\n\
status_socket = false\n\
autosave = 3600\n\n[persistence]\n\
state_path = \"{}\"\n\
save_on_shutdown = true\n",
            state_path.display()
        ),
    )
}

fn spawn_daemon(config: &Path) -> io::Result<Child> {
    Command::new(env!("CARGO_BIN_EXE_cli"))
        .arg("--config")
        .arg(config)
        .arg("-v")
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

fn wait_for_exit(mut child: Child, budget: Duration) -> io::Result<Output> {
    let start = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if start.elapsed() > budget {
            let _ = child.kill();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the daemon did not exit in time",
            ));
        }
        sleep(Duration::from_millis(50));
    }
    child.wait_with_output()
}

fn text_of(output: &Output) -> String {
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text
}

#[test]
fn a_second_instance_on_the_same_state_is_refused() -> io::Result<()> {
    let dir = tempdir()?;
    let config_path = dir.path().join("config.toml");
    let state_path = dir.path().join("state.db");
    write_config(&config_path, &state_path)?;

    let first = spawn_daemon(&config_path)?;
    // Wait until it starts and holds the lock.
    sleep(Duration::from_millis(800));

    let second = spawn_daemon(&config_path)?;
    let output = wait_for_exit(second, Duration::from_secs(10))?;
    let text = text_of(&output);

    assert!(
        !output.status.success(),
        "the second one fails and exits: {text}"
    );
    assert!(
        text.contains("another preload-ng instance"),
        "the reason is stated: {text}"
    );
    assert!(
        text.contains("state database"),
        "it says why this is not allowed: {text}"
    );

    // Shut down the first one. SIGINT makes it exit normally (with the save on exit).
    let pid = Pid::from_raw(first.id() as i32);
    kill(pid, Signal::SIGINT).ok();
    let first_output = wait_for_exit(first, Duration::from_secs(10))?;
    assert!(
        first_output.status.success(),
        "the first one exits cleanly: {}",
        text_of(&first_output)
    );

    // The lock is not left behind as a corpse. The next one gets through.
    let mut third = spawn_daemon(&config_path)?;
    sleep(Duration::from_millis(800));
    assert!(
        third
            .try_wait()
            .map(|status| status.is_none())
            .unwrap_or(true),
        "the third one should still be running"
    );
    kill(Pid::from_raw(third.id() as i32), Signal::SIGINT).ok();
    let third_output = wait_for_exit(third, Duration::from_secs(10))?;
    let text = text_of(&third_output);
    assert!(
        third_output.status.success(),
        "once the first one is gone, it can start: {text}"
    );
    assert!(
        !text.contains("another preload-ng instance"),
        "the first one is no longer there: {text}"
    );

    Ok(())
}

#[test]
fn no_persist_does_not_take_the_lock() -> io::Result<()> {
    // Benchmarks and tests can read the same state as the main daemon. If they do not
    // write the state, there is no reason to stop a second instance.
    let dir = tempdir()?;
    let config_path = dir.path().join("config.toml");
    let state_path = dir.path().join("state.db");
    write_config(&config_path, &state_path)?;

    let first = spawn_daemon(&config_path)?;
    sleep(Duration::from_millis(800));

    let second = Command::new(env!("CARGO_BIN_EXE_cli"))
        .arg("--config")
        .arg(&config_path)
        .arg("--no-persist")
        .arg("--once")
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let output = wait_for_exit(second, Duration::from_secs(20))?;
    let text = text_of(&output);
    assert!(
        output.status.success(),
        "--no-persist --once gets through even while the main daemon runs: {text}"
    );

    kill(Pid::from_raw(first.id() as i32), Signal::SIGINT).ok();
    wait_for_exit(first, Duration::from_secs(10))?;
    Ok(())
}
