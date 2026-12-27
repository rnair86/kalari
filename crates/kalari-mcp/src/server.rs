//! Dual-version Passthrough MCP server (`rmcp 3.17+`) with SQLite-backed
//! `tools/list` and lazy upstream stdio spawning on first `tools/call`.

use crate::SUPPORTED_PROTOCOL_VERSIONS;
use crate::elicitation::{
    DEFAULT_REQUEST_STATE_TTL, RequestStateStore, build_approval_form_params,
    build_input_required_result, canonical_args_hash, validate_elicit_result,
    validate_input_responses,
};
use crate::launcher::{build_tokio_command, resolve_launch_command};
use crate::naming::{CatalogEntry, NamingError, ToolCatalog};
use crate::redactor::Redactor;
use crate::stderr::{StderrCapture, StderrSink, process_stderr_sink};
use kalari_core::{
    CatalogStore, ConfigStore, Effect, KalariError, LockedSecretStore, ResolvedLaunch, SecretStore,
    ServerLaunchSpec, ServerName, ServerStatus, ToolDefinition, ToolStatus, canonical_json,
    evaluate_rule, launch_command_hash, resolve_secrets, tool_canonical_hash,
};
use rmcp::{
    ClientHandler, ErrorData as McpError, Peer, RoleClient, RoleServer, ServerHandler,
    ServiceError, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, Implementation,
        InputRequiredResult, JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
    },
    service::{ElicitationMode, NotificationContext, RequestContext, RunningService},
    transport::{TokioChildProcess, io::stdio},
};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("core error: {0}")]
    Core(#[from] KalariError),

    #[error("naming error: {0}")]
    Naming(#[from] NamingError),

    #[error("invalid stored tool metadata for '{server}__{tool}' ({field}): {source}")]
    InvalidToolMetadata {
        server: String,
        tool: String,
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },

    #[error("mcp transport error: {0}")]
    Transport(String),

    #[error("elicitation initialization error: {0}")]
    Elicitation(&'static str),
}

/// A running upstream and what is needed to keep its secrets out of errors.
struct Upstream {
    client: RunningService<RoleClient, UpstreamHandler>,
    redactor: Redactor,
    stderr: StderrCapture,
}

type ClientSlot = Arc<Mutex<Option<Arc<Upstream>>>>;

/// Runtime state shared between `KalariServer` and upstream `ClientHandler` callbacks.
#[derive(Clone)]
struct DriftState {
    exposed_tools: Arc<RwLock<Vec<Tool>>>,
    held_tools: Arc<RwLock<HashSet<(ServerName, String)>>>,
    client_peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
}

/// What starting an upstream depends on.
#[derive(Clone)]
struct SpawnDeps {
    store: Arc<dyn CatalogStore>,
    config: Arc<dyn ConfigStore>,
    secrets: Arc<dyn SecretStore>,
    stderr_sink: StderrSink,
    drift: DriftState,
}

/// Client-side handler attached to each upstream stdio MCP connection so
/// `notifications/tools/list_changed` triggers canonical re-hashing.
#[derive(Clone)]
struct UpstreamHandler {
    server_name: ServerName,
    store: Arc<dyn CatalogStore>,
    drift: DriftState,
}

impl ClientHandler for UpstreamHandler {
    async fn on_tool_list_changed(&self, context: NotificationContext<RoleClient>) {
        if let Ok(changed) =
            verify_upstream_tools(&self.server_name, &context.peer, &self.store, &self.drift).await
            && changed
            && let Some(peer) = self.drift.client_peer.lock().await.clone()
        {
            let _ = peer.notify_tool_list_changed().await;
        }
    }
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

async fn verify_upstream_tools(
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
    let held_clone = Arc::clone(&drift.held_tools);
    let exposed_clone = Arc::clone(&drift.exposed_tools);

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
            let mut held_guard = held_clone
                .write()
                .map_err(|_| McpError::internal_error("held_tools lock poisoned", None))?;
            for name in &newly_held {
                held_guard.insert((server_clone.clone(), name.clone()));
            }
            drop(held_guard);

            let prefix = format!("{server_clone}__");
            let mut exposed_guard = exposed_clone
                .write()
                .map_err(|_| McpError::internal_error("exposed_tools lock poisoned", None))?;
            // Rebuild exposed_tools from approved catalog if any approved tool became held.
            if changed {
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
                    exposed_guard.retain(|t| {
                        let name = t.name.as_ref();
                        !(name.starts_with(&prefix) && newly_held.contains(&name[prefix.len()..]))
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

#[cfg(unix)]
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(7);
#[cfg(not(unix))]
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

struct UpstreamPool {
    clients: Mutex<HashMap<ServerName, ClientSlot>>,
    shutdown_tx: watch::Sender<bool>,
}

impl Default for UpstreamPool {
    fn default() -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            clients: Mutex::new(HashMap::new()),
            shutdown_tx,
        }
    }
}

impl UpstreamPool {
    fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    async fn get_or_spawn(
        &self,
        server: &ServerName,
        deps: &SpawnDeps,
    ) -> Result<Arc<Upstream>, McpError> {
        let mut shutdown_rx = self.subscribe_shutdown();
        if *shutdown_rx.borrow() {
            return Err(McpError::internal_error(
                "kalari serve is shutting down",
                None,
            ));
        }

        let slot = {
            let mut guard = self.clients.lock().await;
            guard
                .entry(server.clone())
                .or_insert_with(|| Arc::new(Mutex::new(None)))
                .clone()
        };

        let mut slot_guard = tokio::select! {
            guard = slot.lock() => guard,
            _ = shutdown_rx.changed() => {
                return Err(McpError::internal_error("kalari serve is shutting down", None));
            }
        };

        if let Some(existing) = slot_guard.as_ref() {
            if !existing.client.is_closed() && !existing.client.is_transport_closed() {
                return Ok(Arc::clone(existing));
            }
            existing.client.cancellation_token().cancel();
            *slot_guard = None;
        }

        let store = Arc::clone(&deps.store);
        let config = Arc::clone(&deps.config);
        let secrets = Arc::clone(&deps.secrets);
        let server_name = server.clone();
        // Step 6: Verify launch_hash BEFORE reading the OS keychain or spawning any process.
        // The store, config, and OS keychain all block.
        let ResolvedLaunch { spec, secrets } = tokio::task::spawn_blocking(move || {
            let record = store
                .get_approved_server(&server_name)
                .map_err(|err| {
                    McpError::internal_error(format!("store lookup failed: {err}"), None)
                })?
                .ok_or_else(|| {
                    McpError::invalid_params(
                        format!("server '{server_name}' is not approved"),
                        None,
                    )
                })?;

            if record.status != ServerStatus::Approved {
                return Err(blocked(
                    "SERVER_COMMAND_CHANGED",
                    format!(
                        "server '{server_name}' launch command is held pending review; run 'kalari review {server_name}'"
                    ),
                ));
            }

            let approved_spec: ServerLaunchSpec =
                serde_json::from_str(&record.approved_command_json).map_err(|err| {
                    McpError::internal_error(
                        format!("invalid approved command for '{server_name}': {err}"),
                        None,
                    )
                })?;

            let current_cfg = config
                .current()
                .map_err(|err| blocked("ERR_CONFIG_INVALID", err))?;

            if let Some(cfg_srv) = current_cfg.servers.get(&server_name) {
                let configured_hash = launch_command_hash(&cfg_srv.command, &cfg_srv.args);
                if configured_hash != record.launch_hash {
                    let pending_spec = ServerLaunchSpec {
                        command: cfg_srv.command.clone(),
                        args: cfg_srv.args.clone(),
                        env: cfg_srv.env.clone(),
                    };
                    let pending_json = serde_json::to_string(&pending_spec).map_err(|err| {
                        McpError::internal_error(
                            format!("failed to serialize pending command for '{server_name}': {err}"),
                            None,
                        )
                    })?;
                    store
                        .hold_server_command_change(&server_name, &configured_hash, &pending_json)
                        .map_err(|err| {
                            McpError::internal_error(
                                format!("failed to record pending command change: {err}"),
                                None,
                            )
                        })?;
                    return Err(blocked(
                        "SERVER_COMMAND_CHANGED",
                        format!(
                            "server '{server_name}' launch command changed in config.toml; run 'kalari review {server_name}'"
                        ),
                    ));
                }
            } else {
                let spec_hash = launch_command_hash(&approved_spec.command, &approved_spec.args);
                if spec_hash != record.launch_hash {
                    let pending_json = serde_json::to_string(&approved_spec).map_err(|err| {
                        McpError::internal_error(
                            format!("failed to serialize pending command for '{server_name}': {err}"),
                            None,
                        )
                    })?;
                    store
                        .hold_server_command_change(&server_name, &spec_hash, &pending_json)
                        .map_err(|err| {
                            McpError::internal_error(
                                format!("failed to record pending command change: {err}"),
                                None,
                            )
                        })?;
                    return Err(blocked(
                        "SERVER_COMMAND_CHANGED",
                        format!(
                            "server '{server_name}' launch command hash mismatch; run 'kalari review {server_name}'"
                        ),
                    ));
                }
            }

            resolve_secrets(&approved_spec, secrets.as_ref()).map_err(secret_error)
        })
        .await
        .map_err(|err| McpError::internal_error(format!("launch task failed: {err}"), None))??;
        let redactor = Redactor::new(&secrets);

        let resolved = resolve_launch_command(&spec).map_err(|err| {
            McpError::internal_error(
                redactor.redact(&format!("failed to resolve launcher: {err}")),
                None,
            )
        })?;
        let cmd = build_tokio_command(&resolved, &spec.env);
        let (child, pipe) = TokioChildProcess::builder(cmd)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                McpError::internal_error(
                    redactor.redact(&format!("failed to spawn upstream '{server}': {err}")),
                    None,
                )
            })?;
        let pipe = pipe.ok_or_else(|| {
            McpError::internal_error(format!("upstream '{server}' has no stderr pipe"), None)
        })?;
        let stderr = StderrCapture::start(
            server.to_string(),
            pipe,
            redactor.clone(),
            Arc::clone(&deps.stderr_sink),
        );
        let upstream_handler = UpstreamHandler {
            server_name: server.clone(),
            store: Arc::clone(&deps.store),
            drift: deps.drift.clone(),
        };
        let initialized = tokio::select! {
            res = upstream_handler.serve(child) => res,
            _ = shutdown_rx.changed() => {
                return Err(McpError::internal_error("kalari serve is shutting down", None));
            }
        };
        let mut running = match initialized {
            Ok(running) => running,
            Err(err) => {
                let message =
                    redactor.redact(&format!("failed to initialize upstream '{server}': {err}"));
                let suffix = stderr.error_suffix().await;
                return Err(McpError::internal_error(format!("{message}{suffix}"), None));
            }
        };
        // Immediately verify live tools/list against approved_tools before returning.
        if let Err(err) =
            verify_upstream_tools(server, running.peer(), &deps.store, &deps.drift).await
        {
            running.cancellation_token().cancel();
            let _ = running.close_with_timeout(SHUTDOWN_TIMEOUT).await;
            return Err(err);
        }
        let client = Arc::new(Upstream {
            client: running,
            redactor,
            stderr,
        });
        *slot_guard = Some(Arc::clone(&client));
        Ok(client)
    }

    async fn evict_if_same(&self, server: &ServerName, upstream: &Arc<Upstream>) {
        let slot = {
            let guard = self.clients.lock().await;
            guard.get(server).cloned()
        };
        if let Some(slot) = slot {
            let mut slot_guard = slot.lock().await;
            if slot_guard
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, upstream))
            {
                *slot_guard = None;
            }
        }
    }

    async fn shutdown_all(&self) {
        let _ = self.shutdown_tx.send(true);
        let slots: Vec<ClientSlot> = {
            let mut guard = self.clients.lock().await;
            guard.drain().map(|(_, slot)| slot).collect()
        };

        let mut join_set = JoinSet::new();
        for slot in slots {
            join_set.spawn(async move {
                let client = slot.lock().await.take();
                if let Some(client) = client {
                    client.client.cancellation_token().cancel();
                    if let Ok(mut upstream) = Arc::try_unwrap(client) {
                        let _ = upstream.client.close_with_timeout(SHUTDOWN_TIMEOUT).await;
                        upstream.stderr.drain().await;
                    }
                }
            });
        }

        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT + Duration::from_secs(1), async {
            while join_set.join_next().await.is_some() {}
        })
        .await;
    }
}

