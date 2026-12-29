//! Integration tests for S6: pre-spawn launch_hash verification, canonical
//! tool change detection on connect and `notifications/tools/list_changed`.

use kalari_core::{
    KalariError, SecretRef, SecretStore, ServerLaunchSpec, ServerName, ServerStatus, ToolStatus,
    launch_command_hash, tool_canonical_hash,
};
use kalari_mcp::server::KalariServer;
use kalari_storage::{ConfigSource, Database, SqliteCatalogStore};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct CountingSecretStore {
    reads: Arc<AtomicUsize>,
    value: String,
}

impl SecretStore for CountingSecretStore {
    fn get(&self, _reference: &SecretRef) -> Result<Option<String>, KalariError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(Some(self.value.clone()))
    }

    fn set(&self, _reference: &SecretRef, _value: &str) -> Result<(), KalariError> {
        Ok(())
    }

    fn delete(&self, _reference: &SecretRef) -> Result<(), KalariError> {
        Ok(())
    }
}

fn echo_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "text": { "type": "string" } },
        "required": ["text"]
    })
}

fn echo_annotations() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false })
}

fn seed_server(
    db_path: &Path,
    marker_path: &Path,
    extra_env: &[(&str, &str)],
    with_secret_ref: bool,
) -> (ServerLaunchSpec, String) {
    let mut env = BTreeMap::from([(
        "FAKE_MCP_SPAWN_MARKER".to_string(),
        marker_path.to_string_lossy().into_owned(),
    )]);
    if with_secret_ref {
        env.insert("API_KEY".to_string(), "keychain:demo/API_KEY".to_string());
    }
    for (k, v) in extra_env {
        env.insert((*k).to_string(), (*v).to_string());
    }

    let spec = ServerLaunchSpec {
        command: env!("CARGO_BIN_EXE_fake_mcp_server").to_string(),
        args: Vec::new(),
        env,
    };
    let lhash = launch_command_hash(&spec.command, &spec.args);
    let schema = echo_schema();
    let ann = echo_annotations();
    let echo_hash = tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&schema),
        Some(&ann),
    );

    let db = Database::open(db_path).unwrap();
    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('demo', ?1, ?2, 'approved', 100)",
            [&lhash, &serde_json::to_string(&spec).unwrap()],
        )
        .unwrap();
    db.connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
             VALUES ('demo', 'echo', ?1, 'Echoes input text back to the caller.', ?2, ?3, 'approved', 100)",
            [&echo_hash, &schema.to_string(), &ann.to_string()],
        )
        .unwrap();
    (spec, lhash)
}

fn spawn_count(marker_path: &Path) -> usize {
    std::fs::read_to_string(marker_path)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

async fn send_json(writer: &mut DuplexStream, msg: &Value) {
    let mut line = serde_json::to_string(msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_json(reader: &mut BufReader<DuplexStream>) -> Value {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
        .await
        .expect("timed out waiting for MCP message")
        .unwrap();
    assert!(n > 0, "unexpected EOF from KalariServer");
    serde_json::from_str(line.trim()).unwrap()
}

async fn recv_response(
    reader: &mut BufReader<DuplexStream>,
    expected_id: u64,
) -> (Value, Vec<Value>) {
    let mut notifications = Vec::new();
    loop {
        let msg = recv_json(reader).await;
        if msg.get("id").and_then(Value::as_u64) == Some(expected_id) {
            return (msg, notifications);
        }
        notifications.push(msg);
    }
}

async fn start_session(
    db_path: &Path,
    config_path: &Path,
    secrets: Arc<dyn SecretStore>,
) -> (
    DuplexStream,
    BufReader<DuplexStream>,
    tokio::task::JoinHandle<()>,
) {
    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.to_path_buf())),
        Arc::new(ConfigSource::open(config_path.to_path_buf()).unwrap()),
    )
    .unwrap()
    .with_secret_store(secrets);

    let (client_to_server, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, server_to_client) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
    });

    let mut w = client_to_server;
    let mut r = BufReader::new(server_to_client);
    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "change-detection-test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let _ = recv_response(&mut r, 1).await;
    send_json(
        &mut w,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    (w, r, handle)
}

