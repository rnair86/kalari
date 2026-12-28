//! Local audit history domain types and helpers.
//!
//! By default only argument *names* (`arg_names_json`) are recorded so secrets
//! passed in tool arguments never enter SQLite.

use crate::types::{KalariError, Result, ServerName};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Default retention window for `activity_events` rows pruned at startup.
pub const DEFAULT_RETENTION_DAYS: u32 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActivityOutcome {
    Started,
    Ok,
    Error,
    Timeout,
    Cancelled,
    Blocked,
}

impl ActivityOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::Blocked => "blocked",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "started" => Ok(Self::Started),
            "ok" => Ok(Self::Ok),
            "error" => Ok(Self::Error),
            "timeout" => Ok(Self::Timeout),
            "cancelled" => Ok(Self::Cancelled),
            "blocked" => Ok(Self::Blocked),
            other => Err(KalariError::Storage(format!(
                "invalid activity outcome '{other}'"
            ))),
        }
    }
}

/// Persisted row from `activity_events`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEvent {
    pub event_id: i64,
    pub ts: i64,
    pub session_id: String,
    pub project_root: String,
    pub event_kind: String,
    pub server_name: Option<ServerName>,
    pub capability_name: Option<String>,
    pub decision: Option<String>,
    pub arg_names_json: Option<String>,
    pub redacted_args: Option<String>,
    pub latency_ms: Option<i64>,
    pub outcome: ActivityOutcome,
    pub error_code: Option<String>,
}

/// Input recorded in the pre-dispatch `started` row before calling upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewActivityEvent {
    pub session_id: String,
    pub project_root: String,
    pub event_kind: String,
    pub server_name: Option<ServerName>,
    pub capability_name: Option<String>,
    pub decision: Option<String>,
    pub arg_names_json: Option<String>,
    pub redacted_args: Option<String>,
}

/// Update applied once a dispatched call completes, fails, times out, or is cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishActivityEvent {
    pub outcome: ActivityOutcome,
    pub latency_ms: i64,
    pub error_code: Option<String>,
}

/// Query filter for `kalari history`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryQuery {
    pub tail: Option<usize>,
    pub server: Option<ServerName>,
}

/// Extract a sorted JSON array of top-level argument names, discarding all values.
pub fn extract_arg_names_json(args: Option<&Map<String, Value>>) -> String {
    let Some(map) = args else {
        return "[]".to_string();
    };
    let mut names: Vec<&str> = map.keys().map(String::as_str).collect();
    names.sort_unstable();
    serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_arg_names_records_sorted_keys_without_values() {
        let map = json!({
            "token": "super-secret-value",
            "alpha": 123,
            "nested": { "password": "hidden" }
        })
        .as_object()
        .cloned()
        .unwrap();

        let names_json = extract_arg_names_json(Some(&map));
        assert_eq!(names_json, r#"["alpha","nested","token"]"#);
        assert!(!names_json.contains("super-secret-value"));
        assert!(!names_json.contains("hidden"));
    }

    #[test]
    fn extract_arg_names_handles_none_and_empty_map() {
        assert_eq!(extract_arg_names_json(None), "[]");
        let empty = Map::new();
        assert_eq!(extract_arg_names_json(Some(&empty)), "[]");
    }

    #[test]
    fn activity_outcome_round_trips_all_variants() {
        for outcome in [
            ActivityOutcome::Started,
            ActivityOutcome::Ok,
            ActivityOutcome::Error,
            ActivityOutcome::Timeout,
            ActivityOutcome::Cancelled,
            ActivityOutcome::Blocked,
        ] {
            assert_eq!(ActivityOutcome::parse(outcome.as_str()).unwrap(), outcome);
        }
        assert!(ActivityOutcome::parse("unknown").is_err());
    }
}
