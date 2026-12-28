use kalari_core::{
    ConfigStore, ServerLaunchSpec, ServerName, launch_command_hash, tool_canonical_hash,
};
use kalari_mcp::MAX_EXPOSED_TOOL_NAME_LEN;
use kalari_mcp::naming::format_exposed_tool_name;
use kalari_mcp::server::KalariServer;
use kalari_storage::{ConfigSource, Database, SqliteCatalogStore, SqliteHistoryStore};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const LONG_TOOL: &str = "very_long_tool_name_exceeding_forty_eight_characters_total";

fn seed_db(db_path: &Path, marker_path: &Path) {
    let db = Database::open(db_path).unwrap();
    let fake_bin = env!("CARGO_BIN_EXE_fake_mcp_server");
    let mut env_map = BTreeMap::new();
    env_map.insert(
        "FAKE_MCP_SPAWN_MARKER".to_string(),
        marker_path.to_string_lossy().into_owned(),
    );
    env_map.insert("FAKE_MCP_INCLUDE_TEST_TOOLS".to_string(), "1".to_string());
    let spec = ServerLaunchSpec {
        command: fake_bin.to_string(),
        args: Vec::new(),
        env: env_map,
    };
    let spec_json = serde_json::to_string(&spec).unwrap();
    let lhash = launch_command_hash(&spec.command, &spec.args);
    let echo_schema = json!({
        "type": "object",
        "properties": { "text": { "type": "string" } },
        "required": ["text"]
    });
    let echo_ann = json!({ "readOnlyHint": true, "destructiveHint": false });
    let echo_hash = tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&echo_schema),
        Some(&echo_ann),
    );

    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('fake-srv', ?1, ?2, 'approved', 100)",
            [&lhash, &spec_json],
        )
        .unwrap();

    let long_schema = json!({ "type": "object", "properties": { "value": { "type": "string" } } });
    let long_hash = tool_canonical_hash(LONG_TOOL, Some("Long tool"), Some(&long_schema), None);

    db.connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
             VALUES ('fake-srv', 'echo', ?1, 'Echoes input text back to the caller.', ?2, ?3, 'approved', 100),
                    ('fake-srv', ?4, ?5, 'Long tool', ?6, NULL, 'approved', 100)",
            [
                &echo_hash,
                &echo_schema.to_string(),
                &echo_ann.to_string(),
                LONG_TOOL,
                &long_hash,
                &long_schema.to_string(),
            ],
        )
        .unwrap();
}

fn allow_all(dir: &TempDir) -> Arc<dyn ConfigStore> {
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "version = 1\n[permissions]\ndefault = \"allow\"").unwrap();
    Arc::new(ConfigSource::open(path).unwrap())
}

fn spawn_count(marker_path: &Path) -> usize {
    match std::fs::read_to_string(marker_path) {
        Ok(contents) => contents.lines().count(),
        Err(_) => 0,
    }
}

async fn send_json(writer: &mut (impl AsyncWriteExt + Unpin), msg: &Value) {
    let mut line = serde_json::to_string(msg).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_json(reader: &mut BufReader<impl tokio::io::AsyncRead + Unpin>) -> Value {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "unexpected EOF from KalariServer");
        let msg: Value = serde_json::from_str(line.trim()).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed") {
            continue;
        }
        return msg;
    }
}

#[tokio::test]
async fn legacy_2025_lists_without_spawning_lazily_spawns_once_and_routes_truncated_names() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let marker_path = dir.path().join("spawns.log");
    seed_db(&db_path, &marker_path);

    let (client_to_server, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, server_to_client) = tokio::io::duplex(64 * 1024);

    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.clone())),
        allow_all(&dir),
    )
    .unwrap()
    .with_history_store(Arc::new(SqliteHistoryStore::new(db_path.clone())));
    let server_task = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
    });

    let mut writer = client_to_server;
    let mut reader = BufReader::new(server_to_client);

    let start = Instant::now();
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let init_resp = recv_json(&mut reader).await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-11-25");

    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;

    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    let list_resp = recv_json(&mut reader).await;
    let elapsed_ms = start.elapsed().as_millis();
    assert!(
        elapsed_ms <= 100,
        "tools/list took {elapsed_ms}ms (budget <= 100ms)"
    );
    assert_eq!(
        spawn_count(&marker_path),
        0,
        "tools/list must spawn 0 upstreams"
    );

    let srv = ServerName::parse("fake-srv").unwrap();
    let expected_long = format_exposed_tool_name(&srv, LONG_TOOL);
    assert!(expected_long.len() <= MAX_EXPOSED_TOOL_NAME_LEN);

    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["fake-srv__echo", expected_long.as_str()]);

    // Invalid tool name returns -32602 without spawning upstream.
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "unknown__nope", "arguments": {} }
        }),
    )
    .await;
    let bad_resp = recv_json(&mut reader).await;
    assert_eq!(bad_resp["error"]["code"], -32602);
    assert_eq!(spawn_count(&marker_path), 0);

    // First valid call lazily spawns upstream once.
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "fake-srv__echo", "arguments": { "text": "hello" } }
        }),
    )
    .await;
    let echo_resp = recv_json(&mut reader).await;
    assert_eq!(echo_resp["result"]["content"][0]["text"], "hello");
    assert_eq!(spawn_count(&marker_path), 1);

    // Second call using > 48-char truncated name reuses the spawned upstream.
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": expected_long, "arguments": { "value": "ok" } }
        }),
    )
    .await;
    let long_resp = recv_json(&mut reader).await;
    assert_eq!(long_resp["result"]["content"][0]["text"], "long:ok");
    assert_eq!(spawn_count(&marker_path), 1);

    drop(writer);
    let _ = server_task.await;
}

