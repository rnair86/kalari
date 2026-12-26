//! Dual-version MCP elicitation helpers for `ask` approvals (D-011, D-014).
//!
//! Builds required-`decision` (`approve` | `deny`) forms for both MCP `2025-xx`
//! (`elicitation/create`) and MCP `2026-07-28` (`input_required`), and signs /
//! verifies single-use HMAC-SHA256 `requestState` tokens bound to exact
//! canonical tool arguments.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use rmcp::model::{
    ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationSchema,
    EnumSchema, InputRequest, InputRequests, InputRequiredResult, InputResponses, JsonObject,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

type HmacSha256 = Hmac<Sha256>;

/// Stable key used inside `2026-07-28` `inputRequests` / `inputResponses`.
pub const APPROVAL_INPUT_REQUEST_ID: &str = "kalari_approval";

/// Default lifetime of a `2026-07-28` `requestState` token.
pub const DEFAULT_REQUEST_STATE_TTL: Duration = Duration::from_secs(300);

/// Serializes `arguments` (`None` treated as `{}`) into deterministic compact
/// JSON with lexicographically sorted object keys at every nesting level.
pub fn canonical_args_json(arguments: Option<&JsonObject>) -> String {
    let value = match arguments {
        Some(obj) => Value::Object(obj.clone()),
        None => Value::Object(JsonObject::new()),
    };
    let mut out = String::new();
    write_canonical_json(&value, &mut out);
    out
}

/// Canonicalizes `arguments` (recursively sorted keys, `None` treated as `{}`)
/// and returns its lowercase hex SHA-256 digest.
pub fn canonical_args_hash(arguments: Option<&JsonObject>) -> String {
    let canonical = canonical_args_json(arguments);
    let digest = Sha256::digest(canonical.as_bytes());
    hex_encode(&digest)
}

fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                let encoded_key = serde_json::to_string(k).expect("string serialization");
                out.push_str(&encoded_key);
                out.push(':');
                write_canonical_json(v, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        primitive => {
            let encoded = serde_json::to_string(primitive).expect("primitive serialization");
            out.push_str(&encoded);
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn approval_schema() -> ElicitationSchema {
    let decision_schema = EnumSchema::builder(vec!["approve".to_string(), "deny".to_string()])
        .title("Decision")
        .description("Select 'approve' to run the tool, or 'deny' to block it.")
        .build();
    ElicitationSchema::builder()
        .required_enum_schema("decision", decision_schema)
        .build()
        .expect("static approval schema is valid")
}

/// Builds a form elicitation request requiring an explicit `decision` enum
/// (`approve` | `deny`) and displaying server, tool, and full arguments.
pub fn build_approval_form_params(
    server: &str,
    tool: &str,
    arguments: Option<&JsonObject>,
) -> ElicitRequestParams {
    let args_display = canonical_args_json(arguments);
    let message = format!(
        "Kalari approval required\nServer: {server}\nTool: {tool}\nArguments: {args_display}\nChoose 'approve' to run this tool or 'deny' to block it."
    );
    ElicitRequestParams::FormElicitationParams {
        meta: None,
        message,
        requested_schema: approval_schema(),
    }
}

/// Builds a `2026-07-28` `InputRequiredResult` carrying the approval form and
/// signed `requestState`.
pub fn build_input_required_result(
    server: &str,
    tool: &str,
    arguments: Option<&JsonObject>,
    request_state: String,
) -> InputRequiredResult {
    let mut requests = InputRequests::new();
    let params = build_approval_form_params(server, tool, arguments);
    requests.insert(
        APPROVAL_INPUT_REQUEST_ID.to_string(),
        InputRequest::Elicitation(ElicitRequest::new(params)),
    );
    InputRequiredResult::new(Some(requests), Some(request_state))
}

/// Accepts an elicitation result only when `action == "accept"` AND
/// `content.decision == "approve"`.
pub fn validate_elicit_result(result: &ElicitResult) -> Result<(), &'static str> {
    if result.action != ElicitationAction::Accept {
        return Err("approval was not accepted");
    }
    let decision = result
        .content
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("decision"))
        .and_then(Value::as_str);
    if decision == Some("approve") {
        Ok(())
    } else {
        Err("approval requires explicit decision == \"approve\"")
    }
}

/// Extracts and validates the approval `ElicitResult` from `2026-07-28`
/// `inputResponses`.
pub fn validate_input_responses(responses: &InputResponses) -> Result<(), &'static str> {
    let raw = responses
        .get(APPROVAL_INPUT_REQUEST_ID)
        .ok_or("missing approval response in inputResponses")?;
    let result: ElicitResult =
        serde_json::from_value(raw.clone()).map_err(|_| "malformed approval response")?;
    validate_elicit_result(&result)
}

#[derive(Debug, Serialize, Deserialize)]
struct RequestStatePayload {
    server: String,
    tool: String,
    args_hash: String,
    nonce: String,
    expires_at_ms: u64,
}

