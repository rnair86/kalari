//! Storage and infrastructure port traits implemented by adapters such as
//! `kalari-storage` (local SQLite and TOML config) or future remote/Enterprise backends.

use crate::config::Config;
use crate::types::{ApprovedToolRecord, Result, ServerLaunchSpec, ServerName};
use std::sync::Arc;

/// Read port for approved MCP servers and tools.
pub trait CatalogStore: Send + Sync {
    /// Return all approved tools on approved servers in deterministic `(server_name, tool_name)` order.
    fn list_approved_tools(&self) -> Result<Vec<ApprovedToolRecord>>;

    /// Return the approved launch specification for `server`, or `None` if missing/not approved.
    fn get_approved_server_command(&self, server: &ServerName) -> Result<Option<ServerLaunchSpec>>;
}

/// Read port for live runtime configuration and permission rules.
pub trait ConfigStore: Send + Sync {
    /// Return the current configuration, or an error if the backing store is unreadable or invalid.
    fn current(&self) -> Result<Arc<Config>>;
}