/// Per-session Passthrough MCP server backed by a `CatalogStore` and `ConfigStore`.
#[derive(Clone)]
pub struct KalariServer {
    deps: SpawnDeps,
    config: Arc<dyn ConfigStore>,
    catalog: Arc<ToolCatalog>,
    pool: Arc<UpstreamPool>,
    request_states: Arc<RequestStateStore>,
}

impl KalariServer {
    /// Load approved tools from `store` without spawning any upstream processes.
    pub fn from_store(
        store: Arc<dyn CatalogStore>,
        config: Arc<dyn ConfigStore>,
    ) -> Result<Self, ServerError> {
        Self::from_store_with_state_ttl(store, config, DEFAULT_REQUEST_STATE_TTL)
    }

    /// Load approved tools from `store` with a custom `2026-07-28` `requestState` TTL.
    pub fn from_store_with_state_ttl(
        store: Arc<dyn CatalogStore>,
        config: Arc<dyn ConfigStore>,
        state_ttl: Duration,
    ) -> Result<Self, ServerError> {
        let records = store.list_approved_tools()?;
        let catalog = ToolCatalog::from_approved_tools(records)?;
        let exposed_tools = catalog
            .entries()
            .iter()
            .map(catalog_entry_to_tool)
            .collect::<Result<Vec<_>, _>>()?;
        let request_states = RequestStateStore::new(state_ttl).map_err(ServerError::Elicitation)?;
        let drift = DriftState {
            exposed_tools: Arc::new(RwLock::new(exposed_tools)),
            held_tools: Arc::new(RwLock::new(HashSet::new())),
            client_peer: Arc::new(Mutex::new(None)),
        };
        Ok(Self {
            deps: SpawnDeps {
                store,
                config: Arc::clone(&config),
                secrets: Arc::new(LockedSecretStore),
                stderr_sink: process_stderr_sink(),
                drift,
            },
            config,
            catalog: Arc::new(catalog),
            pool: Arc::new(UpstreamPool::default()),
            request_states: Arc::new(request_states),
        })
    }

