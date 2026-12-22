use super::wado::{WadoInstanceKey, WadoManifestEntry, WadoObjectReference};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Postgres, QueryBuilder};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MIGRATION_TABLE: &str = "wado_manifest_migrations";
const FINAL_SCHEMA_VERSION: i64 = 3;

pub(super) struct SqliteManifestDb {
  connection: Arc<Mutex<Connection>>,
}

impl SqliteManifestDb {
  pub(super) fn open(path: &str) -> std::result::Result<Self, String> {
    if path.trim().is_empty() {
      return Err("manifest.sqlitePath must not be empty".to_string());
    }
    if path != ":memory:" {
      if let Some(parent) = Path::new(path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
      {
        std::fs::create_dir_all(parent)
          .map_err(|_| "Could not create SQLite manifest directory".to_string())?;
      }
    }

    let mut connection = Connection::open(path)
      .map_err(|_| "Could not open SQLite manifest database".to_string())?;
    #[cfg(unix)]
    if path != ":memory:" {
      use std::os::unix::fs::PermissionsExt;
      std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| "Could not restrict SQLite manifest file permissions".to_string())?;
    }
    connection
      .busy_timeout(Duration::from_secs(5))
      .map_err(|_| "Could not configure SQLite manifest database".to_string())?;
    connection
      .execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
      .map_err(|_| "Could not configure SQLite manifest database".to_string())?;
    migrate_sqlite_manifest(&mut connection)?;

    Ok(Self {
      connection: Arc::new(Mutex::new(connection)),
    })
  }

  pub(super) fn ingest(
    &self,
    entries: Vec<WadoManifestEntry>,
    storage_ids: &HashSet<String>,
    replace_all: bool,
    replace_project_id: Option<&str>,
  ) -> std::result::Result<(), String> {
    let connection = self
      .connection
      .lock()
      .map_err(|_| "Manifest database lock is unavailable".to_string())?;
    ingest_sqlite_manifest(&connection, entries, storage_ids, replace_all, replace_project_id)
  }

  #[cfg(test)]
  pub(super) fn schema_has_table(&self, table: &str) -> bool {
    self
      .connection
      .lock()
      .ok()
      .and_then(|connection| sqlite_table_exists(&connection, table).ok())
      .unwrap_or(false)
  }

  #[cfg(test)]
  pub(super) fn migration_applied(&self, version: i64) -> bool {
    self
      .connection
      .lock()
      .ok()
      .and_then(|connection| {
        connection
          .query_row(
            "SELECT EXISTS(SELECT 1 FROM wado_manifest_migrations WHERE version = ?1)",
            [version],
            |row| row.get(0),
          )
          .ok()
      })
      .unwrap_or(false)
  }

  pub(super) async fn metrics(&self) -> std::result::Result<(f64, f64, f64), String> {
    let connection = self.connection.clone();
    tokio::task::spawn_blocking(move || {
      let connection = connection
        .lock()
        .map_err(|_| "Manifest database lock is unavailable".to_string())?;
      connection
        .query_row(
          "SELECT \
             (SELECT COUNT(*) FROM (SELECT project_id, study_uid \
               FROM wado_manifest GROUP BY project_id, study_uid)), \
             (SELECT COUNT(*) FROM (SELECT project_id, study_uid, series_uid \
               FROM wado_manifest GROUP BY project_id, study_uid, series_uid)), \
             (SELECT COUNT(*) FROM wado_manifest)",
          [],
          |row| {
            Ok((
              row.get::<_, i64>(0)?,
              row.get::<_, i64>(1)?,
              row.get::<_, i64>(2)?,
            ))
          },
        )
        .map(|(studies, series, instances)| (studies as f64, series as f64, instances as f64))
        .map_err(|_| "Manifest database metrics query failed".to_string())
    })
    .await
    .map_err(|_| "Manifest database task failed".to_string())?
  }

  pub(super) async fn metrics_for_project(
    &self,
    project_id: &str,
  ) -> std::result::Result<(f64, f64, f64), String> {
    let connection = self.connection.clone();
    let project_id = project_id.to_string();
    tokio::task::spawn_blocking(move || {
      let connection = connection
        .lock()
        .map_err(|_| "Manifest database lock is unavailable".to_string())?;
      connection
        .query_row(
          "SELECT \
             (SELECT COUNT(*) FROM (SELECT study_uid FROM wado_manifest \
               WHERE project_id = ?1 GROUP BY study_uid)), \
             (SELECT COUNT(*) FROM (SELECT study_uid, series_uid FROM wado_manifest \
               WHERE project_id = ?1 GROUP BY study_uid, series_uid)), \
             (SELECT COUNT(*) FROM wado_manifest WHERE project_id = ?1)",
          [project_id],
          |row| {
            Ok((
              row.get::<_, i64>(0)?,
              row.get::<_, i64>(1)?,
              row.get::<_, i64>(2)?,
            ))
          },
        )
        .map(|(studies, series, instances)| (studies as f64, series as f64, instances as f64))
        .map_err(|_| "Manifest database metrics query failed".to_string())
    })
    .await
    .map_err(|_| "Manifest database task failed".to_string())?
  }

