//! SQLite-backed metadata store (PRD §13).
//!
//! The store is the app's memory, never its source of truth: Docker and the
//! running tunnels are reconciled against it at startup (§12.3).

use crate::core::config::harden_file;
use crate::core::error::{Error, Result};
use crate::core::model::*;
use crate::core::sql::profile::{AccessMode, QueryHistoryEntry, SqlConnectionProfile, TlsMode};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::path::Path;
use std::sync::Mutex;

pub struct Store {
    conn: Mutex<Connection>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        harden_file(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        Ok(store)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.migrate()?;
        Ok(store)
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let guard = self.conn.lock().expect("store mutex poisoned");
        f(&guard)
    }

    fn migrate(&self) -> Result<()> {
        self.with(|c| {
            c.execute_batch(
                r#"
CREATE TABLE IF NOT EXISTS targets (
    id                   TEXT PRIMARY KEY,
    kind                 TEXT NOT NULL,
    display_name         TEXT NOT NULL UNIQUE,
    host                 TEXT,
    ssh_port             INTEGER,
    ssh_username         TEXT,
    auth_type            TEXT,
    identity_path        TEXT,
    docker_command       TEXT NOT NULL DEFAULT 'docker',
    host_key_fingerprint TEXT,
    created_at           TEXT NOT NULL,
    last_connected_at    TEXT
);

CREATE TABLE IF NOT EXISTS engines (
    id             TEXT PRIMARY KEY,
    target_id      TEXT NOT NULL REFERENCES targets(id) ON DELETE CASCADE,
    engine         TEXT NOT NULL,
    major_version  TEXT NOT NULL,
    image          TEXT NOT NULL,
    container_name TEXT NOT NULL,
    volume_name    TEXT NOT NULL,
    bind_address   TEXT NOT NULL,
    host_port      INTEGER NOT NULL,
    console_port   INTEGER,
    admin_user     TEXT NOT NULL,
    credential_ref TEXT NOT NULL,
    managed        INTEGER NOT NULL,
    created_at     TEXT NOT NULL,
    UNIQUE (target_id, engine, major_version)
);

CREATE TABLE IF NOT EXISTS databases (
    id                           TEXT PRIMARY KEY,
    engine_instance_id           TEXT NOT NULL REFERENCES engines(id) ON DELETE CASCADE,
    project_name                 TEXT NOT NULL,
    database_name                TEXT NOT NULL,
    username                     TEXT NOT NULL,
    credential_ref               TEXT NOT NULL,
    preferred_local_tunnel_port  INTEGER,
    created_at                   TEXT NOT NULL,
    last_connection_test_at      TEXT,
    last_backup_at               TEXT,
    UNIQUE (engine_instance_id, database_name),
    UNIQUE (engine_instance_id, username)
);

CREATE TABLE IF NOT EXISTS buckets (
    id                           TEXT PRIMARY KEY,
    engine_instance_id           TEXT NOT NULL REFERENCES engines(id) ON DELETE CASCADE,
    project_name                 TEXT NOT NULL,
    bucket_name                  TEXT NOT NULL,
    access_key                   TEXT NOT NULL,
    credential_ref               TEXT NOT NULL,
    preferred_local_tunnel_port  INTEGER,
    created_at                   TEXT NOT NULL,
    last_connection_test_at      TEXT,
    last_backup_at               TEXT,
    UNIQUE (engine_instance_id, bucket_name),
    UNIQUE (engine_instance_id, access_key)
);

-- Tunnels and backups belong to a project resource, which is a database on a
-- PostgreSQL engine and a bucket on a MinIO engine. The two resource tables
-- have separate primary keys, so referential integrity is enforced by the
-- deleting use case rather than by a foreign key.
CREATE TABLE IF NOT EXISTS tunnels (
    id            TEXT PRIMARY KEY,
    resource_id   TEXT NOT NULL,
    resource_kind TEXT NOT NULL,
    local_host    TEXT NOT NULL,
    local_port    INTEGER NOT NULL,
    remote_host   TEXT NOT NULL,
    remote_port   INTEGER NOT NULL,
    pid           INTEGER,
    pid_file_path TEXT NOT NULL,
    status        TEXT NOT NULL,
    started_at    TEXT NOT NULL,
    stopped_at    TEXT
);
CREATE INDEX IF NOT EXISTS tunnels_by_resource ON tunnels(resource_id);

CREATE TABLE IF NOT EXISTS backups (
    id               TEXT PRIMARY KEY,
    resource_id      TEXT NOT NULL,
    resource_kind    TEXT NOT NULL,
    storage_location TEXT NOT NULL,
    file_name        TEXT NOT NULL,
    format           TEXT NOT NULL,
    size             INTEGER NOT NULL,
    checksum         TEXT NOT NULL,
    status           TEXT NOT NULL,
    created_at       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS backups_by_resource ON backups(resource_id, created_at DESC);

CREATE TABLE IF NOT EXISTS activity (
    id               TEXT PRIMARY KEY,
    target_id        TEXT,
    resource_type    TEXT NOT NULL,
    resource_id      TEXT,
    action           TEXT NOT NULL,
    origin           TEXT NOT NULL,
    status           TEXT NOT NULL,
    redacted_summary TEXT NOT NULL,
    steps            TEXT NOT NULL DEFAULT '[]',
    started_at       TEXT NOT NULL,
    completed_at     TEXT
);
CREATE INDEX IF NOT EXISTS activity_recent ON activity(started_at DESC);

CREATE TABLE IF NOT EXISTS sql_connection_profiles (
    id                      TEXT PRIMARY KEY,
    name                    TEXT NOT NULL UNIQUE,
    host                    TEXT NOT NULL,
    port                    INTEGER NOT NULL,
    database_name           TEXT NOT NULL,
    username                TEXT NOT NULL,
    tls_mode                TEXT NOT NULL,
    access_mode             TEXT NOT NULL,
    credential_ref          TEXT,
    root_ca_path            TEXT,
    client_certificate_path TEXT,
    client_key_path         TEXT,
    connect_timeout_ms      INTEGER NOT NULL,
    query_timeout_ms        INTEGER NOT NULL,
    application_name        TEXT NOT NULL,
    history_text            INTEGER NOT NULL,
    preview_rows            INTEGER NOT NULL,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sql_query_history (
    id            TEXT PRIMARY KEY,
    profile_id    TEXT REFERENCES sql_connection_profiles(id) ON DELETE SET NULL,
    profile_label TEXT NOT NULL,
    executed_at   TEXT NOT NULL,
    success       INTEGER NOT NULL,
    elapsed_ms    INTEGER NOT NULL,
    row_count     INTEGER NOT NULL,
    query_text    TEXT
);
CREATE INDEX IF NOT EXISTS sql_history_recent
    ON sql_query_history(executed_at DESC);
"#,
            )?;
            Ok(())
        })
    }

    // -- targets ------------------------------------------------------------

    pub fn insert_target(&self, t: &Target) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO targets (id, kind, display_name, host, ssh_port, ssh_username,
                                      auth_type, identity_path, docker_command,
                                      host_key_fingerprint, created_at, last_connected_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    t.id,
                    t.kind.as_str(),
                    t.display_name,
                    t.host,
                    t.ssh_port,
                    t.ssh_username,
                    t.auth_type.map(|a| a.as_str()),
                    t.identity_path,
                    t.docker_command,
                    t.host_key_fingerprint,
                    ts(&t.created_at),
                    t.last_connected_at.as_ref().map(ts),
                ],
            )
            .map_err(|e| {
                unique_conflict(
                    e,
                    &format!("Target 이름 `{}`은(는) 이미 사용 중입니다.", t.display_name),
                )
            })?;
            Ok(())
        })
    }

    pub fn update_target(&self, t: &Target) -> Result<()> {
        self.with(|c| {
            let n = c
                .execute(
                    "UPDATE targets SET kind=?2, display_name=?3, host=?4, ssh_port=?5,
                        ssh_username=?6, auth_type=?7, identity_path=?8, docker_command=?9,
                        host_key_fingerprint=?10, last_connected_at=?11
                 WHERE id=?1",
                    params![
                        t.id,
                        t.kind.as_str(),
                        t.display_name,
                        t.host,
                        t.ssh_port,
                        t.ssh_username,
                        t.auth_type.map(|a| a.as_str()),
                        t.identity_path,
                        t.docker_command,
                        t.host_key_fingerprint,
                        t.last_connected_at.as_ref().map(ts),
                    ],
                )
                .map_err(|e| {
                    unique_conflict(
                        e,
                        &format!("Target 이름 `{}`은(는) 이미 사용 중입니다.", t.display_name),
                    )
                })?;
            if n == 0 {
                return Err(Error::NotFound(format!(
                    "Target `{}`을(를) 찾을 수 없습니다.",
                    t.id
                )));
            }
            Ok(())
        })
    }

    pub fn delete_target(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM targets WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    pub fn list_targets(&self) -> Result<Vec<Target>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM targets ORDER BY kind, display_name")?;
            let rows = stmt.query_map([], row_target)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Resolve by id first, then by display name — every CLI subcommand accepts
    /// either form.
    pub fn find_target(&self, key: &str) -> Result<Option<Target>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT * FROM targets WHERE id=?1 OR display_name=?1 LIMIT 1")?;
            Ok(stmt.query_row(params![key], row_target).optional()?)
        })
    }

    pub fn require_target(&self, key: &str) -> Result<Target> {
        self.find_target(key)?
            .ok_or_else(|| Error::NotFound(format!("Target `{key}`을(를) 찾을 수 없습니다.")))
    }

    // -- engines ------------------------------------------------------------

    pub fn insert_engine(&self, e: &EngineInstance) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO engines (id, target_id, engine, major_version, image, container_name,
                                      volume_name, bind_address, host_port, console_port,
                                      admin_user, credential_ref, managed, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    e.id,
                    e.target_id,
                    e.engine.as_str(),
                    e.major_version,
                    e.image,
                    e.container_name,
                    e.volume_name,
                    e.bind_address,
                    e.host_port,
                    e.console_port,
                    e.admin_user,
                    e.credential_ref,
                    e.managed as i32,
                    ts(&e.created_at),
                ],
            )
            .map_err(|err| {
                unique_conflict(
                    err,
                    &format!(
                        "해당 Target에는 이미 {} {} 엔진이 등록되어 있습니다.",
                        e.engine.as_str(),
                        e.major_version
                    ),
                )
            })?;
            Ok(())
        })
    }

    pub fn delete_engine(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM engines WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    /// Remove an engine and its resource metadata in one transaction.
    pub fn delete_engine_with_metadata(&self, id: &str) -> Result<()> {
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            for table in ["tunnels", "backups"] {
                tx.execute(
                    &format!(
                        "DELETE FROM {table}
                         WHERE (resource_kind='database' AND resource_id IN
                                (SELECT id FROM databases WHERE engine_instance_id=?1))
                            OR (resource_kind='bucket' AND resource_id IN
                                (SELECT id FROM buckets WHERE engine_instance_id=?1))"
                    ),
                    params![id],
                )?;
            }
            if tx.execute("DELETE FROM engines WHERE id=?1", params![id])? == 0 {
                return Err(Error::NotFound(format!(
                    "엔진 `{id}`을(를) 찾을 수 없습니다."
                )));
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_engines(&self) -> Result<Vec<EngineInstance>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT * FROM engines ORDER BY target_id, engine, major_version")?;
            let rows = stmt.query_map([], row_engine)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn list_engines_for_target(&self, target_id: &str) -> Result<Vec<EngineInstance>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM engines WHERE target_id=?1 ORDER BY engine, major_version",
            )?;
            let rows = stmt.query_map(params![target_id], row_engine)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn find_engine(
        &self,
        target_id: &str,
        engine: EngineKind,
        major_version: &str,
    ) -> Result<Option<EngineInstance>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM engines WHERE target_id=?1 AND engine=?2 AND major_version=?3",
            )?;
            Ok(stmt
                .query_row(
                    params![target_id, engine.as_str(), major_version],
                    row_engine,
                )
                .optional()?)
        })
    }

    pub fn get_engine(&self, id: &str) -> Result<EngineInstance> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM engines WHERE id=?1")?;
            stmt.query_row(params![id], row_engine)
                .optional()?
                .ok_or_else(|| Error::NotFound(format!("엔진 `{id}`을(를) 찾을 수 없습니다.")))
        })
    }

    // -- databases ----------------------------------------------------------

    pub fn insert_database(&self, d: &ManagedDatabase) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO databases (id, engine_instance_id, project_name, database_name,
                                        username, credential_ref, preferred_local_tunnel_port,
                                        created_at, last_connection_test_at, last_backup_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    d.id,
                    d.engine_instance_id,
                    d.project_name,
                    d.database_name,
                    d.username,
                    d.credential_ref,
                    d.preferred_local_tunnel_port,
                    ts(&d.created_at),
                    d.last_connection_test_at.as_ref().map(ts),
                    d.last_backup_at.as_ref().map(ts),
                ],
            )
            .map_err(|e| {
                unique_conflict(
                    e,
                    &format!(
                        "이 엔진에는 이미 `{}` DB 또는 `{}` 계정이 있습니다.",
                        d.database_name, d.username
                    ),
                )
            })?;
            Ok(())
        })
    }

    pub fn update_database(&self, d: &ManagedDatabase) -> Result<()> {
        self.with(|c| {
            let n = c.execute(
                "UPDATE databases SET project_name=?2, database_name=?3, username=?4,
                        credential_ref=?5, preferred_local_tunnel_port=?6,
                        last_connection_test_at=?7, last_backup_at=?8
                 WHERE id=?1",
                params![
                    d.id,
                    d.project_name,
                    d.database_name,
                    d.username,
                    d.credential_ref,
                    d.preferred_local_tunnel_port,
                    d.last_connection_test_at.as_ref().map(ts),
                    d.last_backup_at.as_ref().map(ts),
                ],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!(
                    "DB `{}`을(를) 찾을 수 없습니다.",
                    d.id
                )));
            }
            Ok(())
        })
    }

    pub fn update_database_backup_time(&self, id: &str, timestamp: &DateTime<Utc>) -> Result<()> {
        self.with(|c| {
            let n = c.execute(
                "UPDATE databases SET last_backup_at=?2 WHERE id=?1",
                params![id, ts(timestamp)],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!(
                    "DB `{id}`을(를) 찾을 수 없습니다."
                )));
            }
            Ok(())
        })
    }

    pub fn delete_database(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM databases WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    pub fn list_databases(&self) -> Result<Vec<ManagedDatabase>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM databases ORDER BY database_name")?;
            let rows = stmt.query_map([], row_database)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn list_databases_for_engine(&self, engine_id: &str) -> Result<Vec<ManagedDatabase>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM databases WHERE engine_instance_id=?1 ORDER BY database_name",
            )?;
            let rows = stmt.query_map(params![engine_id], row_database)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// By id, or by database name when unambiguous. A name that exists on more
    /// than one target is a `Conflict`, never a silent pick.
    pub fn find_database(&self, key: &str) -> Result<Option<ManagedDatabase>> {
        self.with(|c| {
            let mut by_id = c.prepare("SELECT * FROM databases WHERE id=?1")?;
            if let Some(d) = by_id.query_row(params![key], row_database).optional()? {
                return Ok(Some(d));
            }
            let mut stmt = c.prepare("SELECT * FROM databases WHERE database_name=?1")?;
            let matches = stmt
                .query_map(params![key], row_database)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            match matches.len() {
                0 => Ok(None),
                1 => Ok(matches.into_iter().next()),
                _ => Err(Error::Conflict(format!(
                    "`{key}` DB가 여러 Target에 있습니다. `--target`으로 대상을 지정하세요."
                ))),
            }
        })
    }

    pub fn find_database_on_engine(
        &self,
        engine_id: &str,
        name: &str,
    ) -> Result<Option<ManagedDatabase>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM databases WHERE engine_instance_id=?1 AND database_name=?2",
            )?;
            Ok(stmt
                .query_row(params![engine_id, name], row_database)
                .optional()?)
        })
    }

    pub fn require_database(&self, key: &str) -> Result<ManagedDatabase> {
        self.find_database(key)?
            .ok_or_else(|| Error::NotFound(format!("DB `{key}`을(를) 찾을 수 없습니다.")))
    }

    /// Ports already reserved by another project resource, so a new
    /// reservation cannot collide inside the app itself (TUN-009).
    pub fn reserved_tunnel_ports(&self) -> Result<Vec<u16>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT preferred_local_tunnel_port FROM databases
                 WHERE preferred_local_tunnel_port IS NOT NULL
                 UNION
                 SELECT preferred_local_tunnel_port FROM buckets
                 WHERE preferred_local_tunnel_port IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, u16>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // -- buckets ------------------------------------------------------------

    pub fn insert_bucket(&self, b: &ManagedBucket) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO buckets (id, engine_instance_id, project_name, bucket_name,
                                      access_key, credential_ref, preferred_local_tunnel_port,
                                      created_at, last_connection_test_at, last_backup_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    b.id,
                    b.engine_instance_id,
                    b.project_name,
                    b.bucket_name,
                    b.access_key,
                    b.credential_ref,
                    b.preferred_local_tunnel_port,
                    ts(&b.created_at),
                    b.last_connection_test_at.as_ref().map(ts),
                    b.last_backup_at.as_ref().map(ts),
                ],
            )
            .map_err(|e| {
                unique_conflict(
                    e,
                    &format!(
                        "이 엔진에는 이미 `{}` 버킷 또는 `{}` 액세스 키가 있습니다.",
                        b.bucket_name, b.access_key
                    ),
                )
            })?;
            Ok(())
        })
    }

    pub fn update_bucket(&self, b: &ManagedBucket) -> Result<()> {
        self.with(|c| {
            let n = c.execute(
                "UPDATE buckets SET project_name=?2, bucket_name=?3, access_key=?4,
                        credential_ref=?5, preferred_local_tunnel_port=?6,
                        last_connection_test_at=?7, last_backup_at=?8
                 WHERE id=?1",
                params![
                    b.id,
                    b.project_name,
                    b.bucket_name,
                    b.access_key,
                    b.credential_ref,
                    b.preferred_local_tunnel_port,
                    b.last_connection_test_at.as_ref().map(ts),
                    b.last_backup_at.as_ref().map(ts),
                ],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!(
                    "버킷 `{}`을(를) 찾을 수 없습니다.",
                    b.id
                )));
            }
            Ok(())
        })
    }

    pub fn update_bucket_backup_time(&self, id: &str, timestamp: &DateTime<Utc>) -> Result<()> {
        self.with(|c| {
            let n = c.execute(
                "UPDATE buckets SET last_backup_at=?2 WHERE id=?1",
                params![id, ts(timestamp)],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!(
                    "버킷 `{id}`을(를) 찾을 수 없습니다."
                )));
            }
            Ok(())
        })
    }

    pub fn delete_bucket(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM buckets WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    pub fn list_buckets(&self) -> Result<Vec<ManagedBucket>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM buckets ORDER BY bucket_name")?;
            let rows = stmt.query_map([], row_bucket)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn list_buckets_for_engine(&self, engine_id: &str) -> Result<Vec<ManagedBucket>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM buckets WHERE engine_instance_id=?1 ORDER BY bucket_name",
            )?;
            let rows = stmt.query_map(params![engine_id], row_bucket)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// By id, or by bucket name when unambiguous.
    pub fn find_bucket(&self, key: &str) -> Result<Option<ManagedBucket>> {
        self.with(|c| {
            let mut by_id = c.prepare("SELECT * FROM buckets WHERE id=?1")?;
            if let Some(b) = by_id.query_row(params![key], row_bucket).optional()? {
                return Ok(Some(b));
            }
            let mut stmt = c.prepare("SELECT * FROM buckets WHERE bucket_name=?1")?;
            let matches = stmt
                .query_map(params![key], row_bucket)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            match matches.len() {
                0 => Ok(None),
                1 => Ok(matches.into_iter().next()),
                _ => Err(Error::Conflict(format!(
                    "`{key}` 버킷이 여러 Target에 있습니다. `--target`으로 대상을 지정하세요."
                ))),
            }
        })
    }

    pub fn find_bucket_on_engine(
        &self,
        engine_id: &str,
        name: &str,
    ) -> Result<Option<ManagedBucket>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT * FROM buckets WHERE engine_instance_id=?1 AND bucket_name=?2")?;
            Ok(stmt
                .query_row(params![engine_id, name], row_bucket)
                .optional()?)
        })
    }

    pub fn require_bucket(&self, key: &str) -> Result<ManagedBucket> {
        self.find_bucket(key)?
            .ok_or_else(|| Error::NotFound(format!("버킷 `{key}`을(를) 찾을 수 없습니다.")))
    }

    // -- tunnels ------------------------------------------------------------

    pub fn upsert_tunnel(&self, t: &TunnelSession) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO tunnels (id, resource_id, resource_kind, local_host, local_port,
                                      remote_host, remote_port, pid, pid_file_path, status,
                                      started_at, stopped_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(id) DO UPDATE SET
                    local_host=excluded.local_host, local_port=excluded.local_port,
                    remote_host=excluded.remote_host, remote_port=excluded.remote_port,
                    pid=excluded.pid, pid_file_path=excluded.pid_file_path,
                    status=excluded.status, started_at=excluded.started_at,
                    stopped_at=excluded.stopped_at",
                params![
                    t.id,
                    t.resource_id,
                    t.resource_kind.as_str(),
                    t.local_host,
                    t.local_port,
                    t.remote_host,
                    t.remote_port,
                    t.pid,
                    t.pid_file_path,
                    t.status.as_str(),
                    ts(&t.started_at),
                    t.stopped_at.as_ref().map(ts),
                ],
            )?;
            Ok(())
        })
    }

    pub fn list_tunnels(&self) -> Result<Vec<TunnelSession>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM tunnels ORDER BY started_at DESC")?;
            let rows = stmt.query_map([], row_tunnel)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    /// Most recent session for a project resource, whatever its status.
    pub fn latest_tunnel(&self, resource_id: &str) -> Result<Option<TunnelSession>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM tunnels WHERE resource_id=?1 ORDER BY started_at DESC LIMIT 1",
            )?;
            Ok(stmt
                .query_row(params![resource_id], row_tunnel)
                .optional()?)
        })
    }

    pub fn active_tunnels(&self) -> Result<Vec<TunnelSession>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM tunnels WHERE status='active'")?;
            let rows = stmt.query_map([], row_tunnel)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn delete_tunnel(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM tunnels WHERE id=?1", params![id])?;
            Ok(())
        })
    }

    pub fn delete_tunnels_for_resource(&self, resource_id: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM tunnels WHERE resource_id=?1",
                params![resource_id],
            )?;
            Ok(())
        })
    }

    // -- backups ------------------------------------------------------------

    pub fn insert_backup(&self, b: &BackupRecord) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO backups (id, resource_id, resource_kind, storage_location, file_name,
                                      format, size, checksum, status, created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 ON CONFLICT(id) DO UPDATE SET
                    size=excluded.size, checksum=excluded.checksum, status=excluded.status",
                params![
                    b.id,
                    b.resource_id,
                    b.resource_kind.as_str(),
                    b.storage_location,
                    b.file_name,
                    b.format.as_str(),
                    b.size,
                    b.checksum,
                    b.status.as_str(),
                    ts(&b.created_at),
                ],
            )?;
            Ok(())
        })
    }

    pub fn list_backups(&self, resource_id: Option<&str>) -> Result<Vec<BackupRecord>> {
        self.with(|c| match resource_id {
            Some(id) => {
                let mut stmt = c.prepare(
                    "SELECT * FROM backups WHERE resource_id=?1 ORDER BY created_at DESC",
                )?;
                let rows = stmt.query_map(params![id], row_backup)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
            None => {
                let mut stmt = c.prepare("SELECT * FROM backups ORDER BY created_at DESC")?;
                let rows = stmt.query_map([], row_backup)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
        })
    }

    pub fn find_backup(&self, id: &str) -> Result<Option<BackupRecord>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT * FROM backups WHERE id=?1")?;
            Ok(stmt.query_row(params![id], row_backup).optional()?)
        })
    }

    pub fn delete_backups_for_resource(&self, resource_id: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM backups WHERE resource_id=?1",
                params![resource_id],
            )?;
            Ok(())
        })
    }

    // -- activity -----------------------------------------------------------

    pub fn upsert_activity(&self, a: &ActivityRecord) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO activity (id, target_id, resource_type, resource_id, action, origin,
                                       status, redacted_summary, steps, started_at, completed_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                 ON CONFLICT(id) DO UPDATE SET
                    status=excluded.status, redacted_summary=excluded.redacted_summary,
                    steps=excluded.steps, completed_at=excluded.completed_at",
                params![
                    a.id,
                    a.target_id,
                    a.resource_type,
                    a.resource_id,
                    a.action,
                    a.origin.as_str(),
                    a.status.as_str(),
                    a.redacted_summary,
                    serde_json::to_string(&a.steps)?,
                    ts(&a.started_at),
                    a.completed_at.as_ref().map(ts),
                ],
            )?;
            Ok(())
        })
    }

    pub fn list_activity(&self, limit: usize) -> Result<Vec<ActivityRecord>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT * FROM activity ORDER BY started_at DESC, rowid DESC LIMIT ?1")?;
            let rows = stmt.query_map(params![limit as i64], row_activity)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    // -- SQL connection profiles -------------------------------------------

    pub fn insert_sql_profile(&self, p: &SqlConnectionProfile) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO sql_connection_profiles (
                    id, name, host, port, database_name, username, tls_mode, access_mode,
                    credential_ref, root_ca_path, client_certificate_path, client_key_path,
                    connect_timeout_ms, query_timeout_ms, application_name, history_text,
                    preview_rows, created_at, updated_at
                 ) VALUES (
                    ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19
                 )",
                params![
                    p.id,
                    p.name,
                    p.host,
                    p.port,
                    p.database,
                    p.username,
                    p.tls_mode.as_str(),
                    p.access_mode.as_str(),
                    p.credential_ref,
                    p.root_ca_path
                        .as_ref()
                        .map(|v| v.to_string_lossy().into_owned()),
                    p.client_certificate_path
                        .as_ref()
                        .map(|v| v.to_string_lossy().into_owned()),
                    p.client_key_path
                        .as_ref()
                        .map(|v| v.to_string_lossy().into_owned()),
                    p.connect_timeout_ms as i64,
                    p.query_timeout_ms as i64,
                    p.application_name,
                    p.history_text as i32,
                    p.preview_rows as i64,
                    ts(&p.created_at),
                    ts(&p.updated_at),
                ],
            )
            .map_err(|e| {
                unique_conflict(
                    e,
                    &format!("SQL connection 이름 `{}`은(는) 이미 사용 중입니다.", p.name),
                )
            })?;
            Ok(())
        })
    }

    pub fn update_sql_profile(&self, p: &SqlConnectionProfile) -> Result<()> {
        self.with(|c| {
            let n = c
                .execute(
                    "UPDATE sql_connection_profiles SET
                        name=?2, host=?3, port=?4, database_name=?5, username=?6,
                        tls_mode=?7, access_mode=?8, credential_ref=?9, root_ca_path=?10,
                        client_certificate_path=?11, client_key_path=?12,
                        connect_timeout_ms=?13, query_timeout_ms=?14, application_name=?15,
                        history_text=?16, preview_rows=?17, updated_at=?18
                     WHERE id=?1",
                    params![
                        p.id,
                        p.name,
                        p.host,
                        p.port,
                        p.database,
                        p.username,
                        p.tls_mode.as_str(),
                        p.access_mode.as_str(),
                        p.credential_ref,
                        p.root_ca_path
                            .as_ref()
                            .map(|v| v.to_string_lossy().into_owned()),
                        p.client_certificate_path
                            .as_ref()
                            .map(|v| v.to_string_lossy().into_owned()),
                        p.client_key_path
                            .as_ref()
                            .map(|v| v.to_string_lossy().into_owned()),
                        p.connect_timeout_ms as i64,
                        p.query_timeout_ms as i64,
                        p.application_name,
                        p.history_text as i32,
                        p.preview_rows as i64,
                        ts(&p.updated_at),
                    ],
                )
                .map_err(|e| {
                    unique_conflict(
                        e,
                        &format!("SQL connection 이름 `{}`은(는) 이미 사용 중입니다.", p.name),
                    )
                })?;
            if n == 0 {
                return Err(Error::NotFound(format!(
                    "SQL connection `{}`을(를) 찾을 수 없습니다.",
                    p.id
                )));
            }
            Ok(())
        })
    }

    pub fn delete_sql_profile(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM sql_connection_profiles WHERE id=?1",
                params![id],
            )?;
            Ok(())
        })
    }

    pub fn list_sql_profiles(&self) -> Result<Vec<SqlConnectionProfile>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT * FROM sql_connection_profiles ORDER BY name COLLATE NOCASE")?;
            let rows = stmt.query_map([], row_sql_profile)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn find_sql_profile(&self, key: &str) -> Result<Option<SqlConnectionProfile>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT * FROM sql_connection_profiles WHERE id=?1 OR name=?1 LIMIT 1")?;
            Ok(stmt.query_row(params![key], row_sql_profile).optional()?)
        })
    }

    pub fn insert_sql_history(&self, entry: &QueryHistoryEntry) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO sql_query_history (
                    id, profile_id, profile_label, executed_at, success,
                    elapsed_ms, row_count, query_text
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    entry.id,
                    entry.profile_id,
                    entry.profile_label,
                    ts(&entry.executed_at),
                    entry.success as i32,
                    entry.elapsed_ms as i64,
                    entry.row_count as i64,
                    entry.query_text,
                ],
            )?;
            Ok(())
        })
    }

    pub fn list_sql_history(&self, limit: usize) -> Result<Vec<QueryHistoryEntry>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT * FROM sql_query_history
                 ORDER BY executed_at DESC, rowid DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], row_sql_history)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn trim_sql_history(&self, keep: usize) -> Result<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM sql_query_history WHERE id IN (
                    SELECT id FROM sql_query_history
                    ORDER BY executed_at DESC, rowid DESC LIMIT -1 OFFSET ?1
                 )",
                params![keep as i64],
            )?;
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Row mapping
// ---------------------------------------------------------------------------

