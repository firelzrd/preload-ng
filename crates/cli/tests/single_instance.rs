#![forbid(unsafe_code)]

//! 二重起動ガードの実証。
//!
//! 状態の保存は「全部 DELETE してから書き直す」一括トランザクションなので、同じ
//! 状態 DB を二つのインスタンスに書かせると、後から保存した側の学習結果だけが
//! 残る。後から起動したほうを明確なエラーで止め、しかも先手が死ぬと次は通ること
//! （ロックが死体として残らないこと）をここで確かめる。
//!
//! `--no-persist` と `--once` は状態を書かないのでロックしない。それは
//! `shutdown.rs` / `signals.rs` のほうが通ることで分かる。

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
    // 起動してロックを握るまで待つ。
    sleep(Duration::from_millis(800));

    let second = spawn_daemon(&config_path)?;
    let output = wait_for_exit(second, Duration::from_secs(10))?;
    let text = text_of(&output);

    assert!(
        !output.status.success(),
        "二つ目は失敗して終わること: {text}"
    );
    assert!(
        text.contains("another preload-ng instance"),
        "理由が明示されること: {text}"
    );
    assert!(
        text.contains("state database"),
        "なぜ駄目なのかを書くこと: {text}"
    );

    // 先手を畳む。SIGINT で通常終了（終了時保存）させる。
    let pid = Pid::from_raw(first.id() as i32);
    kill(pid, Signal::SIGINT).ok();
    let first_output = wait_for_exit(first, Duration::from_secs(10))?;
    assert!(
        first_output.status.success(),
        "先手は正常終了: {}",
        text_of(&first_output)
    );

    // ロックは死体として残らない。次は通る。
    let mut third = spawn_daemon(&config_path)?;
    sleep(Duration::from_millis(800));
    assert!(
        third
            .try_wait()
            .map(|status| status.is_none())
            .unwrap_or(true),
        "三つ目は起動したままのはず"
    );
    kill(Pid::from_raw(third.id() as i32), Signal::SIGINT).ok();
    let third_output = wait_for_exit(third, Duration::from_secs(10))?;
    let text = text_of(&third_output);
    assert!(
        third_output.status.success(),
        "先手が消えれば起動できる: {text}"
    );
    assert!(
        !text.contains("another preload-ng instance"),
        "もう先手はいない: {text}"
    );

    Ok(())
}

#[test]
fn no_persist_does_not_take_the_lock() -> io::Result<()> {
    // ベンチやテストが本体のデーモンと同じ状態を読めること。状態を書かないなら
    // 二重起動を止める理由はない。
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
        "--no-persist --once は本体が動いていても通る: {text}"
    );

    kill(Pid::from_raw(first.id() as i32), Signal::SIGINT).ok();
    wait_for_exit(first, Duration::from_secs(10))?;
    Ok(())
}
