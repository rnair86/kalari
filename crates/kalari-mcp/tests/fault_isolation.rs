//! Integration tests for S7: startup timeout, post-elicitation call timeout,
//! OS process-group teardown, 4 MiB payload cap, pre-dispatch audit writes,
//! and fail-closed mutating audit guard.

use kalari_core::{
    ActivityEvent, ActivityOutcome, Config, ConfigStore, Effect, FinishActivityEvent, HistoryQuery,
    HistoryStore, KalariError, NewActivityEvent, PermissionsConfig, Result as CoreResult,
    ServerName, launch_command_hash, tool_canonical_hash,
};
use kalari_mcp::server::KalariServer;
use kalari_storage::{Database, SqliteCatalogStore, SqliteHistoryStore};
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, ClientConfig, JsonObject},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct StaticConfig(Arc<Config>);

impl ConfigStore for StaticConfig {
    fn current(&self) -> CoreResult<Arc<Config>> {
        Ok(Arc::clone(&self.0))
    }
}

struct FailingHistoryStore;

impl HistoryStore for FailingHistoryStore {
    fn insert_started(&self, _event: &NewActivityEvent) -> CoreResult<i64> {
        Err(KalariError::Storage("simulated disk full".to_string()))
    }

    fn finish_event(&self, _event_id: i64, _finish: &FinishActivityEvent) -> CoreResult<()> {
        Err(KalariError::Storage("simulated disk full".to_string()))
    }

    fn prune_older_than(&self, _retention_days: u32) -> CoreResult<usize> {
        Err(KalariError::Storage("simulated disk full".to_string()))
    }

    fn query_history(&self, _query: &HistoryQuery) -> CoreResult<Vec<ActivityEvent>> {
        Err(KalariError::Storage("simulated disk full".to_string()))
    }
}

fn fake_server_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake_mcp_server"))
}

fn seed_db(db_path: &Path, server_name: &str, env: BTreeMap<String, String>) {
    let db = Database::open(db_path).unwrap();
    let spec = kalari_core::ServerLaunchSpec {
        command: fake_server_bin().to_string_lossy().into_owned(),
        args: Vec::new(),
        env,
    };
    let launch_hash = launch_command_hash(&spec.command, &spec.args);
    let command_json = serde_json::to_string(&spec).unwrap();
    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES (?1, ?2, ?3, 'approved', 100)",
            [server_name, launch_hash.as_str(), command_json.as_str()],
        )
        .unwrap();

    for (name, desc, schema, annotations) in [
        (
            "echo",
            "Echoes input text back to the caller.",
            json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
            json!({ "readOnlyHint": true, "destructiveHint": false }),
        ),
        (
            "mutate_item",
            "Simulates a mutating operation on a named item.",
            json!({
                "type": "object",
                "properties": { "target": { "type": "string" } },
                "required": ["target"]
            }),
            json!({ "readOnlyHint": false, "destructiveHint": true }),
        ),
    ] {
        let canonical = tool_canonical_hash(name, Some(desc), Some(&schema), Some(&annotations));
        let schema_str = schema.to_string();
        let annotations_str = annotations.to_string();
        db.connection()
            .execute(
                "INSERT INTO approved_tools (
                     server_name, tool_name, canonical_hash, description, schema_json,
                     annotations_json, status, approved_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'approved', 100)",
                [
                    server_name,
                    name,
                    canonical.as_str(),
                    desc,
                    schema_str.as_str(),
                    annotations_str.as_str(),
                ],
            )
            .unwrap();
    }
}

fn allow_all_config() -> Arc<dyn ConfigStore> {
    let cfg = Config {
        permissions: PermissionsConfig {
            default: Effect::Allow,
            rules: Vec::new(),
        },
        ..Config::default()
    };
    Arc::new(StaticConfig(Arc::new(cfg)))
}

fn json_args(value: Value) -> JsonObject {
    value.as_object().cloned().unwrap()
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        text.contains(&format!("\"{pid}\""))
    }
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

async fn wait_for_pid_file(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("grandchild PID file '{}' was never written", path.display());
}

async fn wait_until_pid_dead(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    !is_pid_alive(pid)
}

