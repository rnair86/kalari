//! Dual-version Passthrough MCP server (`rmcp 3.17+`) with SQLite-backed
//! `tools/list` and lazy upstream stdio spawning on first `tools/call`.

use crate::MAX_PAYLOAD_BYTES;
use crate::SUPPORTED_PROTOCOL_VERSIONS;
use crate::audit::{
    entry_is_mutating, finish_audit_event, generate_session_id, record_started_event,
    record_terminal_event,
};
use crate::drift::{
    DriftState, UpstreamHandler, find_held_tool_by_exposed_name, refresh_catalog_from_store,
    verify_launch_command, verify_upstream_tools,
};
use crate::elicitation::{
    DEFAULT_REQUEST_STATE_TTL, RequestStateStore, build_approval_form_params,
    build_input_required_result, canonical_args_hash, validate_elicit_result,
    validate_input_responses,
};
use crate::launcher::{build_tokio_command, resolve_launch_command};
use crate::naming::{CatalogEntry, NamingError, ToolCatalog};
use crate::redactor::Redactor;
use crate::skills::{LOAD_SKILL, Skills};
use crate::stderr::{StderrCapture, StderrSink, process_stderr_sink};
use kalari_core::{
    ActivityOutcome, CatalogStore, Config, ConfigStore, Effect, HistoryStore, KalariError,
    LockedSecretStore, ResolvedLaunch, SecretStore, ServerName, SkillCatalog, evaluate_rule,
    extract_arg_names_json, resolve_secrets,
};
use rmcp::{
    ErrorData as McpError, RoleClient, RoleServer, ServerHandler, ServiceError, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, DiscoverResult, Implementation,
        InitializeRequestParams, InitializeResult, InputRequiredResult, JsonObject,
        ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
        Tool, ToolAnnotations,
    },
    service::{ElicitationMode, RequestContext, RunningService},
    transport::{TokioChildProcess, io::stdio},
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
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

/// Default timeout covering upstream spawn, `initialize`, and initial `tools/list`.
pub const DEFAULT_SERVER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for a single upstream `tools/call` (starts strictly after elicitation).
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(60);

const MUTATING_WARNING: &str =
    " — warning: this mutating tool may already have run; do not retry blindly";

/// What starting an upstream depends on.
#[derive(Clone)]
struct SpawnDeps {
    store: Arc<dyn CatalogStore>,
    config: Arc<dyn ConfigStore>,
    secrets: Arc<dyn SecretStore>,
    history: Option<Arc<dyn HistoryStore>>,
    project_root: String,
    session_id: String,
    startup_timeout: Duration,
    call_timeout: Duration,
    stderr_sink: StderrSink,
    drift: DriftState,
}

