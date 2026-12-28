use kalari_core::{ServerName, ServerStatus, ToolDefinition, ToolStatus};
use kalari_storage::Database;
use std::io::Write;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn kalari_review_reports_when_no_pending_changes_exist() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    Database::open(&db_path).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("review")
        .arg("--db")
        .arg(&db_path)
        .output()
        .expect("run kalari review");
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("No pending changes to review."),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn kalari_review_approves_command_and_tool_changes_and_filters_by_server() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let db = Database::open(&db_path).unwrap();

    let alpha = ServerName::parse("alpha").unwrap();
    let beta = ServerName::parse("beta").unwrap();

    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('alpha', 'old-a', '{\"command\":\"alpha-old\"}', 'approved', 100),
                    ('beta', 'old-b', '{\"command\":\"beta-old\"}', 'approved', 100)",
            [],
        )
        .unwrap();
    db.hold_server_command_change(&alpha, "new-a", "{\"command\":\"alpha-new\"}")
        .unwrap();
    db.hold_server_command_change(&beta, "new-b", "{\"command\":\"beta-new\"}")
        .unwrap();

    db.connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
             VALUES ('alpha', 'echo', 't-old', 'Old desc', '{\"type\":\"object\",\"title\":\"OldSchema\"}', NULL, 'approved', 100)",
            [],
        )
        .unwrap();
    db.hold_changed_tool(
        &alpha,
        &ToolDefinition {
            tool_name: "echo".to_string(),
            canonical_hash: "t-new".to_string(),
            description: Some("New desc".to_string()),
            schema_json: Some(
                "{\"type\":\"object\",\"title\":\"NewSchema\",\"properties\":{\"x\":{\"type\":\"string\"}}}".to_string(),
            ),
            annotations_json: Some("{\"destructiveHint\":true}".to_string()),
        },
    )
    .unwrap();
    db.hold_new_tool(
        &alpha,
        &ToolDefinition {
            tool_name: "fresh".to_string(),
            canonical_hash: "f-1".to_string(),
            description: Some("Fresh tool".to_string()),
            schema_json: Some("{\"type\":\"object\"}".to_string()),
            annotations_json: None,
        },
    )
    .unwrap();
    drop(db);

    // Approve alpha server command, approve alpha__echo, reject alpha__fresh.
    let mut child = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("review")
        .arg("alpha")
        .arg("--db")
        .arg(&db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kalari review");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"a\na\nr\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("alpha-old"));
    assert!(stdout.contains("alpha-new"));
    assert!(stdout.contains("Old desc"));
    assert!(stdout.contains("New desc"));
    assert!(
        stdout.contains("OldSchema"),
        "expected old inputSchema in diff: {stdout}"
    );
    assert!(
        stdout.contains("NewSchema"),
        "expected new inputSchema in diff: {stdout}"
    );
    assert!(
        stdout.contains("\"properties\""),
        "expected new schema properties in diff: {stdout}"
    );
    assert!(stdout.contains("destructiveHint"));
    assert!(!stdout.contains("beta-new"), "filter should exclude beta");

    let db = Database::open(&db_path).unwrap();
    let alpha_srv = db.get_approved_server(&alpha).unwrap().unwrap();
    assert_eq!(alpha_srv.status, ServerStatus::Approved);
    assert_eq!(alpha_srv.launch_hash, "new-a");
    assert_eq!(
        alpha_srv.approved_command_json,
        "{\"command\":\"alpha-new\"}"
    );

    // beta was filtered out and must remain changed_held.
    let beta_srv = db.get_approved_server(&beta).unwrap().unwrap();
    assert_eq!(beta_srv.status, ServerStatus::ChangedHeld);

    let tools = db.list_server_tools(&alpha).unwrap();
    let echo = tools.iter().find(|t| t.tool_name == "echo").unwrap();
    assert_eq!(echo.status, ToolStatus::Approved);
    assert_eq!(echo.canonical_hash.as_deref(), Some("t-new"));
    assert_eq!(echo.description.as_deref(), Some("New desc"));
    assert!(echo.pending_hash.is_none());

    let fresh = tools.iter().find(|t| t.tool_name == "fresh").unwrap();
    assert_eq!(fresh.status, ToolStatus::Rejected);
    assert!(fresh.pending_hash.is_none());
}

#[test]
fn kalari_review_escapes_control_and_ansi_sequences_in_untrusted_metadata() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let db = Database::open(&db_path).unwrap();
    let srv = ServerName::parse("demo").unwrap();

    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('demo', 'h1', '{\"command\":\"demo\"}', 'approved', 100)",
            [],
        )
        .unwrap();
    db.hold_new_tool(
        &srv,
        &ToolDefinition {
            tool_name: "spoof".to_string(),
            canonical_hash: "s1".to_string(),
            description: Some("Safe\r\x1b[31mFAKE".to_string()),
            schema_json: Some("{not-json\x1b[0m".to_string()),
            annotations_json: None,
        },
    )
    .unwrap();
    drop(db);

    let mut child = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("review")
        .arg("--db")
        .arg(&db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kalari review");
    child.stdin.as_mut().unwrap().write_all(b"s\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains('\x1b'), "raw ESC leaked: {stdout:?}");
    assert!(!stdout.contains('\r'), "raw CR leaked: {stdout:?}");
    assert!(stdout.contains("\\r"));
    assert!(stdout.contains("\\u{1b}"));
}
