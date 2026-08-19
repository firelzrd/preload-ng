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
