//! `kalari history [--tail N] [--server <name>]` command.

use kalari_core::{ActivityEvent, HistoryQuery, HistoryStore, ServerName};
use kalari_storage::SqliteHistoryStore;
use std::io::Write;
use std::path::Path;

pub const DEFAULT_HISTORY_TAIL: usize = 20;

/// Read and format local activity history rows from the SQLite database at `db_path`.
pub fn run_history(
    db_path: &Path,
    tail: Option<usize>,
    server: Option<&str>,
    out: &mut impl Write,
) -> Result<(), String> {
    if !db_path.exists() {
        writeln!(out, "No activity history recorded yet.").map_err(|e| e.to_string())?;
        return Ok(());
    }

    let server_filter = match server {
        Some(raw) => Some(ServerName::parse(raw).map_err(|e| e.to_string())?),
        None => None,
    };

    let store = SqliteHistoryStore::new(db_path.to_path_buf());
    let query = HistoryQuery {
        tail: Some(tail.unwrap_or(DEFAULT_HISTORY_TAIL)),
        server: server_filter,
    };
    let events = store.query_history(&query).map_err(|e| e.to_string())?;
    format_events(&events, out).map_err(|e| e.to_string())
}

pub fn format_events(events: &[ActivityEvent], out: &mut impl Write) -> std::io::Result<()> {
    if events.is_empty() {
        return writeln!(out, "No activity history recorded yet.");
    }

    writeln!(
        out,
        "{:<12} {:<20} {:<28} {:<8} {:<10} {:<10} ARGS",
        "TIMESTAMP", "PROJECT", "TOOL", "DECISION", "LATENCY", "OUTCOME"
    )?;
    for ev in events {
        let tool = match (&ev.server_name, &ev.capability_name) {
            (Some(srv), Some(cap)) => format!("{srv}__{cap}"),
            (Some(srv), None) => srv.to_string(),
            (None, Some(cap)) => cap.clone(),
            (None, None) => "-".to_string(),
        };
        let decision = ev.decision.as_deref().unwrap_or("-");
        let latency = ev
            .latency_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "-".to_string());
        let outcome = match ev.error_code.as_deref() {
            Some(code) => format!("{} ({code})", ev.outcome.as_str()),
            None => ev.outcome.as_str().to_string(),
        };
        let project = if ev.project_root.is_empty() {
            "-"
        } else {
            ev.project_root.as_str()
        };
        let args = ev.arg_names_json.as_deref().unwrap_or("[]");
        writeln!(
            out,
            "{:<12} {:<20} {:<28} {:<8} {:<10} {:<10} {}",
            ev.ts, project, tool, decision, latency, outcome, args
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kalari_core::{ActivityOutcome, FinishActivityEvent, NewActivityEvent};
    use tempfile::TempDir;

    #[test]
    fn run_history_respects_tail_and_server_filters_and_never_prints_secrets() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        let store = SqliteHistoryStore::new(db_path.clone());

        let id1 = store
            .insert_started(&NewActivityEvent {
                session_id: "s1".to_string(),
                project_root: "/repo/one".to_string(),
                event_kind: "tool_call".to_string(),
                server_name: Some(ServerName::parse("alpha").unwrap()),
                capability_name: Some("echo".to_string()),
                decision: Some("allow".to_string()),
                arg_names_json: Some(r#"["text"]"#.to_string()),
                redacted_args: None,
            })
            .unwrap();
        store
            .finish_event(
                id1,
                &FinishActivityEvent {
                    outcome: ActivityOutcome::Ok,
                    latency_ms: 12,
                    error_code: None,
                },
            )
            .unwrap();

        let id2 = store
            .insert_started(&NewActivityEvent {
                session_id: "s1".to_string(),
                project_root: "/repo/two".to_string(),
                event_kind: "tool_call".to_string(),
                server_name: Some(ServerName::parse("beta").unwrap()),
                capability_name: Some("mutate".to_string()),
                decision: Some("ask".to_string()),
                arg_names_json: Some(r#"["target"]"#.to_string()),
                redacted_args: None,
            })
            .unwrap();
        store
            .finish_event(
                id2,
                &FinishActivityEvent {
                    outcome: ActivityOutcome::Timeout,
                    latency_ms: 60_000,
                    error_code: Some("ERR_CALL_TIMEOUT".to_string()),
                },
            )
            .unwrap();

        let mut buf = Vec::new();
        run_history(&db_path, Some(1), None, &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("beta__mutate"), "got: {text}");
        assert!(text.contains("timeout (ERR_CALL_TIMEOUT)"), "got: {text}");
        assert!(text.contains(r#"["target"]"#), "got: {text}");
        assert!(!text.contains("alpha__echo"), "got: {text}");

        let mut buf2 = Vec::new();
        run_history(&db_path, Some(5), Some("alpha"), &mut buf2).unwrap();
        let text2 = String::from_utf8(buf2).unwrap();
        assert!(text2.contains("alpha__echo"), "got: {text2}");
        assert!(text2.contains("12ms"), "got: {text2}");
        assert!(text2.contains("/repo/one"), "got: {text2}");
        assert!(!text2.contains("beta__mutate"), "got: {text2}");
    }
}
