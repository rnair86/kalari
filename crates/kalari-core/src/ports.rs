//! Storage and infrastructure port traits implemented by adapters such as
//! `kalari-storage` (local SQLite and TOML config) or future remote/Enterprise backends.

use crate::config::Config;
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
    fn get_approved_server(&self, _server: &ServerName) -> Result<Option<ApprovedServerRecord>> {
        Ok(None)
    }

    /// Record a pending launch command mismatch and transition `server` to `changed_held`.
    fn hold_server_command_change(
        &self,
        _server: &ServerName,
        _pending_hash: &str,
        _pending_command_json: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// Return all tool rows (approved, held, rejected) for `server`.
    fn list_server_tools(&self, _server: &ServerName) -> Result<Vec<ToolReviewRecord>> {
        Ok(Vec::new())
    }

    /// Record an unseen upstream tool as `new_held` with its live definition in `pending_*`.
    fn hold_new_tool(&self, _server: &ServerName, _def: &ToolDefinition) -> Result<()> {
        Ok(())
    }

    /// Record a modified upstream tool as `changed_held` with its live definition in `pending_*`.
    fn hold_changed_tool(&self, _server: &ServerName, _def: &ToolDefinition) -> Result<()> {
        Ok(())
    }
}

/// Read port for live runtime configuration and permission rules.
pub trait ConfigStore: Send + Sync {
    /// Return the current configuration, or an error if the backing store is unreadable or invalid.
    fn current(&self) -> Result<Arc<Config>>;
}
