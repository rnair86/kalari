//! Storage and infrastructure port traits implemented by adapters such as
//! `kalari-storage` (local SQLite) or future remote/Enterprise backends.

use crate::types::{ApprovedToolRecord, Result, ServerLaunchSpec, ServerName};

/// Read port for approved MCP servers and tools.
pub trait CatalogStore: Send + Sync {
    /// Return all approved tools on approved servers in deterministic `(server_name, tool_name)` order.
    fn list_approved_tools(&self) -> Result<Vec<ApprovedToolRecord>>;

    /// Return the approved launch specification for `server`, or `None` if missing/not approved.
    fn get_approved_server_command(&self, server: &ServerName) -> Result<Option<ServerLaunchSpec>>;
}