fn ts(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339()
}

fn parse_ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

fn opt_ts(raw: Option<String>) -> Option<DateTime<Utc>> {
    raw.as_deref().map(parse_ts)
}

/// Turn a UNIQUE violation into a `Conflict` with a domain message instead of
/// leaking SQL text to the user.
fn unique_conflict(e: rusqlite::Error, message: &str) -> Error {
    let is_unique = matches!(
        &e,
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::ConstraintViolation
    );
    if is_unique {
        Error::Conflict(message.to_string())
    } else {
        e.into()
    }
}

fn row_target(r: &Row<'_>) -> rusqlite::Result<Target> {
    Ok(Target {
        id: r.get("id")?,
        kind: TargetKind::parse(&r.get::<_, String>("kind")?).unwrap_or(TargetKind::Local),
        display_name: r.get("display_name")?,
        host: r.get("host")?,
        ssh_port: r.get("ssh_port")?,
        ssh_username: r.get("ssh_username")?,
        auth_type: r
            .get::<_, Option<String>>("auth_type")?
            .and_then(|v| AuthType::parse(&v)),
        identity_path: r.get("identity_path")?,
        docker_command: r.get("docker_command")?,
        host_key_fingerprint: r.get("host_key_fingerprint")?,
        created_at: parse_ts(&r.get::<_, String>("created_at")?),
        last_connected_at: opt_ts(r.get("last_connected_at")?),
    })
}

