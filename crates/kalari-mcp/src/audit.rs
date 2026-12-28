//! Audit history helpers for `KalariServer`.

use crate::naming::CatalogEntry;
use crate::server::blocked;
use kalari_core::{
    ActivityOutcome, FinishActivityEvent, HistoryStore, KalariError, NewActivityEvent,
    ToolAnnotations as CoreToolAnnotations, is_mutating,
};
use rmcp::ErrorData as McpError;
use std::sync::Arc;

pub(crate) fn entry_is_mutating(entry: &CatalogEntry) -> bool {
    let Some(raw) = entry.annotations_json.as_deref() else {
        return true;
    };
    let Ok(annotations) = serde_json::from_str::<CoreToolAnnotations>(raw) else {
        return true;
    };
    is_mutating(&annotations)
}

pub(crate) fn generate_session_id() -> Result<String, &'static str> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| "failed to generate session ID")?;
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

pub(crate) async fn record_started_event(
    history: Option<&Arc<dyn HistoryStore>>,
    session_id: &str,
    project_root: &str,
    entry: &CatalogEntry,
    decision: &'static str,
    arg_names_json: String,
    mutating: bool,
) -> Result<Option<i64>, McpError> {
    let Some(history) = history.cloned() else {
        return Ok(None);
    };
    let event = NewActivityEvent {
        session_id: session_id.to_string(),
        project_root: project_root.to_string(),
        event_kind: "tool_call".to_string(),
        server_name: Some(entry.server_name.clone()),
        capability_name: Some(entry.original_tool_name.clone()),
        decision: Some(decision.to_string()),
        arg_names_json: Some(arg_names_json),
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
