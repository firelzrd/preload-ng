#![forbid(unsafe_code)]

//! 起動時の存在チェック prune（`PreloadEngine::load` 内の `prune_missing`）。
//!
//! 実行中の ENOENT purge（`engine.rs` の tick 内）は **prefetch の計画に載った
//! map しか見ない**。計画はメモリ予算が律速でスコア上位が先に並ぶため、ステールな
//! パスはスコア最下位に固まって計画に載らず、ENOENT を観測する機会そのものが無く、
//! retention（既定 30 モデル日）も発動しない。実測で maps 74189 行のうち 9100 行
//! （12.3%）が残り続けていた。
//!
//! prune するのは **map だけ**。exe は消さない。モデルの状態は exe をパスで指すので
//! exe を落とすと辺が行ごと捨てられ、しかも flatpak 名前空間の exe は次の tick で
//! 復活する。加えて活動集合（`Stores::active`）は prune より先に組み直されるので、
//! exe を消すと `active` だけが残ってゴースト辺の原因になる。
//!
//! ここでは「DB に存在しないパスを混ぜて起動する」形で、消えるもの／残るものを
//! 実ファイルで検証する。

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

/// 空の観測しか返さない情報源。prune は観測より前（`load`）に走る。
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

/// 何も学ばないモデル。prune の検証にスコアは要らない。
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

/// 存在しないパスを混ぜた DB で起動し、prune の結果を見る。
///
/// 削除条件は **ENOENT / ENOTDIR に限定**。`Path::exists()` は EACCES でも false に
/// なるので、パーミッションで読めないだけの実在パスを消してはいけない。
///
/// 消えるのは **map だけ**。exe は ENOENT でも残る（`exe` の項を参照）。
#[tokio::test]
async fn startup_prune_removes_missing_maps_but_never_exes() {
    let dir = tempdir().unwrap();

    // 実在するもの（残る）。
    let alive_exe = dir.path().join("alive-exe");
    let alive_map = dir.path().join("alive-map");
    write_file(&alive_exe);
    write_file(&alive_map);

    // 存在しないもの（map は消える / ENOENT。exe は消えない）。
    let gone_exe = dir.path().join("gone-exe");
    let gone_map = dir.path().join("gone-map");
    assert!(!gone_exe.exists() && !gone_map.exists());

    // 経路の途中がディレクトリでないもの（消える / ENOTDIR）。
    let enotdir_map = alive_exe.join("nested-map");

    // 実在するが stat できないもの（**残る** / EACCES）。chmod 000 のディレクトリ
    // 配下に置く。`Path::exists()` なら false になるので、exists() を使った実装は
    // ここで落ちる。
    let locked_dir = dir.path().join("locked");
    std::fs::create_dir(&locked_dir).unwrap();
    let locked_exe = locked_dir.join("locked-exe");
    let locked_map = locked_dir.join("locked-map");
    write_file(&locked_exe);
    write_file(&locked_map);
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();

    // 前提の実測: EACCES 経路が実際に成立していること。root で走らせている環境だと
    // chmod 000 を素通りするので、そのときは「削除されない」ことだけを検証する
    // （それでも結論は変わらない。exists() 実装との差が出るのは EACCES のとき）。
    match std::fs::metadata(&locked_map) {
        Err(err) => assert_eq!(
            err.kind(),
            std::io::ErrorKind::PermissionDenied,
            "前提: 読み取れない（EACCES）であること"
        ),
        Ok(_) => eprintln!(
            "注意: chmod 000 配下が読める（root 相当）。EACCES 経路は通っていないが、\
             削除されないことは同じく成立する"
        ),
    }

    // DB に混ぜる。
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
    // 混ぜた直後の行数（prune 前）。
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
    assert_eq!((maps_before, exes_before), (4, 3), "前提: 混ぜた通り");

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

    // --- map: 実体のないものだけ消える ---
    // ENOENT は消える。
    assert!(
        !maps.contains(&gone_map),
        "ENOENT の map は prune される: {maps:?}"
    );
    // ENOTDIR（途中がディレクトリでない）も同じく消える。
    assert!(
        !maps.contains(&enotdir_map),
        "ENOTDIR の map も prune される: {maps:?}"
    );
    // 実在するものは残る。
    assert!(maps.contains(&alive_map), "実在する map は残る: {maps:?}");
    // **EACCES は消さない**（`Path::exists()` だと消える）。
    assert!(
        maps.contains(&locked_map),
        "読めないだけの実在 map は残る: {maps:?}"
    );
    assert_eq!(
        maps.len(),
        2,
        "残る map は alive / locked の 2 件: {maps:?}"
    );

    // --- exe: prune しない ---
    // ENOENT の exe も残る。モデルの行は exe をパスで指すので、exe を落とすと
    // その exe を指す辺が次回起動で捨てられる。flatpak 名前空間の exe は毎起動で
    // 消えても次の tick で復活するので、消すほうが損だった。
    assert!(
        exes.contains(&gone_exe),
        "ENOENT の exe は prune されない: {exes:?}"
    );
    assert!(exes.contains(&alive_exe), "実在する exe は残る: {exes:?}");
    // EACCES はそもそも消さない。
    assert!(
        exes.contains(&locked_exe),
        "読めないだけの実在 exe は残る: {exes:?}"
    );
    assert_eq!(exes.len(), 3, "exe は 3 件とも残る: {exes:?}");

    // exe は残っても、消えた map との辺は外れていること。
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
    assert_eq!(linked, vec![alive_map.clone()], "消えた map の辺も外れる");
    let gone_id = exe_id(&gone_exe).expect("prune しないので exe は引きける");
    assert!(
        stores.exe_maps.maps_for_exe(gone_id).next().is_none(),
        "消えた map との辺は外れていて、残った exe は孤立している"
    );

    // ゴースト辺の再発防止。活動集合（`Stores::active`）は prune より前に
    // `last_seen_time` から組み直されるので、exe を消すと `active` 側に実体のない
    // ExeId が残る。`MarkovModel::learn` は活動中の全ペアに辺を張るので、そこが
    // C(n, 2) のゴースト辺になって status と永続化の件数をずらす。
    let active: Vec<_> = stores.active.exes().into_iter().collect();
    assert!(
        !active.is_empty(),
        "前提: last_seen_time が窓内なので活動集合は空ではない"
    );
    for id in active {
        assert!(
            stores.exes.get(id).is_some(),
            "活動集合に実体のない ExeId が残った（ゴースト辺の原因）"
        );
    }

    // prune はメモリ上で消しただけ。保存すると DB からも消える（＝掃除として成立）。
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
        "保存すると DB からもステールな map が消える（exe は残る）（{maps_before},{exes_before} -> ）"
    );

    // tempdir を片付けられるように戻す（000 のままだと削除できない）。
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// 空の DB では prune は何もしない（`info!` も出ない）。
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

/// `Arc<Path>` を素で扱うところの型合わせ（コンパイル確認用ではなく、
/// prune が `MapKey` / `ExeKey` を壊さずに引きけることの確認）。
#[test]
fn prune_keys_survive_a_roundtrip() {
    let key = MapKey::new("/some/where", 0, 4096);
    let arc: Arc<Path> = key.path.clone();
    assert_eq!(PathBuf::from(arc.as_ref()), PathBuf::from("/some/where"));
}
