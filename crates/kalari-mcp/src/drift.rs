//! Pre-spawn launch-command verification and canonical tool change detection
//! for upstream MCP servers (S6).

use crate::naming::ToolCatalog;
use crate::server::{blocked, catalog_entry_to_tool};
use crate::stderr::StderrSink;
use kalari_core::{
    CatalogStore, Config, ServerLaunchSpec, ServerName, ServerStatus, ToolDefinition, ToolStatus,
    canonical_json, launch_command_hash, tool_canonical_hash,
};
use rmcp::{
    ClientHandler, ErrorData as McpError, Peer, RoleClient, RoleServer, model::Tool,
    service::NotificationContext,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use tokio::sync::Mutex;

/// Runtime state shared between `KalariServer` and upstream `ClientHandler` callbacks.
#[derive(Clone)]
pub(crate) struct DriftState {
    pub(crate) catalog: Arc<ToolCatalog>,
    pub(crate) exposed_tools: Arc<RwLock<Vec<Tool>>>,
    pub(crate) held_tools: Arc<RwLock<HashSet<(ServerName, String)>>>,
    pub(crate) client_peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
}

impl DriftState {
    pub(crate) fn new(catalog: Arc<ToolCatalog>, exposed_tools: Vec<Tool>) -> Self {
        Self {
            catalog,
            exposed_tools: Arc::new(RwLock::new(exposed_tools)),
            held_tools: Arc::new(RwLock::new(HashSet::new())),
            client_peer: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn is_tool_held(&self, server: &ServerName, tool_name: &str) -> bool {
        // Fail closed if the lock is poisoned.
        self.held_tools
            .read()
            .map(|guard| guard.contains(&(server.clone(), tool_name.to_string())))
            .unwrap_or(true)
    }

    pub(crate) async fn set_client_peer(&self, peer: Peer<RoleServer>) {
        *self.client_peer.lock().await = Some(peer);
    }

    pub(crate) async fn notify_client_list_changed(&self) {
        if let Some(peer) = self.client_peer.lock().await.clone() {
            let _ = peer.notify_tool_list_changed().await;
        }
    }

    fn hold_all_for_server(&self, server: &ServerName) {
        let to_hold: Vec<String> = self
            .catalog
            .entries()
            .iter()
            .filter(|e| &e.server_name == server)
            .map(|e| e.original_tool_name.clone())
            .collect();
        if let Ok(mut held_guard) = self.held_tools.write() {
            for name in &to_hold {
                held_guard.insert((server.clone(), name.clone()));
            }
        }
        if let Ok(mut exposed_guard) = self.exposed_tools.write() {
            exposed_guard.retain(|t| match self.catalog.resolve(t.name.as_ref()) {
                Some(entry) => &entry.server_name != server,
                None => true,
            });
        }
    }
}

/// Client-side handler attached to each upstream stdio MCP connection so
/// `notifications/tools/list_changed` triggers canonical re-hashing.
#[derive(Clone)]
pub(crate) struct UpstreamHandler {
    pub(crate) server_name: ServerName,
    pub(crate) store: Arc<dyn CatalogStore>,
    pub(crate) drift: DriftState,
    pub(crate) stderr_sink: StderrSink,
}

impl ClientHandler for UpstreamHandler {
    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        match verify_upstream_tools(&self.server_name, &context.peer, &self.store, &self.drift)
            .await
        {
            Ok(true) => self.drift.notify_client_list_changed().await,
            Ok(false) => {}
            Err(err) => {
                // Fail closed: hold this server's tools until a live tools/list succeeds.
                self.drift.hold_all_for_server(&self.server_name);
                let msg = format!(
                    "[kalari] failed to verify tools/list for '{}' after list_changed; holding server tools: {}",
                    self.server_name, err.message
                );
                (self.stderr_sink)(&msg);
                self.drift.notify_client_list_changed().await;
            }
        }
    }
}

/// Verify the server's configured launch command and stored `approved_command_json`
/// against `approved_servers.launch_hash` before any secret lookup or process spawn.
pub(crate) fn verify_launch_command(
    server_name: &ServerName,
    store: &dyn CatalogStore,
    config: &Config,
) -> Result<ServerLaunchSpec, McpError> {
    let record = store
        .get_approved_server(server_name)
        .map_err(|err| McpError::internal_error(format!("store lookup failed: {err}"), None))?
        .ok_or_else(|| {
            McpError::invalid_params(format!("server '{server_name}' is not approved"), None)
        })?;

    if record.status != ServerStatus::Approved {
        return Err(blocked(
            "SERVER_COMMAND_CHANGED",
            format!(
                "server '{server_name}' launch command is held pending review; run 'kalari review {server_name}'"
            ),
        ));
    }

    let approved_spec: ServerLaunchSpec = serde_json::from_str(&record.approved_command_json)
        .map_err(|err| {
            McpError::internal_error(
                format!("invalid approved command for '{server_name}': {err}"),
                None,
            )
        })?;

    let mismatch = if let Some(cfg_srv) = config.servers.get(server_name) {
        let configured_hash = launch_command_hash(&cfg_srv.command, &cfg_srv.args);
        if configured_hash != record.launch_hash {
            Some((
                ServerLaunchSpec {
                    command: cfg_srv.command.clone(),
                    args: cfg_srv.args.clone(),
                    env: cfg_srv.env.clone(),
                },
                configured_hash,
                "launch command changed in config.toml",
            ))
        } else {
            None
        }
    } else {
        None
    };

    let mismatch = mismatch.or_else(|| {
        let spec_hash = launch_command_hash(&approved_spec.command, &approved_spec.args);
        if spec_hash != record.launch_hash {
            Some((
                approved_spec.clone(),
                spec_hash,
                "launch command hash mismatch",
            ))
        } else {
            None
        }
    });

    if let Some((pending_spec, pending_hash, reason)) = mismatch {
        let pending_json = serde_json::to_string(&pending_spec).map_err(|err| {
            McpError::internal_error(
                format!("failed to serialize pending command for '{server_name}': {err}"),
                None,
            )
        })?;
        store
            .hold_server_command_change(server_name, &pending_hash, &pending_json)
            .map_err(|err| {
                McpError::internal_error(
                    format!("failed to record pending command change: {err}"),
                    None,
                )
            })?;
        return Err(blocked(
            "SERVER_COMMAND_CHANGED",
            format!("server '{server_name}' {reason}; run 'kalari review {server_name}'"),
        ));
    }

    Ok(approved_spec)
}

fn tool_to_definition(tool: &Tool) -> ToolDefinition {
    let schema_val = Value::Object((*tool.input_schema).clone());
    let ann_val = tool
        .annotations
        .as_ref()
        .and_then(|a| serde_json::to_value(a).ok());
    let hash = tool_canonical_hash(
        tool.name.as_ref(),
        tool.description.as_deref(),
        Some(&schema_val),
        ann_val.as_ref(),
    );
    ToolDefinition {
        tool_name: tool.name.to_string(),
        canonical_hash: hash,
        description: tool.description.as_deref().map(ToOwned::to_owned),
        schema_json: Some(canonical_json(&schema_val)),
        annotations_json: ann_val.as_ref().map(canonical_json),
    }
}

/// Fetch live `tools/list` from `upstream_peer`, compare canonical hashes against
/// `store`, hold new/changed tools, and update `drift`. Returns `true` if any
/// tool status or pending definition changed.
pub(crate) async fn verify_upstream_tools(
    server_name: &ServerName,
    upstream_peer: &Peer<RoleClient>,
    store: &Arc<dyn CatalogStore>,
    drift: &DriftState,
) -> Result<bool, McpError> {
    let live_tools = upstream_peer.list_all_tools().await.map_err(|err| {
        McpError::internal_error(
            format!("failed to list tools from upstream '{server_name}': {err}"),
            None,
        )
    })?;

    let store_clone = Arc::clone(store);
    let server_clone = server_name.clone();
    let drift_clone = drift.clone();

    tokio::task::spawn_blocking(move || {
        let existing = store_clone
            .list_server_tools(&server_clone)
            .map_err(|err| McpError::internal_error(format!("store lookup failed: {err}"), None))?;

        let existing_by_name: HashMap<String, _> = existing
            .into_iter()
            .map(|r| (r.tool_name.clone(), r))
            .collect();

        let mut changed = false;
        let mut newly_held = HashSet::new();

        for tool in live_tools {
            let def = tool_to_definition(&tool);
            match existing_by_name.get(&def.tool_name) {
                None => {
                    store_clone
                        .hold_new_tool(&server_clone, &def)
                        .map_err(|err| {
                            McpError::internal_error(
                                format!("failed to hold new tool: {err}"),
                                None,
                            )
                        })?;
                    newly_held.insert(def.tool_name);
                    changed = true;
                }
                Some(rec) => match rec.status {
                    ToolStatus::Approved => {
                        if rec.canonical_hash.as_deref() != Some(def.canonical_hash.as_str()) {
                            store_clone
                                .hold_changed_tool(&server_clone, &def)
                                .map_err(|err| {
                                    McpError::internal_error(
                                        format!("failed to hold changed tool: {err}"),
                                        None,
                                    )
                                })?;
                            newly_held.insert(def.tool_name);
                            changed = true;
                        }
                    }
                    ToolStatus::ChangedHeld => {
                        if rec.pending_hash.as_deref() != Some(def.canonical_hash.as_str()) {
                            store_clone
                                .hold_changed_tool(&server_clone, &def)
                                .map_err(|err| {
                                    McpError::internal_error(
                                        format!("failed to update pending tool: {err}"),
                                        None,
                                    )
                                })?;
                            changed = true;
                        }
                        newly_held.insert(def.tool_name);
                    }
                    ToolStatus::NewHeld => {
                        if rec.pending_hash.as_deref() != Some(def.canonical_hash.as_str()) {
                            store_clone
                                .hold_new_tool(&server_clone, &def)
                                .map_err(|err| {
                                    McpError::internal_error(
                                        format!("failed to update pending new tool: {err}"),
                                        None,
                                    )
                                })?;
                            changed = true;
                        }
                        newly_held.insert(def.tool_name);
                    }
                    ToolStatus::Rejected => {
                        newly_held.insert(def.tool_name);
                    }
                },
            }
        }

        if !newly_held.is_empty() {
            let mut held_guard = drift_clone
                .held_tools
                .write()
                .map_err(|_| McpError::internal_error("held_tools lock poisoned", None))?;
            for name in &newly_held {
                held_guard.insert((server_clone.clone(), name.clone()));
            }
            drop(held_guard);

            if changed {
                let mut exposed_guard = drift_clone
                    .exposed_tools
                    .write()
                    .map_err(|_| McpError::internal_error("exposed_tools lock poisoned", None))?;
                let approved = store_clone.list_approved_tools().map_err(|err| {
                    McpError::internal_error(format!("store lookup failed: {err}"), None)
                })?;
                if let Ok(catalog) = ToolCatalog::from_approved_tools(approved)
                    && let Ok(tools) = catalog
                        .entries()
                        .iter()
                        .map(catalog_entry_to_tool)
                        .collect::<Result<Vec<_>, _>>()
                {
                    *exposed_guard = tools;
                } else {
                    // Resolve exposed (possibly truncated) names via the immutable catalog.
                    exposed_guard.retain(|t| match drift_clone.catalog.resolve(t.name.as_ref()) {
                        Some(entry) => {
                            !(entry.server_name == server_clone
                                && newly_held.contains(&entry.original_tool_name))
                        }
                        None => true,
                    });
                }
            }
        }

        Ok(changed)
    })
    .await
    .map_err(|err| {
        McpError::internal_error(format!("tool verification task failed: {err}"), None)
    })?
}
