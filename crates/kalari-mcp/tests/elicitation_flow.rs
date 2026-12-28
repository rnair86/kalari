use kalari_core::{ServerLaunchSpec, launch_command_hash, tool_canonical_hash};
use kalari_mcp::elicitation::{APPROVAL_INPUT_REQUEST_ID, DEFAULT_REQUEST_STATE_TTL};
use kalari_mcp::server::KalariServer;
use kalari_storage::{ConfigSource, Database, SqliteCatalogStore};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct ElicitationSession {
    dir: TempDir,
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    next_id: u64,
}

impl ElicitationSession {
    async fn start_raw(config: Option<&str>, state_ttl: Duration) -> Self {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        let spec = ServerLaunchSpec {
            command: env!("CARGO_BIN_EXE_fake_mcp_server").to_string(),
            args: Vec::new(),
            env: BTreeMap::from([(
                "FAKE_MCP_SPAWN_MARKER".to_string(),
                dir.path().join("spawns.log").to_string_lossy().into_owned(),
            )]),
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
        db.connection()
            .execute(
                "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
                 VALUES ('fake-srv', 'echo', ?1, 'Echoes input text back to the caller.', ?2, ?3, 'approved', 100)",
                [&echo_hash, &echo_schema.to_string(), &echo_ann.to_string()],
            )
            .unwrap();
        drop(db);

        if let Some(contents) = config {
            std::fs::write(dir.path().join("config.toml"), contents).unwrap();
        }
        let server = KalariServer::from_store_with_state_ttl(
            Arc::new(SqliteCatalogStore::new(db_path)),
            Arc::new(ConfigSource::open(dir.path().join("config.toml")).unwrap()),
            state_ttl,
        )
        .unwrap();
        let (writer, server_rx) = tokio::io::duplex(64 * 1024);
        let (server_tx, reader) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let running = server.serve((server_rx, server_tx)).await.unwrap();
            let _ = running.waiting().await;
        });

