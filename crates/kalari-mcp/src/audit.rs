//! Audit history helpers for `KalariServer`.

use crate::naming::CatalogEntry;
use crate::redactor::Redactor;
use crate::server::blocked;
use kalari_core::{
    ActivityOutcome, FinishActivityEvent, HistoryStore, KalariError, NewActivityEvent,
    ToolAnnotations as CoreToolAnnotations, is_mutating,
};
use rmcp::ErrorData as McpError;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn entry_is_mutating(entry: &CatalogEntry) -> bool {
    let Some(raw) = entry.annotations_json.as_deref() else {
        return true;
    };
    let Ok(annotations) = serde_json::from_str::<CoreToolAnnotations>(raw) else {
        return true;
    };
    is_mutating(&annotations)
}

/// Generate an RFC 9562 UUIDv7 session identifier (48-bit Unix ms timestamp + random bits).
pub(crate) fn generate_session_id() -> Result<String, &'static str> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| "failed to generate session ID")?;
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let ts_bytes = unix_ms.to_be_bytes();
    bytes[0..6].copy_from_slice(&ts_bytes[2..8]);
    // Set version 7 (0b0111) in the high nibble of byte 6.
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    // Set RFC 9562 variant (0b10) in the top two bits of byte 8.
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

/// Redact any known secret values appearing inside caller-supplied argument names JSON.
fn redact_arg_names_json(arg_names_json: String, redactor: Option<&Redactor>) -> String {
    match redactor {
        Some(r) => r.redact(&arg_names_json),
        None => arg_names_json,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_started_event(
    history: Option<&Arc<dyn HistoryStore>>,
    session_id: &str,
    project_root: &str,
    entry: &CatalogEntry,
    decision: &'static str,
    arg_names_json: String,
    redactor: Option<&Redactor>,
    mutating: bool,
) -> Result<Option<i64>, McpError> {
    let Some(history) = history.cloned() else {
        if mutating {
            return Err(blocked(
                "ERR_AUDIT_WRITE_FAILED",
                format!(
                    "audit history store is required for mutating tool '{}'",
                    entry.original_name()
                ),
            ));
        }
        return Ok(None);
    };
    let event = NewActivityEvent {
        session_id: session_id.to_string(),
        project_root: project_root.to_string(),
        event_kind: "tool_call".to_string(),
        server_name: Some(entry.server_name.clone()),
        capability_name: Some(entry.original_tool_name.clone()),
        decision: Some(decision.to_string()),
        arg_names_json: Some(redact_arg_names_json(arg_names_json, redactor)),
        redacted_args: None,
    };
    let result = tokio::task::spawn_blocking(move || history.insert_started(&event))
        .await
        .map_err(|err| KalariError::Storage(format!("audit task failed: {err}")))
        .and_then(|res| res);
    match result {
        Ok(id) => Ok(Some(id)),
        Err(err) if mutating => Err(blocked(
            "ERR_AUDIT_WRITE_FAILED",
            format!(
                "audit write failed for mutating tool '{}': {err}",
                entry.original_name()
            ),
        )),
        Err(_) => Ok(None),
    }
}

/// Best-effort single-shot record for blocked calls and startup timeouts.
/// Argument names are omitted because no redactor is available on these paths.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_terminal_event(
    history: Option<&Arc<dyn HistoryStore>>,
    session_id: &str,
    project_root: &str,
    entry: &CatalogEntry,
    decision: &'static str,
    outcome: ActivityOutcome,
    error_code: &'static str,
) {
    let Some(history) = history.cloned() else {
        return;
    };
    let event = NewActivityEvent {
        session_id: session_id.to_string(),
        project_root: project_root.to_string(),
        event_kind: "tool_call".to_string(),
        server_name: Some(entry.server_name.clone()),
        capability_name: Some(entry.original_tool_name.clone()),
        decision: Some(decision.to_string()),
        arg_names_json: None,
        redacted_args: None,
    };
    let finish = FinishActivityEvent {
        outcome,
        latency_ms: 0,
        error_code: Some(error_code.to_string()),
    };
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(id) = history.insert_started(&event) {
            let _ = history.finish_event(id, &finish);
        }
    })
    .await;
}

pub(crate) async fn finish_audit_event(
    history: Option<&Arc<dyn HistoryStore>>,
    event_id: Option<i64>,
    outcome: ActivityOutcome,
    latency_ms: i64,
    error_code: Option<&'static str>,
) {
    let (Some(id), Some(history)) = (event_id, history.cloned()) else {
        return;
    };
    let finish = FinishActivityEvent {
        outcome,
        latency_ms,
        error_code: error_code.map(str::to_string),
    };
    let _ = tokio::task::spawn_blocking(move || history.finish_event(id, &finish)).await;
}

/// Best-effort `skill_load` row; loading is read-only, so a failed write does not block it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_skill_load(
    history: Option<&Arc<dyn HistoryStore>>,
    session_id: &str,
    project_root: &str,
    skill: &str,
    arg_names_json: &str,
    decision: &'static str,
    outcome: ActivityOutcome,
    error_code: Option<&'static str>,
) {
    let Some(history) = history.cloned() else {
        return;
    };
    let event = NewActivityEvent {
        session_id: session_id.to_string(),
        project_root: project_root.to_string(),
        event_kind: "skill_load".to_string(),
        server_name: None,
        capability_name: Some(skill.to_string()),
        decision: Some(decision.to_string()),
        arg_names_json: Some(arg_names_json.to_string()),
        redacted_args: None,
    };
    let finish = FinishActivityEvent {
        outcome,
        latency_ms: 0,
        error_code: error_code.map(str::to_string),
    };
    let _ = tokio::task::spawn_blocking(move || {
        let id = history.insert_started(&event)?;
        history.finish_event(id, &finish)
    })
    .await;
}
