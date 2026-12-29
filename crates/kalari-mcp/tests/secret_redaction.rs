//! Keychain injection, fail-closed lookup, and canary leak sweep through the MCP surface.

use kalari_core::{
    ActivityOutcome, HistoryQuery, HistoryStore, InMemorySecretStore, LockedSecretStore, SecretRef,
    SecretStore, ServerLaunchSpec, launch_command_hash, tool_canonical_hash,
};
use kalari_mcp::server::KalariServer;
use kalari_storage::{ConfigSource, Database, SqliteCatalogStore, SqliteHistoryStore};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

const CANARY: &str = "canary-7f3a9c1e";
const REF: &str = "keychain:demo/API_KEY";

struct Harness {
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    stderr: Arc<Mutex<Vec<String>>>,
    dir: TempDir,
    next_id: u64,
}

impl Harness {
    async fn start(
        secrets: Arc<dyn SecretStore>,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Self {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        let db = Database::open(&db_path).unwrap();

        let mut env = BTreeMap::from([
            ("API_KEY".to_string(), REF.to_string()),
            (
                "FAKE_MCP_SPAWN_MARKER".to_string(),
                dir.path().join("spawns.log").display().to_string(),
            ),
            ("FAKE_MCP_INCLUDE_TEST_TOOLS".to_string(), "1".to_string()),
        ]);
        for (key, value) in extra_env {
            env.insert((*key).to_string(), (*value).to_string());
        }
        let spec = ServerLaunchSpec {
            command: env!("CARGO_BIN_EXE_fake_mcp_server").to_string(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            env,
        };
        let lhash = launch_command_hash(&spec.command, &spec.args);
        db.connection()
            .execute(
                "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
                 VALUES ('demo', ?1, ?2, 'approved', 1)",
                [&lhash, &serde_json::to_string(&spec).unwrap()],
            )
            .unwrap();
        for (tool, desc) in [
            ("get_env", "Reads env var"),
            ("get_args", "Reads argv"),
            ("leak", "Leaks test canary"),
        ] {
            let hash =
                tool_canonical_hash(tool, Some(desc), Some(&json!({ "type": "object" })), None);
            db.connection()
                .execute(
                    "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, status, approved_at)
                     VALUES ('demo', ?1, ?2, ?3, '{\"type\":\"object\"}', 'approved', 1)",
                    [tool, &hash, desc],
                )
                .unwrap();
        }

        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "version = 1\n[permissions]\ndefault = \"allow\"",
        )
        .unwrap();

        let stderr = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&stderr);
        let server = KalariServer::from_store(
            Arc::new(SqliteCatalogStore::new(db_path.clone())),
            Arc::new(ConfigSource::open(config_path).unwrap()),
        )
        .unwrap()
        .with_history_store(Arc::new(SqliteHistoryStore::new(db_path)))
        .with_secret_store(secrets)
        .with_stderr_sink(Arc::new(move |line: &str| {
            sink.lock().unwrap().push(line.to_string());
        }));

        let (writer, server_rx) = tokio::io::duplex(64 * 1024);
        let (server_tx, client_rx) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let running = server.serve((server_rx, server_tx)).await.unwrap();
            let _ = running.waiting().await;
        });

        let mut harness = Self {
            writer,
            reader: BufReader::new(client_rx),
            stderr,
            dir,
            next_id: 0,
        };
        harness
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "t", "version": "0" }
                }),
            )
            .await;
        harness
            .send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        harness
    }

    async fn send(&mut self, message: &Value) {
        let line = format!("{message}\n");
        self.writer.write_all(line.as_bytes()).await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        loop {
            let mut line = String::new();
            assert!(self.reader.read_line(&mut line).await.unwrap() > 0);
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed")
            {
                continue;
            }
            return msg;
        }
    }

    async fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": format!("demo__{tool}"), "arguments": arguments }),
        )
        .await
    }

    fn spawn_count(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("spawns.log"))
            .map_or(0, |log| log.lines().count())
    }

    /// Wait for the upstream's `stderr` to be drained, then return it.
    async fn stderr_containing(&self, needle: &str) -> String {
        for _ in 0..200 {
            let text = self.stderr.lock().unwrap().join("\n");
            if text.contains(needle) {
                return text;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("stderr never contained {needle}");
    }
}

fn store() -> Arc<InMemorySecretStore> {
    let store = InMemorySecretStore::default();
    let reference = SecretRef::parse(REF).unwrap().unwrap();
    store.set(&reference, CANARY).unwrap();
    Arc::new(store)
}

fn text(response: &Value) -> &str {
    response["result"]["content"][0]["text"].as_str().unwrap()
}

fn assert_redacted(response: &Value) {
    let raw = response.to_string();
    assert!(!raw.contains(CANARY), "canary leaked: {raw}");
    assert!(raw.contains("[REDACTED]"), "nothing redacted: {raw}");
}

#[tokio::test]
async fn injects_secrets_into_env_and_args_and_strips_unrelated_parent_env() {
    let mut h = Harness::start(store(), &["--token", REF], &[]).await;

    let env = h.call("get_env", json!({ "key": "API_KEY" })).await;
    assert_eq!(text(&env), CANARY);
    let args = h.call("get_args", json!({})).await;
    assert_eq!(text(&args), format!("--token {CANARY}"));
    // Cargo sets this for the test process, so inheriting it would show here.
    assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
    let inherited = h.call("get_env", json!({ "key": "CARGO_PKG_NAME" })).await;
    assert_eq!(text(&inherited), "<unset>");
}

#[tokio::test]
async fn locked_keychain_fails_closed_without_spawning() {
    let mut h = Harness::start(Arc::new(LockedSecretStore), &[], &[]).await;

    let response = h.call("get_env", json!({ "key": "API_KEY" })).await;

    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.contains("KeychainUnavailable"), "{message}");
    assert_eq!(
        response["error"]["data"]["code"],
        "ERR_KEYCHAIN_UNAVAILABLE"
    );
    assert_eq!(h.spawn_count(), 0);
}