        Self {
            dir,
            writer,
            reader: BufReader::new(reader),
            next_id: 0,
        }
    }

    async fn start_2025(config: Option<&str>, advertise_elicitation: bool) -> Self {
        let mut session = Self::start_raw(config, DEFAULT_REQUEST_STATE_TTL).await;
        let capabilities = if advertise_elicitation {
            json!({ "elicitation": { "form": {} } })
        } else {
            json!({})
        };
        let init_resp = session
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": capabilities,
                    "clientInfo": { "name": "elicitation-test", "version": "0.1.0" }
                }),
            )
            .await;
        assert!(init_resp.get("result").is_some(), "{init_resp}");
        session
            .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        session
    }

    async fn start_2026(config: Option<&str>, state_ttl: Duration) -> Self {
        let mut session = Self::start_raw(config, state_ttl).await;
        let disc = session
            .request("server/discover", json!({ "_meta": meta_2026(true) }))
            .await;
        assert!(disc.get("result").is_some(), "{disc}");
        session
    }

    async fn send(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn send_request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        id
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let _ = self.send_request(method, params).await;
        self.receive().await
    }

    async fn receive(&mut self) -> Value {
        loop {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                .await
                .expect("timed out waiting for server message")
                .unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("notifications/tools/list_changed")
            {
                continue;
            }
            return msg;
        }
    }

    fn write_config(&self, contents: &str) {
        std::fs::write(self.dir.path().join("config.toml"), contents).unwrap();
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
async fn v2025_ask_approved_dispatches_upstream_and_shows_full_args() {
    let mut session = ElicitationSession::start_2025(None, true).await;

    let call_id = session
        .send_request(
            "tools/call",
            json!({ "name": "fake-srv__echo", "arguments": { "text": "approve-me" } }),
        )
        .await;

    let elicit_req = session.receive().await;
    assert_eq!(elicit_req["method"], "elicitation/create", "{elicit_req}");
    let message = elicit_req["params"]["message"].as_str().unwrap();
    assert!(message.contains("fake-srv"), "{message}");
    assert!(message.contains("echo"), "{message}");
    assert!(message.contains("approve-me"), "{message}");
    assert_eq!(
        elicit_req["params"]["requestedSchema"]["required"],
        json!(["decision"])
    );
    assert_eq!(
        elicit_req["params"]["requestedSchema"]["properties"]["decision"]["enum"],
        json!(["approve", "deny"])
    );

    session
        .send(json!({
            "jsonrpc": "2.0",
            "id": elicit_req["id"],
            "result": {
                "action": "accept",
                "content": { "decision": "approve" }
            }
        }))
        .await;

    let call_resp = session.receive().await;
    assert_eq!(call_resp["id"], call_id);
    assert_eq!(call_resp["result"]["content"][0]["text"], "approve-me");
    assert_eq!(session.spawn_count(), 1);
}

#[tokio::test]
async fn v2025_ask_rejects_empty_form_decline_cancel_and_deny_without_spawning() {
    let mut session = ElicitationSession::start_2025(None, true).await;

    let bad_responses = [
        json!({ "action": "accept", "content": {} }),
        json!({ "action": "accept" }),
        json!({ "action": "accept", "content": { "decision": "deny" } }),
        json!({ "action": "decline", "content": { "decision": "approve" } }),
        json!({ "action": "cancel" }),
    ];

    for bad_result in bad_responses {
        let call_id = session
            .send_request(
                "tools/call",
                json!({ "name": "fake-srv__echo", "arguments": { "text": "nope" } }),
            )
            .await;

        let elicit_req = session.receive().await;
        assert_eq!(elicit_req["method"], "elicitation/create");

        session
            .send(json!({
                "jsonrpc": "2.0",
                "id": elicit_req["id"],
                "result": bad_result
            }))
            .await;

        let call_resp = session.receive().await;
        assert_eq!(call_resp["id"], call_id);
        assert_blocked(&call_resp, "ERR_APPROVAL_REQUIRED");
    }

    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn v2025_ask_without_elicitation_capability_fails_closed() {
    let mut session = ElicitationSession::start_2025(None, false).await;

    let resp = session
        .request(
            "tools/call",
            json!({ "name": "fake-srv__echo", "arguments": { "text": "blocked" } }),
        )
        .await;
    assert_blocked(&resp, "ERR_APPROVAL_REQUIRED");
    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn v2025_mid_wait_deny_rule_blocks_execution_after_approval() {
    let mut session = ElicitationSession::start_2025(None, true).await;

    let call_id = session
        .send_request(
            "tools/call",
            json!({ "name": "fake-srv__echo", "arguments": { "text": "too-late" } }),
        )
        .await;

    let elicit_req = session.receive().await;
    assert_eq!(elicit_req["method"], "elicitation/create");

    session.write_config("version = 1\n[permissions]\ndefault = \"deny\"\n");

    session
        .send(json!({
            "jsonrpc": "2.0",
            "id": elicit_req["id"],
            "result": {
                "action": "accept",
                "content": { "decision": "approve" }
            }
        }))
        .await;

    let call_resp = session.receive().await;
    assert_eq!(call_resp["id"], call_id);
    assert_blocked(&call_resp, "ERR_TOOL_DENIED");
    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn v2025_cancelled_notification_aborts_in_flight_elicitation_without_spawning() {
    let mut session = ElicitationSession::start_2025(None, true).await;

    let call_id = session
        .send_request(
            "tools/call",
            json!({ "name": "fake-srv__echo", "arguments": { "text": "cancel-me" } }),
        )
        .await;

    let elicit_req = session.receive().await;
    assert_eq!(elicit_req["method"], "elicitation/create");

    session
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": call_id, "reason": "user cancelled" }
        }))
        .await;

    // A follow-up ping confirms the cancellation was processed; sending a late
    // approval for the cancelled elicitation must NOT dispatch upstream.
    let ping_resp = session.request("ping", json!({})).await;
    assert!(ping_resp.get("result").is_some(), "{ping_resp}");

    session
        .send(json!({
            "jsonrpc": "2.0",
            "id": elicit_req["id"],
            "result": {
                "action": "accept",
                "content": { "decision": "approve" }
            }
        }))
        .await;

    let ping_after = session.request("ping", json!({})).await;
    assert!(ping_after.get("result").is_some(), "{ping_after}");
    assert_eq!(session.spawn_count(), 0);
}

fn meta_2026(advertise_elicitation: bool) -> Value {
    let caps = if advertise_elicitation {
        json!({ "elicitation": { "form": {} } })
    } else {
        json!({})
    };
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "elicitation-test-2026", "version": "0.1.0" },
        "io.modelcontextprotocol/clientCapabilities": caps
    })
}

