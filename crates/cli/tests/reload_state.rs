#![forbid(unsafe_code)]

//! Regression test for SIGHUP wiping the learning (real binary, real DB, real signal).
//!
//! `orchestrator` has a test for the same bug, but it sends `ControlEvent::Reload`
//! directly from inside the library. This one starts the real binary and sends a real
//! SIGHUP, so it goes through the signal wiring (`install_signal_handlers`) and the
//! **empty model** that `build_reload_bundle` builds.
//!
//! The broken behaviour: SIGHUP swapped in the model still empty, so the first save after
//! it left `model_state` with 0 rows. `exes` / `maps` / `exe_maps` live in `Stores`
//! and were unharmed. So opening the DB showed "only the learned edges are gone", with
//! nothing pointing at the reload as the cause.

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

/// A value that marks the learned state. Relearning never produces it, so whether it vanished is
/// visible.
const MARKER: f64 = 7.0;

/// Disables both autosave and the save on stop. A save happens only on SIGUSR2. The test seeds
/// Markov rows, so it runs the Markov model rather than the default.
const CONFIG: &str = "\
[model]
cycle = 1
kind = \"markov\"

[system]
doscan = false
dopredict = false
fanotify = false
status_socket = false
autosave = 3600

[persistence]
save_on_shutdown = false
";

/// Returns the values of a Markov row (21 of them) with a mark.
///
/// Only the first is set to `MARKER`, so it can be told apart from edges rebuilt by relearning.
const fn marked_row_len() -> usize {
    21
}

fn marked_values() -> Vec<f64> {
    let mut values = vec![MARKER];
    values.resize(marked_row_len(), 0.5);
    values
}

/// Builds a DB holding 3 learned-state rows. Returns the number of rows inserted.
async fn seed(db: &Path) -> usize {
    let config = config::Config::default();
    // Let an empty model introduce itself, and borrow its name and version. If the row shape
    // changes, the test notices first.
    let probe = MarkovModel::new(&config).save_state(&Stores::default());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();

    // The exes are paths that exist. The prune at startup (`PreloadEngine::prune_missing`)
    // removes only maps, but model rows refer to exes by path, so making them exist keeps
    // lookups from missing on any path. Creating empty files next to the DB is enough.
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
    // A Markov row has 21 values (time_to_leave 4 + transition probabilities 4x4 +
    // both_running_time 1). If the shape is wrong the model drops the row, which the baseline check
    // below catches.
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

/// The number of `model_state` rows saved in the DB.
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

/// The number of rows that have the mark (`MARKER`) as a value.
///
/// The row count alone cannot track this bug. Even after the swap to an empty model, the
/// next tick redraws edges between active exes, so the row count recovers. What vanished
/// is the **learned values**, so look at the values.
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

    // Wait for it to start and load the state.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Save 1 (SIGUSR2). This is the baseline. If the seed was not restored, something else needs
    // fixing.
    kill(pid, Signal::SIGUSR2).expect("first save");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let before = model_rows(&db);
    let marked_before = marked_rows(&db);
    // The tick after startup grows the model (edges are drawn between active exes).
    // The row count only has to not drop. The marks should survive exactly as seeded.
    assert!(
        before >= seeded as i64,
        "the save right after startup lost the learned state (seeded {seeded} / actual {before})"
    );
    assert!(
        marked_before >= seeded as i64,
        "the seeded learned values are missing from the save right after startup \
         (marked {marked_before} / seeded {seeded})"
    );

    // SIGHUP -> save again.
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
        "model_state shrank in the save after SIGHUP ({before} -> {after}). \
         The reload swapped in an empty model and saved it as is"
    );
    assert!(
        marked_after >= marked_before,
        "the learned values vanished in the save after SIGHUP \
         (marked {marked_before} -> {marked_after}). Even if relearning restores the row count, \
         the relearned values are not the original learning"
    );
}