#[tokio::test]
async fn missing_secret_fails_closed_without_spawning() {
    let mut h = Harness::start(Arc::new(InMemorySecretStore::default()), &[], &[]).await;

    let response = h.call("get_env", json!({ "key": "API_KEY" })).await;

    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.contains("demo/API_KEY"), "{message}");
    assert_eq!(response["error"]["data"]["code"], "ERR_SECRET_UNRESOLVED");
    assert_eq!(h.spawn_count(), 0);
}

#[tokio::test]
async fn startup_failure_leaks_no_secret_to_stderr_or_the_agent() {
    let env = [("FAKE_MCP_FAIL_INIT", "1")];
    let mut h = Harness::start(store(), &["--token", REF], &env).await;

    let response = h.call("get_env", json!({ "key": "API_KEY" })).await;

    assert!(response["error"].is_object(), "{response}");
    assert_redacted(&response);
    // Only the last ten lines are kept: steps 7 to 15, then the key line.
    let message = response["error"]["message"].as_str().unwrap();
    let kept: Vec<String> = (7..=15)
        .map(|step| format!("startup step {step}"))
        .collect();
    let tail = format!(
        "upstream stderr:\n{}\nstarting with key [REDACTED]",
        kept.join("\n")
    );
    assert!(message.ends_with(&tail), "{message}");
    // The stderr tail is what tells the user why the server died.
    assert!(
        response.to_string().contains("starting with key"),
        "{response}"
    );
    let stderr = h.stderr_containing("starting with key").await;
    assert!(!stderr.contains(CANARY), "canary leaked: {stderr}");
    assert!(stderr.contains("[REDACTED]"));
}

#[tokio::test]
async fn upstream_error_responses_are_redacted() {
    let mut h = Harness::start(store(), &[], &[]).await;

    let protocol_error = h.call("leak", json!({ "mode": "error" })).await;
    assert!(protocol_error["error"].is_object(), "{protocol_error}");
    assert_redacted(&protocol_error);

    let tool_error = h.call("leak", json!({ "mode": "result" })).await;
    assert_eq!(tool_error["result"]["isError"], true);
    assert_redacted(&tool_error);

    let crash = h.call("leak", json!({ "mode": "crash" })).await;
    assert!(crash["error"].is_object(), "{crash}");
    assert_redacted(&crash);
    let stderr = h.stderr_containing("crashing with key").await;
    assert!(!stderr.contains(CANARY), "canary leaked: {stderr}");
}

#[tokio::test]
async fn history_and_database_bytes_never_contain_leaked_canary() {
    let mut h = Harness::start(store(), &[], &[]).await;

    let protocol_error = h.call("leak", json!({ "mode": "error" })).await;
    assert!(protocol_error["error"].is_object(), "{protocol_error}");
    assert_redacted(&protocol_error);

    let tool_error = h.call("leak", json!({ "mode": "result" })).await;
    assert_eq!(tool_error["result"]["isError"], true);
    assert_redacted(&tool_error);

    let crash = h.call("leak", json!({ "mode": "crash" })).await;
    assert!(crash["error"].is_object(), "{crash}");
    assert_redacted(&crash);
    let stderr = h.stderr_containing("crashing with key").await;
    assert!(!stderr.contains(CANARY), "canary leaked: {stderr}");

    let db_path = h.dir.path().join("kalari.db");
    let history = SqliteHistoryStore::new(db_path.clone());
    let records = history
        .query_history(&HistoryQuery {
            tail: None,
            server: None,
        })
        .unwrap();
    assert_eq!(records.len(), 3, "expected 3 history records: {records:?}");
    for record in &records {
        assert_ne!(
            record.outcome,
            ActivityOutcome::Started,
            "history record left in started state: {record:?}"
        );
    }
    let rendered = format!("{records:?}");
    assert!(
        !rendered.contains(CANARY),
        "canary leaked in history records: {rendered}"
    );

    let needle = CANARY.as_bytes();
    for path in [db_path.clone(), h.dir.path().join("kalari.db-wal")] {
        if !path.exists() {
            continue;
        }
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            !bytes.windows(needle.len()).any(|window| window == needle),
            "canary bytes found in {}",
            path.display()
        );
    }
}