    fn is_tool_held(&self, server: &ServerName, tool_name: &str) -> bool {
        self.deps
            .drift
            .held_tools
            .read()
            .map(|guard| guard.contains(&(server.clone(), tool_name.to_string())))
            .unwrap_or(false)
    }

    /// Resolve `keychain:` references from `secrets`. Without this, any server
    /// that needs a secret fails closed.
    pub fn with_secret_store(mut self, secrets: Arc<dyn SecretStore>) -> Self {
        self.deps.secrets = secrets;
        self
    }

    /// Send redacted upstream `stderr` lines to `sink` instead of process `stderr`.
    pub fn with_stderr_sink(mut self, sink: StderrSink) -> Self {
        self.deps.stderr_sink = sink;
        self
    }

    async fn evaluate_permission(&self, entry: &CatalogEntry) -> Result<Effect, McpError> {
        let config = Arc::clone(&self.config);
        let config = tokio::task::spawn_blocking(move || config.current())
            .await
            .map_err(|err| McpError::internal_error(format!("config task failed: {err}"), None))?
            .map_err(|err| blocked("ERR_CONFIG_INVALID", err))?;

        let original_name = entry.original_name();
        Ok(evaluate_rule(&original_name, &config.permissions))
    }

    /// Recheck `config.toml` rules right before upstream spawn or dispatch.
    async fn recheck_before_dispatch(
        &self,
        entry: &CatalogEntry,
        approved: bool,
    ) -> Result<(), McpError> {
        let original_name = entry.original_name();
        match self.evaluate_permission(entry).await? {
            Effect::Allow => Ok(()),
            Effect::Ask if approved => Ok(()),
            Effect::Ask => Err(blocked(
                "ERR_APPROVAL_REQUIRED",
                format!(
                    "'{original_name}' now requires approval after config reload; retry to request approval"
                ),
            )),
            Effect::Deny => Err(blocked(
                "ERR_TOOL_DENIED",
                format!("'{original_name}' is denied by a permission rule"),
            )),
        }
    }

