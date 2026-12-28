//! End-to-end CLI test for `kalari history [--tail N] [--server <name>]`.

use kalari_core::{
    ActivityOutcome, FinishActivityEvent, HistoryStore, NewActivityEvent, ServerName,
};
use kalari_storage::SqliteHistoryStore;
use std::process::Command;
use tempfile::TempDir;

fn kalari_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kalari")
}

#[test]
fn kalari_history_filters_by_tail_and_server() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let store = SqliteHistoryStore::new(db_path.clone());

    let id1 = store
        .insert_started(&NewActivityEvent {
            session_id: "sess-1".to_string(),
            project_root: "/proj/alpha".to_string(),
            event_kind: "tool_call".to_string(),
            server_name: Some(ServerName::parse("demo").unwrap()),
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
                latency_ms: 9,
                error_code: None,
            },
        )
        .unwrap();

    let id2 = store
        .insert_started(&NewActivityEvent {
            session_id: "sess-1".to_string(),
            project_root: "/proj/beta".to_string(),
            event_kind: "tool_call".to_string(),
            server_name: Some(ServerName::parse("other").unwrap()),
            capability_name: Some("write".to_string()),
            decision: Some("ask".to_string()),
            arg_names_json: Some(r#"["path"]"#.to_string()),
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

    let tail_out = Command::new(kalari_bin())
        .args(["history", "--db"])
        .arg(&db_path)
        .args(["--tail", "1"])
        .output()
        .unwrap();
    assert!(tail_out.status.success());
    let stdout = String::from_utf8_lossy(&tail_out.stdout);
    assert!(stdout.contains("other__write"), "stdout: {stdout}");
    assert!(
        stdout.contains("timeout (ERR_CALL_TIMEOUT)"),
        "stdout: {stdout}"
    );
    assert!(!stdout.contains("demo__echo"), "stdout: {stdout}");

    let srv_out = Command::new(kalari_bin())
        .args(["history", "--db"])
        .arg(&db_path)
        .args(["--server", "demo"])
        .output()
        .unwrap();
    assert!(srv_out.status.success());
    let stdout2 = String::from_utf8_lossy(&srv_out.stdout);
    assert!(stdout2.contains("demo__echo"), "stdout: {stdout2}");
    assert!(stdout2.contains("/proj/alpha"), "stdout: {stdout2}");
    assert!(stdout2.contains("9ms"), "stdout: {stdout2}");
    assert!(!stdout2.contains("other__write"), "stdout: {stdout2}");
}

#[test]
fn kalari_history_handles_missing_db_gracefully() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("missing.db");
    let out = Command::new(kalari_bin())
        .args(["history", "--db"])
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("No activity history"));
}
