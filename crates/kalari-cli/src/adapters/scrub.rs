//! Secret detection and scrubbing helpers for agent server definitions.

use kalari_core::{SecretRef, ServerLaunchSpec, ServerName, migrate_secrets};
use serde_json::Value;
use std::collections::BTreeMap;

/// The server name used for scrub keychain accounts; falls back to a
/// deterministic safe name for keys that are not valid Kalari server names.
pub(super) fn scrub_server_name(key: &str) -> ServerName {
    if let Ok(name) = ServerName::parse(key) {
        return name;
    }
    let mut sanitized: String = key
        .chars()
        .map(|ch| {
            let lower = ch.to_ascii_lowercase();
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '-' {
                lower
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized = "server".to_string();
    }
    ServerName::parse(sanitized).unwrap_or_else(|_| ServerName::parse("server").unwrap())
}

const SUSPICIOUS_FRAMING: &[&str] = &[
    "secret",
    "token",
    "pass",
    "key",
    "auth",
    "bearer",
    "basic",
    "credential",
    "cookie",
    "sk-",
    "ghp_",
    "github",
    "glpat",
    "xox",
];

fn is_brace_placeholder(value: &str) -> bool {
    let Some(inner) = value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    if inner.contains("${") || inner.contains('}') {
        return false;
    }
    let name = match inner.split_once(":-") {
        Some((name, default)) => {
            // A detected secret may fall back to a literal value that looks
            // harmless but is still a credential. Never preserve non-empty
            // literal defaults; only allow an empty fallback `${VAR:-}`.
            if !default.is_empty() {
                return false;
            }
            name
        }
        None => inner,
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn is_template_placeholder(value: &str) -> bool {
    match value
        .strip_prefix("{env:")
        .or_else(|| value.strip_prefix("{file:"))
    {
        Some(rest) => {
            rest.len() > 1 && rest.ends_with('}') && !rest[..rest.len() - 1].contains('}')
        }
        None => false,
    }
}

fn safe_literal_framing(literal: &str) -> bool {
    let lower = literal.to_ascii_lowercase();
    !lower
        .chars()
        .any(|ch| !(ch.is_ascii_alphabetic() || matches!(ch, '-' | '_' | '.')))
        && !SUSPICIOUS_FRAMING
            .iter()
            .any(|marker| lower.contains(marker))
}

fn safe_embedded_expansion_template(value: &str) -> bool {
    let mut rest = value;
    let mut found = false;
    while let Some(start) = rest.find("${") {
        if !safe_literal_framing(&rest[..start]) {
            return false;
        }
        let after = &rest[start..];
        let Some(end) = after.find('}') else {
            return false;
        };
        if !is_brace_placeholder(&after[..=end]) {
            return false;
        }
        found = true;
        rest = &after[end + 1..];
    }
    found && (rest.is_empty() || safe_literal_framing(rest))
}

fn is_auth_header_prefix(prefix: &str) -> bool {
    if prefix.is_empty() {
        return true;
    }
    let Some((name, spacing)) = prefix.split_once(':') else {
        return false;
    };
    if spacing.chars().any(|ch| ch != ' ') || name.is_empty() || name.len() > 128 {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if ["sk-", "ghp_", "github_pat_", "glpat-", "xoxb-", "xoxp-"]
        .iter()
        .any(|token_prefix| lower.starts_with(token_prefix))
    {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
}

fn is_auth_header_placeholder(value: &str) -> bool {
    for scheme in ["Bearer ", "Basic "] {
        if let Some(index) = value.find(scheme) {
            let prefix = &value[..index];
            let token = &value[index + scheme.len()..];
            if is_auth_header_prefix(prefix)
                && (is_brace_placeholder(token) || is_template_placeholder(token))
            {
                return true;
            }
        }
    }
    false
}

fn is_safe_url_username(user: &str) -> bool {
    user.chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
}

fn is_url_password_template(value: &str) -> bool {
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let remainder = &rest[authority.len()..];
    let lower_remainder = remainder.to_ascii_lowercase();
    if remainder.contains(['?', '#']) {
        // Query strings and fragments can carry opaque credentials (for
        // example a signed URL signature). Treat any URL that has them as
        // sensitive instead of trying to guess which parameters are safe.
        return false;
    }
    if SUSPICIOUS_FRAMING
        .iter()
        .any(|marker| lower_remainder.contains(marker))
    {
        return false;
    }
    let Some((userinfo, _)) = authority.rsplit_once('@') else {
        return false;
    };
    let Some((user, password)) = userinfo.split_once(':') else {
        return false;
    };
    let valid_user =
        is_brace_placeholder(user) || is_template_placeholder(user) || is_safe_url_username(user);
    valid_user && (is_brace_placeholder(password) || is_template_placeholder(password))
}

fn is_placeholder_body(value: &str, allow_embedded: bool) -> bool {
    is_template_placeholder(value)
        || is_brace_placeholder(value)
        || is_auth_header_placeholder(value)
        || is_url_password_template(value)
        || (allow_embedded && safe_embedded_expansion_template(value))
}

fn is_placeholder(value: &str) -> bool {
    if value.starts_with("keychain:") {
        return true;
    }
    if is_placeholder_body(value, true) {
        return true;
    }
    if let Some((flag, rest)) = value.split_once('=')
        && flag.starts_with('-')
    {
        return rest.is_empty()
            || rest.starts_with("keychain:")
            || is_placeholder_body(rest, false);
    }
    false
}

/// Replace detected secrets in a launch spec with `keychain:` markers while
/// leaving variable placeholders and existing references untouched.
pub(super) fn scrub_launch_spec(
    server: &ServerName,
    spec: &ServerLaunchSpec,
) -> (ServerLaunchSpec, Vec<(SecretRef, String)>) {
    let (mut scrubbed, secrets) = migrate_secrets(server, spec);
    for (key, original) in &spec.env {
        if is_placeholder(original) {
            scrubbed.env.insert(key.clone(), original.clone());
        }
    }
    for (index, original) in spec.args.iter().enumerate() {
        if is_placeholder(original) && index < scrubbed.args.len() {
            scrubbed.args[index] = original.clone();
        }
    }
    let secrets = secrets
        .into_iter()
        .filter(|(_, value)| !is_placeholder(value))
        .collect();
    (scrubbed, secrets)
}

pub(super) fn scrub_env_map(
    server: &ServerName,
    env: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<(SecretRef, String)>) {
    let spec = ServerLaunchSpec {
        command: String::new(),
        args: Vec::new(),
        env: env.clone(),
    };
    let (scrubbed, secrets) = scrub_launch_spec(server, &spec);
    (scrubbed.env, secrets)
}

/// Verify that a scrubbed server entry contains no remaining un-scrubbed secrets
/// in any field (including unknown or nested fields). Refuses non-scrubbable edits
/// without leaking the secret value in the error message.
pub(super) fn ensure_scrubbed_entry(server_key: &str, value: &Value) -> Result<(), String> {
    let server = scrub_server_name(server_key);
    check_scrubbed_value(&server, server_key, "", None, value, false)
}

/// Verify that a full rendered backup document contains no plaintext secrets outside
/// the scrubbed server section (both in parsed JSON fields and in JSONC comments).
pub(super) fn ensure_scrubbed_backup(
    parsed: Option<&Value>,
    rendered_text: &str,
    path_display: &str,
) -> Result<(), String> {
    let server = scrub_server_name("backup");
    if let Some(root) = parsed {
        check_scrubbed_value(&server, "backup", "", None, root, false).map_err(|_| {
            format!(
                "refusing unsafe backup for '{path_display}': file contains a non-scrubbable secret outside the managed server section"
            )
        })?;
    }
    if comments_contain_secret(&server, rendered_text) {
        return Err(format!(
            "refusing unsafe backup for '{path_display}': comments contain a non-scrubbable secret"
        ));
    }
    Ok(())
}

fn check_scrubbed_value(
    server: &ServerName,
    server_key: &str,
    path: &str,
    field_name: Option<&str>,
    value: &Value,
    in_array: bool,
) -> Result<(), String> {
    match value {
        Value::String(text) => {
            if text.is_empty() || is_placeholder(text) {
                return Ok(());
            }
            let is_flag = in_array && text.starts_with('-');
            let env_has_secret = if is_flag {
                false
            } else {
                let env_key = field_name.unwrap_or("VALUE").to_string();
                let (_, env_secrets) =
                    scrub_env_map(server, &BTreeMap::from([(env_key, text.clone())]));
                !env_secrets.is_empty()
            };
            let spec = ServerLaunchSpec {
                command: String::new(),
                args: vec![text.clone()],
                env: BTreeMap::new(),
            };
            let (_, arg_secrets) = scrub_launch_spec(server, &spec);
            if env_has_secret || !arg_secrets.is_empty() {
                let location = if path.is_empty() { "<root>" } else { path };
                return Err(format!(
                    "server '{server_key}' contains a non-scrubbable secret in field '{location}'; remove or externalize it before connecting"
                ));
            }
            Ok(())
        }
        Value::Object(map) => {
            for (key, item) in map {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                check_scrubbed_value(server, server_key, &child, Some(key.as_str()), item, false)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            // Check string elements together as a CLI argument list so flag+value pairs
            // like ["--token", "<secret>"] are caught even in unrecognized fields.
            let string_args: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect();
            if !string_args.is_empty() {
                let spec = ServerLaunchSpec {
                    command: String::new(),
                    args: string_args,
                    env: BTreeMap::new(),
                };
                let (_, arg_secrets) = scrub_launch_spec(server, &spec);
                if !arg_secrets.is_empty() {
                    let location = if path.is_empty() { "<root>" } else { path };
                    return Err(format!(
                        "server '{server_key}' contains a non-scrubbable secret in field '{location}'; remove or externalize it before connecting"
                    ));
                }
            }
            for (index, item) in items.iter().enumerate() {
                let child = format!("{path}[{index}]");
                check_scrubbed_value(server, server_key, &child, field_name, item, true)?;
            }
            Ok(())
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
    }
}

fn comments_contain_secret(server: &ServerName, text: &str) -> bool {
    let mut comments = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            let start = i + 2;
            i = start;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            comments.push(&text[start..i]);
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let start = i + 2;
            i = start;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            comments.push(&text[start..i]);
            i = (i + 2).min(bytes.len());
        } else {
            i += 1;
        }
    }
    for comment in comments {
        if comment_fragment_has_secret(server, comment) {
            return true;
        }
    }
    false
}

fn comment_fragment_has_secret(server: &ServerName, comment: &str) -> bool {
    // Check key=value or "key": "value" patterns inside comments.
    for segment in comment.split([',', ';', '\n', '\r']) {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((raw_key, raw_val)) =
            trimmed.split_once(':').or_else(|| trimmed.split_once('='))
        {
            let key = raw_key
                .trim()
                .trim_matches(|c| matches!(c, '"' | '\'' | '{' | '}'));
            let val = raw_val
                .trim()
                .trim_matches(|c| matches!(c, '"' | '\'' | '{' | '}'));
            if !key.is_empty() && !val.is_empty() && !is_placeholder(val) {
                let (_, secrets) = scrub_env_map(
                    server,
                    &BTreeMap::from([(key.to_string(), val.to_string())]),
                );
                if !secrets.is_empty() {
                    return true;
                }
            }
        }
        for token in trimmed.split_whitespace() {
            let cleaned = token.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
            if cleaned.is_empty() || is_placeholder(cleaned) {
                continue;
            }
            let spec = ServerLaunchSpec {
                command: String::new(),
                args: vec![cleaned.to_string()],
                env: BTreeMap::new(),
            };
            let (_, secrets) = scrub_launch_spec(server, &spec);
            if !secrets.is_empty() {
                return true;
            }
        }
    }
    false
}

pub(super) fn map_strings_to_btree(
    value: Option<&Value>,
    field: &str,
    key: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let Some(value) = value else {
        return Ok(out);
    };
    let Some(map) = value.as_object() else {
        return Err(format!(
            "server '{key}': '{field}' must be an object of strings"
        ));
    };
    for (name, item) in map {
        let Some(text) = item.as_str() else {
            return Err(format!(
                "server '{key}': '{field}' must be an object of strings"
            ));
        };
        out.insert(name.clone(), text.to_string());
    }
    Ok(out)
}

pub(super) fn btreemap_to_json(map: &BTreeMap<String, String>) -> Value {
    Value::Object(
        map.iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect(),
    )
}

pub(super) fn vector_strings(
    value: Option<&Value>,
    field: &str,
    key: &str,
) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(format!(
            "server '{key}': '{field}' must be a list of strings"
        ));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("server '{key}': '{field}' must be a list of strings"))
        })
        .collect()
}
