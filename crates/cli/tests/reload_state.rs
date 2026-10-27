#![forbid(unsafe_code)]

//! SIGHUP で学習が消える回帰テスト（実バイナリ・実 DB・本物のシグナル）。
//!
//! `orchestrator` 側にも同じバグのテストがあるが、あれはライブラリの内側から
//! `ControlEvent::Reload` を直接送っている。こっちは実バイナリを起動して本物の
//! SIGHUP を送るので、シグナルの取りつけ（`install_signal_handlers`）と
//! `build_reload_bundle` が組み立てる**空のモデル**まで通る。
//!
//! 壊れていたころの挙動: SIGHUP はモデルを空のまま差し替えるので、そのあとの
//! 最初の保存で `model_state` が 0 行になる。`exes` / `maps` / `exe_maps` は
//! `Stores` 側にあるので無傷。つまり DB を開いても「学習した辺だけ消えた」形で、
//! 原因がリロードだと分からない。

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use orchestrator::persistence::{
    ExeRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta, SqliteRepository, StateRepository,
    StateSnapshot, StoresSnapshot,
};
use orchestrator::prediction::{MarkovModel, ModelRow, ModelState, PredictionModel};
use orchestrator::stores::Stores;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 自動保存も停止時の保存も止める。保存が起きるのは SIGUSR2 のときだけ。
/// 学習状態に印を付ける値。再学習ではこの値は出ないので、消えたかどうか分かる。
const MARKER: f64 = 7.0;

const CONFIG: &str = "\
[model]
cycle = 1

[system]
doscan = false
dopredict = false
fanotify = false
status_socket = false
autosave = 3600

[persistence]
save_on_shutdown = false
";

/// Markov の行の値（21 個）に印を付けて返す。
///
/// 先頭だけ `MARKER` にして、再学習で作り直された辺と区別できるようにする。
const fn marked_row_len() -> usize {
    21
}

fn marked_values() -> Vec<f64> {
    let mut values = vec![MARKER];
    values.resize(marked_row_len(), 0.5);
    values
}

/// 学習状態を 3 本入れた DB を作る。返り値は入れた行数。
async fn seed(db: &Path) -> usize {
    let config = config::Config::default();
    // 空のモデルに名乗らせて、名前と版を借りる。行の形を変えたらテストが先に気づく。
    let probe = MarkovModel::new(&config).save_state(&Stores::default());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();

    // exe は実在するパスにしておく。起動時の prune（`PreloadEngine::prune_missing`）は
    // map しか消さないが、モデルの行は exe をパスで指すので、実在させておけば
    // どの経路でも引き当てが外れない。DB の隣に空ファイルを作っておけば安心。
    let dir = db.parent().expect("db sits in a directory");
    let exe_paths: Vec<PathBuf> = (0..4).map(|i| dir.join(format!("exe{i}"))).collect();
    for path in &exe_paths {
        std::fs::write(path, "#!/bin/sh\n").expect("seed exe file");
    }
    let exes: Vec<ExeRecord> = exe_paths
        .iter()
        .enumerate()
        .map(|(i, path)| ExeRecord {
            path: path.clone(),
            total_running_time: 10 * i as u64,
            last_seen_time: Some(now),
        })
        .collect();
    // Markov の行は 21 値（time_to_leave 4 + 遷移確率 4x4 + both_running_time 1）。
    // 形が合わないとモデルが行を捨てるので、下の基準値の検査で分かる。
    let rows: Vec<ModelRow> = (0..3)
        .map(|i| ModelRow {
            keys: vec![exe_paths[i].clone(), exe_paths[i + 1].clone()],
            values: marked_values(),
        })
        .collect();

    let seeded = rows.len();
    let snapshot = StoresSnapshot {
        meta: SnapshotMeta {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            app_version: None,
            created_at: None,
        },
        state: StateSnapshot {
            model_time: now,
            last_accounting_time: now,
            exes,
            maps: Vec::new(),
            exe_maps: Vec::new(),
            model: ModelState {
                name: probe.name,
                version: probe.version,
                rows,
            },
        },
    };

    let repo = SqliteRepository::new(db.to_path_buf())
        .await
        .expect("seed repo");
    repo.save(&snapshot).await.expect("seed save");
    drop(repo);
    seeded
}

/// DB に保存された `model_state` の行数。
fn model_rows(db: &Path) -> i64 {
    let out = Command::new("sqlite3")
        .arg(db)
        .arg("SELECT count(*) FROM model_state;")
        .output()
        .expect("run sqlite3");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(-1)
}

/// 印（`MARKER`）を値に持つ行の数。
///
/// 行数だけではこのバグを追えない。空のモデルに差し替わっても、次の tick が
/// 活動中の exe 同士に辺を張り直すので、行数は元に戻る。消えたのは**学習した値**
/// なので、値の方を見る。
fn marked_rows(db: &Path) -> i64 {
    let out = Command::new("sqlite3")
        .arg(db)
        .arg("SELECT values_json FROM model_state;")
        .output()
        .expect("run sqlite3");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| {
            serde_json::from_str::<Vec<f64>>(line.trim())
                .map(|values| values.iter().any(|v| *v >= MARKER))
                .unwrap_or(false)
        })
        .count() as i64
}

#[tokio::test]
async fn sighup_does_not_wipe_the_learned_model_state() {
    if Command::new("sqlite3").arg("-version").output().is_err() {
        eprintln!("skipping: sqlite3 is not available");
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    let db = dir.path().join("state.db");
    std::fs::write(&config_path, CONFIG).expect("write config");
    let seeded = seed(&db).await;

    let mut child = Command::new(env!("CARGO_BIN_EXE_cli"))
        .arg("-c")
        .arg(&config_path)
        .arg("-s")
        .arg(&db)
        .arg("--no-prefetch")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");
    let pid = Pid::from_raw(child.id() as i32);

    // 起動して状態を読み込むのを待つ。
    tokio::time::sleep(Duration::from_secs(2)).await;

    // 保存 1（SIGUSR2）。ここが基準値。シードが復元できていなければ別の手当てが必要。
    kill(pid, Signal::SIGUSR2).expect("first save");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let before = model_rows(&db);
    let marked_before = marked_rows(&db);
    // 起動後の 1 tick でモデルは増える（活動中の exe 同士に辺が張られる）。
    // 行数は減っていなければよい。印のほうは、シードした分がそのまま残るはず。
    assert!(
        before >= seeded as i64,
        "起動直後の保存に学習状態が残っていない（シード {seeded} / 実際 {before}）"
    );
    assert!(
        marked_before >= seeded as i64,
        "シードした学習値が起動直後の保存に残っていない（印 {marked_before} / シード {seeded}）"
    );

    // SIGHUP → もう一度保存。
    kill(pid, Signal::SIGHUP).expect("sighup");
    tokio::time::sleep(Duration::from_millis(800)).await;
    kill(pid, Signal::SIGUSR2).expect("second save");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let after = model_rows(&db);
    let marked_after = marked_rows(&db);

    let _ = kill(pid, Signal::SIGKILL);
    let _ = child.wait();

    assert!(
        after >= before,
        "SIGHUP 後の保存で model_state が減った ({before} -> {after})。\
         再読み込みが空のモデルに差し替えたまま保存されている"
    );
    assert!(
        marked_after >= marked_before,
        "SIGHUP 後の保存で学習した値が消えた（印 {marked_before} -> {marked_after}）。\
         行数は再学習で戻っても、覚え直した値は元の学習ではない"
    );
}
