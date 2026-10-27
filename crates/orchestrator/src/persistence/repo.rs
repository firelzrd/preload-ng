#![forbid(unsafe_code)]

use crate::error::Error;
use crate::persistence::{
    ExeMapRecord, ExeRecord, MapRecord, SNAPSHOT_SCHEMA_VERSION, SnapshotMeta, StateSnapshot,
    StoresSnapshot,
};
use crate::prediction::{ModelRow, ModelState};
use async_trait::async_trait;
use serde::Serialize;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tracing::{debug, warn};

#[async_trait]
pub trait StateRepository: Send + Sync {
    /// Load a snapshot from persistence.
    async fn load(&self) -> Result<StoresSnapshot, Error>;
    /// Persist a snapshot.
    async fn save(&self, snapshot: &StoresSnapshot) -> Result<(), Error>;
}

#[derive(Debug, Default)]
pub struct NoopRepository;

#[async_trait]
impl StateRepository for NoopRepository {
    async fn load(&self) -> Result<StoresSnapshot, Error> {
        Ok(StoresSnapshot {
            meta: SnapshotMeta {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                app_version: None,
                created_at: None,
            },
            state: StateSnapshot::default(),
        })
    }

    async fn save(&self, _snapshot: &StoresSnapshot) -> Result<(), Error> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SqliteRepository {
    path: PathBuf,
    pool: SqlitePool,
}

impl SqliteRepository {
    /// Create a repository backed by a SQLite database file.
    pub async fn new(path: PathBuf) -> Result<Self, Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .pragma("synchronous", "NORMAL")
            .pragma("mmap_size", "268435456")
            .pragma("cache_size", "-8000");

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;

        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(sqlx::Error::from)?;

        Ok(Self { path, pool })
    }

    async fn save_snapshot(&self, snapshot: &StoresSnapshot) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;

        sqlx::query!("DELETE FROM state").execute(&mut *tx).await?;
        sqlx::query!("DELETE FROM exes").execute(&mut *tx).await?;
        sqlx::query!("DELETE FROM maps").execute(&mut *tx).await?;
        sqlx::query!("DELETE FROM exe_maps")
            .execute(&mut *tx)
            .await?;
        // 全部消してから書き直す。つまり **読み直せなかった行はここで消える**。
        // 起動時に隔離した行（壊れた JSON・別モデル名の行）は `model.rows` に
        // 入っていないので、この 1 回の保存で DB から無くなる。残るのは
        // sidecar ファイルだけ（[`Self::quarantine`]）。
        sqlx::query!("DELETE FROM model_state")
            .execute(&mut *tx)
            .await?;

