use kalari_core::{
    ActivityEvent, ActivityOutcome, ApprovedServerRecord, ApprovedToolRecord, CatalogStore,
    FinishActivityEvent, HistoryQuery, HistoryStore, KalariError, NewActivityEvent, Result,
    ServerLaunchSpec, ServerName, ServerStatus, ToolDefinition, ToolReviewRecord, ToolStatus,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS approved_servers (
  server_name           TEXT PRIMARY KEY,
  launch_hash           TEXT NOT NULL,
  approved_command_json TEXT NOT NULL,
  pending_hash          TEXT,
  pending_command_json  TEXT,
  status                TEXT NOT NULL CHECK (status IN ('approved', 'changed_held')),
  approved_at           INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS approved_tools (
  server_name              TEXT NOT NULL REFERENCES approved_servers(server_name) ON DELETE CASCADE,
  tool_name                TEXT NOT NULL,
  canonical_hash           TEXT,
  description              TEXT,
  schema_json              TEXT,
  annotations_json         TEXT,
  pending_hash             TEXT,
  pending_description      TEXT,
  pending_schema_json      TEXT,
  pending_annotations_json TEXT,
  status                   TEXT NOT NULL CHECK (status IN ('approved', 'new_held', 'changed_held', 'rejected')),
  approved_at              INTEGER,
  PRIMARY KEY (server_name, tool_name)
);

CREATE TABLE IF NOT EXISTS installed_skills (
  skill_name       TEXT PRIMARY KEY,
  source_repo      TEXT NOT NULL,
  source_path      TEXT NOT NULL,
  active_commit    TEXT NOT NULL,
  active_digest    TEXT NOT NULL,
  installed_at     INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS skill_versions (
  skill_name       TEXT NOT NULL REFERENCES installed_skills(skill_name) ON DELETE CASCADE,
  commit_sha       TEXT NOT NULL,
  content_digest   TEXT NOT NULL,
  installed_at     INTEGER NOT NULL,
  PRIMARY KEY (skill_name, commit_sha)
);

CREATE TABLE IF NOT EXISTS activity_events (
  event_id         INTEGER PRIMARY KEY AUTOINCREMENT,
  ts               INTEGER NOT NULL,
  session_id       TEXT NOT NULL,
  project_root     TEXT NOT NULL,
  event_kind       TEXT NOT NULL,
  server_name      TEXT,
  capability_name  TEXT,
  decision         TEXT,
  arg_names_json   TEXT,
  redacted_args    TEXT,
  latency_ms       INTEGER,
  outcome          TEXT NOT NULL CHECK (outcome IN ('started', 'ok', 'error', 'timeout', 'cancelled', 'blocked')),
  error_code       TEXT
);

CREATE INDEX IF NOT EXISTS idx_activity_ts ON activity_events(ts DESC);
CREATE INDEX IF NOT EXISTS idx_activity_server_ts ON activity_events(server_name, ts DESC);
"#;

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn read_server_record(row: &Row<'_>) -> Result<ApprovedServerRecord> {
    let raw_server: String = row.get(0).map_err(map_sqlite_err)?;
    let raw_status: String = row.get(5).map_err(map_sqlite_err)?;
    Ok(ApprovedServerRecord {
        server_name: ServerName::parse(raw_server)?,
        launch_hash: row.get(1).map_err(map_sqlite_err)?,
        approved_command_json: row.get(2).map_err(map_sqlite_err)?,
        pending_hash: row.get(3).map_err(map_sqlite_err)?,
        pending_command_json: row.get(4).map_err(map_sqlite_err)?,
        status: ServerStatus::parse(&raw_status)?,
        approved_at: row.get(6).map_err(map_sqlite_err)?,
    })
}

fn read_tool_review_record(row: &Row<'_>) -> Result<ToolReviewRecord> {
    let raw_server: String = row.get(0).map_err(map_sqlite_err)?;
    let raw_status: String = row.get(10).map_err(map_sqlite_err)?;
    Ok(ToolReviewRecord {
        server_name: ServerName::parse(raw_server)?,
        tool_name: row.get(1).map_err(map_sqlite_err)?,
        canonical_hash: row.get(2).map_err(map_sqlite_err)?,
        description: row.get(3).map_err(map_sqlite_err)?,
        schema_json: row.get(4).map_err(map_sqlite_err)?,
        annotations_json: row.get(5).map_err(map_sqlite_err)?,
        pending_hash: row.get(6).map_err(map_sqlite_err)?,
        pending_description: row.get(7).map_err(map_sqlite_err)?,
        pending_schema_json: row.get(8).map_err(map_sqlite_err)?,
        pending_annotations_json: row.get(9).map_err(map_sqlite_err)?,
        status: ToolStatus::parse(&raw_status)?,
        approved_at: row.get(11).map_err(map_sqlite_err)?,
    })
}

fn read_activity_event(row: &Row<'_>) -> Result<ActivityEvent> {
    let raw_server: Option<String> = row.get(5).map_err(map_sqlite_err)?;
    let server_name = raw_server.map(ServerName::parse).transpose()?;
    let raw_outcome: String = row.get(11).map_err(map_sqlite_err)?;
    Ok(ActivityEvent {
        event_id: row.get(0).map_err(map_sqlite_err)?,
        ts: row.get(1).map_err(map_sqlite_err)?,
        session_id: row.get(2).map_err(map_sqlite_err)?,
        project_root: row.get(3).map_err(map_sqlite_err)?,
        event_kind: row.get(4).map_err(map_sqlite_err)?,
        server_name,
        capability_name: row.get(6).map_err(map_sqlite_err)?,
        decision: row.get(7).map_err(map_sqlite_err)?,
        arg_names_json: row.get(8).map_err(map_sqlite_err)?,
        redacted_args: row.get(9).map_err(map_sqlite_err)?,
        latency_ms: row.get(10).map_err(map_sqlite_err)?,
        outcome: ActivityOutcome::parse(&raw_outcome)?,
        error_code: row.get(12).map_err(map_sqlite_err)?,
    })
}

fn map_sqlite_err(err: rusqlite::Error) -> KalariError {
    KalariError::Storage(err.to_string())
}

pub struct Database {
    conn: Connection,
}

impl Database {
    /// Open or create a Kalari SQLite database in WAL mode and apply migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path).map_err(map_sqlite_err)?;
        Self::configure_and_migrate(conn)
    }

    /// Open an in-memory SQLite database (useful for isolated unit tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(map_sqlite_err)?;
        Self::configure_and_migrate(conn)
    }

    fn configure_and_migrate(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_millis(5000))
            .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(map_sqlite_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(map_sqlite_err)?;

        let user_version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(map_sqlite_err)?;
        if user_version < 1 {
            conn.execute_batch(SCHEMA_V1).map_err(map_sqlite_err)?;
            conn.pragma_update(None, "user_version", 1)
                .map_err(map_sqlite_err)?;
        }

        Ok(Self { conn })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Return all tools whose status is `approved` on servers whose status is `approved`,
    /// ordered deterministically by `(server_name, tool_name)`.
    pub fn list_approved_tools(&self) -> Result<Vec<ApprovedToolRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT t.server_name, t.tool_name, t.description, t.schema_json, t.annotations_json
                 FROM approved_tools t
                 INNER JOIN approved_servers s ON s.server_name = t.server_name
                 WHERE t.status = 'approved' AND s.status = 'approved'
                 ORDER BY t.server_name ASC, t.tool_name ASC",
            )
            .map_err(map_sqlite_err)?;

        let mut rows = stmt.query([]).map_err(map_sqlite_err)?;
        let mut tools = Vec::new();
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            let raw_server: String = row.get(0).map_err(map_sqlite_err)?;
            tools.push(ApprovedToolRecord {
                server_name: ServerName::parse(raw_server)?,
                tool_name: row.get(1).map_err(map_sqlite_err)?,
                description: row.get(2).map_err(map_sqlite_err)?,
                schema_json: row.get(3).map_err(map_sqlite_err)?,
                annotations_json: row.get(4).map_err(map_sqlite_err)?,
            });
        }
        Ok(tools)
    }

    /// Return the approved launch command spec for `server`, or `None` if not approved/missing.
    pub fn get_approved_server_command(
        &self,
        server: &ServerName,
    ) -> Result<Option<ServerLaunchSpec>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT approved_command_json
                 FROM approved_servers
                 WHERE server_name = ?1 AND status = 'approved'",
                [server.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite_err)?;

        match raw {
            Some(json_str) => Ok(Some(serde_json::from_str(&json_str)?)),
            None => Ok(None),
        }
    }

    /// Return the full `approved_servers` record for `server`, regardless of status.
    pub fn get_approved_server(&self, server: &ServerName) -> Result<Option<ApprovedServerRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT server_name, launch_hash, approved_command_json,
                        pending_hash, pending_command_json, status, approved_at
                 FROM approved_servers
                 WHERE server_name = ?1",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([server.as_str()]).map_err(map_sqlite_err)?;
        match rows.next().map_err(map_sqlite_err)? {
            Some(row) => Ok(Some(read_server_record(row)?)),
            None => Ok(None),
        }
    }

    /// Return all servers whose launch command is currently held (`changed_held`),
    /// optionally filtered by `server_filter`.
    pub fn list_pending_servers(
        &self,
        server_filter: Option<&ServerName>,
    ) -> Result<Vec<ApprovedServerRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT server_name, launch_hash, approved_command_json,
                        pending_hash, pending_command_json, status, approved_at
                 FROM approved_servers
                 WHERE status = 'changed_held' AND (?1 IS NULL OR server_name = ?1)
                 ORDER BY server_name ASC",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt
            .query([server_filter.map(ServerName::as_str)])
            .map_err(map_sqlite_err)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            out.push(read_server_record(row)?);
        }
        Ok(out)
    }

    /// Store a pending launch command mismatch and mark `server` as `changed_held`.
    pub fn hold_server_command_change(
        &self,
        server: &ServerName,
        pending_hash: &str,
        pending_command_json: &str,
    ) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE approved_servers
                 SET pending_hash = ?2,
                     pending_command_json = ?3,
                     status = 'changed_held'
                 WHERE server_name = ?1",
                params![server.as_str(), pending_hash, pending_command_json],
            )
            .map_err(map_sqlite_err)?;
        if updated == 0 {
            return Err(KalariError::Storage(format!(
                "server '{server}' does not exist in approved_servers"
            )));
        }
        Ok(())
    }

    /// Promote a held server's pending command to approved and clear `pending_*`,
    /// only if `pending_hash` still matches `expected_pending_hash` (TOCTOU guard).
    pub fn approve_server_command_change(
        &self,
        server: &ServerName,
        expected_pending_hash: &str,
    ) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE approved_servers
                 SET launch_hash = pending_hash,
                     approved_command_json = pending_command_json,
                     pending_hash = NULL,
                     pending_command_json = NULL,
                     status = 'approved',
                     approved_at = ?3
                 WHERE server_name = ?1
                   AND status = 'changed_held'
                   AND pending_hash = ?2
                   AND pending_command_json IS NOT NULL",
                params![server.as_str(), expected_pending_hash, now_unix_secs()],
            )
            .map_err(map_sqlite_err)?;
        if updated == 0 {
            return Err(KalariError::Storage(format!(
                "server '{server}' pending command changed or is no longer held; rerun 'kalari review'"
            )));
        }
        Ok(())
    }

    /// Discard a held server's pending command and keep the previously approved command.
    pub fn reject_server_command_change(&self, server: &ServerName) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE approved_servers
                 SET pending_hash = NULL,
                     pending_command_json = NULL,
                     status = 'approved'
                 WHERE server_name = ?1 AND status = 'changed_held'",
                params![server.as_str()],
            )
            .map_err(map_sqlite_err)?;
        if updated == 0 {
            return Err(KalariError::Storage(format!(
                "server '{server}' has no pending command change to reject"
            )));
        }
        Ok(())
    }

    /// Return all tool rows (approved, held, rejected) for `server` ordered by `tool_name`.
    pub fn list_server_tools(&self, server: &ServerName) -> Result<Vec<ToolReviewRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT server_name, tool_name, canonical_hash, description, schema_json,
                        annotations_json, pending_hash, pending_description,
                        pending_schema_json, pending_annotations_json, status, approved_at
                 FROM approved_tools
                 WHERE server_name = ?1
                 ORDER BY tool_name ASC",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt.query([server.as_str()]).map_err(map_sqlite_err)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            out.push(read_tool_review_record(row)?);
        }
        Ok(out)
    }

    /// Return all tools currently held (`new_held` or `changed_held`),
    /// optionally filtered by `server_filter`.
    pub fn list_pending_tools(
        &self,
        server_filter: Option<&ServerName>,
    ) -> Result<Vec<ToolReviewRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT server_name, tool_name, canonical_hash, description, schema_json,
                        annotations_json, pending_hash, pending_description,
                        pending_schema_json, pending_annotations_json, status, approved_at
                 FROM approved_tools
                 WHERE status IN ('new_held', 'changed_held')
                   AND (?1 IS NULL OR server_name = ?1)
                 ORDER BY server_name ASC, tool_name ASC",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt
            .query([server_filter.map(ServerName::as_str)])
            .map_err(map_sqlite_err)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            out.push(read_tool_review_record(row)?);
        }
        Ok(out)
    }

    /// Insert or update an unseen tool as `new_held` with its live definition in `pending_*`.
    pub fn hold_new_tool(&self, server: &ServerName, def: &ToolDefinition) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO approved_tools (
                     server_name, tool_name,
                     canonical_hash, description, schema_json, annotations_json,
                     pending_hash, pending_description, pending_schema_json, pending_annotations_json,
                     status, approved_at
                 ) VALUES (?1, ?2, NULL, NULL, NULL, NULL, ?3, ?4, ?5, ?6, 'new_held', NULL)
                 ON CONFLICT(server_name, tool_name) DO UPDATE SET
                     pending_hash = excluded.pending_hash,
                     pending_description = excluded.pending_description,
                     pending_schema_json = excluded.pending_schema_json,
                     pending_annotations_json = excluded.pending_annotations_json,
                     status = CASE
                         WHEN approved_tools.status = 'approved' THEN 'changed_held'
                         WHEN approved_tools.status = 'changed_held' THEN 'changed_held'
                         WHEN approved_tools.status = 'rejected' THEN 'rejected'
                         ELSE 'new_held'
                     END",
                params![
                    server.as_str(),
                    def.tool_name,
                    def.canonical_hash,
                    def.description,
                    def.schema_json,
                    def.annotations_json,
                ],
            )
            .map_err(map_sqlite_err)?;
        Ok(())
    }

    /// Mark an existing tool as `changed_held` with its live definition in `pending_*`.
    pub fn hold_changed_tool(&self, server: &ServerName, def: &ToolDefinition) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE approved_tools
                 SET pending_hash = ?3,
                     pending_description = ?4,
                     pending_schema_json = ?5,
                     pending_annotations_json = ?6,
                     status = 'changed_held'
                 WHERE server_name = ?1 AND tool_name = ?2",
                params![
                    server.as_str(),
                    def.tool_name,
                    def.canonical_hash,
                    def.description,
                    def.schema_json,
                    def.annotations_json,
                ],
            )
            .map_err(map_sqlite_err)?;
        if updated == 0 {
            return Err(KalariError::Storage(format!(
                "tool '{server}__{}' does not exist in approved_tools",
                def.tool_name
            )));
        }
        Ok(())
    }

    /// Promote a held tool's `pending_*` definition to approved and clear `pending_*`,
    /// only if `pending_hash` still matches `expected_pending_hash` (TOCTOU guard).
    pub fn approve_tool_change(
        &self,
        server: &ServerName,
        tool_name: &str,
        expected_pending_hash: &str,
    ) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE approved_tools
                 SET canonical_hash = pending_hash,
                     description = pending_description,
                     schema_json = pending_schema_json,
                     annotations_json = pending_annotations_json,
                     pending_hash = NULL,
                     pending_description = NULL,
                     pending_schema_json = NULL,
                     pending_annotations_json = NULL,
                     status = 'approved',
                     approved_at = ?4
                 WHERE server_name = ?1
                   AND tool_name = ?2
                   AND status IN ('new_held', 'changed_held')
                   AND pending_hash = ?3",
                params![
                    server.as_str(),
                    tool_name,
                    expected_pending_hash,
                    now_unix_secs()
                ],
            )
            .map_err(map_sqlite_err)?;
        if updated == 0 {
            return Err(KalariError::Storage(format!(
                "tool '{server}__{tool_name}' pending definition changed or is no longer held; rerun 'kalari review'"
            )));
        }
        Ok(())
    }

    /// Insert a pre-dispatch `started` row into `activity_events` and return its `event_id`.
    pub fn insert_started_event(&self, event: &NewActivityEvent) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO activity_events (
                     ts, session_id, project_root, event_kind, server_name,
                     capability_name, decision, arg_names_json, redacted_args, outcome
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'started')",
                params![
                    now_unix_secs(),
                    event.session_id,
                    event.project_root,
                    event.event_kind,
                    event.server_name.as_ref().map(ServerName::as_str),
                    event.capability_name,
                    event.decision,
                    event.arg_names_json,
                    event.redacted_args,
                ],
            )
            .map_err(map_sqlite_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Update an `activity_events` row with its final outcome, latency, and optional error code.
    pub fn finish_activity_event(&self, event_id: i64, finish: &FinishActivityEvent) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE activity_events
                 SET outcome = ?2, latency_ms = ?3, error_code = ?4
                 WHERE event_id = ?1",
                params![
                    event_id,
                    finish.outcome.as_str(),
                    finish.latency_ms,
                    finish.error_code
                ],
            )
            .map_err(map_sqlite_err)?;
        if updated == 0 {
            return Err(KalariError::Storage(format!(
                "activity event {event_id} not found"
            )));
        }
        Ok(())
    }

    /// Delete `activity_events` rows older than `retention_days` relative to `now_ts`.
    pub fn prune_activity_events_before(&self, cutoff_ts: i64) -> Result<usize> {
        let deleted = self
            .conn
            .execute("DELETE FROM activity_events WHERE ts < ?1", [cutoff_ts])
            .map_err(map_sqlite_err)?;
        Ok(deleted)
    }

    /// Delete `activity_events` rows older than `retention_days` relative to the current clock.
    pub fn prune_activity_events(&self, retention_days: u32) -> Result<usize> {
        let retention_secs = i64::from(retention_days).saturating_mul(86_400);
        let cutoff = now_unix_secs().saturating_sub(retention_secs);
        self.prune_activity_events_before(cutoff)
    }

    /// Query `activity_events` filtered by optional `server` and limited to the most recent `tail`
    /// rows, returned oldest-to-newest for terminal display.
    pub fn query_activity_events(&self, query: &HistoryQuery) -> Result<Vec<ActivityEvent>> {
        let limit = query.tail.map(|n| n.min(i64::MAX as usize) as i64);
        let server_filter = query.server.as_ref().map(ServerName::as_str);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT event_id, ts, session_id, project_root, event_kind, server_name,
                        capability_name, decision, arg_names_json, redacted_args,
                        latency_ms, outcome, error_code
                 FROM (
                     SELECT event_id, ts, session_id, project_root, event_kind, server_name,
                            capability_name, decision, arg_names_json, redacted_args,
                            latency_ms, outcome, error_code
                     FROM activity_events
                     WHERE (?1 IS NULL OR server_name = ?1)
                     ORDER BY event_id DESC
                     LIMIT CASE WHEN ?2 IS NULL THEN -1 ELSE ?2 END
                 )
                 ORDER BY event_id ASC",
            )
            .map_err(map_sqlite_err)?;
        let mut rows = stmt
            .query(params![server_filter, limit])
            .map_err(map_sqlite_err)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(map_sqlite_err)? {
            out.push(read_activity_event(row)?);
        }
        Ok(out)
    }

    /// Reject a held tool (`new_held` or `changed_held`), clearing `pending_*` and
    /// setting `status = 'rejected'` so it remains excluded from `tools/list`.
    /// Existing approved columns are preserved for auditability when rejecting a change.
    pub fn reject_tool_change(&self, server: &ServerName, tool_name: &str) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE approved_tools
                 SET pending_hash = NULL,
                     pending_description = NULL,
                     pending_schema_json = NULL,
                     pending_annotations_json = NULL,
                     status = 'rejected'
                 WHERE server_name = ?1
                   AND tool_name = ?2
                   AND status IN ('new_held', 'changed_held')",
                params![server.as_str(), tool_name],
            )
            .map_err(map_sqlite_err)?;
        if updated == 0 {
            return Err(KalariError::Storage(format!(
                "tool '{server}__{tool_name}' has no pending change to reject"
            )));
        }
        Ok(())
    }
}