#[tokio::test]
async fn stateless_2026_07_28_supports_discover_list_and_lazy_call() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let marker_path = dir.path().join("spawns.log");
    seed_db(&db_path, &marker_path);

    let (client_to_server, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, server_to_client) = tokio::io::duplex(64 * 1024);

    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.clone())),
        allow_all(&dir),
    )
    .unwrap()
    .with_history_store(Arc::new(SqliteHistoryStore::new(db_path.clone())));
    let server_task = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
    });

    let mut writer = client_to_server;
    let mut reader = BufReader::new(server_to_client);

    let meta_2026 = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "test-2026", "version": "0.1.0" },
        "io.modelcontextprotocol/clientCapabilities": {}
    });

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": { "_meta": meta_2026 }
        }),
    )
    .await;
    let disc_resp = recv_json(&mut reader).await;
    assert!(
        disc_resp["result"]["supportedVersions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "2026-07-28"),
        "discover must advertise 2026-07-28: {disc_resp}"
    );

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": { "_meta": meta_2026 }
        }),
    )
    .await;
    let list_resp = recv_json(&mut reader).await;
    assert_eq!(spawn_count(&marker_path), 0);
    assert_eq!(list_resp["result"]["tools"].as_array().unwrap().len(), 2);

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "_meta": meta_2026,
                "name": "fake-srv__echo",
                "arguments": { "text": "from-2026" }
            }
        }),
    )
    .await;
    let call_resp = recv_json(&mut reader).await;
    assert_eq!(call_resp["result"]["content"][0]["text"], "from-2026");
    assert_eq!(spawn_count(&marker_path), 1);

    drop(writer);
    let _ = server_task.await;
}

#[tokio::test]
async fn evicts_crashed_upstream_and_respawns_on_next_call() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let marker_path = dir.path().join("spawns.log");
    seed_db(&db_path, &marker_path);

    let crash_hash = tool_canonical_hash(
        "crash_now",
        Some("Exits process immediately"),
        Some(&json!({ "type": "object" })),
        None,
    );
    let db = Database::open(&db_path).unwrap();
    db.connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, status, approved_at)
             VALUES ('fake-srv', 'crash_now', ?1, 'Exits process immediately', '{\"type\":\"object\"}', 'approved', 100)",
            [&crash_hash],
        )
        .unwrap();
    drop(db);

    let (client_to_server, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, server_to_client) = tokio::io::duplex(64 * 1024);

    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.clone())),
        allow_all(&dir),
    )
    .unwrap()
    .with_history_store(Arc::new(SqliteHistoryStore::new(db_path.clone())));
    let server_for_shutdown = server.clone();
    let server_task = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
        server_for_shutdown.shutdown().await;
    });

    let mut writer = client_to_server;
    let mut reader = BufReader::new(server_to_client);

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "crash-test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let _ = recv_json(&mut reader).await;
    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "fake-srv__echo", "arguments": { "text": "before-crash" } }
        }),
    )
    .await;
    let ok1 = recv_json(&mut reader).await;
    assert_eq!(ok1["result"]["content"][0]["text"], "before-crash");
    assert_eq!(spawn_count(&marker_path), 1);

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "fake-srv__crash_now", "arguments": {} }
        }),
    )
    .await;
    let err_resp = recv_json(&mut reader).await;
    assert!(
        err_resp.get("error").is_some(),
        "expected error on crash: {err_resp}"
    );
    assert_eq!(spawn_count(&marker_path), 1);

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "fake-srv__echo", "arguments": { "text": "after-respawn" } }
        }),
    )
    .await;
    let ok2 = recv_json(&mut reader).await;
    assert_eq!(ok2["result"]["content"][0]["text"], "after-respawn");
    assert_eq!(spawn_count(&marker_path), 2);

    drop(writer);
    let _ = server_task.await;
}