#[tokio::test]
async fn altered_config_command_blocks_before_keychain_and_spawn() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(&db_path, &marker_path, &[], true);

    std::fs::write(
        &config_path,
        r#"
version = 1
[permissions]
default = "allow"

[servers.demo]
command = "tampered-binary"
args = ["--evil"]
[servers.demo.env]
API_KEY = "keychain:demo/API_KEY"
"#,
    )
    .unwrap();

    let reads = Arc::new(AtomicUsize::new(0));
    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::clone(&reads),
        value: "super-secret".to_string(),
    });

    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "hi" } }
        }),
    )
    .await;
    let (resp, _) = recv_response(&mut r, 2).await;
    assert_eq!(resp["error"]["code"], -32600);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("SERVER_COMMAND_CHANGED"),
        "expected SERVER_COMMAND_CHANGED, got {resp}"
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0, "must not read keychain");
    assert_eq!(spawn_count(&marker_path), 0, "must not spawn upstream");

    let db = Database::open(&db_path).unwrap();
    let rec = db
        .get_approved_server(&ServerName::parse("demo").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(rec.status, ServerStatus::ChangedHeld);
    assert_eq!(
        rec.pending_hash.as_deref(),
        Some(launch_command_hash("tampered-binary", &["--evil".to_string()]).as_str())
    );
    let pending_spec: ServerLaunchSpec =
        serde_json::from_str(rec.pending_command_json.as_deref().unwrap()).unwrap();
    assert_eq!(pending_spec.command, "tampered-binary");
    assert_eq!(pending_spec.args, vec!["--evil"]);

    // Subsequent call against already-held server must also skip keychain and spawn.
    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "again" } }
        }),
    )
    .await;
    let (resp2, _) = recv_response(&mut r, 3).await;
    assert!(
        resp2["error"]["message"]
            .as_str()
            .unwrap()
            .contains("SERVER_COMMAND_CHANGED")
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(spawn_count(&marker_path), 0);

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn reordered_schema_keys_produce_zero_false_positives() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(
        &db_path,
        &marker_path,
        &[("FAKE_MCP_REORDER_ECHO_SCHEMA", "1")],
        false,
    );
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: String::new(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "clean" } }
        }),
    )
    .await;
    let (resp, _) = recv_response(&mut r, 2).await;
    assert_eq!(resp["result"]["content"][0]["text"], "clean");

    let db = Database::open(&db_path).unwrap();
    let tools = db
        .list_server_tools(&ServerName::parse("demo").unwrap())
        .unwrap();
    assert_eq!(tools[0].tool_name, "echo");
    assert_eq!(tools[0].status, ToolStatus::Approved);

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn mid_session_tool_mutation_holds_tool_excludes_from_list_and_blocks_calls() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(
        &db_path,
        &marker_path,
        &[("FAKE_MCP_EXTRA_TOOL", "1")],
        false,
    );
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: String::new(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    // Trigger mutation on echo; fake server emits notifications/tools/list_changed afterward.
    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "__mutate__" } }
        }),
    )
    .await;
    let (first_resp, _) = recv_response(&mut r, 2).await;
    assert_eq!(first_resp["result"]["content"][0]["text"], "__mutate__");

    // Wait for KalariServer to process the upstream notification, mark echo as changed_held,
    // and forward notifications/tools/list_changed to the client.
    let mut saw_list_changed = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !saw_list_changed {
        let msg = tokio::time::timeout(
            deadline.saturating_duration_since(std::time::Instant::now()),
            recv_json(&mut r),
        )
        .await
        .expect("timed out waiting for notifications/tools/list_changed from KalariServer");
        if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed") {
            saw_list_changed = true;
        }
    }
    let db = Database::open(&db_path).unwrap();
    let pending = db
        .list_pending_tools(Some(&ServerName::parse("demo").unwrap()))
        .unwrap();
    let echo = pending
        .iter()
        .find(|t| t.tool_name == "echo" && t.status == ToolStatus::ChangedHeld)
        .expect("echo should transition to changed_held");
    assert!(
        echo.pending_description
            .as_deref()
            .unwrap()
            .contains("MUTATED")
    );
    assert!(
        pending
            .iter()
            .any(|t| t.tool_name == "surprise_tool" && t.status == ToolStatus::NewHeld),
        "unseen tool should be recorded as new_held"
    );

    // tools/list must now exclude held tools (both echo and surprise_tool).
    send_json(
        &mut w,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
    )
    .await;
    let (list_resp, _) = recv_response(&mut r, 3).await;
    let names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.is_empty(),
        "expected held tools excluded, got {names:?}"
    );

    // Calling demo__echo directly must fail with TOOL_HELD_CHANGED.
    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "blocked" } }
        }),
    )
    .await;
    let (blocked_resp, _) = recv_response(&mut r, 4).await;
    assert_eq!(blocked_resp["error"]["code"], -32600);
    assert!(
        blocked_resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TOOL_HELD_CHANGED"),
        "expected TOOL_HELD_CHANGED, got {blocked_resp}"
    );

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn connect_time_tool_mutation_blocks_triggering_call_with_tool_held_changed() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(&db_path, &marker_path, &[], false);
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    // Alter the stored approved hash so live tools/list on initial spawn detects drift.
    Database::open(&db_path)
        .unwrap()
        .connection()
        .execute(
            "UPDATE approved_tools SET canonical_hash = 'stale-hash' WHERE server_name = 'demo' AND tool_name = 'echo'",
            [],
        )
        .unwrap();

    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: String::new(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "should-block" } }
        }),
    )
    .await;
    let (resp, notifications) = recv_response(&mut r, 2).await;
    assert_eq!(resp["error"]["code"], -32600);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TOOL_HELD_CHANGED"),
        "expected TOOL_HELD_CHANGED, got {resp}"
    );
    assert!(
        notifications.iter().any(|m| {
            m.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed")
        }),
        "expected notifications/tools/list_changed on connect-time drift, got {notifications:?}"
    );

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn server_absent_from_config_blocks_when_stored_launch_hash_mismatches() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(&db_path, &marker_path, &[], true);
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    Database::open(&db_path)
        .unwrap()
        .connection()
        .execute(
            "UPDATE approved_servers SET launch_hash = 'corrupted-hash' WHERE server_name = 'demo'",
            [],
        )
        .unwrap();

    let reads = Arc::new(AtomicUsize::new(0));
    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::clone(&reads),
        value: "secret".to_string(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "blocked" } }
        }),
    )
    .await;
    let (resp, _) = recv_response(&mut r, 2).await;
    assert_eq!(resp["error"]["code"], -32600);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("SERVER_COMMAND_CHANGED"),
        "expected SERVER_COMMAND_CHANGED, got {resp}"
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(spawn_count(&marker_path), 0);

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn direct_call_to_tool_already_held_at_startup_returns_tool_held_changed() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(&db_path, &marker_path, &[], false);
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    Database::open(&db_path)
        .unwrap()
        .connection()
        .execute(
            "UPDATE approved_tools SET status = 'changed_held' WHERE server_name = 'demo' AND tool_name = 'echo'",
            [],
        )
        .unwrap();

    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: String::new(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "blocked" } }
        }),
    )
    .await;
    let (resp, _) = recv_response(&mut r, 2).await;
    assert_eq!(resp["error"]["code"], -32600);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TOOL_HELD_CHANGED"),
        "expected TOOL_HELD_CHANGED, got {resp}"
    );
    assert_eq!(spawn_count(&marker_path), 0);

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn approved_tool_missing_from_live_list_is_held_and_blocked() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(&db_path, &marker_path, &[], false);
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    // Seed an approved tool that fake_mcp_server does not advertise in tools/list.
    Database::open(&db_path)
        .unwrap()
        .connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, status, approved_at)
             VALUES ('demo', 'ghost_tool', 'gh1', 'Disappeared tool', '{\"type\":\"object\"}', 'approved', 100)",
            [],
        )
        .unwrap();

    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: String::new(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__ghost_tool", "arguments": {} }
        }),
    )
    .await;
    let (resp, _) = recv_response(&mut r, 2).await;
    assert_eq!(resp["error"]["code"], -32600);
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TOOL_HELD_CHANGED"),
        "expected TOOL_HELD_CHANGED for missing live tool, got {resp}"
    );

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn approving_held_tool_in_store_refreshes_running_session_catalog() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(&db_path, &marker_path, &[], false);
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    let schema = echo_schema();
    let ann = echo_annotations();
    let real_hash = tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&schema),
        Some(&ann),
    );
    let db = Database::open(&db_path).unwrap();
    db.connection()
        .execute(
            "UPDATE approved_tools
             SET status = 'changed_held',
                 canonical_hash = 'old-hash',
                 pending_hash = ?1,
                 pending_description = 'Echoes input text back to the caller.',
                 pending_schema_json = ?2,
                 pending_annotations_json = ?3
             WHERE server_name = 'demo' AND tool_name = 'echo'",
            [&real_hash, &schema.to_string(), &ann.to_string()],
        )
        .unwrap();
    drop(db);

    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: String::new(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    // Before approval: excluded from tools/list and blocked with TOOL_HELD_CHANGED.
    send_json(
        &mut w,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    let (list1, _) = recv_response(&mut r, 2).await;
    assert!(list1["result"]["tools"].as_array().unwrap().is_empty());

    // Approve via Database (same path as `kalari review`).
    let db = Database::open(&db_path).unwrap();
    db.approve_tool_change(&ServerName::parse("demo").unwrap(), "echo", &real_hash)
        .unwrap();
    drop(db);

    // Without restarting KalariServer, tools/list exposes echo and tools/call succeeds.
    send_json(
        &mut w,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
    )
    .await;
    let (list2, _) = recv_response(&mut r, 3).await;
    let names: Vec<&str> = list2["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["demo__echo"]);

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "after-approval" } }
        }),
    )
    .await;
    let (call_resp, _) = recv_response(&mut r, 4).await;
    assert_eq!(call_resp["result"]["content"][0]["text"], "after-approval");

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn initial_tools_list_error_redacts_keychain_secret() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(
        &db_path,
        &marker_path,
        &[("FAKE_MCP_FAIL_TOOLS_LIST", "1")],
        true,
    );
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    let canary = "canary-list-secret-99x";
    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: canary.to_string(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "hi" } }
        }),
    )
    .await;
    let (resp, _) = recv_response(&mut r, 2).await;
    let err_msg = resp["error"]["message"].as_str().unwrap();
    assert!(
        !err_msg.contains(canary),
        "secret leaked in error: {err_msg}"
    );
    assert!(
        err_msg.contains("REDACTED"),
        "expected redaction marker: {err_msg}"
    );

    drop(w);
    let _ = handle.await;
}