/// Thread-safe `CatalogStore` adapter backed by a local SQLite WAL file.
#[derive(Debug, Clone)]
pub struct SqliteCatalogStore {
    db_path: PathBuf,
}

impl SqliteCatalogStore {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

impl CatalogStore for SqliteCatalogStore {
    fn list_approved_tools(&self) -> Result<Vec<ApprovedToolRecord>> {
        let db = Database::open(&self.db_path)?;
        db.list_approved_tools()
    }

    fn get_approved_server_command(&self, server: &ServerName) -> Result<Option<ServerLaunchSpec>> {
        let db = Database::open(&self.db_path)?;
        db.get_approved_server_command(server)
    }

    fn get_approved_server(&self, server: &ServerName) -> Result<Option<ApprovedServerRecord>> {
        let db = Database::open(&self.db_path)?;
        db.get_approved_server(server)
    }

    fn hold_server_command_change(
        &self,
        server: &ServerName,
        pending_hash: &str,
        pending_command_json: &str,
    ) -> Result<()> {
        let db = Database::open(&self.db_path)?;
        db.hold_server_command_change(server, pending_hash, pending_command_json)
    }

    fn list_server_tools(&self, server: &ServerName) -> Result<Vec<ToolReviewRecord>> {
        let db = Database::open(&self.db_path)?;
        db.list_server_tools(server)
    }