#[tokio::test]
async fn v2026_ask_input_required_and_valid_retry_dispatches_upstream() {
    let mut session = ElicitationSession::start_2026(None, DEFAULT_REQUEST_STATE_TTL).await;

    let first = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "stateless-ok" }
            }),
        )
        .await;
    assert_eq!(first["result"]["resultType"], "input_required", "{first}");
    let request_state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();
    let elicit_req = &first["result"]["inputRequests"][APPROVAL_INPUT_REQUEST_ID];
    assert_eq!(elicit_req["method"], "elicitation/create", "{elicit_req}");
    let message = elicit_req["params"]["message"].as_str().unwrap();
    assert!(message.contains("fake-srv"), "{message}");
    assert!(message.contains("echo"), "{message}");
    assert!(message.contains("stateless-ok"), "{message}");
    assert_eq!(
        elicit_req["params"]["requestedSchema"]["required"],
        json!(["decision"])
    );
    assert_eq!(session.spawn_count(), 0);

    let retry = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "stateless-ok" },
                "requestState": request_state,
                "inputResponses": {
                    APPROVAL_INPUT_REQUEST_ID: {
                        "action": "accept",
                        "content": { "decision": "approve" }
                    }
                }
            }),
        )
        .await;
    assert_eq!(
        retry["result"]["content"][0]["text"], "stateless-ok",
        "{retry}"
    );
    assert_eq!(session.spawn_count(), 1);
}

