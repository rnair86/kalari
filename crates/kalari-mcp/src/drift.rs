//! Pre-spawn launch-command verification and canonical tool change detection
//! for upstream MCP servers (S6).

use crate::naming::{CatalogEntry, ToolCatalog, format_exposed_tool_name};
use crate::redactor::Redactor;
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

/// Consistent routing catalog, exposed `tools/list`, and held-tool set swapped atomically.
pub(crate) struct CatalogSnapshot {
    pub(crate) catalog: Arc<ToolCatalog>,
    pub(crate) exposed_tools: Vec<Tool>,
    pub(crate) held_tools: HashSet<(ServerName, String)>,
    pub(crate) missing_tools: HashSet<(ServerName, String)>,
    pub(crate) verification_failed_servers: HashSet<ServerName>,
}

/// Runtime state shared between `KalariServer` and upstream `ClientHandler` callbacks.
#[derive(Clone)]
pub(crate) struct DriftState {
    snapshot: Arc<RwLock<CatalogSnapshot>>,
    client_peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
}

impl DriftState {
    pub(crate) fn new(catalog: Arc<ToolCatalog>, exposed_tools: Vec<Tool>) -> Self {
        Self {
            snapshot: Arc::new(RwLock::new(CatalogSnapshot {
                catalog,
                exposed_tools,
                held_tools: HashSet::new(),
                missing_tools: HashSet::new(),
                verification_failed_servers: HashSet::new(),
            })),
            client_peer: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn resolve(&self, exposed_name: &str) -> Result<Option<CatalogEntry>, McpError> {
        let guard = self
            .snapshot
            .read()
            .map_err(|_| McpError::internal_error("catalog snapshot lock poisoned", None))?;
        Ok(guard.catalog.resolve(exposed_name).cloned())
    }

    pub(crate) fn exposed_tools(&self) -> Result<Vec<Tool>, McpError> {
        let guard = self
            .snapshot
            .read()
            .map_err(|_| McpError::internal_error("catalog snapshot lock poisoned", None))?;
        Ok(guard.exposed_tools.clone())
    }

    pub(crate) fn is_tool_held(&self, server: &ServerName, tool_name: &str) -> bool {
        // Fail closed if the lock is poisoned.
        self.snapshot
            .read()
            .map(|guard| {
                guard
                    .held_tools
                    .contains(&(server.clone(), tool_name.to_string()))
                    || guard.verification_failed_servers.contains(server)
            })
            .unwrap_or(true)
    }

    pub(crate) fn find_held_exposed_name(
        &self,
        exposed_name: &str,
    ) -> Option<(ServerName, String)> {
        let guard = self.snapshot.read().ok()?;
        for (server, tool) in &guard.held_tools {
            if format_exposed_tool_name(server, tool) == exposed_name {
                return Some((server.clone(), tool.clone()));
            }
        }
        None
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
        if let Ok(mut snap) = self.snapshot.write() {
            snap.verification_failed_servers.insert(server.clone());
            let to_hold: Vec<String> = snap
                .catalog
                .entries()
                .iter()
                .filter(|e| &e.server_name == server)
                .map(|e| e.original_tool_name.clone())
                .collect();
            for name in to_hold {
                snap.held_tools.insert((server.clone(), name));
            }
            let catalog = Arc::clone(&snap.catalog);
            snap.exposed_tools
                .retain(|t| match catalog.resolve(t.name.as_ref()) {
                    Some(entry) => &entry.server_name != server,
                    None => true,
                });
        }
    }
}

/// Refresh the running session's `CatalogSnapshot` from `store` without spawning
/// any upstream process, so approvals applied by `kalari review` take effect
/// immediately in `tools/list` and `tools/call`.
pub(crate) fn refresh_catalog_from_store(
    store: &dyn CatalogStore,
    drift: &DriftState,
) -> Result<bool, McpError> {
    let approved = store
        .list_approved_tools()
        .map_err(|err| McpError::internal_error(format!("store lookup failed: {err}"), None))?;

    let mut snap = drift
        .snapshot
        .write()
        .map_err(|_| McpError::internal_error("catalog snapshot lock poisoned", None))?;

    let approved_keys: HashSet<(ServerName, String)> = approved
        .iter()
        .map(|r| (r.server_name.clone(), r.tool_name.clone()))
        .collect();

    // Clear holds only for tools approved in SQLite that are neither missing from
    // the last live list nor belonging to a server whose live verification failed.
    let prev_held_len = snap.held_tools.len();
    let missing = snap.missing_tools.clone();
    let failed_servers = snap.verification_failed_servers.clone();
    snap.held_tools.retain(|key| {
        !approved_keys.contains(key) || missing.contains(key) || failed_servers.contains(&key.0)
    });
    let holds_cleared = snap.held_tools.len() != prev_held_len;

    let filtered: Vec<_> = approved
        .into_iter()
        .filter(|r| {
            !snap
                .held_tools
                .contains(&(r.server_name.clone(), r.tool_name.clone()))
                && !snap.verification_failed_servers.contains(&r.server_name)
        })
        .collect();

    let current_keys: HashSet<(ServerName, String)> = snap
        .catalog
        .entries()
        .iter()
        .map(|e| (e.server_name.clone(), e.original_tool_name.clone()))
        .collect();
    let next_keys: HashSet<(ServerName, String)> = filtered
        .iter()
        .map(|r| (r.server_name.clone(), r.tool_name.clone()))
        .collect();

    if !holds_cleared && current_keys == next_keys {
        return Ok(false);
    }

    let new_catalog = Arc::new(ToolCatalog::from_approved_tools(filtered).map_err(|err| {
        McpError::internal_error(format!("failed to rebuild tool catalog: {err}"), None)
    })?);
    let new_exposed = new_catalog
        .entries()
        .iter()
        .map(catalog_entry_to_tool)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| {
            McpError::internal_error(
                format!("failed to build exposed tool metadata: {err}"),
                None,
            )
        })?;
    snap.catalog = new_catalog;
    snap.exposed_tools = new_exposed;
    Ok(true)
}

/// Check if an exposed tool name matches a tool currently held (`new_held` or
/// `changed_held`) in `store`, so direct calls return `TOOL_HELD_CHANGED`
/// instead of `unknown tool` even if the tool was already held at startup.
pub(crate) fn find_held_tool_by_exposed_name(
    store: &dyn CatalogStore,
    exposed_name: &str,
) -> Result<Option<(ServerName, String)>, McpError> {
    let Some((raw_server, _)) = exposed_name.split_once("__") else {
        return Ok(None);
    };
    let Ok(server) = ServerName::parse(raw_server) else {
        return Ok(None);
    };
    let tools = store
        .list_server_tools(&server)
        .map_err(|err| McpError::internal_error(format!("store lookup failed: {err}"), None))?;
    for rec in tools {
        if matches!(rec.status, ToolStatus::NewHeld | ToolStatus::ChangedHeld) {
            let candidate = format_exposed_tool_name(&rec.server_name, &rec.tool_name);
            if candidate == exposed_name {
                return Ok(Some((rec.server_name, rec.tool_name)));
            }
        }
    }
    Ok(None)
}

/// Client-side handler attached to each upstream stdio MCP connection so
/// `notifications/tools/list_changed` triggers canonical re-hashing.
#[derive(Clone)]
pub(crate) struct UpstreamHandler {
    pub(crate) server_name: ServerName,
    pub(crate) store: Arc<dyn CatalogStore>,
    pub(crate) drift: DriftState,
    pub(crate) redactor: Redactor,
    pub(crate) stderr_sink: StderrSink,
}

impl ClientHandler for UpstreamHandler {
    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        match verify_upstream_tools(
            &self.server_name,
            &context.peer,
            &self.store,
            &self.drift,
            &self.redactor,
        )
        .await
        {
            Ok(true) => self.drift.notify_client_list_changed().await,
            Ok(false) => {}
            Err(err) => {
                // Fail closed: hold this server's tools until a live tools/list succeeds.
                self.drift.hold_all_for_server(&self.server_name);
                let msg = self.redactor.redact(&format!(
                    "[kalari] failed to verify tools/list for '{}' after list_changed; holding server tools: {}",
                    self.server_name, err.message
                ));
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

pub(crate) fn tool_to_definition(tool: &Tool) -> ToolDefinition {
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
/// `store`, hold new/changed/missing tools, reconcile cleared holds, and atomically
/// swap the routing catalog and exposed tool list. Returns `true` if exposure changed.
pub(crate) async fn verify_upstream_tools(
    server_name: &ServerName,
    upstream_peer: &Peer<RoleClient>,
    store: &Arc<dyn CatalogStore>,
    drift: &DriftState,
    redactor: &Redactor,
) -> Result<bool, McpError> {
    let live_tools = upstream_peer.list_all_tools().await.map_err(|err| match err {
        rmcp::ServiceError::ResponseTooLarge { max_line_length } => blocked(
            "ERR_PAYLOAD_TOO_LARGE",
            format!(
                "upstream '{server_name}' tools/list response exceeded {max_line_length} byte limit"
            ),
        ),
        other => {
            let message = redactor.redact(&format!(
                "failed to list tools from upstream '{server_name}': {other}"
            ));
            McpError::internal_error(message, None)
        }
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

        let mut live_names = HashSet::new();
        let mut server_held = HashSet::new();
        let mut changed = false;

        for tool in live_tools {
            let def = tool_to_definition(&tool);
            live_names.insert(def.tool_name.clone());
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
                    server_held.insert(def.tool_name);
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
                            server_held.insert(def.tool_name);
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
                        server_held.insert(def.tool_name);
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
                        server_held.insert(def.tool_name);
                    }
                    ToolStatus::Rejected => {
                        server_held.insert(def.tool_name);
                    }
                },
            }
        }

        // Hold previously approved tools that disappeared from the live upstream list.
        let mut server_missing = HashSet::new();
        for (name, rec) in &existing_by_name {
            if rec.status == ToolStatus::Approved && !live_names.contains(name) {
                server_held.insert(name.clone());
                server_missing.insert(name.clone());
            }
        }

        let mut snap = drift_clone
            .snapshot
            .write()
            .map_err(|_| McpError::internal_error("catalog snapshot lock poisoned", None))?;

        let prev_server_held: HashSet<String> = snap
            .held_tools
            .iter()
            .filter(|(s, _)| s == &server_clone)
            .map(|(_, t)| t.clone())
            .collect();
        let prev_server_missing: HashSet<String> = snap
            .missing_tools
            .iter()
            .filter(|(s, _)| s == &server_clone)
            .map(|(_, t)| t.clone())
            .collect();
        let was_failed = snap.verification_failed_servers.remove(&server_clone);
        let held_set_changed = prev_server_held != server_held;
        let missing_set_changed = prev_server_missing != server_missing;

        if changed || held_set_changed || missing_set_changed || was_failed {
            snap.held_tools.retain(|(s, _)| s != &server_clone);
            snap.missing_tools.retain(|(s, _)| s != &server_clone);
            for name in &server_held {
                snap.held_tools.insert((server_clone.clone(), name.clone()));
            }
            for name in &server_missing {
                snap.missing_tools
                    .insert((server_clone.clone(), name.clone()));
            }

            let approved = store_clone.list_approved_tools().map_err(|err| {
                McpError::internal_error(format!("store lookup failed: {err}"), None)
            })?;
            let filtered: Vec<_> = approved
                .into_iter()
                .filter(|r| {
                    !snap
                        .held_tools
                        .contains(&(r.server_name.clone(), r.tool_name.clone()))
                        && !snap.verification_failed_servers.contains(&r.server_name)
                })
                .collect();
            let new_catalog =
                Arc::new(ToolCatalog::from_approved_tools(filtered).map_err(|err| {
                    McpError::internal_error(format!("failed to rebuild tool catalog: {err}"), None)
                })?);
            let new_exposed = new_catalog
                .entries()
                .iter()
                .map(catalog_entry_to_tool)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| {
                    McpError::internal_error(
                        format!("failed to build exposed tool metadata: {err}"),
                        None,
                    )
                })?;
            snap.catalog = new_catalog;
            snap.exposed_tools = new_exposed;
        }

        Ok(changed || held_set_changed || missing_set_changed || was_failed)
    })
    .await
    .map_err(|err| {
        McpError::internal_error(format!("tool verification task failed: {err}"), None)
    })?
}
