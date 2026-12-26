use crate::types::Result;
use rusqlite::Connection;
use std::path::Path;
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

pub struct Database {
    conn: Connection,
}

impl Database {
    /// Open or create a Kalari SQLite database in WAL mode and apply migrations.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::configure_and_migrate(conn)
    }

    /// Open an in-memory SQLite database (useful for isolated unit tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::configure_and_migrate(conn)
    }

    fn configure_and_migrate(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_millis(5000))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let user_version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if user_version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
            conn.pragma_update(None, "user_version", 1)?;
        }

        Ok(Self { conn })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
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

        // Re-opening must succeed without re-running DDL errors.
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
}
