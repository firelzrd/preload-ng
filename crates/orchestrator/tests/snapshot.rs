#![forbid(unsafe_code)]

use orchestrator::StateRepository;
use orchestrator::domain::MapKey;
use orchestrator::persistence::{
    ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta, SqliteRepository,
    StateSnapshot, StoresSnapshot,
};
use orchestrator::prediction::{ModelRow, ModelState};
use std::path::PathBuf;
use tempfile::tempdir;

#[tokio::test]
async fn sqlite_roundtrip_snapshot() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");

    let snapshot = StoresSnapshot {
        meta: SnapshotMeta {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            app_version: Some("test".into()),
            created_at: None,
        },
        state: StateSnapshot {
            model_time: 10,
            last_accounting_time: 5,
            exes: vec![ExeRecord {
                path: PathBuf::from("/usr/bin/app"),
                total_running_time: 42,
                last_seen_time: Some(9),
            }],
            maps: vec![MapRecord {
                path: PathBuf::from("/usr/lib/libfoo.so"),
                offset: 0,
                length: 4096,
                update_time: 10,
            }],
            exe_maps: vec![ExeMapRecord {
                exe_path: PathBuf::from("/usr/bin/app"),
                map_key: MapKey::new(PathBuf::from("/usr/lib/libfoo.so"), 0, 4096),
            }],
            model: ModelState {
                name: "demo".into(),
                version: 3,
                rows: vec![
                    // 対を扱うモデルの行。
                    ModelRow {
                        keys: vec![
                            PathBuf::from("/usr/bin/app"),
                            PathBuf::from("/usr/bin/app2"),
                        ],
                        values: vec![1.5, -2.0, 3.25],
                    },
                    // 単項のモデルの行。`key_b` は空で保管される。
                    ModelRow {
                        keys: vec![PathBuf::from("/usr/bin/app")],
                        values: vec![0.5],
                    },
                ],
            },
        },
    };

    let repo = SqliteRepository::new(db_path).await.unwrap();
    repo.save(&snapshot).await.unwrap();
    let loaded = repo.load().await.unwrap();

    assert_eq!(loaded.state.exes.len(), 1);
    assert_eq!(loaded.state.maps.len(), 1);
    assert_eq!(loaded.state.exe_maps.len(), 1);
    assert_eq!(loaded.state.model_time, 10);

    // モデルの状態は名前と版ごと往復すること。位置で意味が決まる値を、別の
    // モデルや別の並びのものとして読まないための照合キー。
    assert_eq!(loaded.state.model.name, "demo");
    assert_eq!(loaded.state.model.version, 3);
    let mut rows = loaded.state.model.rows.clone();
    rows.sort_by_key(|row| row.keys.len());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].keys, vec![PathBuf::from("/usr/bin/app")]);
    assert_eq!(rows[0].values, vec![0.5]);
    assert_eq!(
        rows[1].keys,
        vec![
            PathBuf::from("/usr/bin/app"),
            PathBuf::from("/usr/bin/app2")
        ]
    );
    assert_eq!(rows[1].values, vec![1.5, -2.0, 3.25]);
}

/// 保管側はキーを 2 本までしか受け付けない。
///
/// 黙って切り詰めると、3 本目で区別していた行どうしが主キーで衝突し、片方が
/// 消える。落ちるほうがよい。
#[tokio::test]
async fn a_model_row_with_three_keys_is_refused() {
    let dir = tempdir().unwrap();
    let repo = SqliteRepository::new(dir.path().join("state.db"))
        .await
        .unwrap();

    let snapshot = StoresSnapshot {
        meta: SnapshotMeta {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            app_version: None,
            created_at: None,
        },
        state: StateSnapshot {
            model: ModelState {
                name: "wide".into(),
                version: 1,
                rows: vec![ModelRow {
                    keys: vec![
                        PathBuf::from("/a"),
                        PathBuf::from("/b"),
                        PathBuf::from("/c"),
                    ],
                    values: vec![1.0],
                }],
            },
            ..Default::default()
        },
    };

    let err = repo.save(&snapshot).await.expect_err("should be refused");
    assert!(
        matches!(err, orchestrator::error::Error::ModelRowShape(_)),
        "got {err:?}"
    );
}

