#![forbid(unsafe_code)]

//! 停止シグナルで状態が保存されること。
//!
//! 回帰テスト。以前は SIGINT（Ctrl-C）しか見ていなかったので、`systemctl stop`
//! や再起動が送る SIGTERM ではシャットダウン経路に入らず、既定の
//! `system.autosave`（1 時間）ぶんの学習が丸ごと失われていた。端末から手で
//! 止めるかぎり再現しない。
//!
//! 実バイナリを起動して本物のシグナルを送る。ハンドラの取り付けは `main` の
//! 組み立てで決まるので、ライブラリ側だけを叩いても検証にならない。

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// autosave は事実上無効（既定の 1 時間）。保存が起きたなら停止経路のおかげ。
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

/// シグナルを送って終了させ、DB に記帳が残ったかを返す。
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

    // 1 tick 以上回るのを待つ。DB ファイルができるだけでは足りない
    // （マイグレーションだけで作られる）ので、時間で待つ。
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
        "SIGTERM で状態が保存されていない（exes={rows}）。サービス停止や再起動で \
         学習が失われる"
    );
}

#[test]
fn sigint_saves_state_before_exiting() {
    if Command::new("sqlite3").arg("-version").output().is_err() {
        eprintln!("skipping: sqlite3 is not available");
        return;
    }
    let rows = state_rows_after(Signal::SIGINT);
    assert!(rows > 0, "SIGINT で状態が保存されていない（exes={rows}）");
}