    fn hold_new_tool(&self, server: &ServerName, def: &ToolDefinition) -> Result<()> {
        let db = Database::open(&self.db_path)?;
        db.hold_new_tool(server, def)
    }

    fn hold_changed_tool(&self, server: &ServerName, def: &ToolDefinition) -> Result<()> {
        let db = Database::open(&self.db_path)?;
        db.hold_changed_tool(server, def)
    }
}

/// Thread-safe `HistoryStore` adapter backed by a local SQLite WAL file.
#[derive(Debug, Clone)]
pub struct SqliteHistoryStore {
    db_path: PathBuf,
}

impl SqliteHistoryStore {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

impl HistoryStore for SqliteHistoryStore {
    fn insert_started(&self, event: &NewActivityEvent) -> Result<i64> {
        let db = Database::open(&self.db_path)?;
        db.insert_started_event(event)
    }

    fn finish_event(&self, event_id: i64, finish: &FinishActivityEvent) -> Result<()> {
        let db = Database::open(&self.db_path)?;
        db.finish_activity_event(event_id, finish)
    }

    fn prune_older_than(&self, retention_days: u32) -> Result<usize> {
        let db = Database::open(&self.db_path)?;
        db.prune_activity_events(retention_days)
    }

    fn query_history(&self, query: &HistoryQuery) -> Result<Vec<ActivityEvent>> {
        let db = Database::open(&self.db_path)?;
        db.query_activity_events(query)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use tempfile::TempDir;

    #[test]
    fn migrations_are_idempotent_and_enable_wal() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");

        {
            let db = Database::open(&db_path).unwrap();
            let mode: String = db
                .connection()
                .pragma_query_value(None, "journal_mode", |r| r.get(0))
                .unwrap();
            assert_eq!(mode.to_lowercase(), "wal");
        }

        let db = Database::open(&db_path).unwrap();
        let tables: Vec<String> = db
            .connection()
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();

        assert_eq!(
            tables,
            vec![
                "activity_events",
                "approved_servers",
                "approved_tools",
                "installed_skills",
                "skill_versions",
            ]
        );
    }