#[cfg(unix)]
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(7);
#[cfg(not(unix))]
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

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
        let (ResolvedLaunch { spec, secrets }, cfg_startup_timeout) =
            tokio::task::spawn_blocking(move || {
                let current_cfg = config
                    .current()
                    .map_err(|err| blocked("ERR_CONFIG_INVALID", err))?;
                let timeout_override = current_cfg
                    .servers
                    .get(&server_name)
                    .and_then(|s| s.startup_timeout_secs)
                    .filter(|&secs| secs > 0)
                    .map(Duration::from_secs);
                let approved_spec =
                    verify_launch_command(&server_name, store.as_ref(), &current_cfg)?;
                let resolved =
                    resolve_secrets(&approved_spec, secrets.as_ref()).map_err(secret_error)?;
                Ok::<_, McpError>((resolved, timeout_override))
            })
            .await
            .map_err(|err| {
                McpError::internal_error(format!("launch task failed: {err}"), None)
            })??;
        let redactor = Redactor::new(&secrets);

        let resolved = resolve_launch_command(&spec).map_err(|err| {
            McpError::internal_error(
                redactor.redact(&format!("failed to resolve launcher: {err}")),
                None,
            )
        })?;
        let cmd = build_tokio_command(&resolved, &spec.env);
        let startup_timeout = cfg_startup_timeout.unwrap_or(deps.startup_timeout);
        let mut stderr_holder: Option<StderrCapture> = None;
        let startup_result = tokio::time::timeout(startup_timeout, async {
            let (child, pipe) = TokioChildProcess::builder(cmd)
                .stderr(Stdio::piped())
                .max_line_length(MAX_PAYLOAD_BYTES)
                .process_tree_cleanup(true)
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
            stderr_holder = Some(stderr);
            let upstream_handler = UpstreamHandler {
                server_name: server.clone(),
                store: Arc::clone(&deps.store),
                drift: deps.drift.clone(),
                redactor: redactor.clone(),
                stderr_sink: Arc::clone(&deps.stderr_sink),
            };
            let initialized = tokio::select! {
                res = upstream_handler.serve(child) => res,
                _ = shutdown_rx.changed() => {
                    return Err(McpError::internal_error("kalari serve is shutting down", None));
                }
            };
            let mut running = match initialized {
                Ok(running) => running,
                Err(rmcp::service::ClientInitializeError::ResponseTooLarge { max_line_length }) => {
                    return Err(blocked(
                        "ERR_PAYLOAD_TOO_LARGE",
                        format!(
                            "upstream '{server}' initialize response exceeded {max_line_length} byte limit"
                        ),
                    ));
                }
                Err(err) => {
                    let message =
                        redactor.redact(&format!("failed to initialize upstream '{server}': {err}"));
                    let suffix = match stderr_holder.as_ref() {
                        Some(s) => s.error_suffix().await,
                        None => String::new(),
                    };
                    return Err(McpError::internal_error(format!("{message}{suffix}"), None));
                }
            };
            // Immediately verify live tools/list against approved_tools before returning.
            match verify_upstream_tools(server, running.peer(), &deps.store, &deps.drift, &redactor)
                .await
            {
                Ok(true) => {
                    deps.drift.notify_client_list_changed().await;
                    Ok(running)
                }
                Ok(false) => Ok(running),
                Err(err) => {
                    running.cancellation_token().cancel();
                    let _ = running.close_with_timeout(SHUTDOWN_TIMEOUT).await;
                    Err(err)
                }
            }
        })
        .await;
        let (running, stderr) = match startup_result {
            Ok(Ok(running)) => {
                let stderr = stderr_holder.ok_or_else(|| {
                    McpError::internal_error(
                        format!("upstream '{server}' stderr capture missing"),
                        None,
                    )
                })?;
                (running, stderr)
            }
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                let suffix = match stderr_holder {
                    Some(stderr) => stderr.error_suffix().await,
                    None => String::new(),
                };
                return Err(blocked(
                    "ERR_SERVER_STARTUP_TIMEOUT",
                    format!(
                        "upstream '{server}' failed to start within {}ms{suffix}",
                        startup_timeout.as_millis()
                    ),
                ));
            }
        };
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
    pool: Arc<UpstreamPool>,
    request_states: Arc<RequestStateStore>,
    skills: Option<Arc<Skills>>,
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
        let catalog = Arc::new(ToolCatalog::from_approved_tools(records)?);
        let exposed_tools = catalog
            .entries()
            .iter()
            .map(catalog_entry_to_tool)
            .collect::<Result<Vec<_>, _>>()?;
        let request_states = RequestStateStore::new(state_ttl).map_err(ServerError::Elicitation)?;
        let drift = DriftState::new(catalog, exposed_tools);
        let session_id = generate_session_id().map_err(ServerError::Elicitation)?;
        Ok(Self {
            deps: SpawnDeps {
                store,
                config: Arc::clone(&config),
                secrets: Arc::new(LockedSecretStore),
                history: None,
                project_root: String::new(),
                session_id,
                startup_timeout: DEFAULT_SERVER_STARTUP_TIMEOUT,
                call_timeout: DEFAULT_CALL_TIMEOUT,
                stderr_sink: process_stderr_sink(),
                drift,
            },
            config,
            pool: Arc::new(UpstreamPool::default()),
            request_states: Arc::new(request_states),
            skills: None,
        })
    }

    fn is_tool_held(&self, server: &ServerName, tool_name: &str) -> bool {
        self.deps.drift.is_tool_held(server, tool_name)
    }

    /// Resolve `keychain:` references from `secrets`. Without this, any server
    /// that needs a secret fails closed.
    pub fn with_secret_store(mut self, secrets: Arc<dyn SecretStore>) -> Self {
        self.deps.secrets = secrets;
        self
    }

    /// Record tool call lifecycle events (`started` -> final outcome) in `history`.
    pub fn with_history_store(mut self, history: Arc<dyn HistoryStore>) -> Self {
        self.deps.history = Some(history);
        self
    }

    /// Serve installed skills from `catalog` and the content store at `root` as `load_skill`.
    pub fn with_skills(mut self, catalog: Arc<dyn SkillCatalog>, root: PathBuf) -> Self {
        self.skills = Some(Arc::new(Skills { catalog, root }));
        self
    }

    pub(crate) fn history(&self) -> Option<&Arc<dyn HistoryStore>> {
        self.deps.history.as_ref()
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.deps.session_id
    }

    pub(crate) fn project_root(&self) -> &str {
        &self.deps.project_root
    }

    /// Attach the project root recorded on each `activity_events` row.
    pub fn with_project_root(mut self, project_root: String) -> Self {
        self.deps.project_root = project_root;
        self
    }

    /// Override the startup timeout covering upstream spawn, `initialize`, and `tools/list`.
    pub fn with_startup_timeout(mut self, timeout: Duration) -> Self {
        self.deps.startup_timeout = timeout;
        self
    }

    /// Override the post-elicitation timeout for a single upstream `tools/call`.
    pub fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.deps.call_timeout = timeout;
        self
    }

    /// Send redacted upstream `stderr` lines to `sink` instead of process `stderr`.
    pub fn with_stderr_sink(mut self, sink: StderrSink) -> Self {
        self.deps.stderr_sink = sink;
        self
    }

    pub(crate) async fn current_config(&self) -> Result<Arc<Config>, McpError> {
        let config = Arc::clone(&self.config);
        tokio::task::spawn_blocking(move || config.current())
            .await
            .map_err(|err| McpError::internal_error(format!("config task failed: {err}"), None))?
            .map_err(|err| blocked("ERR_CONFIG_INVALID", err))
    }

    async fn evaluate_permission(&self, entry: &CatalogEntry) -> Result<Effect, McpError> {
        let config = self.current_config().await?;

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

    /// Approval for either protocol era. `Some` is a `2026-07-28` `input_required`
    /// reply to return to the client; `None` means approved.
    pub(crate) async fn request_approval(
        &self,
        entry: &CatalogEntry,
        request: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<Option<InputRequiredResult>, McpError> {
        let stateless = context
            .protocol_version()
            .is_some_and(|v| v >= ProtocolVersion::V_2026_07_28);
        if stateless {
            self.handle_v2026_approval(entry, request, context)
        } else {
            self.request_v2025_approval(entry, request.arguments.as_ref(), context)
                .await
                .map(|()| None)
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

pub(crate) fn blocked(code: &'static str, reason: impl std::fmt::Display) -> McpError {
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

pub(crate) fn catalog_entry_to_tool(entry: &CatalogEntry) -> Result<Tool, ServerError> {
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

impl KalariServer {
    async fn skill_instructions(&self) -> Option<String> {
        let skills = self.skills.clone()?;
        match tokio::task::spawn_blocking(move || skills.instructions()).await {
            Ok(instructions) => instructions,
            Err(err) => {
                eprintln!("kalari serve: skill task failed: {err}");
                None
            }
        }
    }
}

impl ServerHandler for KalariServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("kalari", env!("CARGO_PKG_VERSION")))
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        context.peer.set_peer_info(request.clone());
        let mut info = self.negotiate_initialize(&request)?;
        if let Some(instructions) = self.skill_instructions().await {
            info = info.with_instructions(instructions);
        }
        Ok(info)
    }

    async fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, McpError> {
        let mut info = self.get_info();
        if let Some(instructions) = self.skill_instructions().await {
            info = info.with_instructions(instructions);
        }
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            info,
        ))
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_PROTOCOL_VERSIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        self.deps.drift.set_client_peer(context.peer.clone()).await;
        let store = Arc::clone(&self.deps.store);
        let drift = self.deps.drift.clone();
        let _ =
            tokio::task::spawn_blocking(move || refresh_catalog_from_store(store.as_ref(), &drift))
                .await
                .map_err(|err| {
                    McpError::internal_error(format!("catalog refresh task failed: {err}"), None)
                })??;
        let mut tools = self.deps.drift.exposed_tools()?;
        // An unreadable skill catalog must not hide the upstream tools.
        if let Some(skills) = self.skills.clone() {
            match tokio::task::spawn_blocking(move || skills.tool()).await {
                Ok(Ok(tool)) => tools.push(tool),
                Ok(Err(err)) => eprintln!("kalari serve: cannot list skills: {}", err.message),
                Err(err) => eprintln!("kalari serve: skill task failed: {err}"),
            }
        }
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.deps.drift.set_client_peer(context.peer.clone()).await;
        // Upstream names always contain `__`, so this cannot shadow one.
        if request.name.as_ref() == LOAD_SKILL
            && let Some(skills) = self.skills.clone()
        {
            return self.load_skill(skills, &request, &context).await;
        }
        let entry = match self.deps.drift.resolve(request.name.as_ref())? {
            Some(entry) => entry,
            None => {
                let store = Arc::clone(&self.deps.store);
                let drift = self.deps.drift.clone();
                let name = request.name.to_string();
                let resolved_after_refresh = tokio::task::spawn_blocking(move || {
                    refresh_catalog_from_store(store.as_ref(), &drift)?;
                    drift.resolve(&name)
                })
                .await
                .map_err(|err| {
                    McpError::internal_error(format!("catalog refresh task failed: {err}"), None)
                })??;
                if let Some(entry) = resolved_after_refresh {
                    entry
                } else {
                    if let Some((server, tool)) = self
                        .deps
                        .drift
                        .find_held_exposed_name(request.name.as_ref())
                    {
                        return Err(blocked(
                            "TOOL_HELD_CHANGED",
                            format!(
                                "'{server}__{tool}' is held pending review due to a definition change; run 'kalari review {server}'"
                            ),
                        ));
                    }
                    let store = Arc::clone(&self.deps.store);
                    let name = request.name.to_string();
                    let held = tokio::task::spawn_blocking(move || {
                        find_held_tool_by_exposed_name(store.as_ref(), &name)
                    })
                    .await
                    .map_err(|err| {
                        McpError::internal_error(format!("held lookup task failed: {err}"), None)
                    })??;
                    if let Some((server, tool)) = held {
                        return Err(blocked(
                            "TOOL_HELD_CHANGED",
                            format!(
                                "'{server}__{tool}' is held pending review due to a definition change; run 'kalari review {server}'"
                            ),
                        ));
                    }
                    return Err(McpError::invalid_params(
                        format!("unknown tool: {}", request.name),
                        None,
                    ));
                }
            }
        };
        let entry = &entry;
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

        let raw_arg_names = extract_arg_names_json(request.arguments.as_ref());
        let (approved, decision) = match self.evaluate_permission(entry).await? {
            Effect::Allow => (false, "allow"),
            Effect::Deny => {
                record_terminal_event(
                    self.deps.history.as_ref(),
                    &self.deps.session_id,
                    &self.deps.project_root,
                    entry,
                    "deny",
                    ActivityOutcome::Blocked,
                    "ERR_TOOL_DENIED",
                )
                .await;
                return Err(blocked(
                    "ERR_TOOL_DENIED",
                    format!("'{original_name}' is denied by a permission rule"),
                ));
            }
            Effect::Ask => {
                match self.request_approval(entry, &request, &context).await {
                    Ok(Some(input_required)) => {
                        return Ok(CallToolResponse::InputRequired(input_required));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        record_terminal_event(
                            self.deps.history.as_ref(),
                            &self.deps.session_id,
                            &self.deps.project_root,
                            entry,
                            "ask",
                            ActivityOutcome::Blocked,
                            "ERR_APPROVAL_REQUIRED",
                        )
                        .await;
                        return Err(err);
                    }
                }
                // Recheck rules right after approval resolves, before spawning upstream.
                if let Err(err) = self.recheck_before_dispatch(entry, true).await {
                    record_terminal_event(
                        self.deps.history.as_ref(),
                        &self.deps.session_id,
                        &self.deps.project_root,
                        entry,
                        "ask",
                        ActivityOutcome::Blocked,
                        "ERR_TOOL_DENIED",
                    )
                    .await;
                    return Err(err);
                }
                (true, "ask")
            }
        };

        let upstream = tokio::select! {
            biased;
            _ = context.ct.cancelled() => {
                return Err(McpError::invalid_request("request cancelled", None));
            }
            res = self.pool.get_or_spawn(&entry.server_name, &self.deps) => match res {
                Ok(upstream) => upstream,
                Err(err) => {
                    if err.data.as_ref().and_then(|d| d.get("code")).and_then(|v| v.as_str())
                        == Some("ERR_SERVER_STARTUP_TIMEOUT")
                    {
                        record_terminal_event(
                            self.deps.history.as_ref(),
                            &self.deps.session_id,
                            &self.deps.project_root,
                            entry,
                            decision,
                            ActivityOutcome::Timeout,
                            "ERR_SERVER_STARTUP_TIMEOUT",
                        )
                        .await;
                    }
                    return Err(err);
                }
            },
        };
        // Starting the upstream can be slow, and the rules or tool hashes may have changed meanwhile.
        if let Err(err) = self.recheck_before_dispatch(entry, approved).await {
            record_terminal_event(
                self.deps.history.as_ref(),
                &self.deps.session_id,
                &self.deps.project_root,
                entry,
                decision,
                ActivityOutcome::Blocked,
                "ERR_TOOL_DENIED",
            )
            .await;
            return Err(err);
        }
        if self.is_tool_held(&entry.server_name, &entry.original_tool_name) {
            record_terminal_event(
                self.deps.history.as_ref(),
                &self.deps.session_id,
                &self.deps.project_root,
                entry,
                decision,
                ActivityOutcome::Blocked,
                "TOOL_HELD_CHANGED",
            )
            .await;
            return Err(blocked(
                "TOOL_HELD_CHANGED",
                format!(
                    "'{original_name}' is held pending review due to a definition change; run 'kalari review {}'",
                    entry.server_name
                ),
            ));
        }

        let mutating = entry_is_mutating(entry);
        // Record the pre-dispatch 'started' row before calling upstream; fail closed for mutating tools.
        let event_id = record_started_event(
            self.deps.history.as_ref(),
            &self.deps.session_id,
            &self.deps.project_root,
            entry,
            decision,
            raw_arg_names,
            Some(&upstream.redactor),
            mutating,
        )
        .await?;

        // Recheck rules and held status after the async audit write, immediately before dispatch.
        if let Err(err) = self.recheck_before_dispatch(entry, approved).await {
            finish_audit_event(
                self.deps.history.as_ref(),
                event_id,
                ActivityOutcome::Blocked,
                0,
                Some("ERR_TOOL_DENIED"),
            )
            .await;
            return Err(err);
        }
        if self.is_tool_held(&entry.server_name, &entry.original_tool_name) {
            finish_audit_event(
                self.deps.history.as_ref(),
                event_id,
                ActivityOutcome::Blocked,
                0,
                Some("TOOL_HELD_CHANGED"),
            )
            .await;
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
            finish_audit_event(
                self.deps.history.as_ref(),
                event_id,
                ActivityOutcome::Cancelled,
                0,
                Some("ERR_SHUTDOWN"),
            )
            .await;
            return Err(McpError::internal_error(
                "kalari serve is shutting down",
                None,
            ));
        }
        // Start the upstream call timer strictly after elicitation has resolved.
        let call_started = Instant::now();
        let call_timeout = self.deps.call_timeout;
        let call_result = tokio::select! {
            biased;
            _ = context.ct.cancelled() => {
                let latency_ms = call_started.elapsed().as_millis() as i64;
                finish_audit_event(self.deps.history.as_ref(), event_id, ActivityOutcome::Cancelled, latency_ms, Some("ERR_CANCELLED")).await;
                return Err(McpError::invalid_request("request cancelled", None));
            }
            _ = shutdown_rx.changed() => {
                let latency_ms = call_started.elapsed().as_millis() as i64;
                finish_audit_event(self.deps.history.as_ref(), event_id, ActivityOutcome::Cancelled, latency_ms, Some("ERR_SHUTDOWN")).await;
                return Err(McpError::internal_error("kalari serve is shutting down", None));
            }
            res = tokio::time::timeout(call_timeout, upstream.client.call_tool_once(upstream_params)) => res,
        };
        let latency_ms = call_started.elapsed().as_millis() as i64;

        let tool = format!(
            "upstream tool '{}__{}' failed",
            entry.server_name, entry.original_tool_name
        );
        let warn_suffix = if mutating { MUTATING_WARNING } else { "" };
        match call_result {
            Err(_elapsed) => {
                self.pool.evict_if_same(&entry.server_name, &upstream).await;
                upstream.client.cancellation_token().cancel();
                finish_audit_event(
                    self.deps.history.as_ref(),
                    event_id,
                    ActivityOutcome::Timeout,
                    latency_ms,
                    Some("ERR_CALL_TIMEOUT"),
                )
                .await;
                let suffix = match Arc::try_unwrap(upstream) {
                    Ok(mut u) => {
                        let _ = u.client.close_with_timeout(SHUTDOWN_TIMEOUT).await;
                        u.stderr.error_suffix().await
                    }
                    Err(shared) => shared.stderr.error_suffix().await,
                };
                Err(blocked(
                    "ERR_CALL_TIMEOUT",
                    format!(
                        "{tool}: timed out after {}ms{warn_suffix}{suffix}",
                        call_timeout.as_millis()
                    ),
                ))
            }
            Ok(Ok(resp)) => {
                let is_err =
                    matches!(&resp, CallToolResponse::Complete(r) if r.is_error == Some(true));
                let outcome = if is_err {
                    ActivityOutcome::Error
                } else {
                    ActivityOutcome::Ok
                };
                finish_audit_event(
                    self.deps.history.as_ref(),
                    event_id,
                    outcome,
                    latency_ms,
                    None,
                )
                .await;
                redact_tool_error(&upstream.redactor, resp)
            }
            Ok(Err(ServiceError::ResponseTooLarge { max_line_length })) => {
                self.pool.evict_if_same(&entry.server_name, &upstream).await;
                upstream.client.cancellation_token().cancel();
                if let Ok(mut u) = Arc::try_unwrap(upstream) {
                    let _ = u.client.close_with_timeout(SHUTDOWN_TIMEOUT).await;
                    u.stderr.drain().await;
                }
                finish_audit_event(
                    self.deps.history.as_ref(),
                    event_id,
                    ActivityOutcome::Error,
                    latency_ms,
                    Some("ERR_PAYLOAD_TOO_LARGE"),
                )
                .await;
                Err(blocked(
                    "ERR_PAYLOAD_TOO_LARGE",
                    format!("{tool}: response exceeded {max_line_length} byte limit{warn_suffix}"),
                ))
            }
            Ok(Err(ServiceError::McpError(mut mcp_err))) => {
                finish_audit_event(
                    self.deps.history.as_ref(),
                    event_id,
                    ActivityOutcome::Error,
                    latency_ms,
                    Some("ERR_UPSTREAM"),
                )
                .await;
                mcp_err.message = upstream
                    .redactor
                    .redact(&format!("{}{warn_suffix}", mcp_err.message))
                    .into();
                if let Some(data) = mcp_err.data.as_mut() {
                    upstream.redactor.redact_value(data);
                }
                Err(mcp_err)
            }
            Ok(Err(err @ (ServiceError::TransportClosed | ServiceError::TransportSend(_)))) => {
                // Only evict and cancel when the transport itself broke; per-request
                // decode/shape errors must not abort unrelated in-flight calls.
                self.pool.evict_if_same(&entry.server_name, &upstream).await;
                upstream.client.cancellation_token().cancel();
                finish_audit_event(
                    self.deps.history.as_ref(),
                    event_id,
                    ActivityOutcome::Error,
                    latency_ms,
                    Some("ERR_TRANSPORT"),
                )
                .await;
                let message = upstream
                    .redactor
                    .redact(&format!("{tool}: {err}{warn_suffix}"));
                let suffix = upstream.stderr.error_suffix().await;
                Err(McpError::internal_error(format!("{message}{suffix}"), None))
            }
            Ok(Err(err)) => {
                finish_audit_event(
                    self.deps.history.as_ref(),
                    event_id,
                    ActivityOutcome::Error,
                    latency_ms,
                    Some("ERR_UPSTREAM"),
                )
                .await;
                Err(McpError::internal_error(
                    upstream
                        .redactor
                        .redact(&format!("{tool}: {err}{warn_suffix}")),
                    None,
                ))
            }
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

/// Startup context for `serve_stdio_with_history`.
pub struct ServeOptions {
    pub project_root: String,
    /// Warnings emitted to stderr before serving (for example, direct server
    /// entries detected as bypassing Kalari).
    pub startup_warnings: Vec<String>,
}

/// Run `KalariServer` on process stdin/stdout with SQLite audit history and
/// project root metadata, emitting startup warnings to stderr before serving
/// (for example, detected direct server entries bypassing Kalari).
pub async fn serve_stdio_with_history(
    store: Arc<dyn CatalogStore>,
    config: Arc<dyn ConfigStore>,
    secrets: Arc<dyn SecretStore>,
    history: Arc<dyn HistoryStore>,
    options: ServeOptions,
    skills: Arc<dyn SkillCatalog>,
    skills_root: PathBuf,
) -> Result<(), ServerError> {
    for warning in &options.startup_warnings {
        eprintln!("kalari serve: warning: {warning}");
    }
    let server = KalariServer::from_store(store, config)?
        .with_skills(skills, skills_root)
        .with_secret_store(secrets)
        .with_history_store(history)
        .with_project_root(options.project_root);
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
    use kalari_core::{
        ApprovedServerRecord, ApprovedToolRecord, Result as CoreResult, ServerLaunchSpec,
        ToolDefinition, ToolReviewRecord,
    };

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

        fn get_approved_server(
            &self,
            _server: &ServerName,
        ) -> CoreResult<Option<ApprovedServerRecord>> {
            Ok(None)
        }

        fn hold_server_command_change(
            &self,
            _server: &ServerName,
            _pending_hash: &str,
            _pending_command_json: &str,
        ) -> CoreResult<()> {
            Ok(())
        }

        fn list_server_tools(&self, _server: &ServerName) -> CoreResult<Vec<ToolReviewRecord>> {
            Ok(Vec::new())
        }

        fn hold_new_tool(&self, _server: &ServerName, _def: &ToolDefinition) -> CoreResult<()> {
            Ok(())
        }

        fn hold_changed_tool(&self, _server: &ServerName, _def: &ToolDefinition) -> CoreResult<()> {
            Ok(())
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
        let tools = server.deps.drift.exposed_tools().unwrap();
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