#[tokio::test]
async fn normal_call_records_started_to_ok_with_arg_names_only_no_secrets() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    seed_db(&db_path, "demo", BTreeMap::new());

    let store = Arc::new(SqliteCatalogStore::new(db_path.clone()));
    let history = Arc::new(SqliteHistoryStore::new(db_path.clone()));
    let server = KalariServer::from_store(store, allow_all_config())
        .unwrap()
        .with_history_store(history.clone())
        .with_project_root("/repo/kalari-test".to_string());
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let secret = "sk-canary-never-persist-in-sqlite";
    let resp = client
        .call_tool(
            CallToolRequestParams::new("demo__echo")
                .with_arguments(json_args(json!({ "text": secret }))),
        )
        .await
        .unwrap();
    assert_eq!(resp.content[0].as_text().unwrap().text, secret);

    let events = history
        .query_history(&HistoryQuery {
            tail: Some(5),
            server: Some(ServerName::parse("demo").unwrap()),
        })
        .unwrap();
    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev.outcome, ActivityOutcome::Ok);
    assert_eq!(ev.project_root, "/repo/kalari-test");
    assert_eq!(ev.decision.as_deref(), Some("allow"));
    assert_eq!(ev.capability_name.as_deref(), Some("echo"));
    assert_eq!(ev.arg_names_json.as_deref(), Some(r#"["text"]"#));
    assert!(ev.redacted_args.is_none());
    assert!(ev.latency_ms.is_some());
    assert!(ev.error_code.is_none());

    let raw_db_text = format!("{ev:?}");
    assert!(!raw_db_text.contains(secret));

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn hung_initialize_triggers_startup_timeout_and_kills_grandchild() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let pid_file = dir.path().join("grandchild-init.pid");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_HANG_INIT".to_string(), "1".to_string());
    env.insert(
        "FAKE_MCP_GRANDCHILD_PID_FILE".to_string(),
        pid_file.to_string_lossy().into_owned(),
    );
    seed_db(&db_path, "hang-init", env);

    let store = Arc::new(SqliteCatalogStore::new(db_path.clone()));
    let history = Arc::new(SqliteHistoryStore::new(db_path));
    let server = KalariServer::from_store(store, allow_all_config())
        .unwrap()
        .with_history_store(history.clone())
        .with_startup_timeout(Duration::from_millis(400));
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let err = client
        .call_tool(
            CallToolRequestParams::new("hang-init__echo")
                .with_arguments(json_args(json!({ "text": "hi" }))),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("ERR_SERVER_STARTUP_TIMEOUT"),
        "expected ERR_SERVER_STARTUP_TIMEOUT, got: {err}"
    );

    let grandchild_pid = wait_for_pid_file(&pid_file).await;
    assert!(
        wait_until_pid_dead(grandchild_pid).await,
        "grandchild process {grandchild_pid} survived startup timeout teardown"
    );

    let events = history.query_history(&HistoryQuery::default()).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, ActivityOutcome::Timeout);
    assert_eq!(
        events[0].error_code.as_deref(),
        Some("ERR_SERVER_STARTUP_TIMEOUT")
    );

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn hung_mid_call_times_out_kills_grandchild_and_warns_on_mutating_call() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let pid_file = dir.path().join("grandchild-call.pid");
    let call_marker = dir.path().join("call-count.log");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_HANG_CALL".to_string(), "1".to_string());
    env.insert(
        "FAKE_MCP_GRANDCHILD_PID_FILE".to_string(),
        pid_file.to_string_lossy().into_owned(),
    );
    env.insert(
        "FAKE_MCP_CALL_COUNT_MARKER".to_string(),
        call_marker.to_string_lossy().into_owned(),
    );
    seed_db(&db_path, "hang-call", env);

    let store = Arc::new(SqliteCatalogStore::new(db_path.clone()));
    let history = Arc::new(SqliteHistoryStore::new(db_path));
    let server = KalariServer::from_store(store, allow_all_config())
        .unwrap()
        .with_history_store(history.clone())
        .with_call_timeout(Duration::from_millis(400));
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let err = client
        .call_tool(
            CallToolRequestParams::new("hang-call__mutate_item")
                .with_arguments(json_args(json!({ "target": "prod-db" }))),
        )
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ERR_CALL_TIMEOUT"), "got: {msg}");
    assert!(msg.contains("may already have run"), "got: {msg}");

    let grandchild_pid = wait_for_pid_file(&pid_file).await;
    assert!(
        wait_until_pid_dead(grandchild_pid).await,
        "grandchild process {grandchild_pid} survived call timeout teardown"
    );

    let calls = std::fs::read_to_string(&call_marker).unwrap();
    assert_eq!(calls.lines().count(), 1, "mutating call must never retry");

    let events = history.query_history(&HistoryQuery::default()).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, ActivityOutcome::Timeout);
    assert_eq!(events[0].error_code.as_deref(), Some("ERR_CALL_TIMEOUT"));

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn oversized_5mib_response_is_rejected_with_payload_too_large() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let pid_file = dir.path().join("grandchild-huge.pid");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_OVERSIZED_RESPONSE".to_string(), "1".to_string());
    env.insert(
        "FAKE_MCP_GRANDCHILD_PID_FILE".to_string(),
        pid_file.to_string_lossy().into_owned(),
    );
    seed_db(&db_path, "huge", env);

    let store = Arc::new(SqliteCatalogStore::new(db_path.clone()));
    let history = Arc::new(SqliteHistoryStore::new(db_path));
    let server = KalariServer::from_store(store, allow_all_config())
        .unwrap()
        .with_history_store(history.clone());
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let err = client
        .call_tool(
            CallToolRequestParams::new("huge__mutate_item")
                .with_arguments(json_args(json!({ "target": "blob" }))),
        )
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ERR_PAYLOAD_TOO_LARGE"), "got: {msg}");
    assert!(msg.contains("may already have run"), "got: {msg}");

    let grandchild_pid = wait_for_pid_file(&pid_file).await;
    assert!(
        wait_until_pid_dead(grandchild_pid).await,
        "grandchild process {grandchild_pid} survived oversized response teardown"
    );

    let events = history.query_history(&HistoryQuery::default()).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, ActivityOutcome::Error);
    assert_eq!(
        events[0].error_code.as_deref(),
        Some("ERR_PAYLOAD_TOO_LARGE")
    );

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn mutating_mcp_error_includes_may_already_have_run_warning() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_ERROR_ON_MUTATE".to_string(), "1".to_string());
    seed_db(&db_path, "err-mut", env);

    let store = Arc::new(SqliteCatalogStore::new(db_path.clone()));
    let history = Arc::new(SqliteHistoryStore::new(db_path));
    let server = KalariServer::from_store(store, allow_all_config())
        .unwrap()
        .with_history_store(history.clone());
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let err = client
        .call_tool(
            CallToolRequestParams::new("err-mut__mutate_item")
                .with_arguments(json_args(json!({ "target": "row" }))),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("may already have run"),
        "expected mutating warning on MCP error, got: {err}"
    );

    let events = history.query_history(&HistoryQuery::default()).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, ActivityOutcome::Error);
    assert_eq!(events[0].error_code.as_deref(), Some("ERR_UPSTREAM"));

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn denied_call_records_blocked_event_in_history() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    seed_db(&db_path, "denied", BTreeMap::new());

    let cfg = Config {
        permissions: PermissionsConfig {
            default: Effect::Deny,
            rules: Vec::new(),
        },
        ..Config::default()
    };
    let store = Arc::new(SqliteCatalogStore::new(db_path.clone()));
    let history = Arc::new(SqliteHistoryStore::new(db_path));
    let server = KalariServer::from_store(store, Arc::new(StaticConfig(Arc::new(cfg))))
        .unwrap()
        .with_history_store(history.clone());
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let err = client
        .call_tool(
            CallToolRequestParams::new("denied__echo")
                .with_arguments(json_args(json!({ "text": "nope" }))),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("ERR_TOOL_DENIED"));

    let events = history.query_history(&HistoryQuery::default()).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].outcome, ActivityOutcome::Blocked);
    assert_eq!(events[0].decision.as_deref(), Some("deny"));
    assert_eq!(events[0].error_code.as_deref(), Some("ERR_TOOL_DENIED"));

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn failed_audit_write_blocks_mutating_call_and_allows_read_only_call() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let call_marker = dir.path().join("dispatch.log");
    let mut env = BTreeMap::new();
    env.insert(
        "FAKE_MCP_CALL_COUNT_MARKER".to_string(),
        call_marker.to_string_lossy().into_owned(),
    );
    seed_db(&db_path, "audit", env);

    let store = Arc::new(SqliteCatalogStore::new(db_path));
    let server = KalariServer::from_store(store, allow_all_config())
        .unwrap()
        .with_history_store(Arc::new(FailingHistoryStore));
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let err = client
        .call_tool(
            CallToolRequestParams::new("audit__mutate_item")
                .with_arguments(json_args(json!({ "target": "secret-row" }))),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("ERR_AUDIT_WRITE_FAILED"),
        "got: {err}"
    );
    assert!(
        !call_marker.exists(),
        "mutating tool must NEVER be dispatched when audit write fails"
    );

    let ok = client
        .call_tool(
            CallToolRequestParams::new("audit__echo")
                .with_arguments(json_args(json!({ "text": "still-works" }))),
        )
        .await
        .unwrap();
    assert_eq!(ok.content[0].as_text().unwrap().text, "still-works");

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn read_only_call_timeout_omits_mutating_warning() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let mut env = BTreeMap::new();
    env.insert("FAKE_MCP_HANG_CALL".to_string(), "1".to_string());
    seed_db(&db_path, "hang-ro", env);

    let store = Arc::new(SqliteCatalogStore::new(db_path));
    let server = KalariServer::from_store(store, allow_all_config())
        .unwrap()
        .with_call_timeout(Duration::from_millis(300));
    let pool_server = server.clone();

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();

    let err = client
        .call_tool(
            CallToolRequestParams::new("hang-ro__echo")
                .with_arguments(json_args(json!({ "text": "wait" }))),
        )
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ERR_CALL_TIMEOUT"), "got: {msg}");
    assert!(!msg.contains("may already have run"), "got: {msg}");

    pool_server.shutdown().await;
    drop(client);
    let _ = server_task.await;
}