fn row_engine(r: &Row<'_>) -> rusqlite::Result<EngineInstance> {
    Ok(EngineInstance {
        id: r.get("id")?,
        target_id: r.get("target_id")?,
        engine: EngineKind::parse(&r.get::<_, String>("engine")?).unwrap_or(EngineKind::Postgres),
        major_version: r.get("major_version")?,
        image: r.get("image")?,
        container_name: r.get("container_name")?,
        volume_name: r.get("volume_name")?,
        bind_address: r.get("bind_address")?,
        host_port: r.get("host_port")?,
        console_port: r.get("console_port")?,
        admin_user: r.get("admin_user")?,
        credential_ref: r.get("credential_ref")?,
        managed: r.get::<_, i32>("managed")? != 0,
        created_at: parse_ts(&r.get::<_, String>("created_at")?),
    })
}

fn row_database(r: &Row<'_>) -> rusqlite::Result<ManagedDatabase> {
    Ok(ManagedDatabase {
        id: r.get("id")?,
        engine_instance_id: r.get("engine_instance_id")?,
        project_name: r.get("project_name")?,
        database_name: r.get("database_name")?,
        username: r.get("username")?,
        credential_ref: r.get("credential_ref")?,
        preferred_local_tunnel_port: r.get("preferred_local_tunnel_port")?,
        created_at: parse_ts(&r.get::<_, String>("created_at")?),
        last_connection_test_at: opt_ts(r.get("last_connection_test_at")?),
        last_backup_at: opt_ts(r.get("last_backup_at")?),
    })
}