    async fn request_v2025_approval(
        &self,
        entry: &CatalogEntry,
        arguments: Option<&JsonObject>,
        context: &RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let original_name = entry.original_name();
        if !context
            .peer
            .supported_elicitation_modes()
            .contains(&ElicitationMode::Form)
        {
            return Err(unsupported_elicitation_error(&original_name));
        }

        let mut shutdown_rx = self.pool.subscribe_shutdown();
        if *shutdown_rx.borrow() {
            return Err(McpError::internal_error(
                "kalari serve is shutting down",
                None,
            ));
        }
        let params = build_approval_form_params(
            entry.server_name.as_str(),
            &entry.original_tool_name,
            arguments,
        );
        let elicit_result = tokio::select! {
            biased;
            _ = context.ct.cancelled() => {
                return Err(blocked(
                    "ERR_APPROVAL_REQUIRED",
                    format!("'{original_name}' approval request was cancelled"),
                ));
            }
            _ = shutdown_rx.changed() => {
                return Err(McpError::internal_error("kalari serve is shutting down", None));
            }
            res = context.peer.create_elicitation(params) => res.map_err(|err| {
                blocked(
                    "ERR_APPROVAL_REQUIRED",
                    format!("'{original_name}' approval request failed: {err}"),
                )
            })?,
        };

        validate_elicit_result(&elicit_result).map_err(|reason| {
            blocked(
                "ERR_APPROVAL_REQUIRED",
                format!("'{original_name}' approval denied: {reason}"),
            )
        })
    }