  pub(super) async fn get(
    &self,
    project_id: String,
    key: WadoInstanceKey,
  ) -> std::result::Result<Option<WadoObjectReference>, String> {
    let connection = self.connection.clone();
    tokio::task::spawn_blocking(move || {
      let connection = connection
        .lock()
        .map_err(|_| "Manifest database lock is unavailable".to_string())?;
      connection
        .query_row(
          "SELECT storage_id, object_key, version_id FROM wado_manifest \
           WHERE project_id = ?1 AND study_uid = ?2 AND series_uid = ?3 AND sop_uid = ?4",
          params![project_id, key.0, key.1, key.2],
          |row| {
            Ok(WadoObjectReference {
              storage_id: row.get(0)?,
              object_key: row.get(1)?,
              version_id: row.get(2)?,
            })
          },
        )
        .optional()
        .map_err(|_| "Manifest database lookup failed".to_string())
    })
    .await
    .map_err(|_| "Manifest database task failed".to_string())?
  }

  pub(super) async fn study_instances(
    &self,
    project_id: String,
    study_uid: String,
  ) -> std::result::Result<Vec<WadoInstanceKey>, String> {
    let connection = self.connection.clone();
    tokio::task::spawn_blocking(move || {
      let connection = connection
        .lock()
        .map_err(|_| "Manifest database lock is unavailable".to_string())?;
      let mut statement = connection
        .prepare_cached(
          "SELECT study_uid, series_uid, sop_uid FROM wado_manifest \
           WHERE project_id = ?1 AND study_uid = ?2 ORDER BY series_uid, sop_uid",
        )
        .map_err(|_| "Manifest database query failed".to_string())?;
      let rows = statement
        .query_map(params![project_id, study_uid], |row| {
          Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|_| "Manifest database query failed".to_string())?;
      rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Manifest database query failed".to_string())
    })
    .await
    .map_err(|_| "Manifest database task failed".to_string())?
  }

  pub(super) async fn series_instances(
    &self,
    project_id: String,
    study_uid: String,
    series_uid: String,
  ) -> std::result::Result<Vec<WadoInstanceKey>, String> {
    let connection = self.connection.clone();
    tokio::task::spawn_blocking(move || {
      let connection = connection
        .lock()
        .map_err(|_| "Manifest database lock is unavailable".to_string())?;
      let mut statement = connection
        .prepare_cached(
          "SELECT study_uid, series_uid, sop_uid FROM wado_manifest \
           WHERE project_id = ?1 AND study_uid = ?2 AND series_uid = ?3 ORDER BY sop_uid",
        )
        .map_err(|_| "Manifest database query failed".to_string())?;
      let rows = statement
        .query_map(params![project_id, study_uid, series_uid], |row| {
          Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|_| "Manifest database query failed".to_string())?;
      rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "Manifest database query failed".to_string())
    })
    .await
    .map_err(|_| "Manifest database task failed".to_string())?
  }
}

pub(super) struct PostgresManifestDb {
  pool: PgPool,
}

impl PostgresManifestDb {
  pub(super) fn connect_lazy(url: &str) -> std::result::Result<Self, String> {
    let pool = PgPoolOptions::new()
      .max_connections(16)
      .connect_lazy(url)
      .map_err(|_| "Could not configure PostgreSQL manifest database".to_string())?;
    Ok(Self { pool })
  }

