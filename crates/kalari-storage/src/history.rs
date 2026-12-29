//! SQLite WAL adapter for `activity_events` audit history.

use crate::db::{Database, map_sqlite_err, now_unix_secs};
use kalari_core::{
    ActivityEvent, ActivityOutcome, FinishActivityEvent, HistoryQuery, HistoryStore, KalariError,
    NewActivityEvent, Result, ServerName,
};
use rusqlite::{Row, params};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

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

impl Database {
    /// Insert a pre-dispatch `started` row into `activity_events` and return its `event_id`.
    pub fn insert_started_event(&self, event: &NewActivityEvent) -> Result<i64> {
        self.connection()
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
        Ok(self.connection().last_insert_rowid())
    }

    /// Update an `activity_events` row with its final outcome, latency, and optional error code.
    pub fn finish_activity_event(&self, event_id: i64, finish: &FinishActivityEvent) -> Result<()> {
        let updated = self
            .connection()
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

    /// Delete `activity_events` rows with `ts < cutoff_ts`.
    pub fn prune_activity_events_before(&self, cutoff_ts: i64) -> Result<usize> {
        let deleted = self
            .connection()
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
            .connection()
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
}

/// Thread-safe `HistoryStore` adapter backed by a local SQLite WAL file.
///
/// Keeps one lazily opened connection so per-call pre-dispatch and finish
/// audit writes stay within the proxy latency budget.
#[derive(Clone)]
pub struct SqliteHistoryStore {
    db_path: PathBuf,
    connection: Arc<Mutex<Option<Database>>>,
}

impl fmt::Debug for SqliteHistoryStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteHistoryStore")
            .field("db_path", &self.db_path)
            .finish()
    }
}

impl SqliteHistoryStore {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            connection: Arc::new(Mutex::new(None)),
        }
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn with_db<T>(&self, operation: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
        let mut guard = self
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(Database::open(&self.db_path)?);
        }
        let db = guard
            .as_ref()
            .expect("database connection just initialized");
        operation(db)
    }
}

impl HistoryStore for SqliteHistoryStore {
    fn insert_started(&self, event: &NewActivityEvent) -> Result<i64> {
        self.with_db(|db| db.insert_started_event(event))
    }

    fn finish_event(&self, event_id: i64, finish: &FinishActivityEvent) -> Result<()> {
        self.with_db(|db| db.finish_activity_event(event_id, finish))
    }

    fn prune_older_than(&self, retention_days: u32) -> Result<usize> {
        self.with_db(|db| db.prune_activity_events(retention_days))
    }

    fn query_history(&self, query: &HistoryQuery) -> Result<Vec<ActivityEvent>> {
        self.with_db(|db| db.query_activity_events(query))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn sqlite_store_reuses_its_connection_and_sees_external_commits() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        let store = SqliteHistoryStore::new(db_path.clone());
        let started = NewActivityEvent {
            session_id: "sess-reuse".to_string(),
            project_root: "/proj/reuse".to_string(),
            event_kind: "tool_call".to_string(),
            server_name: Some(ServerName::parse("demo").unwrap()),
            capability_name: Some("echo".to_string()),
            decision: Some("allow".to_string()),
            arg_names_json: Some("[]".to_string()),
            redacted_args: None,
        };
        let id = store.insert_started(&started).unwrap();
        // A separate connection commits while the store keeps its cached connection.
        let other = Database::open(&db_path).unwrap();
        other
            .finish_activity_event(
                id,
                &FinishActivityEvent {
                    outcome: ActivityOutcome::Ok,
                    latency_ms: 3,
                    error_code: None,
                },
            )
            .unwrap();
        let events = store.query_history(&HistoryQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, id);
        assert_eq!(events[0].outcome, ActivityOutcome::Ok);
        assert_eq!(events[0].latency_ms, Some(3));
    }
}
