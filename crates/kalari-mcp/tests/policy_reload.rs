use kalari_core::{ServerLaunchSpec, ServerName, launch_command_hash, tool_canonical_hash};
use kalari_mcp::naming::format_exposed_tool_name;
use kalari_mcp::server::KalariServer;
use kalari_storage::{ConfigSource, Database, SqliteCatalogStore, SqliteHistoryStore};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

const LONG_TOOL: &str = "very_long_tool_name_exceeding_forty_eight_characters_total";

/// A live `KalariServer` session whose `config.toml` the test can rewrite.
struct Session {
    dir: TempDir,
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    next_id: u64,
}

impl Session {
    async fn start(config: Option<&str>) -> Self {
        let session = Self::start_with_gated_upstream(config).await;
        session.open_upstream_gate();
        session
    }

    /// The upstream answers `initialize` only after `open_upstream_gate`.
    async fn start_with_gated_upstream(config: Option<&str>) -> Self {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        let spec = ServerLaunchSpec {
            command: env!("CARGO_BIN_EXE_fake_mcp_server").to_string(),
            args: Vec::new(),
            env: BTreeMap::from([
                (
                    "FAKE_MCP_SPAWN_MARKER".to_string(),
                    dir.path().join("spawns.log").to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_MCP_INIT_GATE".to_string(),
                    dir.path().join("gate").to_string_lossy().into_owned(),
                ),
                ("FAKE_MCP_INCLUDE_TEST_TOOLS".to_string(), "1".to_string()),
            ]),
        };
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
        let db = Database::open(&db_path).unwrap();
        db.connection()
            .execute(
                "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
                 VALUES ('fake-srv', ?1, ?2, 'approved', 100)",
                [&lhash, &serde_json::to_string(&spec).unwrap()],
            )
            .unwrap();
        let long_schema =
            json!({ "type": "object", "properties": { "value": { "type": "string" } } });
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
        drop(db);

        if let Some(contents) = config {
            std::fs::write(dir.path().join("config.toml"), contents).unwrap();
        }
        let server = KalariServer::from_store(
            Arc::new(SqliteCatalogStore::new(db_path.clone())),
            Arc::new(ConfigSource::open(dir.path().join("config.toml")).unwrap()),
        )
        .unwrap()
        .with_history_store(Arc::new(SqliteHistoryStore::new(db_path)));
        let (writer, server_rx) = tokio::io::duplex(64 * 1024);
        let (server_tx, reader) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let running = server.serve((server_rx, server_tx)).await.unwrap();
            let _ = running.waiting().await;
        });

        let mut session = Self {
            dir,
            writer,
            reader: BufReader::new(reader),
            next_id: 0,
        };
        session
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "policy-test", "version": "0.1.0" }
                }),
            )
            .await;
        session
            .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        session
    }

    async fn send(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.send_request(method, params).await;
        self.receive().await
    }

    async fn send_request(&mut self, method: &str, params: Value) {
        self.next_id += 1;
        self.send(
            json!({ "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params }),
        )
        .await;
    }

    async fn receive(&mut self) -> Value {
        loop {
            let mut line = String::new();
            self.reader.read_line(&mut line).await.unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed")
            {
                continue;
            }
            return msg;
        }
    }

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await
    }

    fn open_upstream_gate(&self) {
        std::fs::write(self.dir.path().join("gate"), "").unwrap();
    }

    fn config_path(&self) -> PathBuf {
        self.dir.path().join("config.toml")
    }

    fn write_config(&self, contents: &str) {
        std::fs::write(self.config_path(), contents).unwrap();
    }

    fn spawn_count(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("spawns.log"))
            .map_or(0, |contents| contents.lines().count())
    }
}

fn assert_blocked(response: &Value, code: &str) {
    assert_eq!(response["error"]["data"]["code"], code, "{response}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.starts_with(code), "{message}");
}

#[tokio::test]
async fn deny_beats_overlapping_allow_and_never_spawns_upstream() {
    let mut session = Session::start(Some(
        r#"
        version = 1
        [permissions]
        rules = [
          { match = "fake-srv__*", effect = "allow" },
          { match = "*__echo", effect = "deny" },
        ]
        "#,
    ))
    .await;

    let denied = session.call("fake-srv__echo", json!({ "text": "x" })).await;
    assert_blocked(&denied, "ERR_TOOL_DENIED");
    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn deny_added_mid_session_blocks_truncated_tool_by_its_original_name() {
    let exposed = format_exposed_tool_name(&ServerName::parse("fake-srv").unwrap(), LONG_TOOL);
    assert!(!exposed.ends_with("_total"), "tool name must be truncated");
    let allow = "version = 1\n[permissions]\ndefault = \"allow\"\n";
    let mut session = Session::start(Some(allow)).await;

    let allowed = session.call(&exposed, json!({ "value": "ok" })).await;
    assert_eq!(allowed["result"]["content"][0]["text"], "long:ok");

    session.write_config(&format!(
        "{allow}rules = [{{ match = \"*_characters_total\", effect = \"deny\" }}]"
    ));
    let denied = session.call(&exposed, json!({ "value": "ok" })).await;
    assert_blocked(&denied, "ERR_TOOL_DENIED");

    let other = session
        .call("fake-srv__echo", json!({ "text": "hi" }))
        .await;
    assert_eq!(other["result"]["content"][0]["text"], "hi");
    assert_eq!(session.spawn_count(), 1);
}

#[tokio::test]
async fn ask_is_refused_without_spawning_and_is_the_default_without_a_config() {
    let mut session = Session::start(None).await;

    let refused = session.call("fake-srv__echo", json!({ "text": "x" })).await;
    assert_blocked(&refused, "ERR_APPROVAL_REQUIRED");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("ask the user") && message.contains("do not change"),
        "must send the agent to the user, not to the config file: {message}"
    );
    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn config_broken_mid_session_blocks_calls_until_it_is_fixed() {
    let allow = "version = 1\n[permissions]\ndefault = \"allow\"";
    let mut session = Session::start(Some(allow)).await;

    session.write_config("version = 1\n[permissions]\ndefault = \"alow\"");
    let blocked = session.call("fake-srv__echo", json!({ "text": "x" })).await;
    assert_blocked(&blocked, "ERR_CONFIG_INVALID");
    assert_eq!(session.spawn_count(), 0);

    session.write_config(allow);
    let allowed = session
        .call("fake-srv__echo", json!({ "text": "hi" }))
        .await;
    assert_eq!(allowed["result"]["content"][0]["text"], "hi");
}

#[tokio::test]
async fn deny_added_while_upstream_is_starting_blocks_the_waiting_call() {
    let mut session =
        Session::start_with_gated_upstream(Some("version = 1\n[permissions]\ndefault = \"allow\""))
            .await;

    let call = json!({ "name": "fake-srv__echo", "arguments": { "text": "x" } });
    session.send_request("tools/call", call).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while session.spawn_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("upstream should start");

    session.write_config("version = 1\n[permissions]\ndefault = \"deny\"");
    session.open_upstream_gate();
    assert_blocked(&session.receive().await, "ERR_TOOL_DENIED");
}