        let meta = &snapshot.meta;
        let created_at = meta
            .created_at
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs().to_string());

        let app_version = meta.app_version.clone();
        let schema_version = meta.schema_version as i64;
        let model_time = snapshot.state.model_time as i64;
        let last_accounting_time = snapshot.state.last_accounting_time as i64;
        sqlx::query!(
            "INSERT INTO state (id, schema_version, app_version, created_at, model_time, last_accounting_time) \
             VALUES (1, ?, ?, ?, ?, ?)",
            schema_version,
            app_version,
            created_at,
            model_time,
            last_accounting_time
        )
        .execute(&mut *tx)
        .await?;

        for exe in &snapshot.state.exes {
            let path = exe.path.to_string_lossy().to_string();
            let total_running_time = exe.total_running_time as i64;
            let last_seen_time = exe.last_seen_time.map(|v| v as i64);
            sqlx::query!(
                "INSERT INTO exes (path, total_running_time, last_seen_time) VALUES (?, ?, ?)",
                path,
                total_running_time,
                last_seen_time
            )
            .execute(&mut *tx)
            .await?;
        }

        for map in &snapshot.state.maps {
            let path = map.path.to_string_lossy().to_string();
            let offset = map.offset as i64;
            let length = map.length as i64;
            let update_time = map.update_time as i64;
            sqlx::query!(
                "INSERT INTO maps (path, offset, length, update_time) VALUES (?, ?, ?, ?)",
                path,
                offset,
                length,
                update_time
            )
            .execute(&mut *tx)
            .await?;
        }

        for map in &snapshot.state.exe_maps {
            let exe_path = map.exe_path.to_string_lossy().to_string();
            let map_path = map.map_key.path.to_string_lossy().to_string();
            let map_offset = map.map_key.offset as i64;
            let map_length = map.map_key.length as i64;
            sqlx::query!(
                "INSERT INTO exe_maps (exe_path, map_path, map_offset, map_length) \
                 VALUES (?, ?, ?, ?)",
                exe_path,
                map_path,
                map_offset,
                map_length
            )
            .execute(&mut *tx)
            .await?;
        }

        let model = &snapshot.state.model;
        let model_name = model.name.clone();
        let version = model.version as i64;
        for row in &model.rows {
            // キーは 2 本まで。単項のモデルは `key_b` を空にする。3 本以上は
            // テーブルの形が受け付けないので、静かに切り詰めずに落とす。
            let mut keys = row.keys.iter();
            let Some(key_a) = keys.next().map(|p| p.to_string_lossy().to_string()) else {
                return Err(Error::ModelRowShape("a model row carried no key".into()));
            };
            let key_b = keys
                .next()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            if keys.next().is_some() {
                return Err(Error::ModelRowShape(format!(
                    "a model row carried {} keys; model_state stores at most 2",
                    row.keys.len()
                )));
            }
            let values_json =
                serde_json::to_string(&row.values).map_err(|err| Error::Json(err.to_string()))?;
            sqlx::query!(
                "INSERT INTO model_state (model_name, version, key_a, key_b, values_json) \
                 VALUES (?, ?, ?, ?, ?)",
                model_name,
                version,
                key_a,
                key_b,
                values_json
            )
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        debug!(path = %self.path.display(), "snapshot persisted");
        Ok(())
    }

    async fn load_snapshot(&self) -> Result<StoresSnapshot, Error> {
        let mut meta = SnapshotMeta {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            app_version: None,
            created_at: None,
        };
        let mut state = StateSnapshot::default();

        let row = sqlx::query!(
            "SELECT schema_version as \"schema_version!\", app_version, created_at, \
             model_time as \"model_time!\", last_accounting_time as \"last_accounting_time!\" \
             FROM state WHERE id = 1"
        )
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            meta.schema_version = row.schema_version as u32;
            meta.app_version = row.app_version;
            meta.created_at = row
                .created_at
                .and_then(|s| s.parse::<u64>().ok())
                .map(|secs| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs));
            state.model_time = row.model_time as u64;
            state.last_accounting_time = row.last_accounting_time as u64;
        }

        let rows = sqlx::query!(
            "SELECT path as \"path!\", total_running_time as \"total_running_time!\", last_seen_time \
             FROM exes"
        )
            .fetch_all(&self.pool)
            .await?;
        for row in rows {
            state.exes.push(ExeRecord {
                path: PathBuf::from(row.path),
                total_running_time: row.total_running_time as u64,
                last_seen_time: row.last_seen_time.map(|v| v as u64),
            });
        }

        let rows = sqlx::query!(
            "SELECT path as \"path!\", offset as \"offset!\", length as \"length!\", update_time as \"update_time!\" \
             FROM maps"
        )
            .fetch_all(&self.pool)
            .await?;
        for row in rows {
            state.maps.push(MapRecord {
                path: PathBuf::from(row.path),
                offset: row.offset as u64,
                length: row.length as u64,
                update_time: row.update_time as u64,
            });
        }

        let rows = sqlx::query!(
            "SELECT exe_path as \"exe_path!\", map_path as \"map_path!\", map_offset as \"map_offset!\", \
             map_length as \"map_length!\" FROM exe_maps"
        )
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            state.exe_maps.push(ExeMapRecord {
                exe_path: PathBuf::from(row.exe_path),
                map_key: crate::domain::MapKey::new(
                    row.map_path,
                    row.map_offset as u64,
                    row.map_length as u64,
                ),
            });
        }

        let rows = sqlx::query!(
            "SELECT model_name as \"model_name!\", version as \"version!\", key_a as \"key_a!\", \
             key_b as \"key_b!\", values_json as \"values_json!\" FROM model_state"
        )
        .fetch_all(&self.pool)
        .await?;
        // 1 つの DB には 1 つのモデルの状態しか入らない（保存時に全消しして
        // 書き直す）。それでも最初の行の名乗りを採って残りを検査するのは、
        // 手で書き足された DB を黙って混ぜないため。
        let mut model = ModelState::default();
        let mut mismatched = 0usize;
        // 捨てた行の退避先。読み取りの途中でプロセスを落とすのが最悪の選択
        // だったので、行を落とすときは必ずここへ写す。**DB には残らない。**
        // 次の保存が `DELETE FROM model_state`（`save_snapshot`）で書き直した
        // とき、この行たちは DB 側から消える。sidecar が唯一の残存物になる。
        let mut quarantined: Vec<QuarantinedRow> = Vec::new();
        for row in rows {
            if model.rows.is_empty() && model.name.is_empty() {
                model.name = row.model_name.clone();
                model.version = row.version as u32;
            }
            if row.model_name != model.name || row.version as u32 != model.version {
                mismatched += 1;
                // 件数だけ出して中身を捨てると、この行は sidecar にすら残らず
                // 最初の保存で消える（一番サイレントな欠損だった）。別モデル名・
                // 別版は「意図的な乗り換え」でもない限り事故なので、退避する。
                quarantined.push(QuarantinedRow {
                    reason: "model-mismatch",
                    model_name: row.model_name.clone(),
                    version: row.version,
                    key_a: row.key_a.clone(),
                    key_b: row.key_b.clone(),
                    values_json: row.values_json.clone(),
                    error: format!(
                        "row says model {:?} version {}, loaded model is {:?} version {}",
                        row.model_name, row.version, model.name, model.version
                    ),
                });
                continue;
            }
            // 1 行の JSON が壊れているだけで起動を諦めると、状態ファイルが
            // 壊れた瞬間に prefetch が全停止する。行を隔離して続ける。
            let values: Vec<f64> = match serde_json::from_str(&row.values_json) {
                Ok(values) => values,
                Err(err) => {
                    quarantined.push(QuarantinedRow {
                        reason: "unparsable-values",
                        model_name: row.model_name.clone(),
                        version: row.version,
                        key_a: row.key_a.clone(),
                        key_b: row.key_b.clone(),
                        values_json: row.values_json.clone(),
                        error: err.to_string(),
                    });
                    continue;
                }
            };
            let mut keys = vec![PathBuf::from(row.key_a)];
            if !row.key_b.is_empty() {
                keys.push(PathBuf::from(row.key_b));
            }
            model.rows.push(ModelRow { keys, values });
        }
        if mismatched > 0 {
            warn!(
                mismatched,
                model = %model.name,
                "ignored model_state rows written by a different model or layout; \
                 they were copied out with the unparsable rows"
            );
        }
        if !quarantined.is_empty() {
            self.quarantine(&quarantined);
        }
        state.model = model;

        Ok(StoresSnapshot { meta, state })
    }

    /// 捨てた `model_state` の行をよそへ書き出す。
    ///
    /// **サイレントに捨てない。** 捨てた行と同じ内容を `sidecar` ファイル
    /// （`<state>.corrupt-model-rows.jsonl`）に追記する。
    ///
    /// **DB には残らない。** 読み取りの時点では DB の行そのものには触らないが、
    /// 次の保存が `DELETE FROM model_state`（[`Self::save_snapshot`]）で
    /// 読み直せた行だけを書き直すので、隔離行も mismatch 行もその時点で DB から
    /// 消える。実態として「移動」なので、sidecar が唯一の残存物になる。
    /// 後から中身を確認できるようにするためで、読み直して直せる保証はない。
    ///
    /// 権限は **0600**。中身は exe/map のパスと `values_json`（学習内容そのもの）
    /// なので、既定（0666 & ~umask → systemd 配下では 0644）では他ユーザから
    /// 読めてしまう。umask に頼らず明示的に張る（`.mode()` は新規作成時にしか
    /// 効かないので、過去版が 0644 で作った既存ファイルは `set_permissions` で
    /// 寄せる）。
    ///
    /// 書き出しに失敗しても起動は止めない。ログに出すだけ出す。
    fn quarantine(&self, rows: &[QuarantinedRow]) {
        let path = quarantine_path(&self.path);
        let report = (|| -> std::io::Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&path)?;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            for row in rows {
                let line = serde_json::to_string(row)
                    .map_err(|err| std::io::Error::other(err.to_string()))?;
                writeln!(file, "{line}")?;
            }
            file.flush()
        })();
        match report {
            Ok(()) => warn!(
                rows = rows.len(),
                example = %rows[0].error,
                quarantine = %path.display(),
                "skipped model_state rows; they are kept in the sidecar file and \
                 will be dropped from the database by the next save"
            ),
            Err(err) => warn!(
                rows = rows.len(),
                example = %rows[0].error,
                quarantine = %path.display(),
                %err,
                "skipped model_state rows and could not be copied out; \
                 the next save drops them from the database with no copy left"
            ),
        }
    }
}

/// 捨てた `model_state` の行。
///
/// DB の行そのもの（`values_json` を含む）をそのまま写す。直せるかもしれないし、
/// 少なくとも「何を捨てたか」は残す。
#[derive(Debug, Serialize)]
struct QuarantinedRow {
    /// なぜ捨てたか。`unparsable-values`（JSON が壊れている）か
    /// `model-mismatch`（別モデル名・別版が書いた行）。
    reason: &'static str,
    model_name: String,
    version: i64,
    key_a: String,
    key_b: String,
    values_json: String,
    error: String,
}

/// 隔離ファイルの場所。DB の隣に置く。権限は継がず、常に 0600 で作る
/// （[`SqliteRepository::quarantine`] を参照）。
fn quarantine_path(db: &Path) -> PathBuf {
    let name = db
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.db".to_string());
    db.with_file_name(format!("{name}.corrupt-model-rows.jsonl"))
}

#[async_trait]
impl StateRepository for SqliteRepository {
    async fn load(&self) -> Result<StoresSnapshot, Error> {
        self.load_snapshot().await
    }

    async fn save(&self, snapshot: &StoresSnapshot) -> Result<(), Error> {
        self.save_snapshot(snapshot).await
    }
}