    #[test]
    fn wal_handles_concurrent_multi_connection_writes() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        Database::open(&db_path).unwrap();

        let workers = 4;
        let rows_per_worker = 25;
        let mut handles = Vec::new();

        for worker in 0..workers {
            let path = db_path.clone();
            handles.push(thread::spawn(move || {
                let db = Database::open(&path).unwrap();
                for i in 0..rows_per_worker {
                    db.connection()
                        .execute(
                            "INSERT INTO activity_events (ts, session_id, project_root, event_kind, outcome)
                             VALUES (?1, ?2, ?3, 'call', 'ok')",
                            rusqlite::params![i as i64, format!("sess-{worker}"), "/tmp/project"],
                        )
                        .unwrap();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        let count: i64 = db
            .connection()
            .query_row("SELECT COUNT(*) FROM activity_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, (workers * rows_per_worker) as i64);
    }

    #[test]
    fn list_approved_tools_filters_to_approved_servers_and_tools_in_order() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.connection();

        conn.execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('beta', 'h1', '{\"command\":\"beta-bin\"}', 'approved', 100),
                    ('alpha', 'h2', '{\"command\":\"alpha-bin\"}', 'approved', 100),
                    ('held-srv', 'h3', '{\"command\":\"held-bin\"}', 'changed_held', 100)",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
             VALUES ('beta', 'zeta', 't1', 'Zeta tool', '{\"type\":\"object\"}', '{\"readOnlyHint\":true}', 'approved', 100),
                    ('alpha', 'echo', 't2', 'Echo tool', '{\"type\":\"object\"}', NULL, 'approved', 100),
                    ('alpha', 'pending_new', NULL, NULL, NULL, NULL, 'new_held', NULL),
                    ('alpha', 'changed', 't3', 'Old', '{}', NULL, 'changed_held', 100),
                    ('alpha', 'nope', 't4', 'Rejected', '{}', NULL, 'rejected', 100),
                    ('held-srv', 'hidden', 't5', 'Hidden', '{}', NULL, 'approved', 100)",
            [],
        )
        .unwrap();

        let tools = db.list_approved_tools().unwrap();
        let names: Vec<(&str, &str)> = tools
            .iter()
            .map(|t| (t.server_name.as_str(), t.tool_name.as_str()))
            .collect();
        assert_eq!(names, vec![("alpha", "echo"), ("beta", "zeta")]);
        assert_eq!(tools[0].description.as_deref(), Some("Echo tool"));
        assert_eq!(
            tools[0].schema_json.as_deref(),
            Some("{\"type\":\"object\"}")
        );
        assert_eq!(tools[0].annotations_json, None);
        assert_eq!(
            tools[1].annotations_json.as_deref(),
            Some("{\"readOnlyHint\":true}")
        );
    }

    #[test]
    fn get_approved_server_command_returns_spec_or_none_or_json_error() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.connection();

        conn.execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('good', 'h1', '{\"command\":\"node\",\"args\":[\"srv.js\"],\"env\":{\"MODE\":\"test\"}}', 'approved', 100),
                    ('held', 'h2', '{\"command\":\"node\"}', 'changed_held', 100),
                    ('broken', 'h3', 'not-valid-json', 'approved', 100)",
            [],
        )
        .unwrap();

        let good = db
            .get_approved_server_command(&ServerName::parse("good").unwrap())
            .unwrap()
            .expect("approved server should return spec");
        assert_eq!(good.command, "node");
        assert_eq!(good.args, vec!["srv.js"]);
        assert_eq!(good.env.get("MODE").map(String::as_str), Some("test"));

        assert!(
            db.get_approved_server_command(&ServerName::parse("held").unwrap())
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_approved_server_command(&ServerName::parse("missing").unwrap())
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            db.get_approved_server_command(&ServerName::parse("broken").unwrap()),
            Err(KalariError::Json(_))
        ));
    }

