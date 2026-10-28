#![forbid(unsafe_code)]

use orchestrator::StateRepository;
use orchestrator::domain::MapKey;
use orchestrator::persistence::{
    ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta, SqliteRepository,
    StateSnapshot, StoresSnapshot,
};
use orchestrator::prediction::{ModelRow, ModelState};
use std::os::unix::fs::PermissionsExt;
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
                    // A row of a model that deals in pairs.
                    ModelRow {
                        keys: vec![
                            PathBuf::from("/usr/bin/app"),
                            PathBuf::from("/usr/bin/app2"),
                        ],
                        values: vec![1.5, -2.0, 3.25],
                    },
                    // A row of a unary model. `key_b` is stored empty.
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

    // The model state round-trips together with its name and version. They are the key that keeps
    // values whose meaning depends on position from being read as another model's or another
    // layout's.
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

/// The storage side accepts at most 2 keys.
///
/// Silently truncating would make rows told apart by the third key collide on the primary key,
/// and one of them would disappear. Failing is better.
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

/// Reading a DB that was never saved gives an empty model state.
#[tokio::test]
async fn an_empty_database_yields_an_empty_model_state() {
    let dir = tempdir().unwrap();
    let repo = SqliteRepository::new(dir.path().join("state.db"))
        .await
        .unwrap();
    let loaded = repo.load().await.unwrap();
    assert_eq!(loaded.state.model, ModelState::default());
}

/// Where the DB's quarantined broken rows go. Kept in line with `SqliteRepository`.
fn sidecar_of(db: &std::path::Path) -> PathBuf {
    db.with_extension("db.corrupt-model-rows.jsonl")
}

/// Measures the lower 9 bits of the file mode. To confirm the mode was set explicitly rather than
/// via the umask, it judges by what is observed, not by the writing side.
fn mode_of(path: &std::path::Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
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

/// One broken `model_state` row is no reason to give up on starting.
///
/// A broken row is (1) skipped, (2) left in the DB as is, and (3) copied with the same content
/// to a JSONL file alongside. Killing the process in the middle of reading is the worst option;
/// prefetch used to stop entirely the moment the state file got corrupted.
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

    // After saving, corrupt it by writing directly (imitating disk damage or a partial write).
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
    assert_eq!(loaded.state.model.rows.len(), 1, "readable rows remain");
    assert_eq!(
        loaded.state.model.rows[0].keys,
        vec![PathBuf::from("/good/one")]
    );

    // The broken row is copied out rather than discarded.
    let text = std::fs::read_to_string(sidecar_of(&db_path))
        .expect("the broken row was copied out, not silently dropped");
    assert!(text.contains("[2.5, "), "the body is kept as is: {text}");
    assert!(text.contains("/broken/two"));
    assert!(
        text.contains("EOF while parsing a value"),
        "why it could not be read: {text}"
    );

    // The quarantine file is 0600. Its contents are exe/map paths and the learned values
    // themselves, so with the default (0666 & ~umask -> 0644 under systemd) other users can read
    // it.
    assert_eq!(
        mode_of(&sidecar_of(&db_path)),
        0o600,
        "the sidecar is created with a mode only the owner can read"
    );

    // While reading, the DB rows are not touched. Up to here it is a "copy".
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/broken/two'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 1, "reading alone leaves it in the DB");

    // A second load can start too (as long as no save runs, the broken row stays, so it is the same
    // every time).
    assert!(repo.load().await.is_ok());

    // **Once a save runs, it disappears from the DB.** `save` does `DELETE FROM model_state`
    // and then rewrites only the rows that could be read back, so the quarantined row is done with
    // there. In reality it is a "move", not a "copy", and only the sidecar remains.
    repo.save(&loaded).await.expect("save should work");
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/broken/two'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        left, 0,
        "the quarantined row disappears from the DB on the first save"
    );
    let kept: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/good/one'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept, 1, "rows that could be read stay as they are");

    let text = std::fs::read_to_string(sidecar_of(&db_path))
        .expect("after leaving the DB, the sidecar is the only thing left");
    assert!(
        text.contains("[2.5, "),
        "the sidecar keeps the body: {text}"
    );
    assert!(
        text.contains("unparsable-values"),
        "it also says why it was discarded: {text}"
    );
}

