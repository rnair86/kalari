//! Deterministic canonical JSON serialization and SHA-256 hashing for launch
//! commands and MCP tool definitions.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// Serializes `value` into deterministic compact JSON with object keys sorted
/// lexicographically at every nesting level. Array element order is preserved.
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical_json(value, &mut out);
    out
}

fn write_canonical_json(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(k, _)| *k);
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

/// Returns the lowercase hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Computes the canonical SHA-256 hash of a server launch command (`command` + `args`).
///
/// Uses `keychain:` references as configured; never reads or hashes plaintext secrets.
pub fn launch_command_hash(command: &str, args: &[String]) -> String {
    let payload = json!({
        "command": command,
        "args": args,
    });
    sha256_hex(canonical_json(&payload).as_bytes())
}

/// Computes the canonical SHA-256 hash of an MCP tool definition over
/// `(name, description, inputSchema, annotations)`.
///
/// Missing `inputSchema` normalizes to `{"type":"object"}` so empty schemas
/// from SQLite and live MCP responses hash identically.
pub fn tool_canonical_hash(
    name: &str,
    description: Option<&str>,
    input_schema: Option<&Value>,
    annotations: Option<&Value>,
) -> String {
    let default_schema = json!({ "type": "object" });
    let schema_val = input_schema.unwrap_or(&default_schema);
    let mut map = Map::new();
    map.insert("name".to_string(), Value::String(name.to_string()));
    map.insert(
        "description".to_string(),
        match description {
            Some(d) => Value::String(d.to_string()),
            None => Value::Null,
        },
    );
    map.insert("inputSchema".to_string(), schema_val.clone());
    map.insert(
        "annotations".to_string(),
        annotations.cloned().unwrap_or(Value::Null),
    );
    sha256_hex(canonical_json(&Value::Object(map)).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_json_sorts_keys_recursively_and_preserves_array_order() {
        let a = json!({
            "z": 1,
            "a": { "d": true, "b": [{ "y": 2, "x": 1 }, "second"] }
        });
        let b = json!({
            "a": { "b": [{ "x": 1, "y": 2 }, "second"], "d": true },
            "z": 1
        });
        assert_eq!(canonical_json(&a), canonical_json(&b));
        assert_eq!(
            canonical_json(&a),
            r#"{"a":{"b":[{"x":1,"y":2},"second"],"d":true},"z":1}"#
        );

        let reordered_array = json!({
            "z": 1,
            "a": { "d": true, "b": ["second", { "x": 1, "y": 2 }] }
        });
        assert_ne!(canonical_json(&a), canonical_json(&reordered_array));
    }

    #[test]
    fn sha256_hex_matches_known_digest() {
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn launch_command_hash_changes_on_command_or_arg_change() {
        let base = launch_command_hash("npx", &["-y".to_string(), "pkg@1".to_string()]);
        let same = launch_command_hash("npx", &["-y".to_string(), "pkg@1".to_string()]);
        let diff_cmd = launch_command_hash("node", &["-y".to_string(), "pkg@1".to_string()]);
        let diff_arg = launch_command_hash("npx", &["-y".to_string(), "pkg@2".to_string()]);
        let diff_order = launch_command_hash("npx", &["pkg@1".to_string(), "-y".to_string()]);

        assert_eq!(base, same);
        assert_ne!(base, diff_cmd);
        assert_ne!(base, diff_arg);
        assert_ne!(base, diff_order);
    }

    #[test]
    fn tool_canonical_hash_is_invariant_to_key_order_and_sensitive_to_fields() {
        let schema_a: Value = serde_json::from_str(
            r#"{"properties":{"text":{"type":"string","description":"t"}},"required":["text"],"type":"object"}"#,
        )
        .unwrap();
        let schema_b: Value = serde_json::from_str(
            r#"{"type":"object","required":["text"],"properties":{"text":{"description":"t","type":"string"}}}"#,
        )
        .unwrap();
        let ann_a: Value =
            serde_json::from_str(r#"{"readOnlyHint":true,"destructiveHint":false}"#).unwrap();
        let ann_b: Value =
            serde_json::from_str(r#"{"destructiveHint":false,"readOnlyHint":true}"#).unwrap();

        let h1 = tool_canonical_hash("echo", Some("Echoes text"), Some(&schema_a), Some(&ann_a));
        let h2 = tool_canonical_hash("echo", Some("Echoes text"), Some(&schema_b), Some(&ann_b));
        assert_eq!(h1, h2);

        let diff_desc =
            tool_canonical_hash("echo", Some("Different"), Some(&schema_a), Some(&ann_a));
        let diff_name =
            tool_canonical_hash("echo2", Some("Echoes text"), Some(&schema_a), Some(&ann_a));
        let diff_ann = tool_canonical_hash("echo", Some("Echoes text"), Some(&schema_a), None);
        assert_ne!(h1, diff_desc);
        assert_ne!(h1, diff_name);
        assert_ne!(h1, diff_ann);
    }

    #[test]
    fn tool_canonical_hash_normalizes_missing_schema_to_empty_object() {
        let explicit = json!({ "type": "object" });
        assert_eq!(
            tool_canonical_hash("ping", None, None, None),
            tool_canonical_hash("ping", None, Some(&explicit), None)
        );
    }
}