fn row_bucket(r: &Row<'_>) -> rusqlite::Result<ManagedBucket> {
    Ok(ManagedBucket {
        id: r.get("id")?,
        engine_instance_id: r.get("engine_instance_id")?,
        project_name: r.get("project_name")?,
        bucket_name: r.get("bucket_name")?,
        access_key: r.get("access_key")?,
        credential_ref: r.get("credential_ref")?,
        preferred_local_tunnel_port: r.get("preferred_local_tunnel_port")?,
        created_at: parse_ts(&r.get::<_, String>("created_at")?),
        last_connection_test_at: opt_ts(r.get("last_connection_test_at")?),
        last_backup_at: opt_ts(r.get("last_backup_at")?),
    })
}

fn row_tunnel(r: &Row<'_>) -> rusqlite::Result<TunnelSession> {
    Ok(TunnelSession {
        id: r.get("id")?,
        resource_id: r.get("resource_id")?,
        resource_kind: ResourceKind::parse(&r.get::<_, String>("resource_kind")?)
            .unwrap_or(ResourceKind::Database),
        local_host: r.get("local_host")?,
        local_port: r.get("local_port")?,
        remote_host: r.get("remote_host")?,
        remote_port: r.get("remote_port")?,
        pid: r.get("pid")?,
        pid_file_path: r.get("pid_file_path")?,
        status: TunnelStatus::parse(&r.get::<_, String>("status")?).unwrap_or(TunnelStatus::Failed),
        started_at: parse_ts(&r.get::<_, String>("started_at")?),
        stopped_at: opt_ts(r.get("stopped_at")?),
    })
}

