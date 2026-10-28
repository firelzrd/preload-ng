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
use tracing::{debug, info, warn};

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

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Migrations whose text changed after builds had applied them, with the
/// SHA-384 checksum of the text those builds applied.
///
/// sqlx checksums the whole migration file, comments included, and refuses
/// to open a database whose recorded checksum differs. The comments of
/// `20260820000000_model_state.sql` were translated from Japanese after dev
/// builds (0.3.5) had applied it; the SQL itself is unchanged. A database
/// that recorded exactly the old checksum is moved to the new one before
/// migrating ([`adopt_rewritten_migrations`]); any other checksum is left
/// alone, so a migration that really differs still fails.
const REWRITTEN_MIGRATIONS: &[(i64, &str)] = &[(
    20260820000000,
    "9ba31fcfc7290cab4c892f88b5f4db1c15ece24ed41061db06b1a52a25de9c1ba4bae35ca879c41de89c4c2f1ba42fa4",
)];

/// Point the recorded checksums of [`REWRITTEN_MIGRATIONS`] at the current
/// text, but only where they still match the old text exactly.
async fn adopt_rewritten_migrations(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let recorded: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_optional(pool)
    .await?;
    if recorded.is_none() {
        return Ok(());
    }
    for (version, old_hex) in REWRITTEN_MIGRATIONS {
        let Some(migration) = MIGRATOR.iter().find(|m| m.version == *version) else {
            continue;
        };
        let old: Vec<u8> = (0..old_hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&old_hex[i..i + 2], 16).expect("hex literal"))
            .collect();
        let adopted = sqlx::query(
            "UPDATE _sqlx_migrations SET checksum = ? WHERE version = ? AND checksum = ?",
        )
        .bind(&*migration.checksum)
        .bind(version)
        .bind(old)
        .execute(pool)
        .await?
        .rows_affected();
        if adopted > 0 {
            info!(version, "adopted a migration whose comments were rewritten");
        }
    }
    Ok(())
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

        adopt_rewritten_migrations(&pool).await?;
        MIGRATOR.run(&pool).await.map_err(sqlx::Error::from)?;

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
        // Delete everything, then write it back. That means **rows that could not be read
        // back are lost here**. Rows quarantined at startup (broken JSON, rows from a
        // different model name) are not in `model.rows`, so this one save removes them from
        // the DB. Only the sidecar file keeps them ([`Self::quarantine`]).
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
            // At most two keys. A unary model leaves `key_b` empty. The table's shape does
            // not accept three or more, so such rows are rejected rather than silently
            // truncated.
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
        // One DB only ever holds one model's state (a save deletes everything and writes
        // it back). The first row's claimed identity is still taken and the rest are
        // checked against it, so that a DB with hand-added rows is not silently mixed in.
        let mut model = ModelState::default();
        let mut mismatched = 0usize;
        // Where discarded rows go. Taking the process down in the middle of the read was
        // the worst option, so whenever a row is dropped it is always copied here. **It
        // does not stay in the DB.** When the next save rewrites with
        // `DELETE FROM model_state` (`save_snapshot`), these rows disappear from the DB.
        // The sidecar becomes the only thing that remains.
        let mut quarantined: Vec<QuarantinedRow> = Vec::new();
        for row in rows {
            if model.rows.is_empty() && model.name.is_empty() {
                model.name = row.model_name.clone();
                model.version = row.version as u32;
            }
            if row.model_name != model.name || row.version as u32 != model.version {
                mismatched += 1;
                // If only the count were reported and the contents thrown away, the row
                // would not even reach the sidecar and would vanish on the first save (this
                // was the most silent loss). A different model name or version is an
                // accident unless it is "a deliberate switch", so the row is set aside.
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
            // Giving up on startup because one row's JSON is broken would stop all prefetch
            // the moment the state file got corrupted. Quarantine the row and carry on.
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

    /// Write discarded `model_state` rows somewhere else.
    ///
    /// **They are not discarded silently.** The same contents as the discarded rows are
    /// appended to a `sidecar` file (`<state>.corrupt-model-rows.jsonl`).
    ///
    /// **They do not stay in the DB.** At read time the DB rows themselves are not touched,
    /// but the next save rewrites only the rows that could be read back, with
    /// `DELETE FROM model_state` ([`Self::save_snapshot`]), so quarantined rows and
    /// mismatched rows both disappear from the DB at that point. In effect this is a
    /// "move", so the sidecar becomes the only thing that remains. This is so that the
    /// contents can be inspected later; there is no guarantee they can be read back and
    /// repaired.
    ///
    /// Permissions are **0600**. The contents are exe/map paths and `values_json` (the
    /// learned state itself), so with the default (0666 & ~umask -> 0644 under systemd)
    /// other users could read them. They are set explicitly instead of relying on the umask
    /// (`.mode()` only takes effect on creation, so existing files that older versions
    /// created as 0644 are brought in line with `set_permissions`).
    ///
    /// A failure to write does not stop startup. It is only logged.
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

/// A discarded `model_state` row.
///
/// Copies the DB row itself as is (including `values_json`). It might be repairable, and at
/// the least it keeps a record of "what was discarded".
#[derive(Debug, Serialize)]
struct QuarantinedRow {
    /// Why it was discarded. `unparsable-values` (the JSON is broken) or
    /// `model-mismatch` (a row written by a different model name or version).
    reason: &'static str,
    model_name: String,
    version: i64,
    key_a: String,
    key_b: String,
    values_json: String,
    error: String,
}

/// Location of the quarantine file. It sits next to the DB. Permissions are not inherited;
/// it is always created as 0600 (see [`SqliteRepository::quarantine`]).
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