/// Even a quarantine file created as 0644 by a past version is brought to 0600.
///
/// `.mode(0o600)` only takes effect on creation. Leaving an existing file alone would keep
/// the world-readable sidecar created by 0.3.4 before the upgrade, and the learned values
/// would be readable by other users.
#[tokio::test]
async fn a_preexisting_world_readable_sidecar_is_tightened_to_0600() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let sidecar = sidecar_of(&db_path);
    std::fs::write(&sidecar, "stale line from an older version\n").unwrap();
    std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(mode_of(&sidecar), 0o644, "precondition: it exists as 0644");

    let repo = SqliteRepository::new(db_path.clone()).await.unwrap();
    repo.save(&snapshot_with_rows(vec![ModelRow {
        keys: vec![PathBuf::from("/broken")],
        values: vec![1.0],
    }]))
    .await
    .unwrap();

    let pool = sqlx::SqlitePool::connect(&db_path.to_string_lossy())
        .await
        .unwrap();
    sqlx::query("UPDATE model_state SET values_json = '{'")
        .execute(&pool)
        .await
        .unwrap();
    repo.load().await.unwrap();

    assert_eq!(
        mode_of(&sidecar),
        0o600,
        "an existing 0644 is brought to 0600 too (not relying on the umask)"
    );
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("stale line from an older version"),
        "it appends, so existing content is not erased: {text}"
    );
}

/// Rows of another model name or version (mismatch) are kept in the sidecar too.
///
/// Logging only a count with `warn!` and discarding the content would leave these rows not even in
/// the sidecar, gone on the first save. That was a more silent loss than quarantined rows, so they
/// are copied to the same place.
#[tokio::test]
async fn rows_written_by_another_model_are_quarantined_too() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let repo = SqliteRepository::new(db_path.clone()).await.unwrap();
    repo.save(&snapshot_with_rows(vec![ModelRow {
        keys: vec![PathBuf::from("/good/one")],
        values: vec![1.0],
    }]))
    .await
    .unwrap();

    let pool = sqlx::SqlitePool::connect(&db_path.to_string_lossy())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO model_state (model_name, version, key_a, key_b, values_json) \
         VALUES ('other', 9, '/from/another/model', '', '[7.5]')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let loaded = repo.load().await.unwrap();
    assert_eq!(
        loaded.state.model.name, "demo",
        "the name comes from the first row"
    );
    assert_eq!(loaded.state.model.rows.len(), 1);
    assert!(
        loaded
            .state
            .model
            .rows
            .iter()
            .all(|row| row.keys[0].as_path() != std::path::Path::new("/from/another/model")),
        "rows of another model are not used"
    );

    let text = std::fs::read_to_string(sidecar_of(&db_path))
        .expect("mismatch rows are copied to the sidecar too (not discarded with just a count)");
    assert!(text.contains("model-mismatch"), "{text}");
    assert!(text.contains("/from/another/model"), "{text}");
    assert!(text.contains("[7.5]"), "the body is kept as is too: {text}");
    assert_eq!(mode_of(&sidecar_of(&db_path)), 0o600);

    // These also disappear from the DB on save. The sidecar is the only thing left.
    repo.save(&loaded).await.unwrap();
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/from/another/model'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        left, 0,
        "mismatch rows disappear from the DB on the first save"
    );
    let text = std::fs::read_to_string(sidecar_of(&db_path)).unwrap();
    assert!(
        text.contains("/from/another/model"),
        "after leaving the DB they remain in the sidecar: {text}"
    );
}

/// Even if every row is broken, it can still start. The model relearns from empty.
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

/// A database migrated by a build whose `model_state` migration still had
/// Japanese comments recorded the checksum of that text. It must still open,
/// and a checksum that matches neither text must still be refused.
#[tokio::test]
async fn a_database_migrated_before_the_comment_translation_still_opens() {
    const VERSION: i64 = 20260820000000;
    const OLD: &str = "9ba31fcfc7290cab4c892f88b5f4db1c15ece24ed41061db06b1a52a25de9c1ba4bae35ca879c41de89c4c2f1ba42fa4";
    let old: Vec<u8> = (0..OLD.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&OLD[i..i + 2], 16).unwrap())
        .collect();

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    drop(SqliteRepository::new(db_path.clone()).await.unwrap());

    let url = format!("sqlite://{}", db_path.display());
    let set_checksum = |checksum: Vec<u8>| {
        let url = url.clone();
        async move {
            let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
            sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = ?")
                .bind(checksum)
                .bind(VERSION)
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
    };
    let checksum = || {
        let url = url.clone();
        async move {
            let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
            let value: Vec<u8> =
                sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version = ?")
                    .bind(VERSION)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            pool.close().await;
            value
        }
    };
    let current = checksum().await;
    assert_ne!(current, old, "the migration text did change");

    set_checksum(old).await;
    drop(
        SqliteRepository::new(db_path.clone())
            .await
            .expect("the old checksum is adopted"),
    );
    assert_eq!(
        checksum().await,
        current,
        "the recorded checksum now matches the file"
    );

    set_checksum(vec![0; 48]).await;
    assert!(
        SqliteRepository::new(db_path).await.is_err(),
        "a checksum that matches neither text is still refused"
    );
}