#[tokio::test]
async fn concurrent_first_calls_spawn_once_and_held_server_returns_invalid_params() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let marker_path = dir.path().join("spawns.log");
    seed_db(&db_path, &marker_path);

    let (client_to_server, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, server_to_client) = tokio::io::duplex(64 * 1024);

    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.clone())),
        allow_all(&dir),
    )
    .unwrap()
    .with_history_store(Arc::new(SqliteHistoryStore::new(db_path.clone())));
    let server_for_shutdown = server.clone();
    let server_task = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
        server_for_shutdown.shutdown().await;
    });

    let mut writer = client_to_server;
    let mut reader = BufReader::new(server_to_client);

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "conc-test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let _ = recv_json(&mut reader).await;
    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "fake-srv__echo", "arguments": { "text": "one" } }
        }),
    )
    .await;
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "fake-srv__echo", "arguments": { "text": "two" } }
        }),
    )
    .await;
    let r1 = recv_json(&mut reader).await;
    let r2 = recv_json(&mut reader).await;
    assert!(r1.get("result").is_some() && r2.get("result").is_some());
    assert_eq!(
        spawn_count(&marker_path),
        1,
        "concurrent first calls must spawn only once"
    );

    drop(writer);
    let _ = server_task.await;

    let marker2 = dir.path().join("spawns2.log");
    let db_path2 = dir.path().join("kalari2.db");
    seed_db(&db_path2, &marker2);
    let server2 = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path2.clone())),
        allow_all(&dir),
    )
    .unwrap();
    Database::open(&db_path2)
        .unwrap()
        .connection()
        .execute(
            "UPDATE approved_servers SET status = 'changed_held' WHERE server_name = 'fake-srv'",
            [],
        )
        .unwrap();

    let (c2s, srx) = tokio::io::duplex(64 * 1024);
    let (stx, s2c) = tokio::io::duplex(64 * 1024);
    let task2 = tokio::spawn(async move {
        let running = server2.serve((srx, stx)).await.unwrap();
        let _ = running.waiting().await;
    });
    let mut w2 = c2s;
    let mut r2 = BufReader::new(s2c);
    send_json(
        &mut w2,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "held-test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let _ = recv_json(&mut r2).await;
    send_json(
        &mut w2,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
    send_json(
        &mut w2,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "fake-srv__echo", "arguments": { "text": "blocked" } }
        }),
    )
    .await;
    let held_resp = recv_json(&mut r2).await;
    assert_eq!(held_resp["error"]["code"], -32600);
    assert!(
        held_resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("SERVER_COMMAND_CHANGED"),
        "expected SERVER_COMMAND_CHANGED, got: {held_resp}"
    );
    assert_eq!(spawn_count(&marker2), 0);

    drop(w2);
    let _ = task2.await;
}

#[tokio::test]
async fn upstream_child_does_not_inherit_parent_canary_env() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let marker_path = dir.path().join("spawns.log");
    seed_db(&db_path, &marker_path);

    let get_env_hash = tool_canonical_hash(
        "get_env",
        Some("Reads env var"),
        Some(&json!({ "type": "object" })),
        None,
    );
    let db = Database::open(&db_path).unwrap();
    db.connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, status, approved_at)
             VALUES ('fake-srv', 'get_env', ?1, 'Reads env var', '{\"type\":\"object\"}', 'approved', 100)",
            [&get_env_hash],
        )
        .unwrap();
    drop(db);

    let (client_to_server, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, server_to_client) = tokio::io::duplex(64 * 1024);

    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.clone())),
        allow_all(&dir),
    )
    .unwrap()
    .with_history_store(Arc::new(SqliteHistoryStore::new(db_path)));
    let server_for_shutdown = server.clone();
    let server_task = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
        server_for_shutdown.shutdown().await;
    });

    let mut writer = client_to_server;
    let mut reader = BufReader::new(server_to_client);

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "env-test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let _ = recv_json(&mut reader).await;
    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;

    // CARGO_PKG_NAME is always set in the parent `cargo test` process; it must not leak.
    assert!(std::env::var("CARGO_PKG_NAME").is_ok());
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "fake-srv__get_env", "arguments": { "key": "CARGO_PKG_NAME" } }
        }),
    )
    .await;
    let env_resp = recv_json(&mut reader).await;
    assert_eq!(env_resp["result"]["content"][0]["text"], "<unset>");

    // Declared variable FAKE_MCP_SPAWN_MARKER must be present.
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "fake-srv__get_env", "arguments": { "key": "FAKE_MCP_SPAWN_MARKER" } }
        }),
    )
    .await;
    let declared_resp = recv_json(&mut reader).await;
    assert_eq!(
        declared_resp["result"]["content"][0]["text"],
        marker_path.to_string_lossy().as_ref()
    );

    drop(writer);
    let _ = server_task.await;
}