/// 保存していない DB を読んでも空のモデル状態になること。
#[tokio::test]
async fn an_empty_database_yields_an_empty_model_state() {
    let dir = tempdir().unwrap();
    let repo = SqliteRepository::new(dir.path().join("state.db"))
        .await
        .unwrap();
    let loaded = repo.load().await.unwrap();
    assert_eq!(loaded.state.model, ModelState::default());
}

/// 壊れた行を隔離した DB の場所。`SqliteRepository` の側と揃えている。
fn sidecar_of(db: &std::path::Path) -> PathBuf {
    db.with_extension("db.corrupt-model-rows.jsonl")
}

fn snapshot_with_rows(rows: Vec<ModelRow>) -> StoresSnapshot {
    StoresSnapshot {
        meta: SnapshotMeta {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            app_version: None,
            created_at: None,
        },
        state: StateSnapshot {
            model: ModelState {
                name: "demo".into(),
                version: 3,
                rows,
            },
            ..Default::default()
        },
    }
}

/// `model_state` の 1 行が壊れているくらいで起動を諦めてはいけない。
///
/// 壊れた行は (1) 読み飛ばし、(2) そのまま DB に残し、(3) 同じ内容を横の
/// JSONL ファイルへ写す。読み取りの途中でプロセスを落とすのが最悪の選択で、
/// 状態ファイルが壊れた瞬間に prefetch が全停止していた。
#[tokio::test]
async fn a_corrupt_model_row_does_not_block_startup() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let repo = SqliteRepository::new(db_path.clone()).await.unwrap();

    repo.save(&snapshot_with_rows(vec![
        ModelRow {
            keys: vec![PathBuf::from("/good/one")],
            values: vec![1.5],
        },
        ModelRow {
            keys: vec![PathBuf::from("/broken/two")],
            values: vec![2.5],
        },
    ]))
    .await
    .unwrap();

    // 保存後に直書きで壊す（ディスク損傷や途中書き込みの真似）。
    let pool = sqlx::SqlitePool::connect(&db_path.to_string_lossy())
        .await
        .unwrap();
    sqlx::query("UPDATE model_state SET values_json = '[2.5, ' WHERE key_a = '/broken/two'")
        .execute(&pool)
        .await
        .unwrap();

    let loaded = repo
        .load()
        .await
        .expect("a broken row must not stop the daemon from starting");

    assert_eq!(loaded.state.model.name, "demo");
    assert_eq!(loaded.state.model.version, 3);
    assert_eq!(loaded.state.model.rows.len(), 1, "読める行は残る");
    assert_eq!(
        loaded.state.model.rows[0].keys,
        vec![PathBuf::from("/good/one")]
    );

    // 壊れた行は捨てずに外へ写してあること。
    let text = std::fs::read_to_string(sidecar_of(&db_path))
        .expect("the broken row was copied out, not silently dropped");
    assert!(text.contains("[2.5, "), "本文がそのまま残っている: {text}");
    assert!(text.contains("/broken/two"));
    assert!(
        text.contains("EOF while parsing a value"),
        "なぜ読めなかったか: {text}"
    );

    // DB からは消していない。読み直して直せるように残す。
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/broken/two'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 1, "隔離はコピーであって移動ではない");

    // 2 回目の読み込みでも起動はできる（壊れた行は残り続けるので毎回同じ）。
    assert!(repo.load().await.is_ok());
}

/// すべての行が壊れていても起動はできる。モデルは空から学び直す。
#[tokio::test]
async fn a_wholly_corrupt_model_state_still_loads() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let repo = SqliteRepository::new(db_path.clone()).await.unwrap();
    repo.save(&snapshot_with_rows(vec![
        ModelRow {
            keys: vec![PathBuf::from("/a")],
            values: vec![1.0],
        },
        ModelRow {
            keys: vec![PathBuf::from("/b")],
            values: vec![2.0],
        },
    ]))
    .await
    .unwrap();

    let pool = sqlx::SqlitePool::connect(&db_path.to_string_lossy())
        .await
        .unwrap();
    sqlx::query("UPDATE model_state SET values_json = 'not json at all'")
        .execute(&pool)
        .await
        .unwrap();

    let loaded = repo.load().await.expect("startup must survive");
    assert!(loaded.state.model.rows.is_empty());
    assert_eq!(loaded.state.model.name, "demo");
}