    fn handle_v2026_approval(
        &self,
        entry: &CatalogEntry,
        request: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<Option<InputRequiredResult>, McpError> {
        let original_name = entry.original_name();
        let args_hash = canonical_args_hash(request.arguments.as_ref());

        match (&request.input_responses, &request.request_state) {
            (None, None) => {
                let supports_form = context
                    .client_capabilities()
                    .and_then(|caps| caps.elicitation)
                    .is_some_and(|elicit| elicit.supports_form());
                if !supports_form {
                    return Err(unsupported_elicitation_error(&original_name));
                }
                let state = self
                    .request_states
                    .mint(
                        entry.server_name.as_str(),
                        &entry.original_tool_name,
                        &args_hash,
                    )
                    .map_err(|reason| {
                        blocked(
                            "ERR_APPROVAL_REQUIRED",
                            format!("'{original_name}' failed to create approval state: {reason}"),
                        )
                    })?;
                Ok(Some(build_input_required_result(
                    entry.server_name.as_str(),
                    &entry.original_tool_name,
                    request.arguments.as_ref(),
                    state,
                )))
            }
            (Some(responses), Some(state)) => {
                self.request_states
                    .verify_and_consume(
                        state,
                        entry.server_name.as_str(),
                        &entry.original_tool_name,
                        &args_hash,
                    )
                    .map_err(|reason| {
                        blocked(
                            "ERR_APPROVAL_REQUIRED",
                            format!("'{original_name}' approval invalid: {reason}"),
                        )
                    })?;
                validate_input_responses(responses).map_err(|reason| {
                    blocked(
                        "ERR_APPROVAL_REQUIRED",
                        format!("'{original_name}' approval denied: {reason}"),
                    )
                })?;
                Ok(None)
            }
            _ => Err(blocked(
                "ERR_APPROVAL_REQUIRED",
                format!(
                    "'{original_name}' approval retry requires both inputResponses and requestState"
                ),
            )),
        }
    }

    /// Shut down all lazily spawned upstream child processes cleanly.
    pub async fn shutdown(&self) {
        self.pool.shutdown_all().await;
    }
}

fn blocked(code: &'static str, reason: impl std::fmt::Display) -> McpError {
    McpError::invalid_request(
        format!("{code}: {reason}"),
        Some(serde_json::json!({ "code": code })),
    )
}

fn unsupported_elicitation_error(original_name: &str) -> McpError {
    blocked(
        "ERR_APPROVAL_REQUIRED",
        format!(
            "'{original_name}' needs approval, but this client does not support form elicitation; ask the user to review its rule in config.toml, and do not change Kalari's config yourself"
        ),
    )
}

fn catalog_entry_to_tool(entry: &CatalogEntry) -> Result<Tool, ServerError> {
    let input_schema: JsonObject = match entry.schema_json.as_deref() {
        Some(raw) => serde_json::from_str::<JsonObject>(raw).map_err(|source| {
            ServerError::InvalidToolMetadata {
                server: entry.server_name.to_string(),
                tool: entry.original_tool_name.clone(),
                field: "schema_json",
                source,
            }
        })?,
        None => {
            let mut obj = JsonObject::new();
            obj.insert(
                "type".to_string(),
                serde_json::Value::String("object".to_string()),
            );
            obj
        }
    };

    let mut tool = Tool::new_with_raw(
        entry.exposed_name.clone(),
        entry.description.clone().map(Cow::Owned),
        Arc::new(input_schema),
    );

    if let Some(raw_annotations) = entry.annotations_json.as_deref() {
        let annotations =
            serde_json::from_str::<ToolAnnotations>(raw_annotations).map_err(|source| {
                ServerError::InvalidToolMetadata {
                    server: entry.server_name.to_string(),
                    tool: entry.original_tool_name.clone(),
                    field: "annotations_json",
                    source,
                }
            })?;
        tool.annotations = Some(annotations);
    }

    Ok(tool)
}

impl ServerHandler for KalariServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("kalari", env!("CARGO_PKG_VERSION")))
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_PROTOCOL_VERSIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        *self.deps.drift.client_peer.lock().await = Some(context.peer.clone());
        let tools = self
            .deps
            .drift
            .exposed_tools
            .read()
            .map_err(|_| McpError::internal_error("exposed_tools lock poisoned", None))?
            .clone();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        *self.deps.drift.client_peer.lock().await = Some(context.peer.clone());
        let entry = self.catalog.resolve(request.name.as_ref()).ok_or_else(|| {
            McpError::invalid_params(format!("unknown tool: {}", request.name), None)
        })?;
        let original_name = entry.original_name();

        if self.is_tool_held(&entry.server_name, &entry.original_tool_name) {
            return Err(blocked(
                "TOOL_HELD_CHANGED",
                format!(
                    "'{original_name}' is held pending review due to a definition change; run 'kalari review {}'",
                    entry.server_name
                ),
            ));
        }

        let approved = match self.evaluate_permission(entry).await? {
            Effect::Allow => false,
            Effect::Deny => {
                return Err(blocked(
                    "ERR_TOOL_DENIED",
                    format!("'{original_name}' is denied by a permission rule"),
                ));
            }
            Effect::Ask => {
                let is_stateless = context
                    .protocol_version()
                    .is_some_and(|v| v >= ProtocolVersion::V_2026_07_28);
                if is_stateless {
                    if let Some(input_required) =
                        self.handle_v2026_approval(entry, &request, &context)?
                    {
                        return Ok(CallToolResponse::InputRequired(input_required));
                    }
                } else {
                    self.request_v2025_approval(entry, request.arguments.as_ref(), &context)
                        .await?;
                    // Recheck rules immediately after elicitation resolves, before spawning upstream.
                    self.recheck_before_dispatch(entry, true).await?;
                }
                true
            }
        };

        let upstream = tokio::select! {
            biased;
            _ = context.ct.cancelled() => {
                return Err(McpError::invalid_request("request cancelled", None));
            }
            res = self.pool.get_or_spawn(&entry.server_name, &self.deps) => res?,
        };
        // Starting the upstream can be slow, and the rules or tool hashes may have changed meanwhile.
        self.recheck_before_dispatch(entry, approved).await?;
        if self.is_tool_held(&entry.server_name, &entry.original_tool_name) {
            return Err(blocked(
                "TOOL_HELD_CHANGED",
                format!(
                    "'{original_name}' is held pending review due to a definition change; run 'kalari review {}'",
                    entry.server_name
                ),
            ));
        }

        let mut upstream_params = CallToolRequestParams::new(entry.original_tool_name.clone());
        if let Some(args) = request.arguments {
            upstream_params = upstream_params.with_arguments(args);
        }

        let mut shutdown_rx = self.pool.subscribe_shutdown();
        if *shutdown_rx.borrow() {
            return Err(McpError::internal_error(
                "kalari serve is shutting down",
                None,
            ));
        }
        let call_result = tokio::select! {
            biased;
            _ = context.ct.cancelled() => {
                return Err(McpError::invalid_request("request cancelled", None));
            }
            _ = shutdown_rx.changed() => {
                return Err(McpError::internal_error("kalari serve is shutting down", None));
            }
            res = upstream.client.call_tool_once(upstream_params) => res,
        };

        let tool = format!(
            "upstream tool '{}__{}' failed",
            entry.server_name, entry.original_tool_name
        );
        match call_result {
            Ok(resp) => redact_tool_error(&upstream.redactor, resp),
            Err(ServiceError::McpError(mut mcp_err)) => {
                mcp_err.message = upstream.redactor.redact(&mcp_err.message).into();
                if let Some(data) = mcp_err.data.as_mut() {
                    upstream.redactor.redact_value(data);
                }
                Err(mcp_err)
            }
            Err(err @ (ServiceError::TransportClosed | ServiceError::TransportSend(_))) => {
                // Only evict and cancel when the transport itself broke; per-request
                // decode/shape errors must not abort unrelated in-flight calls.
                self.pool.evict_if_same(&entry.server_name, &upstream).await;
                upstream.client.cancellation_token().cancel();
                let message = upstream.redactor.redact(&format!("{tool}: {err}"));
                let suffix = upstream.stderr.error_suffix().await;
                Err(McpError::internal_error(format!("{message}{suffix}"), None))
            }
            Err(err) => Err(McpError::internal_error(
                upstream.redactor.redact(&format!("{tool}: {err}")),
                None,
            )),
        }
    }
}

