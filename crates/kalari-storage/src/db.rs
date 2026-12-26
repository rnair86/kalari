use kalari_core::{
    ApprovedToolRecord, CatalogStore, KalariError, Result, ServerLaunchSpec, ServerName,
};
use rusqlite::{Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::time::Duration;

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
}