fn row_backup(r: &Row<'_>) -> rusqlite::Result<BackupRecord> {
    Ok(BackupRecord {
        id: r.get("id")?,
        resource_id: r.get("resource_id")?,
        resource_kind: ResourceKind::parse(&r.get::<_, String>("resource_kind")?)
            .unwrap_or(ResourceKind::Database),
        storage_location: r.get("storage_location")?,
        file_name: r.get("file_name")?,
        format: BackupFormat::parse(&r.get::<_, String>("format")?).unwrap_or(BackupFormat::Custom),
        size: r.get::<_, i64>("size")?.max(0) as u64,
        checksum: r.get("checksum")?,
        status: BackupStatus::parse(&r.get::<_, String>("status")?).unwrap_or(BackupStatus::Failed),
        created_at: parse_ts(&r.get::<_, String>("created_at")?),
    })
}

fn row_activity(r: &Row<'_>) -> rusqlite::Result<ActivityRecord> {
    Ok(ActivityRecord {
        id: r.get("id")?,
        target_id: r.get("target_id")?,
        resource_type: r.get("resource_type")?,
        resource_id: r.get("resource_id")?,
        action: r.get("action")?,
        origin: Origin::parse(&r.get::<_, String>("origin")?).unwrap_or(Origin::Cli),
        status: ActivityStatus::parse(&r.get::<_, String>("status")?)
            .unwrap_or(ActivityStatus::Failed),
        redacted_summary: r.get("redacted_summary")?,
        steps: serde_json::from_str(&r.get::<_, String>("steps")?).unwrap_or_default(),
        started_at: parse_ts(&r.get::<_, String>("started_at")?),
        completed_at: opt_ts(r.get("completed_at")?),
    })
}

