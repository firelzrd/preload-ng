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

/// ファイルモードの下 9 ビットを実測する。umask ではなく明示的に張ったことを
/// 確認するため、書き込み側ではなく見た目で判定する。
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

    // 隔離ファイルは 0600。中身は exe/map のパスと学習値そのものなので、
    // 既定（0666 & ~umask → systemd 配下だと 0644）では他ユーザから読める。
    assert_eq!(
        mode_of(&sidecar_of(&db_path)),
        0o600,
        "sidecar は所有者だけが読めるモードで作る"
    );

    // 読み取りのあいだは DB の行に触らない。ここまでは「コピー」。
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/broken/two'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 1, "読み取りだけでは DB に残っている");

    // 2 回目の読み込みでも起動はできる（保存が走る限り壊れた行は残るので毎回同じ）。
    assert!(repo.load().await.is_ok());

    // **保存が走ると DB からは消える。** `save` は `DELETE FROM model_state`
    // してから読み直せた行だけを書き直すので、隔離行はそこでお役御免になる。
    // 実態は「コピー」ではなく「移動」で、残るのは sidecar だけ。
    repo.save(&loaded).await.expect("save should work");
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/broken/two'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0, "隔離行は最初の保存で DB から消える");
    let kept: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/good/one'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(kept, 1, "読めた行はそのまま残る");

    let text = std::fs::read_to_string(sidecar_of(&db_path))
        .expect("DB から消えたあとも sidecar が唯一の残存物");
    assert!(
        text.contains("[2.5, "),
        "sidecar には本文が残っている: {text}"
    );
    assert!(
        text.contains("unparsable-values"),
        "なぜ捨てたかも書く: {text}"
    );
}

/// 過去版が 0644 で作った隔離ファイルでも 0600 に寄せる。
///
/// `.mode(0o600)` は新規作成時にしか効かない。既存ファイルを放置すると、
/// 入れ替え前の 0.3.4 が作った world-readable な sidecar がそのまま残り、
/// 学習値が他ユーザから読める。
#[tokio::test]
async fn a_preexisting_world_readable_sidecar_is_tightened_to_0600() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let sidecar = sidecar_of(&db_path);
    std::fs::write(&sidecar, "stale line from an older version\n").unwrap();
    std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(mode_of(&sidecar), 0o644, "前提: 0644 で存在する");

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
        "既存の 0644 でも 0600 へ寄せる（umask 頼みではない）"
    );
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert!(
        text.contains("stale line from an older version"),
        "追記なので既存の中身は消さない: {text}"
    );
}

/// 別モデル名・別版の行（mismatch）も sidecar に残す。
///
/// 件数だけ `warn!` して中身を捨てると、この行は sidecar にすら残らず最初の
/// 保存で消える。隔離行よりサイレントな欠損だったので、同じ場所へ写す。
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
    assert_eq!(loaded.state.model.name, "demo", "名乗りは最初の行から");
    assert_eq!(loaded.state.model.rows.len(), 1);
    assert!(
        loaded
            .state
            .model
            .rows
            .iter()
            .all(|row| row.keys[0].as_path() != std::path::Path::new("/from/another/model")),
        "別モデルの行は使わない"
    );

    let text = std::fs::read_to_string(sidecar_of(&db_path))
        .expect("mismatch 行も sidecar へ写す（件数だけで捨てない）");
    assert!(text.contains("model-mismatch"), "{text}");
    assert!(text.contains("/from/another/model"), "{text}");
    assert!(text.contains("[7.5]"), "本文もそのまま残す: {text}");
    assert_eq!(mode_of(&sidecar_of(&db_path)), 0o600);

    // ここも save で DB から消える。sidecar が唯一の残存物。
    repo.save(&loaded).await.unwrap();
    let left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_state WHERE key_a = '/from/another/model'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0, "mismatch 行は最初の保存で DB から消える");
    let text = std::fs::read_to_string(sidecar_of(&db_path)).unwrap();
    assert!(
        text.contains("/from/another/model"),
        "DB から消えたあとも sidecar に残る: {text}"
    );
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