#[tokio::test]
async fn notification_tools_list_error_redacts_secret_and_stays_held_after_refresh() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    let recover_gate = dir.path().join("recover.gate");
    seed_server(
        &db_path,
        &marker_path,
        &[(
            "FAKE_MCP_RECOVER_GATE",
            recover_gate.to_string_lossy().as_ref(),
        )],
        true,
    );
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    let canary = "canary-notify-secret-42z";
    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: canary.to_string(),
    });
    let stderr_lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink_lines = Arc::clone(&stderr_lines);
    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.clone())),
        Arc::new(ConfigSource::open(config_path).unwrap()),
    )
    .unwrap()
    .with_secret_store(secrets)
    .with_stderr_sink(Arc::new(move |line: &str| {
        sink_lines.lock().unwrap().push(line.to_string());
    }));

    let (mut w, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
    let mut r = BufReader::new(client_rx);
    let handle = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
    });

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "notify-err-test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let _ = recv_response(&mut r, 1).await;
    send_json(
        &mut w,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;

    // Trigger a list_changed notification whose subsequent tools/list fails with the secret.
    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "__fail_list__" } }
        }),
    )
    .await;
    let (first_resp, _) = recv_response(&mut r, 2).await;
    assert_eq!(first_resp["result"]["content"][0]["text"], "__fail_list__");

    // Wait for KalariServer to emit notifications/tools/list_changed after holding demo's tools.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut saw_notification = false;
    while !saw_notification {
        let msg = tokio::time::timeout(
            deadline.saturating_duration_since(std::time::Instant::now()),
            recv_json(&mut r),
        )
        .await
        .expect("timed out waiting for notifications/tools/list_changed after failure");
        if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed") {
            saw_notification = true;
        }
    }

    let logs = stderr_lines.lock().unwrap().join("\n");
    assert!(
        !logs.contains(canary),
        "secret leaked in notification stderr log: {logs}"
    );
    assert!(
        logs.contains("[REDACTED]"),
        "expected [REDACTED] in notification stderr log: {logs}"
    );

    // Subsequent tools/list triggers refresh_catalog_from_store and MUST keep demo__echo held.
    send_json(
        &mut w,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
    )
    .await;
    let (list_resp, _) = recv_response(&mut r, 3).await;
    assert!(
        list_resp["result"]["tools"].as_array().unwrap().is_empty(),
        "verification-failure hold must not be cleared by catalog refresh: {list_resp}"
    );

    // Calling demo__echo must remain blocked with TOOL_HELD_CHANGED.
    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "blocked" } }
        }),
    )
    .await;
    let (blocked_resp, _) = recv_response(&mut r, 4).await;
    assert_eq!(blocked_resp["error"]["code"], -32600);
    assert!(
        blocked_resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TOOL_HELD_CHANGED"),
        "expected TOOL_HELD_CHANGED while verification failed, got {blocked_resp}"
    );

    // Signal upstream recovery; it emits a new list_changed and serves a valid tools/list.
    std::fs::write(&recover_gate, "go").unwrap();
    let recover_deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut saw_recovery = false;
    while !saw_recovery {
        let msg = tokio::time::timeout(
            recover_deadline.saturating_duration_since(std::time::Instant::now()),
            recv_json(&mut r),
        )
        .await
        .expect("timed out waiting for recovery notifications/tools/list_changed");
        if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed") {
            saw_recovery = true;
        }
    }

    send_json(
        &mut w,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {} }),
    )
    .await;
    let (recovered_list, _) = recv_response(&mut r, 5).await;
    let recovered_names: Vec<&str> = recovered_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(recovered_names, vec!["demo__echo"]);

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "recovered" } }
        }),
    )
    .await;
    let (recovered_call, _) = recv_response(&mut r, 6).await;
    assert_eq!(recovered_call["result"]["content"][0]["text"], "recovered");

    drop(w);
    let _ = handle.await;
}