fn row_sql_profile(r: &Row<'_>) -> rusqlite::Result<SqlConnectionProfile> {
    Ok(SqlConnectionProfile {
        id: r.get("id")?,
        name: r.get("name")?,
        host: r.get("host")?,
        port: r.get("port")?,
        database: r.get("database_name")?,
        username: r.get("username")?,
        tls_mode: TlsMode::parse(&r.get::<_, String>("tls_mode")?).unwrap_or(TlsMode::VerifyFull),
        access_mode: AccessMode::parse(&r.get::<_, String>("access_mode")?)
            .unwrap_or(AccessMode::ReadOnly),
        credential_ref: r.get("credential_ref")?,
        root_ca_path: r.get::<_, Option<String>>("root_ca_path")?.map(Into::into),
        client_certificate_path: r
            .get::<_, Option<String>>("client_certificate_path")?
            .map(Into::into),
        client_key_path: r
            .get::<_, Option<String>>("client_key_path")?
            .map(Into::into),
        connect_timeout_ms: r.get::<_, i64>("connect_timeout_ms")?.max(1) as u64,
        query_timeout_ms: r.get::<_, i64>("query_timeout_ms")?.max(1) as u64,
        application_name: r.get("application_name")?,
        history_text: r.get::<_, i32>("history_text")? != 0,
        preview_rows: r.get::<_, i64>("preview_rows")?.max(1) as usize,
        created_at: parse_ts(&r.get::<_, String>("created_at")?),
        updated_at: parse_ts(&r.get::<_, String>("updated_at")?),
    })
}