    #[test]
    fn server_command_hold_approve_and_reject_transitions() {
        let db = Database::open_in_memory().unwrap();
        let srv = ServerName::parse("demo").unwrap();
        db.connection()
            .execute(
                "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
                 VALUES ('demo', 'old-hash', '{\"command\":\"old-bin\"}', 'approved', 100)",
                [],
            )
            .unwrap();

        db.hold_server_command_change(&srv, "new-hash", "{\"command\":\"new-bin\"}")
            .unwrap();
        let held = db.get_approved_server(&srv).unwrap().unwrap();
        assert_eq!(held.status, ServerStatus::ChangedHeld);
        assert_eq!(held.pending_hash.as_deref(), Some("new-hash"));
        assert_eq!(
            held.pending_command_json.as_deref(),
            Some("{\"command\":\"new-bin\"}")
        );
        assert_eq!(db.list_pending_servers(None).unwrap().len(), 1);
        assert_eq!(db.list_pending_servers(Some(&srv)).unwrap().len(), 1);
        assert!(db.get_approved_server_command(&srv).unwrap().is_none());

        assert!(
            db.approve_server_command_change(&srv, "stale-hash")
                .is_err()
        );
        db.approve_server_command_change(&srv, "new-hash").unwrap();
        let approved = db.get_approved_server(&srv).unwrap().unwrap();
        assert_eq!(approved.status, ServerStatus::Approved);
        assert_eq!(approved.launch_hash, "new-hash");
        assert_eq!(approved.approved_command_json, "{\"command\":\"new-bin\"}");
        assert!(approved.pending_hash.is_none());
        assert!(approved.pending_command_json.is_none());

        db.hold_server_command_change(&srv, "bad-hash", "{\"command\":\"evil-bin\"}")
            .unwrap();
        db.reject_server_command_change(&srv).unwrap();
        let kept = db.get_approved_server(&srv).unwrap().unwrap();
        assert_eq!(kept.status, ServerStatus::Approved);
        assert_eq!(kept.launch_hash, "new-hash");
        assert_eq!(kept.approved_command_json, "{\"command\":\"new-bin\"}");
        assert!(kept.pending_hash.is_none());
        assert!(kept.pending_command_json.is_none());
    }