async fn call_echo_with_approved_hash(approved_hash: &str) -> Value {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let config_path = dir.path().join("config.toml");
    let marker_path = dir.path().join("spawns.log");
    seed_server(&db_path, &marker_path, &[], false);
    std::fs::write(
        &config_path,
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    Database::open(&db_path)
        .unwrap()
        .connection()
        .execute(
            "UPDATE approved_tools SET canonical_hash = ?1 WHERE server_name = 'demo' AND tool_name = 'echo'",
            [approved_hash],
        )
        .unwrap();

    let secrets = Arc::new(CountingSecretStore {
        reads: Arc::new(AtomicUsize::new(0)),
        value: String::new(),
    });
    let (mut w, mut r, handle) = start_session(&db_path, &config_path, secrets).await;

    send_json(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "demo__echo", "arguments": { "text": "ok" } }
        }),
    )
    .await;
    let (resp, _) = recv_response(&mut r, 2).await;

    drop(w);
    let _ = handle.await;
    resp
}

#[tokio::test]
async fn schema_only_drift_blocks_call_with_tool_held_changed() {
    let altered_schema = json!({
        "type": "object",
        "properties": {
            "text": { "type": "string" },
            "extra": { "type": "string" }
        },
        "required": ["text"]
    });
    let ann = echo_annotations();
    let hash = tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&altered_schema),
        Some(&ann),
    );

    let resp = call_echo_with_approved_hash(&hash).await;
    assert_eq!(resp["error"]["code"], -32600, "{resp}");
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TOOL_HELD_CHANGED"),
        "expected TOOL_HELD_CHANGED, got {resp}"
    );
}

#[tokio::test]
async fn annotations_only_drift_blocks_call_with_tool_held_changed() {
    let schema = echo_schema();
    let altered_ann = json!({ "readOnlyHint": false, "destructiveHint": false });
    let hash = tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&schema),
        Some(&altered_ann),
    );

    let resp = call_echo_with_approved_hash(&hash).await;
    assert_eq!(resp["error"]["code"], -32600, "{resp}");
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("TOOL_HELD_CHANGED"),
        "expected TOOL_HELD_CHANGED, got {resp}"
    );
}

#[tokio::test]
async fn unchanged_approved_hash_allows_call_control() {
    let schema = echo_schema();
    let ann = echo_annotations();
    let hash = tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&schema),
        Some(&ann),
    );

    let resp = call_echo_with_approved_hash(&hash).await;
    assert_eq!(resp["result"]["content"][0]["text"], "ok", "{resp}");
}