  pub(super) async fn ingest(
    &self,
    entries: Vec<WadoManifestEntry>,
    storage_ids: &HashSet<String>,
    replace_all: bool,
    replace_project_id: Option<&str>,
  ) -> std::result::Result<(), String> {
    let mut transaction = self
      .pool
      .begin()
      .await
      .map_err(|_| "Could not start PostgreSQL manifest transaction".to_string())?;
    sqlx::query("SELECT pg_advisory_xact_lock(7349210468821)")
      .execute(&mut *transaction)
      .await
      .map_err(|_| "Could not lock PostgreSQL manifest migration".to_string())?;
    migrate_postgres_manifest(&mut transaction).await?;

    if replace_all {
      let delete_result = if let Some(project_id) = replace_project_id {
        sqlx::query("DELETE FROM wado_manifest WHERE project_id = $1")
          .bind(project_id)
          .execute(&mut *transaction)
          .await
      } else {
        sqlx::query("DELETE FROM wado_manifest")
          .execute(&mut *transaction)
          .await
      };
      delete_result.map_err(|_| "Could not clear previous PostgreSQL manifest".to_string())?;
    }

    let mut batch_keys = HashSet::new();
    for entry in &entries {
      validate_manifest_entry(entry, storage_ids)?;
      if replace_project_id.is_some_and(|expected| entry.project_id.as_deref() != Some(expected)) {
        return Err("Manifest replacement entries must match projectId".to_string());
      }
      let key = (
        entry.project_id.clone().unwrap_or_default(),
        entry.study_instance_uid.clone(),
        entry.series_instance_uid.clone(),
        entry.sop_instance_uid.clone(),
      );
      if !batch_keys.insert(key) {
        return Err("Manifest contains duplicate DICOM UID tuples".to_string());
      }
    }

    for batch in entries.chunks(1000) {
      let mut query = QueryBuilder::<Postgres>::new(
        "INSERT INTO wado_manifest \
         (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) ",
      );
      query.push_values(batch, |mut row, entry| {
        row
          .push_bind(entry.project_id.as_deref().unwrap_or(""))
          .push_bind(&entry.study_instance_uid)
          .push_bind(&entry.series_instance_uid)
          .push_bind(&entry.sop_instance_uid)
          .push_bind(&entry.object.storage_id)
          .push_bind(&entry.object.object_key)
          .push_bind(&entry.object.version_id);
      });
      query.push(
        " ON CONFLICT (project_id, study_uid, series_uid, sop_uid) DO UPDATE SET \
         storage_id = EXCLUDED.storage_id, \
         object_key = EXCLUDED.object_key, \
         version_id = EXCLUDED.version_id",
      );
      query
        .build()
        .execute(&mut *transaction)
        .await
        .map_err(|_| "Could not import PostgreSQL manifest entries".to_string())?;
    }

    transaction
      .commit()
      .await
      .map_err(|_| "Could not commit PostgreSQL manifest replacement".to_string())
  }

  pub(super) async fn metrics(&self) -> std::result::Result<(f64, f64, f64), String> {
    sqlx::query_as::<_, (i64, i64, i64)>(
      "SELECT \
         (SELECT COUNT(*) FROM (SELECT project_id, study_uid \
           FROM wado_manifest GROUP BY project_id, study_uid) AS manifest_studies), \
         (SELECT COUNT(*) FROM (SELECT project_id, study_uid, series_uid \
           FROM wado_manifest GROUP BY project_id, study_uid, series_uid) AS manifest_series), \
         (SELECT COUNT(*) FROM wado_manifest)",
    )
    .fetch_one(&self.pool)
    .await
    .map(|(studies, series, instances)| (studies as f64, series as f64, instances as f64))
    .map_err(|_| "Manifest database metrics query failed".to_string())
  }

  pub(super) async fn metrics_for_project(
    &self,
    project_id: &str,
  ) -> std::result::Result<(f64, f64, f64), String> {
    sqlx::query_as::<_, (i64, i64, i64)>(
      "SELECT \
         (SELECT COUNT(*) FROM (SELECT study_uid FROM wado_manifest \
           WHERE project_id = $1 GROUP BY study_uid) AS manifest_studies), \
         (SELECT COUNT(*) FROM (SELECT study_uid, series_uid FROM wado_manifest \
           WHERE project_id = $1 GROUP BY study_uid, series_uid) AS manifest_series), \
         (SELECT COUNT(*) FROM wado_manifest WHERE project_id = $1)",
    )
    .bind(project_id)
    .fetch_one(&self.pool)
    .await
    .map(|(studies, series, instances)| (studies as f64, series as f64, instances as f64))
    .map_err(|_| "Manifest database metrics query failed".to_string())
  }

  pub(super) async fn get(
    &self,
    project_id: String,
    key: WadoInstanceKey,
  ) -> std::result::Result<Option<WadoObjectReference>, String> {
    sqlx::query_as::<_, (String, String, Option<String>)>(
      "SELECT storage_id, object_key, version_id FROM wado_manifest \
       WHERE project_id = $1 AND study_uid = $2 AND series_uid = $3 AND sop_uid = $4",
    )
    .bind(project_id)
    .bind(&key.0)
    .bind(&key.1)
    .bind(&key.2)
    .fetch_optional(&self.pool)
    .await
    .map(|reference| {
      reference.map(|(storage_id, object_key, version_id)| WadoObjectReference {
        storage_id,
        object_key,
        version_id,
      })
    })
    .map_err(|_| "Manifest database lookup failed".to_string())
  }

