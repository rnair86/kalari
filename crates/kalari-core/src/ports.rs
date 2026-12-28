//! Storage and infrastructure port traits implemented by adapters such as
//! `kalari-storage` (local SQLite and TOML config) or future remote/Enterprise backends.

use crate::config::Config;
use crate::history::{ActivityEvent, FinishActivityEvent, HistoryQuery, NewActivityEvent};
use crate::skill::InstalledSkill;
use crate::types::{
    ApprovedServerRecord, ApprovedToolRecord, Result, ServerLaunchSpec, ServerName, ToolDefinition,
    ToolReviewRecord,
};
use std::sync::Arc;

/// Read and drift-tracking port for approved MCP servers and tools.
pub trait CatalogStore: Send + Sync {
    /// Return all approved tools on approved servers in deterministic `(server_name, tool_name)` order.
    fn list_approved_tools(&self) -> Result<Vec<ApprovedToolRecord>>;

    /// Return the approved launch specification for `server`, or `None` if missing/not approved.
    fn get_approved_server_command(&self, server: &ServerName) -> Result<Option<ServerLaunchSpec>>;

    /// Return the full `approved_servers` record for `server`, regardless of status.
    fn get_approved_server(&self, server: &ServerName) -> Result<Option<ApprovedServerRecord>>;

    /// Record a pending launch command mismatch and transition `server` to `changed_held`.
    fn hold_server_command_change(
        &self,
        server: &ServerName,
        pending_hash: &str,
        pending_command_json: &str,
    ) -> Result<()>;

    /// Return all tool rows (approved, held, rejected) for `server`.
    fn list_server_tools(&self, server: &ServerName) -> Result<Vec<ToolReviewRecord>>;

    /// Record an unseen upstream tool as `new_held` with its live definition in `pending_*`.
    fn hold_new_tool(&self, server: &ServerName, def: &ToolDefinition) -> Result<()>;

    /// Record a modified upstream tool as `changed_held` with its live definition in `pending_*`.
    fn hold_changed_tool(&self, server: &ServerName, def: &ToolDefinition) -> Result<()>;
}

/// Read port for live runtime configuration and permission rules.
pub trait ConfigStore: Send + Sync {
    /// Return the current configuration, or an error if the backing store is unreadable or invalid.
    fn current(&self) -> Result<Arc<Config>>;
}

/// Audit history port for recording tool call lifecycle events and querying history.
pub trait HistoryStore: Send + Sync {
    /// Insert a pre-dispatch `started` event and return its `event_id`.
    fn insert_started(&self, event: &NewActivityEvent) -> Result<i64>;

    /// Update an existing `started` event with its final outcome, latency, and optional error code.
    fn finish_event(&self, event_id: i64, finish: &FinishActivityEvent) -> Result<()>;

    /// Delete events older than `retention_days` and return the number of removed rows.
    fn prune_older_than(&self, retention_days: u32) -> Result<usize>;

    /// Return matching activity events ordered oldest-to-newest within the requested tail window.
    fn query_history(&self, query: &HistoryQuery) -> Result<Vec<ActivityEvent>>;
}

/// Read port for installed skills served by `load_skill`.
pub trait SkillCatalog: Send + Sync {
    /// Return installed skills ordered by name.
    fn list_skills(&self) -> Result<Vec<InstalledSkill>>;
}