/// Ephemeral per-process HMAC-SHA256 signer and single-use nonce registry for
/// MCP `2026-07-28` `requestState` tokens.
pub struct RequestStateStore {
    key: [u8; 32],
    ttl: Duration,
    origin: Instant,
    consumed_nonces: Mutex<HashMap<String, u64>>,
}

impl RequestStateStore {
    /// Creates a store with a fresh 32-byte ephemeral key from OS randomness.
    pub fn new(ttl: Duration) -> Result<Self, &'static str> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|_| "failed to generate ephemeral HMAC key")?;
        Ok(Self {
            key,
            ttl,
            origin: Instant::now(),
            consumed_nonces: Mutex::new(HashMap::new()),
        })
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Mints a signed `requestState` token bound to `(server, tool, args_hash, nonce, expires_at_ms)`.
    pub fn mint(&self, server: &str, tool: &str, args_hash: &str) -> Result<String, &'static str> {
        self.mint_at(server, tool, args_hash, self.now_ms())
    }

    /// Mints a signed `requestState` token using an explicit monotonic timestamp (milliseconds).
    pub fn mint_at(
        &self,
        server: &str,
        tool: &str,
        args_hash: &str,
        now_ms: u64,
    ) -> Result<String, &'static str> {
        let mut nonce_bytes = [0u8; 16];
        getrandom::fill(&mut nonce_bytes).map_err(|_| "failed to generate requestState nonce")?;
        let ttl_ms = u64::try_from(self.ttl.as_millis()).unwrap_or(u64::MAX);
        let payload = RequestStatePayload {
            server: server.to_string(),
            tool: tool.to_string(),
            args_hash: args_hash.to_string(),
            nonce: hex_encode(&nonce_bytes),
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        };
        let payload_bytes =
            serde_json::to_vec(&payload).map_err(|_| "failed to serialize requestState")?;
        let mut mac =
            HmacSha256::new_from_slice(&self.key).map_err(|_| "failed to initialize HMAC")?;
        mac.update(&payload_bytes);
        let sig = mac.finalize().into_bytes();
        Ok(format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(&payload_bytes),
            URL_SAFE_NO_PAD.encode(sig)
        ))
    }

    /// Verifies signature, expiry, bindings, and single-use nonce, consuming the nonce atomically.
    pub fn verify_and_consume(
        &self,
        token: &str,
        server: &str,
        tool: &str,
        args_hash: &str,
    ) -> Result<(), &'static str> {
        self.verify_and_consume_at(token, server, tool, args_hash, self.now_ms())
    }

    /// Verifies and consumes a token using an explicit monotonic timestamp (milliseconds).
    pub fn verify_and_consume_at(
        &self,
        token: &str,
        server: &str,
        tool: &str,
        args_hash: &str,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        let (encoded_payload, encoded_sig) = token
            .split_once('.')
            .ok_or("malformed requestState token")?;
        if encoded_sig.contains('.') {
            return Err("malformed requestState token");
        }
        let payload_bytes = URL_SAFE_NO_PAD
            .decode(encoded_payload)
            .map_err(|_| "malformed requestState payload")?;
        let sig_bytes = URL_SAFE_NO_PAD
            .decode(encoded_sig)
            .map_err(|_| "malformed requestState signature")?;

        let mut mac =
            HmacSha256::new_from_slice(&self.key).map_err(|_| "failed to initialize HMAC")?;
        mac.update(&payload_bytes);
        mac.verify_slice(&sig_bytes)
            .map_err(|_| "invalid requestState signature")?;

        let payload: RequestStatePayload = serde_json::from_slice(&payload_bytes)
            .map_err(|_| "invalid requestState payload JSON")?;

        if now_ms >= payload.expires_at_ms {
            return Err("requestState has expired");
        }
        if payload.server != server || payload.tool != tool {
            return Err("requestState does not match tool");
        }
        if payload.args_hash != args_hash {
            return Err("arguments changed between approval and retry");
        }

        let mut consumed = self
            .consumed_nonces
            .lock()
            .map_err(|_| "requestState nonce store unavailable")?;
        consumed.retain(|_, exp| *exp > now_ms);
        if consumed.contains_key(&payload.nonce) {
            return Err("requestState nonce already consumed");
        }
        consumed.insert(payload.nonce, payload.expires_at_ms);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ElicitationAction;
    use serde_json::{Value, json};

    fn json_obj(value: Value) -> JsonObject {
        value.as_object().expect("expected JSON object").clone()
    }

    #[test]
    fn canonical_args_hash_is_order_independent_and_treats_none_as_empty_object() {
        let a = json_obj(json!({ "b": 2, "a": { "z": 1, "y": [3, 2] } }));
        let b = json_obj(json!({ "a": { "y": [3, 2], "z": 1 }, "b": 2 }));
        assert_eq!(canonical_args_hash(Some(&a)), canonical_args_hash(Some(&b)));

        let empty = json_obj(json!({}));
        assert_eq!(canonical_args_hash(None), canonical_args_hash(Some(&empty)));
        assert_eq!(canonical_args_hash(None).len(), 64);
    }

    #[test]
    fn build_approval_form_includes_server_tool_arguments_and_required_decision_enum() {
        let args = json_obj(json!({ "path": "/tmp/secret.txt", "force": true }));
        let params = build_approval_form_params("fs-srv", "delete_file", Some(&args));
        let wire = serde_json::to_value(&params).unwrap();

        let message = wire["message"].as_str().unwrap();
        assert!(message.contains("fs-srv"), "{message}");
        assert!(message.contains("delete_file"), "{message}");
        assert!(message.contains("/tmp/secret.txt"), "{message}");
        assert!(message.contains("true"), "{message}");

        let schema = &wire["requestedSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["decision"]));
        assert_eq!(
            schema["properties"]["decision"]["enum"],
            json!(["approve", "deny"])
        );
    }

    #[test]
    fn validate_elicit_result_accepts_only_explicit_approve() {
        let ok = ElicitResult::new(ElicitationAction::Accept)
            .with_content(json!({ "decision": "approve" }));
        assert!(validate_elicit_result(&ok).is_ok());

        let empty_form = ElicitResult::new(ElicitationAction::Accept).with_content(json!({}));
        assert!(validate_elicit_result(&empty_form).is_err());

        let no_content = ElicitResult::new(ElicitationAction::Accept);
        assert!(validate_elicit_result(&no_content).is_err());

        let denied = ElicitResult::new(ElicitationAction::Accept)
            .with_content(json!({ "decision": "deny" }));
        assert!(validate_elicit_result(&denied).is_err());

        let declined = ElicitResult::new(ElicitationAction::Decline)
            .with_content(json!({ "decision": "approve" }));
        assert!(validate_elicit_result(&declined).is_err());

        let cancelled = ElicitResult::new(ElicitationAction::Cancel);
        assert!(validate_elicit_result(&cancelled).is_err());
    }

    #[test]
    fn request_state_store_verifies_valid_token_and_blocks_replay_tamper_and_expiry() {
        let store = RequestStateStore::new(Duration::from_secs(60)).unwrap();
        let args = json_obj(json!({ "text": "hello" }));
        let hash = canonical_args_hash(Some(&args));

        let token = store.mint_at("fake-srv", "echo", &hash, 1_000).unwrap();

        // Tampered args hash is rejected.
        let tampered_hash = canonical_args_hash(Some(&json_obj(json!({ "text": "evil" }))));
        assert!(
            store
                .verify_and_consume_at(&token, "fake-srv", "echo", &tampered_hash, 11_000)
                .is_err()
        );

        // Wrong server or tool is rejected.
        assert!(
            store
                .verify_and_consume_at(&token, "other-srv", "echo", &hash, 11_000)
                .is_err()
        );
        assert!(
            store
                .verify_and_consume_at(&token, "fake-srv", "other", &hash, 11_000)
                .is_err()
        );

        // Expired token is rejected.
        assert!(
            store
                .verify_and_consume_at(&token, "fake-srv", "echo", &hash, 61_000)
                .is_err()
        );

        // Valid token succeeds once.
        assert!(
            store
                .verify_and_consume_at(&token, "fake-srv", "echo", &hash, 60_999)
                .is_ok()
        );

        // Replay of the same token is rejected.
        assert!(
            store
                .verify_and_consume_at(&token, "fake-srv", "echo", &hash, 60_999)
                .is_err()
        );

        // Tampered signature or payload is rejected.
        let mut chars: Vec<char> = token.chars().collect();
        let last = chars.len() - 1;
        chars[last] = if chars[last] == 'A' { 'B' } else { 'A' };
        let bad_sig: String = chars.into_iter().collect();
        assert!(
            store
                .verify_and_consume_at(&bad_sig, "fake-srv", "echo", &hash, 1_010)
                .is_err()
        );
    }

    #[test]
    fn validate_input_responses_requires_valid_approval_entry() {
        let mut ok_map = InputResponses::new();
        ok_map.insert(
            APPROVAL_INPUT_REQUEST_ID.to_string(),
            json!({ "action": "accept", "content": { "decision": "approve" } }),
        );
        assert!(validate_input_responses(&ok_map).is_ok());

        let empty_map = InputResponses::new();
        assert!(validate_input_responses(&empty_map).is_err());

        let mut wrong_decision = InputResponses::new();
        wrong_decision.insert(
            APPROVAL_INPUT_REQUEST_ID.to_string(),
            json!({ "action": "accept", "content": { "decision": "deny" } }),
        );
        assert!(validate_input_responses(&wrong_decision).is_err());
    }
}