  pub(super) async fn study_instances(
    &self,
    project_id: String,
    study_uid: String,
  ) -> std::result::Result<Vec<WadoInstanceKey>, String> {
    sqlx::query_as::<_, WadoInstanceKey>(
      "SELECT study_uid, series_uid, sop_uid FROM wado_manifest \
       WHERE project_id = $1 AND study_uid = $2 ORDER BY series_uid, sop_uid",
    )
    .bind(project_id)
    .bind(study_uid)
    .fetch_all(&self.pool)
    .await
    .map_err(|_| "Manifest database query failed".to_string())
  }

  pub(super) async fn series_instances(
    &self,
    project_id: String,
    study_uid: String,
    series_uid: String,
  ) -> std::result::Result<Vec<WadoInstanceKey>, String> {
    sqlx::query_as::<_, WadoInstanceKey>(
      "SELECT study_uid, series_uid, sop_uid FROM wado_manifest \
       WHERE project_id = $1 AND study_uid = $2 AND series_uid = $3 ORDER BY sop_uid",
    )
    .bind(project_id)
    .bind(study_uid)
    .bind(series_uid)
    .fetch_all(&self.pool)
    .await
    .map_err(|_| "Manifest database query failed".to_string())
  }
}

fn migrate_sqlite_manifest(connection: &mut Connection) -> std::result::Result<(), String> {
  let transaction = connection
    .transaction()
    .map_err(|_| "Could not start SQLite manifest migration".to_string())?;
  transaction
    .execute_batch(&format!(
      "CREATE TABLE IF NOT EXISTS {MIGRATION_TABLE} (version INTEGER PRIMARY KEY) WITHOUT ROWID;"
    ))
    .map_err(|_| "Could not initialize SQLite manifest migrations".to_string())?;
  let finalized: bool = transaction
    .query_row(
      &format!("SELECT EXISTS(SELECT 1 FROM {MIGRATION_TABLE} WHERE version = ?1)"),
      [FINAL_SCHEMA_VERSION],
      |row| row.get(0),
    )
    .map_err(|_| "Could not inspect SQLite manifest migrations".to_string())?;

  if !finalized {
    transaction
      .execute_batch(
        "DROP TABLE IF EXISTS wado_manifest_migration_target;
         CREATE TABLE wado_manifest_migration_target (
           project_id TEXT NOT NULL,
           study_uid TEXT NOT NULL,
           series_uid TEXT NOT NULL,
           sop_uid TEXT NOT NULL,
           storage_id TEXT NOT NULL,
           object_key TEXT NOT NULL,
           version_id TEXT,
           PRIMARY KEY (project_id, study_uid, series_uid, sop_uid)
         ) WITHOUT ROWID;",
      )
      .map_err(|_| "Could not prepare SQLite manifest migration".to_string())?;

    if sqlite_table_exists(&transaction, "wado_manifest_v2")? {
      transaction
        .execute(
          "INSERT OR IGNORE INTO wado_manifest_migration_target \
           (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) \
           SELECT project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id \
           FROM wado_manifest_v2",
          [],
        )
        .map_err(|_| "Could not migrate transitional SQLite manifest".to_string())?;
    }

    if sqlite_table_exists(&transaction, "wado_manifest")? {
      let has_project_id = sqlite_column_exists(&transaction, "wado_manifest", "project_id")?;
      let copy_sql = if has_project_id {
        "INSERT OR IGNORE INTO wado_manifest_migration_target \
         (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) \
         SELECT project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id \
         FROM wado_manifest"
      } else {
        "INSERT OR IGNORE INTO wado_manifest_migration_target \
         (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) \
         SELECT '', study_uid, series_uid, sop_uid, storage_id, object_key, version_id \
         FROM wado_manifest"
      };
      transaction
        .execute(copy_sql, [])
        .map_err(|_| "Could not migrate legacy SQLite manifest".to_string())?;
    }

    transaction
      .execute_batch(
        "DROP TABLE IF EXISTS wado_manifest;
         DROP TABLE IF EXISTS wado_manifest_v2;
         ALTER TABLE wado_manifest_migration_target RENAME TO wado_manifest;",
      )
      .map_err(|_| "Could not finalize SQLite manifest migration".to_string())?;
    transaction
      .execute(
        &format!("INSERT OR IGNORE INTO {MIGRATION_TABLE}(version) VALUES (2)"),
        [],
      )
      .map_err(|_| "Could not record SQLite manifest migration".to_string())?;
    transaction
      .execute(
        &format!("INSERT OR IGNORE INTO {MIGRATION_TABLE}(version) VALUES (?1)"),
        [FINAL_SCHEMA_VERSION],
      )
      .map_err(|_| "Could not record SQLite manifest migration".to_string())?;
  } else {
    transaction
      .execute_batch(
        "CREATE TABLE IF NOT EXISTS wado_manifest (
           project_id TEXT NOT NULL,
           study_uid TEXT NOT NULL,
           series_uid TEXT NOT NULL,
           sop_uid TEXT NOT NULL,
           storage_id TEXT NOT NULL,
           object_key TEXT NOT NULL,
           version_id TEXT,
           PRIMARY KEY (project_id, study_uid, series_uid, sop_uid)
         ) WITHOUT ROWID;",
      )
      .map_err(|_| "Could not initialize SQLite manifest database".to_string())?;
  }