    #[test]
    fn tool_hold_approve_and_reject_transitions() {
        let db = Database::open_in_memory().unwrap();
        let srv = ServerName::parse("demo").unwrap();
        db.connection()
            .execute(
                "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
                 VALUES ('demo', 'h1', '{\"command\":\"bin\"}', 'approved', 100)",
                [],
            )
            .unwrap();

        let new_def = ToolDefinition {
            tool_name: "fresh".to_string(),
            canonical_hash: "fh1".to_string(),
            description: Some("Fresh tool".to_string()),
            schema_json: Some("{\"type\":\"object\"}".to_string()),
            annotations_json: None,
        };
        db.hold_new_tool(&srv, &new_def).unwrap();
        let pending = db.list_pending_tools(Some(&srv)).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, ToolStatus::NewHeld);
        assert!(pending[0].canonical_hash.is_none());
        assert_eq!(pending[0].pending_hash.as_deref(), Some("fh1"));
        assert!(db.list_approved_tools().unwrap().is_empty());

        assert!(db.approve_tool_change(&srv, "fresh", "stale-hash").is_err());
        db.approve_tool_change(&srv, "fresh", "fh1").unwrap();
        let approved = db.list_approved_tools().unwrap();
        assert_eq!(approved.len(), 1);
        assert_eq!(approved[0].tool_name, "fresh");
        assert_eq!(approved[0].description.as_deref(), Some("Fresh tool"));