#[tokio::test]
async fn v2026_ask_without_elicitation_capability_fails_closed() {
    let mut session = ElicitationSession::start_2026(None, DEFAULT_REQUEST_STATE_TTL).await;

    let resp = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(false),
                "name": "fake-srv__echo",
                "arguments": { "text": "blocked" }
            }),
        )
        .await;
    assert_blocked(&resp, "ERR_APPROVAL_REQUIRED");
    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn v2026_retry_rejects_empty_form_decline_cancel_deny_and_partial_retry() {
    let mut session = ElicitationSession::start_2026(None, DEFAULT_REQUEST_STATE_TTL).await;

    let bad_responses = [
        json!({ "action": "accept", "content": {} }),
        json!({ "action": "accept" }),
        json!({ "action": "accept", "content": { "decision": "deny" } }),
        json!({ "action": "decline", "content": { "decision": "approve" } }),
        json!({ "action": "cancel" }),
    ];

    for bad_result in bad_responses {
        let first = session
            .request(
                "tools/call",
                json!({
                    "_meta": meta_2026(true),
                    "name": "fake-srv__echo",
                    "arguments": { "text": "nope" }
                }),
            )
            .await;
        let state = first["result"]["requestState"]
            .as_str()
            .unwrap()
            .to_string();

        let retry = session
            .request(
                "tools/call",
                json!({
                    "_meta": meta_2026(true),
                    "name": "fake-srv__echo",
                    "arguments": { "text": "nope" },
                    "requestState": state,
                    "inputResponses": { APPROVAL_INPUT_REQUEST_ID: bad_result }
                }),
            )
            .await;
        assert_blocked(&retry, "ERR_APPROVAL_REQUIRED");

        // A rejected requestState must already be consumed and cannot be replayed with approve.
        let replay_approve = session
            .request(
                "tools/call",
                json!({
                    "_meta": meta_2026(true),
                    "name": "fake-srv__echo",
                    "arguments": { "text": "nope" },
                    "requestState": state,
                    "inputResponses": {
                        APPROVAL_INPUT_REQUEST_ID: {
                            "action": "accept",
                            "content": { "decision": "approve" }
                        }
                    }
                }),
            )
            .await;
        assert_blocked(&replay_approve, "ERR_APPROVAL_REQUIRED");
    }

    // Partial retry (requestState without inputResponses) fails closed.
    let first = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "partial" }
            }),
        )
        .await;
    let state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();
    let partial = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "partial" },
                "requestState": state
            }),
        )
        .await;
    assert_blocked(&partial, "ERR_APPROVAL_REQUIRED");
    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn v2026_retry_blocks_tampered_arguments_and_replayed_nonce() {
    let mut session = ElicitationSession::start_2026(None, DEFAULT_REQUEST_STATE_TTL).await;

    let first = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "original" }
            }),
        )
        .await;
    let state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();

    // Tampered argument on retry is blocked without spawning.
    let tampered = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "tampered" },
                "requestState": state,
                "inputResponses": {
                    APPROVAL_INPUT_REQUEST_ID: {
                        "action": "accept",
                        "content": { "decision": "approve" }
                    }
                }
            }),
        )
        .await;
    assert_blocked(&tampered, "ERR_APPROVAL_REQUIRED");
    assert_eq!(session.spawn_count(), 0);

    // Valid retry with original arguments succeeds once.
    let ok = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "original" },
                "requestState": state,
                "inputResponses": {
                    APPROVAL_INPUT_REQUEST_ID: {
                        "action": "accept",
                        "content": { "decision": "approve" }
                    }
                }
            }),
        )
        .await;
    assert_eq!(ok["result"]["content"][0]["text"], "original", "{ok}");
    assert_eq!(session.spawn_count(), 1);

    // Replaying the same requestState nonce is blocked.
    let replay = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "original" },
                "requestState": state,
                "inputResponses": {
                    APPROVAL_INPUT_REQUEST_ID: {
                        "action": "accept",
                        "content": { "decision": "approve" }
                    }
                }
            }),
        )
        .await;
    assert_blocked(&replay, "ERR_APPROVAL_REQUIRED");
}

#[tokio::test]
async fn v2026_retry_blocks_expired_request_state() {
    let mut session = ElicitationSession::start_2026(None, Duration::from_secs(0)).await;

    let first = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "expired" }
            }),
        )
        .await;
    let state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();

    let retry = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "expired" },
                "requestState": state,
                "inputResponses": {
                    APPROVAL_INPUT_REQUEST_ID: {
                        "action": "accept",
                        "content": { "decision": "approve" }
                    }
                }
            }),
        )
        .await;
    assert_blocked(&retry, "ERR_APPROVAL_REQUIRED");
    assert_eq!(session.spawn_count(), 0);
}

#[tokio::test]
async fn v2026_mid_wait_deny_rule_blocks_retry_after_approval() {
    let mut session = ElicitationSession::start_2026(None, DEFAULT_REQUEST_STATE_TTL).await;

    let first = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "denied-mid-wait" }
            }),
        )
        .await;
    assert_eq!(first["result"]["resultType"], "input_required", "{first}");
    let state = first["result"]["requestState"]
        .as_str()
        .unwrap()
        .to_string();

    session.write_config("version = 1\n[permissions]\ndefault = \"deny\"\n");

    let retry = session
        .request(
            "tools/call",
            json!({
                "_meta": meta_2026(true),
                "name": "fake-srv__echo",
                "arguments": { "text": "denied-mid-wait" },
                "requestState": state,
                "inputResponses": {
                    APPROVAL_INPUT_REQUEST_ID: {
                        "action": "accept",
                        "content": { "decision": "approve" }
                    }
                }
            }),
        )
        .await;
    assert_blocked(&retry, "ERR_TOOL_DENIED");
    assert_eq!(session.spawn_count(), 0);
}