  transaction
    .commit()
    .map_err(|_| "Could not commit SQLite manifest migration".to_string())
}

fn sqlite_table_exists(
  connection: &Connection,
  table: &str,
) -> std::result::Result<bool, String> {
  connection
    .query_row(
      "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
      [table],
      |row| row.get(0),
    )
    .map_err(|_| "Could not inspect SQLite manifest schema".to_string())
}

fn sqlite_column_exists(
  connection: &Connection,
  table: &str,
  column: &str,
) -> std::result::Result<bool, String> {
  let mut statement = connection
    .prepare(&format!("PRAGMA table_info({table})"))
    .map_err(|_| "Could not inspect SQLite manifest columns".to_string())?;
  let rows = statement
    .query_map([], |row| row.get::<_, String>(1))
    .map_err(|_| "Could not inspect SQLite manifest columns".to_string())?;
  for name in rows {
    if name.map_err(|_| "Could not inspect SQLite manifest columns".to_string())? == column {
      return Ok(true);
    }
  }
  Ok(false)
}

fn ingest_sqlite_manifest(
  connection: &Connection,
  entries: Vec<WadoManifestEntry>,
  storage_ids: &HashSet<String>,
  replace_all: bool,
  replace_project_id: Option<&str>,
) -> std::result::Result<(), String> {
  let mut connection = connection
    .unchecked_transaction()
    .map_err(|_| "Could not start SQLite manifest transaction".to_string())?;
  if replace_all {
    let delete_result = if let Some(project_id) = replace_project_id {
      connection.execute("DELETE FROM wado_manifest WHERE project_id = ?1", [project_id])
    } else {
      connection.execute("DELETE FROM wado_manifest", [])
    };
    delete_result.map_err(|_| "Could not clear previous SQLite manifest".to_string())?;
  }

  let mut batch_keys = HashSet::new();
  for entry in entries {
    validate_manifest_entry(&entry, storage_ids)?;
    let project_id = entry.project_id.as_deref().unwrap_or("");
    if replace_project_id.is_some_and(|expected| expected != project_id) {
      return Err("Manifest replacement entries must match projectId".to_string());
    }
    let key = (
      project_id.to_string(),
      entry.study_instance_uid.clone(),
      entry.series_instance_uid.clone(),
      entry.sop_instance_uid.clone(),
    );
    if !batch_keys.insert(key) {
      return Err("Manifest contains duplicate DICOM UID tuples".to_string());
    }
    connection
      .execute(
        "INSERT INTO wado_manifest \
         (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(project_id, study_uid, series_uid, sop_uid) DO UPDATE SET \
           storage_id = excluded.storage_id, object_key = excluded.object_key, \
           version_id = excluded.version_id",
        params![
          project_id,
          entry.study_instance_uid,
          entry.series_instance_uid,
          entry.sop_instance_uid,
          entry.object.storage_id,
          entry.object.object_key,
          entry.object.version_id,
        ],
      )
      .map_err(|_| "Could not import SQLite manifest entry".to_string())?;
  }

  connection
    .commit()
    .map_err(|_| "Could not commit SQLite manifest replacement".to_string())
}

#[cfg(test)]
pub(super) fn ingest_test_manifest(
  database: &SqliteManifestDb,
  entries: Vec<WadoManifestEntry>,
  storage_ids: &HashSet<String>,
  replace_all: bool,
) -> std::result::Result<(), String> {
  database.ingest(entries, storage_ids, replace_all, None)
}

#[cfg(test)]
pub(super) fn ingest_test_manifest_for_project(
  database: &SqliteManifestDb,
  entries: Vec<WadoManifestEntry>,
  storage_ids: &HashSet<String>,
  replace_all: bool,
  project_id: Option<&str>,
) -> std::result::Result<(), String> {
  database.ingest(entries, storage_ids, replace_all, project_id)
}