        let changed_def = ToolDefinition {
            tool_name: "fresh".to_string(),
            canonical_hash: "fh2".to_string(),
            description: Some("Mutated tool".to_string()),
            schema_json: Some(
                "{\"type\":\"object\",\"properties\":{\"x\":{\"type\":\"string\"}}}".to_string(),
            ),
            annotations_json: Some("{\"destructiveHint\":true}".to_string()),
        };
        db.hold_changed_tool(&srv, &changed_def).unwrap();
        assert!(db.list_approved_tools().unwrap().is_empty());
        let pending = db.list_pending_tools(None).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, ToolStatus::ChangedHeld);
        assert_eq!(pending[0].canonical_hash.as_deref(), Some("fh1"));
        assert_eq!(pending[0].pending_hash.as_deref(), Some("fh2"));

        db.reject_tool_change(&srv, "fresh").unwrap();
        assert!(db.list_pending_tools(None).unwrap().is_empty());
        assert!(db.list_approved_tools().unwrap().is_empty());
        let all = db.list_server_tools(&srv).unwrap();
        assert_eq!(all[0].status, ToolStatus::Rejected);
        assert_eq!(all[0].canonical_hash.as_deref(), Some("fh1"));
        assert!(all[0].pending_hash.is_none());
    }

    #[test]
    fn activity_events_record_started_finish_filter_tail_and_prune() {
        let db = Database::open_in_memory().unwrap();
        let alpha = ServerName::parse("alpha").unwrap();
        let beta = ServerName::parse("beta").unwrap();

        let id1 = db
            .insert_started_event(&NewActivityEvent {
                session_id: "sess-1".to_string(),
                project_root: "/proj/a".to_string(),
                event_kind: "tool_call".to_string(),
                server_name: Some(alpha.clone()),
                capability_name: Some("echo".to_string()),
                decision: Some("allow".to_string()),
                arg_names_json: Some(r#"["text"]"#.to_string()),
                redacted_args: None,
            })
            .unwrap();
        let started_rows = db.query_activity_events(&HistoryQuery::default()).unwrap();
        assert_eq!(started_rows.len(), 1);
        assert_eq!(started_rows[0].outcome, ActivityOutcome::Started);
        assert!(started_rows[0].latency_ms.is_none());

        db.finish_activity_event(
            id1,
            &FinishActivityEvent {
                outcome: ActivityOutcome::Ok,
                latency_ms: 17,
                error_code: None,
            },
        )
        .unwrap();

        let id2 = db
            .insert_started_event(&NewActivityEvent {
                session_id: "sess-1".to_string(),
                project_root: "/proj/a".to_string(),
                event_kind: "tool_call".to_string(),
                server_name: Some(beta.clone()),
                capability_name: Some("mutate_item".to_string()),
                decision: Some("ask".to_string()),
                arg_names_json: Some(r#"["target"]"#.to_string()),
                redacted_args: None,
            })
            .unwrap();
        db.finish_activity_event(
            id2,
            &FinishActivityEvent {
                outcome: ActivityOutcome::Timeout,
                latency_ms: 60_000,
                error_code: Some("ERR_CALL_TIMEOUT".to_string()),
            },
        )
        .unwrap();

        let id3 = db
            .insert_started_event(&NewActivityEvent {
                session_id: "sess-1".to_string(),
                project_root: "/proj/b".to_string(),
                event_kind: "tool_call".to_string(),
                server_name: Some(alpha.clone()),
                capability_name: Some("read".to_string()),
                decision: Some("allow".to_string()),
                arg_names_json: Some("[]".to_string()),
                redacted_args: None,
            })
            .unwrap();
        db.finish_activity_event(
            id3,
            &FinishActivityEvent {
                outcome: ActivityOutcome::Ok,
                latency_ms: 5,
                error_code: None,
            },
        )
        .unwrap();

        let tail2 = db
            .query_activity_events(&HistoryQuery {
                tail: Some(2),
                server: None,
            })
            .unwrap();
        assert_eq!(tail2.len(), 2);
        assert_eq!(tail2[0].event_id, id2);
        assert_eq!(tail2[1].event_id, id3);

        let only_alpha = db
            .query_activity_events(&HistoryQuery {
                tail: None,
                server: Some(alpha),
            })
            .unwrap();
        assert_eq!(only_alpha.len(), 2);
        assert_eq!(only_alpha[0].event_id, id1);
        assert_eq!(only_alpha[1].event_id, id3);

        // Age event 1 past retention cutoff and verify startup pruning removes only old rows.
        db.connection()
            .execute(
                "UPDATE activity_events SET ts = ?1 WHERE event_id = ?2",
                params![now_unix_secs() - (91 * 86_400), id1],
            )
            .unwrap();
        let removed = db.prune_activity_events(90).unwrap();
        assert_eq!(removed, 1);

        let remaining = db.query_activity_events(&HistoryQuery::default()).unwrap();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].event_id, id2);
        assert_eq!(remaining[1].event_id, id3);

        assert!(
            db.finish_activity_event(
                9999,
                &FinishActivityEvent {
                    outcome: ActivityOutcome::Error,
                    latency_ms: 1,
                    error_code: None,
                }
            )
            .is_err()
        );
    }
}
