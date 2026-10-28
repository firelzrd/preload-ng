#![forbid(unsafe_code)]

//! The existence-check prune at startup (`prune_missing` in `PreloadEngine::load`).
//!
//! The ENOENT purge at run time (inside the tick in `engine.rs`) **only looks at maps that
//! made it into the prefetch plan**. The plan is limited by the memory budget and lists the
//! highest scores first, so stale paths cluster at the bottom of the scores and never make it
//! into the plan. They never get a chance to hit ENOENT, and retention (30 model days by
//! default) does not kick in either. As measured, 9100 of 74189 maps rows (12.3%) stayed on.
//!
//! Only **maps** are pruned. Exes are not removed. The model state refers to exes by path, so
//! dropping an exe throws away its edges row by row, and exes in a flatpak namespace come back
//! on the next tick anyway. On top of that, the active set (`Stores::active`) is rebuilt before
//! the prune, so removing exes leaves them only in `active`, which causes ghost edges.
//!
//! Here it starts with paths that do not exist mixed into the DB, and checks what disappears
//! and what stays against real files.

use config::Config;
use orchestrator::StateRepository;
use orchestrator::clock::SystemClock;
use orchestrator::domain::MapKey;
use orchestrator::observation::{
    DefaultAdmissionPolicy, DefaultModelUpdater, Observation, Scanner,
};
use orchestrator::persistence::{
    ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta, SqliteRepository,
    StateSnapshot, StoresSnapshot,
};
use orchestrator::prediction::{ModelContext, Prediction, PredictionModel};
use orchestrator::prefetch::{GreedyPrefetchPlanner, NoopPrefetcher};
use orchestrator::{PreloadEngine, Services};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::tempdir;

/// A source that only returns empty observations. The prune runs before observation (in `load`).
#[derive(Debug)]
struct EmptyScanner;

impl Scanner for EmptyScanner {
    fn scan(
        &mut self,
        _time: u64,
        _scan_id: u64,
    ) -> Result<Observation, orchestrator::error::Error> {
        Ok(Vec::new())
    }
}

/// A model that learns nothing. Checking the prune needs no scores.
#[derive(Debug)]
struct EmptyModel;

impl PredictionModel for EmptyModel {
    fn learn(&mut self, _ctx: ModelContext<'_>) {}

    fn predict(&mut self, _ctx: ModelContext<'_>) -> Prediction {
        Prediction {
            exe_scores: Default::default(),
            map_scores: Default::default(),
        }
    }

    fn name(&self) -> &str {
        "empty"
    }

    fn size(&self) -> Option<usize> {
        Some(0)
    }
}

fn write_file(path: &Path) {
    std::fs::write(path, b"not really an executable").expect("write seed file");
}

fn map_record(path: &Path) -> MapRecord {
    MapRecord {
        path: path.to_path_buf(),
        offset: 0,
        length: 4096,
        update_time: 100,
    }
}

fn link(exe: &Path, map: &Path) -> ExeMapRecord {
    ExeMapRecord {
        exe_path: exe.to_path_buf(),
        map_key: MapKey::new(map, 0, 4096),
    }
}

fn map_paths(stores: &orchestrator::stores::Stores) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = stores
        .maps
        .iter()
        .map(|(_, map)| PathBuf::from(map.path.as_ref()))
        .collect();
    paths.sort();
    paths
}

fn exe_paths(stores: &orchestrator::stores::Stores) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = stores
        .exes
        .iter()
        .map(|(_, exe)| PathBuf::from(exe.key.path()))
        .collect();
    paths.sort();
    paths
}