async fn migrate_postgres_manifest(
  transaction: &mut sqlx::Transaction<'_, Postgres>,
) -> std::result::Result<(), String> {
  sqlx::query(
    "CREATE TABLE IF NOT EXISTS wado_manifest_migrations (version INTEGER PRIMARY KEY)",
  )
  .execute(&mut **transaction)
  .await
  .map_err(|_| "Could not initialize PostgreSQL manifest migrations".to_string())?;
  let finalized: bool = sqlx::query_scalar(
    "SELECT EXISTS(SELECT 1 FROM wado_manifest_migrations WHERE version = $1)",
  )
  .bind(FINAL_SCHEMA_VERSION)
  .fetch_one(&mut **transaction)
  .await
  .map_err(|_| "Could not inspect PostgreSQL manifest migrations".to_string())?;

  if !finalized {
    sqlx::query("DROP TABLE IF EXISTS wado_manifest_migration_target")
      .execute(&mut **transaction)
      .await
      .map_err(|_| "Could not prepare PostgreSQL manifest migration".to_string())?;
    sqlx::query(
      "CREATE TABLE wado_manifest_migration_target (
         project_id TEXT NOT NULL,
         study_uid TEXT NOT NULL,
         series_uid TEXT NOT NULL,
         sop_uid TEXT NOT NULL,
         storage_id TEXT NOT NULL,
         object_key TEXT NOT NULL,
         version_id TEXT,
         PRIMARY KEY (project_id, study_uid, series_uid, sop_uid)
       )",
    )
    .execute(&mut **transaction)
    .await
    .map_err(|_| "Could not prepare PostgreSQL manifest migration".to_string())?;

    let transitional_exists: bool = sqlx::query_scalar(
      "SELECT to_regclass('wado_manifest_v2') IS NOT NULL",
    )
    .fetch_one(&mut **transaction)
    .await
    .map_err(|_| "Could not inspect transitional PostgreSQL manifest".to_string())?;
    if transitional_exists {
      sqlx::query(
        "INSERT INTO wado_manifest_migration_target \
         (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) \
         SELECT project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id \
         FROM wado_manifest_v2 ON CONFLICT DO NOTHING",
      )
      .execute(&mut **transaction)
      .await
      .map_err(|_| "Could not migrate transitional PostgreSQL manifest".to_string())?;
    }

    let legacy_exists: bool = sqlx::query_scalar("SELECT to_regclass('wado_manifest') IS NOT NULL")
      .fetch_one(&mut **transaction)
      .await
      .map_err(|_| "Could not inspect legacy PostgreSQL manifest".to_string())?;
    if legacy_exists {
      let has_project_id: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'wado_manifest' \
         AND column_name = 'project_id')",
      )
      .fetch_one(&mut **transaction)
      .await
      .map_err(|_| "Could not inspect PostgreSQL manifest columns".to_string())?;
      let copy_sql = if has_project_id {
        "INSERT INTO wado_manifest_migration_target \
         (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) \
         SELECT project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id \
         FROM wado_manifest ON CONFLICT DO NOTHING"
      } else {
        "INSERT INTO wado_manifest_migration_target \
         (project_id, study_uid, series_uid, sop_uid, storage_id, object_key, version_id) \
         SELECT '', study_uid, series_uid, sop_uid, storage_id, object_key, version_id \
         FROM wado_manifest ON CONFLICT DO NOTHING"
      };
      sqlx::query(copy_sql)
        .execute(&mut **transaction)
        .await
        .map_err(|_| "Could not migrate legacy PostgreSQL manifest".to_string())?;
    }

    sqlx::query("DROP TABLE IF EXISTS wado_manifest")
      .execute(&mut **transaction)
      .await
      .map_err(|_| "Could not replace legacy PostgreSQL manifest".to_string())?;
    sqlx::query("DROP TABLE IF EXISTS wado_manifest_v2")
      .execute(&mut **transaction)
      .await
      .map_err(|_| "Could not remove transitional PostgreSQL manifest".to_string())?;
    sqlx::query("ALTER TABLE wado_manifest_migration_target RENAME TO wado_manifest")
      .execute(&mut **transaction)
      .await
      .map_err(|_| "Could not finalize PostgreSQL manifest migration".to_string())?;
    sqlx::query("INSERT INTO wado_manifest_migrations(version) VALUES (2) ON CONFLICT DO NOTHING")
      .execute(&mut **transaction)
      .await
      .map_err(|_| "Could not record PostgreSQL manifest migration".to_string())?;
    sqlx::query("INSERT INTO wado_manifest_migrations(version) VALUES ($1) ON CONFLICT DO NOTHING")
      .bind(FINAL_SCHEMA_VERSION)
      .execute(&mut **transaction)
      .await
      .map_err(|_| "Could not record PostgreSQL manifest migration".to_string())?;
  } else {
    sqlx::query(
      "CREATE TABLE IF NOT EXISTS wado_manifest (
         project_id TEXT NOT NULL,
         study_uid TEXT NOT NULL,
         series_uid TEXT NOT NULL,
         sop_uid TEXT NOT NULL,
         storage_id TEXT NOT NULL,
         object_key TEXT NOT NULL,
         version_id TEXT,
         PRIMARY KEY (project_id, study_uid, series_uid, sop_uid)
       )",
    )
    .execute(&mut **transaction)
    .await
    .map_err(|_| "Could not initialize PostgreSQL manifest database".to_string())?;
  }
  Ok(())
}