fn row_sql_history(r: &Row<'_>) -> rusqlite::Result<QueryHistoryEntry> {
    Ok(QueryHistoryEntry {
        id: r.get("id")?,
        profile_id: r.get("profile_id")?,
        profile_label: r.get("profile_label")?,
        executed_at: parse_ts(&r.get::<_, String>("executed_at")?),
        success: r.get::<_, i32>("success")? != 0,
        elapsed_ms: r.get::<_, i64>("elapsed_ms")?.max(0) as u64,
        row_count: r.get::<_, i64>("row_count")?.max(0) as u64,
        query_text: r.get("query_text")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::util::{new_id, now};

    fn local_target(name: &str) -> Target {
        Target {
            id: new_id(),
            kind: TargetKind::Local,
            display_name: name.into(),
            host: None,
            ssh_port: None,
            ssh_username: None,
            auth_type: None,
            identity_path: None,
            docker_command: "docker".into(),
            host_key_fingerprint: None,
            created_at: now(),
            last_connected_at: None,
        }
    }

    fn engine(target_id: &str) -> EngineInstance {
        let id = new_id();
        EngineInstance {
            credential_ref: crate::core::secrets::engine_ref(&id),
            id,
            target_id: target_id.into(),
            engine: EngineKind::Postgres,
            major_version: "17".into(),
            image: "postgres:17".into(),
            container_name: "linf-postgres-17".into(),
            volume_name: "linf-pg17-data".into(),
            bind_address: "127.0.0.1".into(),
            host_port: 5432,
            console_port: None,
            admin_user: "linf_admin".into(),
            managed: true,
            created_at: now(),
        }
    }

    fn database(engine_id: &str, name: &str) -> ManagedDatabase {
        let id = new_id();
        ManagedDatabase {
            credential_ref: crate::core::secrets::database_ref(&id),
            id,
            engine_instance_id: engine_id.into(),
            project_name: name.into(),
            database_name: format!("{name}_dev"),
            username: format!("{name}_user"),
            preferred_local_tunnel_port: None,
            created_at: now(),
            last_connection_test_at: None,
            last_backup_at: None,
        }
    }

    #[test]
    fn targets_round_trip_and_resolve_by_id_or_name() {
        let s = Store::open_in_memory().unwrap();
        let t = local_target("local");
        s.insert_target(&t).unwrap();
        assert_eq!(s.find_target(&t.id).unwrap().unwrap(), t);
        assert_eq!(s.find_target("local").unwrap().unwrap(), t);
        assert!(s.find_target("nope").unwrap().is_none());
        assert!(s.require_target("nope").is_err());
    }

    #[test]
    fn duplicate_target_name_is_a_conflict_not_a_sql_error() {
        let s = Store::open_in_memory().unwrap();
        s.insert_target(&local_target("local")).unwrap();
        let err = s.insert_target(&local_target("local")).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(matches!(err, Error::Conflict(_)));
    }

    #[test]
    fn duplicate_database_name_on_one_engine_is_rejected() {
        let s = Store::open_in_memory().unwrap();
        let t = local_target("local");
        s.insert_target(&t).unwrap();
        let e = engine(&t.id);
        s.insert_engine(&e).unwrap();
        s.insert_database(&database(&e.id, "letsbid")).unwrap();
        let err = s.insert_database(&database(&e.id, "letsbid")).unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
    }

    #[test]
    fn ambiguous_database_name_across_targets_is_a_conflict() {
        let s = Store::open_in_memory().unwrap();
        let a = local_target("local");
        let b = local_target("dev-vps");
        s.insert_target(&a).unwrap();
        s.insert_target(&b).unwrap();
        let ea = engine(&a.id);
        let eb = engine(&b.id);
        s.insert_engine(&ea).unwrap();
        s.insert_engine(&eb).unwrap();
        s.insert_database(&database(&ea.id, "shared")).unwrap();
        s.insert_database(&database(&eb.id, "shared")).unwrap();
        assert!(matches!(
            s.find_database("shared_dev").unwrap_err(),
            Error::Conflict(_)
        ));
    }

    #[test]
    fn deleting_an_engine_cascades_to_its_databases_only() {
        let s = Store::open_in_memory().unwrap();
        let t = local_target("local");
        s.insert_target(&t).unwrap();
        let e17 = engine(&t.id);
        let mut e16 = engine(&t.id);
        e16.major_version = "16".into();
        e16.container_name = "linf-postgres-16".into();
        s.insert_engine(&e17).unwrap();
        s.insert_engine(&e16).unwrap();
        s.insert_database(&database(&e17.id, "a")).unwrap();
        s.insert_database(&database(&e16.id, "b")).unwrap();

        s.delete_engine(&e17.id).unwrap();
        let remaining = s.list_databases().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].database_name, "b_dev");
    }

    #[test]
    fn one_engine_per_target_and_major_version() {
        let s = Store::open_in_memory().unwrap();
        let t = local_target("local");
        s.insert_target(&t).unwrap();
        s.insert_engine(&engine(&t.id)).unwrap();
        assert!(matches!(
            s.insert_engine(&engine(&t.id)).unwrap_err(),
            Error::Conflict(_)
        ));
    }

    #[test]
    fn activity_steps_survive_the_json_round_trip() {
        let s = Store::open_in_memory().unwrap();
        let record = ActivityRecord {
            id: new_id(),
            target_id: None,
            resource_type: "database".into(),
            resource_id: None,
            action: "create".into(),
            origin: Origin::Cli,
            status: ActivityStatus::Started,
            redacted_summary: "postgresql://u:****@h:1/d".into(),
            steps: vec!["1. 이미지 확인".into(), "2. 컨테이너 생성".into()],
            started_at: now(),
            completed_at: None,
        };
        s.upsert_activity(&record).unwrap();
        let mut done = record.clone();
        done.status = ActivityStatus::Ok;
        done.steps.push("3. 접속 테스트".into());
        done.completed_at = Some(now());
        s.upsert_activity(&done).unwrap();

        let all = s.list_activity(10).unwrap();
        assert_eq!(all.len(), 1, "upsert must not duplicate");
        assert_eq!(all[0].steps.len(), 3);
        assert_eq!(all[0].status, ActivityStatus::Ok);
    }

    #[test]
    fn engine_metadata_cleanup_is_atomic_and_scoped_to_the_resource_kind() {
        let store = Store::open_in_memory().unwrap();
        let target = local_target("local");
        store.insert_target(&target).unwrap();
        let selected = engine(&target.id);
        let mut other = engine(&target.id);
        other.major_version = "16".into();
        store.insert_engine(&selected).unwrap();
        store.insert_engine(&other).unwrap();
        let database = database(&selected.id, "project");
        store.insert_database(&database).unwrap();
        let bucket = ManagedBucket {
            id: database.id.clone(),
            engine_instance_id: other.id.clone(),
            project_name: "other".into(),
            bucket_name: "other-assets".into(),
            access_key: "other-access".into(),
            credential_ref: "other-secret".into(),
            preferred_local_tunnel_port: None,
            created_at: now(),
            last_connection_test_at: None,
            last_backup_at: None,
        };
        store.insert_bucket(&bucket).unwrap();
        for kind in [ResourceKind::Database, ResourceKind::Bucket] {
            store
                .upsert_tunnel(&TunnelSession {
                    id: new_id(),
                    resource_id: database.id.clone(),
                    resource_kind: kind,
                    local_host: "127.0.0.1".into(),
                    local_port: 10000,
                    remote_host: "127.0.0.1".into(),
                    remote_port: 5432,
                    pid: None,
                    pid_file_path: String::new(),
                    status: TunnelStatus::Stopped,
                    started_at: now(),
                    stopped_at: None,
                })
                .unwrap();
            store
                .insert_backup(&BackupRecord {
                    id: new_id(),
                    resource_id: database.id.clone(),
                    resource_kind: kind,
                    storage_location: "/tmp".into(),
                    file_name: "test-backup".into(),
                    format: if kind == ResourceKind::Database {
                        BackupFormat::Custom
                    } else {
                        BackupFormat::Objects
                    },
                    size: 1,
                    checksum: "checksum".into(),
                    status: BackupStatus::Ok,
                    created_at: now(),
                })
                .unwrap();
        }
        store
            .with(|c| {
                c.execute_batch(
                    "CREATE TRIGGER block_engine_delete BEFORE DELETE ON engines
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
                )?;
                Ok(())
            })
            .unwrap();

        assert!(store.delete_engine_with_metadata(&selected.id).is_err());
        assert!(store.get_engine(&selected.id).is_ok());
        assert_eq!(
            store.list_databases_for_engine(&selected.id).unwrap().len(),
            1
        );
        assert_eq!(store.list_tunnels().unwrap().len(), 2);
        assert_eq!(store.list_backups(None).unwrap().len(), 2);

        store
            .with(|c| {
                c.execute_batch("DROP TRIGGER block_engine_delete")?;
                Ok(())
            })
            .unwrap();
        store.delete_engine_with_metadata(&selected.id).unwrap();
        assert!(store.get_engine(&selected.id).is_err());
        assert_eq!(
            store.list_buckets_for_engine(&other.id).unwrap(),
            vec![bucket]
        );
        let tunnels = store.list_tunnels().unwrap();
        let backups = store.list_backups(None).unwrap();
        assert_eq!(tunnels.len(), 1);
        assert_eq!(tunnels[0].resource_kind, ResourceKind::Bucket);
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].resource_kind, ResourceKind::Bucket);
    }

    #[test]
    fn backup_timestamps_do_not_overwrite_newer_database_or_bucket_fields() {
        let store = Store::open_in_memory().unwrap();
        let target = local_target("local");
        store.insert_target(&target).unwrap();
        let engine = engine(&target.id);
        store.insert_engine(&engine).unwrap();
        let mut database = database(&engine.id, "project");
        store.insert_database(&database).unwrap();
        database.project_name = "renamed".into();
        database.credential_ref = "new-db-credential".into();
        store.update_database(&database).unwrap();
        let mut bucket = ManagedBucket {
            id: new_id(),
            engine_instance_id: engine.id.clone(),
            project_name: "old".into(),
            bucket_name: "assets".into(),
            access_key: "access".into(),
            credential_ref: "old-bucket-credential".into(),
            preferred_local_tunnel_port: None,
            created_at: now(),
            last_connection_test_at: None,
            last_backup_at: None,
        };
        store.insert_bucket(&bucket).unwrap();
        bucket.project_name = "renamed-bucket".into();
        bucket.credential_ref = "new-bucket-credential".into();
        store.update_bucket(&bucket).unwrap();
        let timestamp = now();
        store
            .update_database_backup_time(&database.id, &timestamp)
            .unwrap();
        store
            .update_bucket_backup_time(&bucket.id, &timestamp)
            .unwrap();
        let stored_database = store.find_database(&database.id).unwrap().unwrap();
        let stored_bucket = store.find_bucket(&bucket.id).unwrap().unwrap();
        assert_eq!(stored_database.project_name, database.project_name);
        assert_eq!(stored_database.credential_ref, database.credential_ref);
        assert_eq!(stored_database.last_backup_at, Some(timestamp));
        assert_eq!(stored_bucket.project_name, bucket.project_name);
        assert_eq!(stored_bucket.credential_ref, bucket.credential_ref);
        assert_eq!(stored_bucket.last_backup_at, Some(timestamp));
        assert!(matches!(
            store.update_database_backup_time("missing", &timestamp),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            store.update_bucket_backup_time("missing", &timestamp),
            Err(Error::NotFound(_))
        ));
    }
}