/// Starts with a DB that has nonexistent paths mixed in, and looks at the result of the prune.
///
/// Removal is **limited to ENOENT / ENOTDIR**. `Path::exists()` is false for EACCES too,
/// so a path that exists but cannot be read due to permissions must not be removed.
///
/// Only **maps** disappear. Exes stay even on ENOENT (see the `exe` section).
#[tokio::test]
async fn startup_prune_removes_missing_maps_but_never_exes() {
    let dir = tempdir().unwrap();

    // Things that exist (stay).
    let alive_exe = dir.path().join("alive-exe");
    let alive_map = dir.path().join("alive-map");
    write_file(&alive_exe);
    write_file(&alive_map);

    // Things that do not exist (the map is removed / ENOENT; the exe is not removed).
    let gone_exe = dir.path().join("gone-exe");
    let gone_map = dir.path().join("gone-map");
    assert!(!gone_exe.exists() && !gone_map.exists());

    // Something whose path has a non-directory along the way (removed / ENOTDIR).
    let enotdir_map = alive_exe.join("nested-map");

    // Something that exists but cannot be stat'ed (**stays** / EACCES). Placed under a
    // chmod 000 directory. `Path::exists()` gives false for it, so an implementation using
    // exists() fails here.
    let locked_dir = dir.path().join("locked");
    std::fs::create_dir(&locked_dir).unwrap();
    let locked_exe = locked_dir.join("locked-exe");
    let locked_map = locked_dir.join("locked-map");
    write_file(&locked_exe);
    write_file(&locked_map);
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    // Checking the precondition: the EACCES path really happens. In an environment running as root,
    // chmod 000 is bypassed, so in that case only "not removed" is checked (the conclusion is the
    // same; the difference from an exists() implementation shows only with EACCES).
    match std::fs::metadata(&locked_map) {
        Err(err) => assert_eq!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied,
            "precondition: it is unreadable (EACCES)"
        ),
        Ok(_) => eprintln!(
            "note: the chmod 000 directory is readable (root or equivalent). The EACCES path \
             is not exercised, but not being removed holds all the same"
        ),
    }

    // Mix them into the DB.
    let db_path = dir.path().join("state.db");
    let snapshot = StoresSnapshot {
        meta: SnapshotMeta {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            app_version: None,
            created_at: None,
        },
        state: StateSnapshot {
            model_time: 100,
            last_accounting_time: 100,
            exes: vec![
                ExeRecord {
                    path: alive_exe.clone(),
                    total_running_time: 30,
                    last_seen_time: Some(100),
                },
                ExeRecord {
                    path: gone_exe.clone(),
                    total_running_time: 20,
                    last_seen_time: Some(100),
                },
                ExeRecord {
                    path: locked_exe.clone(),
                    total_running_time: 10,
                    last_seen_time: Some(100),
                },
            ],
            maps: vec![
                map_record(&alive_map),
                map_record(&gone_map),
                map_record(&locked_map),
                map_record(&enotdir_map),
            ],
            exe_maps: vec![
                link(&alive_exe, &alive_map),
                link(&alive_exe, &enotdir_map),
                link(&gone_exe, &gone_map),
                link(&locked_exe, &locked_map),
            ],
            model: Default::default(),
        },
    };

    let repo = SqliteRepository::new(db_path.clone()).await.unwrap();
    repo.save(&snapshot).await.unwrap();
    // Row counts right after mixing (before the prune).
    let pool = sqlx::SqlitePool::connect(&db_path.to_string_lossy())
        .await
        .unwrap();
    let maps_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM maps")
        .fetch_one(&pool)
        .await
        .unwrap();
    let exes_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM exes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (maps_before, exes_before),
        (4, 3),
        "precondition: as mixed in"
    );

    let mut config = Config::default();
    config.persistence.state_path = Some(db_path.clone());
    config.system.exeprefix = vec!["!/".into(), dir.path().to_string_lossy().into_owned()];
    config.system.mapprefix = vec!["!/".into(), dir.path().to_string_lossy().into_owned()];
    let services = Services {
        scanner: Box::new(EmptyScanner),
        admission: Box::new(DefaultAdmissionPolicy::new(&config)),
        updater: Box::new(DefaultModelUpdater::new(&config)),
        model: Box::new(EmptyModel),
        planner: Box::new(GreedyPrefetchPlanner::new(&config)),
        prefetcher: Box::new(NoopPrefetcher),
        repo: Box::new(repo),
        clock: Box::new(SystemClock),
    };

    let mut engine = PreloadEngine::load(config, services)
        .await
        .expect("startup must survive a database full of missing paths");
    let stores = engine.stores();

    let maps = map_paths(stores);
    let exes = exe_paths(stores);

    // --- map: only things with nothing behind them disappear ---
    // ENOENT is removed.
    assert!(
        !maps.contains(&gone_map),
        "an ENOENT map is pruned: {maps:?}"
    );
    // ENOTDIR (a non-directory along the way) is removed too.
    assert!(
        !maps.contains(&enotdir_map),
        "an ENOTDIR map is pruned too: {maps:?}"
    );
    // What exists stays.
    assert!(
        maps.contains(&alive_map),
        "a map that exists stays: {maps:?}"
    );
    // **EACCES is not removed** (`Path::exists()` would remove it).
    assert!(
        maps.contains(&locked_map),
        "a map that exists but just cannot be read stays: {maps:?}"
    );
    assert_eq!(
        maps.len(),
        2,
        "the remaining maps are the 2 entries alive / locked: {maps:?}"
    );

    // --- exe: not pruned ---
    // An ENOENT exe stays too. Model rows refer to exes by path, so dropping an exe throws
    // away the edges pointing at it on the next startup. Exes in a flatpak namespace come
    // back on the next tick even if removed at every startup, so removing them was a loss.
    assert!(
        exes.contains(&gone_exe),
        "an ENOENT exe is not pruned: {exes:?}"
    );
    assert!(
        exes.contains(&alive_exe),
        "an exe that exists stays: {exes:?}"
    );
    // EACCES is never removed in the first place.
    assert!(
        exes.contains(&locked_exe),
        "an exe that exists but just cannot be read stays: {exes:?}"
    );
    assert_eq!(exes.len(), 3, "all 3 exes stay: {exes:?}");

    // Even though the exe stays, its edges to the removed maps are gone.
    let exe_id = |path: &Path| {
        stores
            .exes
            .id_by_key(&orchestrator::domain::ExeKey::new(path.to_path_buf()))
    };
    let alive_id = exe_id(&alive_exe).expect("alive exe");
    let linked: Vec<PathBuf> = stores
        .exe_maps
        .maps_for_exe(alive_id)
        .filter_map(|id| stores.maps.get(id))
        .map(|map| PathBuf::from(map.path.as_ref()))
        .collect();
    assert_eq!(
        linked,
        vec![alive_map.clone()],
        "edges to removed maps are gone too"
    );
    let gone_id = exe_id(&gone_exe).expect("not pruned, so the exe can still be looked up");
    assert!(
        stores.exe_maps.maps_for_exe(gone_id).next().is_none(),
        "edges to the removed maps are gone, and the remaining exe is isolated"
    );

    // Guard against ghost edges coming back. The active set (`Stores::active`) is rebuilt from
    // `last_seen_time` before the prune, so removing exes leaves ExeIds with nothing behind
    // them in `active`. `MarkovModel::learn` draws edges between every active pair, so those
    // become C(n, 2) ghost edges and throw off the counts in status and persistence.
    let active: Vec<_> = stores.active.exes().into_iter().collect();
    assert!(
        !active.is_empty(),
        "precondition: last_seen_time is within the window, so the active set is not empty"
    );
    for id in active {
        assert!(
            stores.exes.get(id).is_some(),
            "an ExeId with nothing behind it remained in the active set (the cause of ghost edges)"
        );
    }

    // The prune only removed things in memory. Saving removes them from the DB too (= it works as a
    // cleanup).
    engine.save().await.expect("save after prune");
    let maps_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM maps")
        .fetch_one(&pool)
        .await
        .unwrap();
    let exes_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM exes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (maps_after, exes_after),
        (2, 3),
        "saving removes the stale maps from the DB too (exes stay) \
         ({maps_before},{exes_before} -> )"
    );

    // Restore so the tempdir can be cleaned up (it cannot be removed while left at 000).
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// On an empty DB the prune does nothing (and no `info!` is logged).
#[tokio::test]
async fn startup_prune_is_a_noop_for_an_empty_database() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let repo = SqliteRepository::new(db_path.clone()).await.unwrap();

    let mut config = Config::default();
    config.persistence.state_path = Some(db_path);
    let services = Services {
        scanner: Box::new(EmptyScanner),
        admission: Box::new(DefaultAdmissionPolicy::new(&config)),
        updater: Box::new(DefaultModelUpdater::new(&config)),
        model: Box::new(EmptyModel),
        planner: Box::new(GreedyPrefetchPlanner::new(&config)),
        prefetcher: Box::new(NoopPrefetcher),
        repo: Box::new(repo),
        clock: Box::new(SystemClock),
    };

    let engine = PreloadEngine::load(config, services).await.unwrap();
    assert_eq!(engine.stores().maps.iter().count(), 0);
    assert_eq!(engine.stores().exes.iter().count(), 0);
}

/// Type matching where `Arc<Path>` is handled bare (not a compile check, but a check that
/// the prune can look things up without breaking `MapKey` / `ExeKey`).
#[test]
fn prune_keys_survive_a_roundtrip() {
    let key = MapKey::new("/some/where", 0, 4096);
    let arc: Arc<Path> = key.path.clone();
    assert_eq!(PathBuf::from(arc.as_ref()), PathBuf::from("/some/where"));
}