pub(super) fn validate_manifest_entry(
  entry: &WadoManifestEntry,
  storage_ids: &HashSet<String>,
) -> std::result::Result<(), String> {
  if entry.study_instance_uid.is_empty()
    || entry.series_instance_uid.is_empty()
    || entry.sop_instance_uid.is_empty()
    || entry.object.object_key.is_empty()
  {
    return Err("Manifest entries require DICOM UIDs and an object key".to_string());
  }
  if entry.project_id.as_deref().is_some_and(|project_id| {
    project_id.is_empty()
      || project_id.len() > 64
      || !project_id
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
  }) {
    return Err("projectId must contain 1-64 ASCII letters, digits, hyphens, or underscores".to_string());
  }
  if !storage_ids.contains(&entry.object.storage_id) {
    return Err("Manifest entry references an unknown storageId".to_string());
  }
  if entry.object.version_id.as_deref() == Some("") {
    return Err("versionId must be omitted or non-empty".to_string());
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::env;

  #[test]
  fn migrates_intermediate_v2_table_into_canonical_manifest() {
    let mut connection = Connection::open_in_memory().unwrap();
    connection
      .execute_batch(
        "CREATE TABLE wado_manifest_migrations (version INTEGER PRIMARY KEY);
         INSERT INTO wado_manifest_migrations VALUES (2);
         CREATE TABLE wado_manifest (
           study_uid TEXT NOT NULL,
           series_uid TEXT NOT NULL,
           sop_uid TEXT NOT NULL,
           storage_id TEXT NOT NULL,
           object_key TEXT NOT NULL,
           version_id TEXT,
           PRIMARY KEY (study_uid, series_uid, sop_uid)
         ) WITHOUT ROWID;
         INSERT INTO wado_manifest VALUES (
           '1.2.3', '1.2.3.4', '1.2.3.4.5', 'store', 'legacy-stale', NULL
         );
         CREATE TABLE wado_manifest_v2 (
           project_id TEXT NOT NULL,
           study_uid TEXT NOT NULL,
           series_uid TEXT NOT NULL,
           sop_uid TEXT NOT NULL,
           storage_id TEXT NOT NULL,
           object_key TEXT NOT NULL,
           version_id TEXT,
           PRIMARY KEY (project_id, study_uid, series_uid, sop_uid)
         ) WITHOUT ROWID;
         INSERT INTO wado_manifest_v2 VALUES (
           '', '1.2.3', '1.2.3.4', '1.2.3.4.5', 'store', 'v2-current', NULL
         );
         INSERT INTO wado_manifest_v2 VALUES (
           'project-a', '1.2.3', '1.2.3.4', '1.2.3.4.5', 'store', 'tenant-entry', 'v1'
         );",
      )
      .unwrap();

    migrate_sqlite_manifest(&mut connection).unwrap();

    let default_object_key: String = connection
      .query_row(
        "SELECT object_key FROM wado_manifest WHERE project_id = ''",
        [],
        |row| row.get(0),
      )
      .unwrap();
    let tenant_object_key: String = connection
      .query_row(
        "SELECT object_key FROM wado_manifest WHERE project_id = 'project-a'",
        [],
        |row| row.get(0),
      )
      .unwrap();

    assert_eq!(default_object_key, "v2-current");
    assert_eq!(tenant_object_key, "tenant-entry");
    assert!(!sqlite_table_exists(&connection, "wado_manifest_v2").unwrap());
    let version_two: bool = connection
      .query_row(
        "SELECT EXISTS(SELECT 1 FROM wado_manifest_migrations WHERE version = 2)",
        [],
        |row| row.get(0),
      )
      .unwrap();
    let final_version: bool = connection
      .query_row(
        "SELECT EXISTS(SELECT 1 FROM wado_manifest_migrations WHERE version = 3)",
        [],
        |row| row.get(0),
      )
      .unwrap();
    assert!(version_two);
    assert!(final_version);
  }

  #[tokio::test]
  #[ignore = "requires WADO_TEST_DATABASE_URL pointing to a disposable PostgreSQL database"]
  async fn postgres_migrates_legacy_and_v2_tables_and_scopes_metrics() {
    let database_url = env::var("WADO_TEST_DATABASE_URL")
      .expect("WADO_TEST_DATABASE_URL must point to a disposable PostgreSQL database");
    let admin_pool = PgPoolOptions::new()
      .max_connections(1)
      .connect(&database_url)
      .await
      .unwrap();
    let schema = format!("wado_manifest_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA \"{schema}\""))
      .execute(&admin_pool)
      .await
      .unwrap();

    let connection_schema = schema.clone();
    let pool = PgPoolOptions::new()
      .max_connections(2)
      .after_connect(move |connection, _| {
        let schema = connection_schema.clone();
        Box::pin(async move {
          sqlx::query(&format!("SET search_path TO \"{schema}\""))
            .execute(connection)
            .await?;
          Ok(())
        })
      })
      .connect(&database_url)
      .await
      .unwrap();

    sqlx::query(
      "CREATE TABLE wado_manifest (
         study_uid TEXT NOT NULL,
         series_uid TEXT NOT NULL,
         sop_uid TEXT NOT NULL,
         storage_id TEXT NOT NULL,
         object_key TEXT NOT NULL,
         version_id TEXT,
         PRIMARY KEY (study_uid, series_uid, sop_uid)
       )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
      "INSERT INTO wado_manifest VALUES
       ('2.2.3', '2.2.3.4', '2.2.3.4.5', 'store', 'legacy-object', NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
      "CREATE TABLE wado_manifest_v2 (
         project_id TEXT NOT NULL,
         study_uid TEXT NOT NULL,
         series_uid TEXT NOT NULL,
         sop_uid TEXT NOT NULL,
         storage_id TEXT NOT NULL,
         object_key TEXT NOT NULL,
         version_id TEXT,
         PRIMARY KEY (project_id, study_uid, series_uid, sop_uid)
       )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
      "INSERT INTO wado_manifest_v2 VALUES
       ('project-a', '1.2.3', '1.2.3.4', '1.2.3.4.5', 'store', 'v2-object', 'v2-version')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let database = PostgresManifestDb { pool: pool.clone() };
    let storage_ids = HashSet::from(["store".to_string()]);
    let mut new_entry = WadoManifestEntry {
      project_id: Some("project-b".to_string()),
      study_instance_uid: "3.2.1".to_string(),
      series_instance_uid: "3.2.1.4".to_string(),
      sop_instance_uid: "3.2.1.4.5".to_string(),
      object: WadoObjectReference {
        storage_id: "store".to_string(),
        object_key: "new-object".to_string(),
        version_id: Some("new-version".to_string()),
      },
    };
    database
      .ingest(vec![new_entry.clone()], &storage_ids, false, None)
      .await
      .unwrap();

    let v2_object = database
      .get(
        "project-a".to_string(),
        ("1.2.3".to_string(), "1.2.3.4".to_string(), "1.2.3.4.5".to_string()),
      )
      .await
      .unwrap()
      .unwrap();
    assert_eq!(v2_object.object_key, "v2-object");
    assert_eq!(v2_object.version_id.as_deref(), Some("v2-version"));
    let legacy_object = database
      .get(
        String::new(),
        ("2.2.3".to_string(), "2.2.3.4".to_string(), "2.2.3.4.5".to_string()),
      )
      .await
      .unwrap()
      .unwrap();
    assert_eq!(legacy_object.object_key, "legacy-object");
    let project_b_counts = database.metrics_for_project("project-b").await.unwrap();
    assert_eq!(project_b_counts, (1.0, 1.0, 1.0));

    let migration_versions = sqlx::query_scalar::<_, i32>(
      "SELECT version FROM wado_manifest_migrations ORDER BY version",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(migration_versions, vec![2, FINAL_SCHEMA_VERSION as i32]);
    let transitional_exists: bool =
      sqlx::query_scalar("SELECT to_regclass('wado_manifest_v2') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!transitional_exists);

    new_entry.object.object_key = "updated-object".to_string();
    database
      .ingest(vec![new_entry], &storage_ids, false, None)
      .await
      .unwrap();
    let updated = database
      .get(
        "project-b".to_string(),
        ("3.2.1".to_string(), "3.2.1.4".to_string(), "3.2.1.4.5".to_string()),
      )
      .await
      .unwrap()
      .unwrap();
    assert_eq!(updated.object_key, "updated-object");

    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
      .execute(&admin_pool)
      .await
      .unwrap();
    admin_pool.close().await;
  }
}