#[tokio::test]
async fn delayed_elicitation_longer_than_call_timeout_succeeds() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    seed_db(&db_path, "ask-srv", BTreeMap::new());

    let cfg = Config {
        permissions: PermissionsConfig {
            default: Effect::Ask,
            rules: Vec::new(),
        },
        ..Config::default()
    };
    let store = Arc::new(SqliteCatalogStore::new(db_path));
    let server = KalariServer::from_store(store, Arc::new(StaticConfig(Arc::new(cfg))))
        .unwrap()
        .with_call_timeout(Duration::from_millis(250));
    let pool_server = server.clone();

    let (mut writer, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, reader) = tokio::io::duplex(64 * 1024);
    let mut reader = BufReader::new(reader);
    let server_task = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
    });

    async fn send_json(w: &mut tokio::io::DuplexStream, msg: &Value) {
        let line = format!("{msg}\n");
        w.write_all(line.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
    }
    async fn recv_json(r: &mut BufReader<tokio::io::DuplexStream>) -> Value {
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": { "elicitation": { "form": {} } },
                "clientInfo": { "name": "test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let init_resp = recv_json(&mut reader).await;
    assert!(init_resp.get("result").is_some(), "init: {init_resp}");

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
            "params": {
                "name": "ask-srv__echo",
                "arguments": { "text": "approved-late" }
            }
        }),
    )
    .await;

    let elicit_req = recv_json(&mut reader).await;
    assert_eq!(
        elicit_req.get("method").and_then(Value::as_str),
        Some("elicitation/create"),
        "expected elicitation/create, got: {elicit_req}"
    );
    let elicit_id = elicit_req.get("id").cloned().unwrap();

    // Wait longer than call_timeout (250ms) before approving.
    tokio::time::sleep(Duration::from_millis(450)).await;
    send_json(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "id": elicit_id,
            "result": {
                "action": "accept",
                "content": { "decision": "approve" }
            }
        }),
    )
    .await;

    let call_resp = recv_json(&mut reader).await;
    assert_eq!(
        call_resp["result"]["content"][0]["text"].as_str(),
        Some("approved-late"),
        "unexpected response: {call_resp}"
    );

    pool_server.shutdown().await;
    drop(writer);
    let _ = server_task.await;
}