/// Redact a result the upstream flagged as an error. Successful results are
/// returned unchanged.
fn redact_tool_error(
    redactor: &Redactor,
    response: CallToolResponse,
) -> Result<CallToolResponse, McpError> {
    let CallToolResponse::Complete(result) = response else {
        return Ok(response);
    };
    if result.is_error != Some(true) {
        return Ok(CallToolResponse::Complete(result));
    }
    let redacted = serde_json::to_value(result).and_then(|mut value| {
        redactor.redact_value(&mut value);
        serde_json::from_value::<CallToolResult>(value)
    });
    redacted
        .map(CallToolResponse::Complete)
        .map_err(|_| McpError::internal_error("upstream returned an unreadable tool error", None))
}

fn secret_error(err: KalariError) -> McpError {
    match err {
        KalariError::KeychainUnavailable(_) => blocked("ERR_KEYCHAIN_UNAVAILABLE", err),
        _ => blocked("ERR_SECRET_UNRESOLVED", err),
    }
}

/// Run `KalariServer` on process stdin/stdout until the client closes EOF,
/// then tear down all pooled upstream child processes.
pub async fn serve_stdio(
    store: Arc<dyn CatalogStore>,
    config: Arc<dyn ConfigStore>,
    secrets: Arc<dyn SecretStore>,
) -> Result<(), ServerError> {
    let server = KalariServer::from_store(store, config)?.with_secret_store(secrets);
    let pool = Arc::clone(&server.pool);
    let running = server
        .serve(stdio())
        .await
        .map_err(|err| ServerError::Transport(err.to_string()))?;
    let wait_res = running
        .waiting()
        .await
        .map_err(|err| ServerError::Transport(err.to_string()));
    pool.shutdown_all().await;
    wait_res?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kalari_core::{ApprovedToolRecord, Config, Result as CoreResult, ServerLaunchSpec};

    struct InMemoryCatalogStore {
        tools: Vec<ApprovedToolRecord>,
    }

    impl CatalogStore for InMemoryCatalogStore {
        fn list_approved_tools(&self) -> CoreResult<Vec<ApprovedToolRecord>> {
            Ok(self.tools.clone())
        }

        fn get_approved_server_command(
            &self,
            _server: &ServerName,
        ) -> CoreResult<Option<ServerLaunchSpec>> {
            Ok(None)
        }
    }

    struct InMemoryConfigStore(Arc<Config>);

    impl ConfigStore for InMemoryConfigStore {
        fn current(&self) -> CoreResult<Arc<Config>> {
            Ok(Arc::clone(&self.0))
        }
    }

    fn no_config() -> Arc<dyn ConfigStore> {
        Arc::new(InMemoryConfigStore(Arc::new(Config::default())))
    }

    #[test]
    fn from_store_loads_tools_from_pure_in_memory_store_without_sqlite() {
        let store = Arc::new(InMemoryCatalogStore {
            tools: vec![ApprovedToolRecord {
                server_name: ServerName::parse("demo").unwrap(),
                tool_name: "ping".to_string(),
                description: Some("Ping tool".to_string()),
                schema_json: Some("{\"type\":\"object\"}".to_string()),
                annotations_json: Some("{\"readOnlyHint\":true}".to_string()),
            }],
        });

        let server = KalariServer::from_store(store, no_config()).unwrap();
        let tools = server.deps.drift.exposed_tools.read().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "demo__ping");
    }

    #[test]
    fn from_store_rejects_corrupt_tool_schema_or_annotations_json() {
        let bad_schema = Arc::new(InMemoryCatalogStore {
            tools: vec![ApprovedToolRecord {
                server_name: ServerName::parse("srv").unwrap(),
                tool_name: "broken".to_string(),
                description: Some("desc".to_string()),
                schema_json: Some("{not-json".to_string()),
                annotations_json: None,
            }],
        });
        let err = KalariServer::from_store(bad_schema, no_config())
            .err()
            .unwrap();
        assert!(matches!(
            err,
            ServerError::InvalidToolMetadata {
                field: "schema_json",
                ..
            }
        ));

        let bad_ann = Arc::new(InMemoryCatalogStore {
            tools: vec![ApprovedToolRecord {
                server_name: ServerName::parse("srv").unwrap(),
                tool_name: "broken".to_string(),
                description: Some("desc".to_string()),
                schema_json: Some("{\"type\":\"object\"}".to_string()),
                annotations_json: Some("not-json".to_string()),
            }],
        });
        let err2 = KalariServer::from_store(bad_ann, no_config())
            .err()
            .unwrap();
        assert!(matches!(
            err2,
            ServerError::InvalidToolMetadata {
                field: "annotations_json",
                ..
            }
        ));
    }
}
