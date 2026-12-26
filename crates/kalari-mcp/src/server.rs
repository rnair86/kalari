//! Dual-version Passthrough MCP server (`rmcp 3.17+`) with SQLite-backed
//! `tools/list` and lazy upstream stdio spawning on first `tools/call`.

use crate::SUPPORTED_PROTOCOL_VERSIONS;
use crate::launcher::{build_tokio_command, resolve_launch_command};
use crate::naming::{CatalogEntry, NamingError, ToolCatalog};
use kalari_core::{Database, KalariError, ServerName};
use rmcp::{
    ErrorData as McpError, RoleClient, RoleServer, ServerHandler, ServiceError, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, Implementation, JsonObject, ListToolsResult,
        PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::{RequestContext, RunningService},
    transport::{TokioChildProcess, io::stdio},
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
}

type UpstreamClient = RunningService<RoleClient, ()>;
type ClientSlot = Arc<Mutex<Option<Arc<UpstreamClient>>>>;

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
        db_path: &Path,
    ) -> Result<Arc<UpstreamClient>, McpError> {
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
            if !existing.is_closed() && !existing.is_transport_closed() {
                return Ok(Arc::clone(existing));
            }
            existing.cancellation_token().cancel();
            *slot_guard = None;
        }

        let db_path = db_path.to_path_buf();
        let server_name = server.clone();
        let spec = tokio::task::spawn_blocking(move || {
            let db = Database::open(&db_path)?;
            db.get_approved_server_command(&server_name)
        })
        .await
        .map_err(|err| McpError::internal_error(format!("db task failed: {err}"), None))?
        .map_err(|err| McpError::internal_error(format!("db lookup failed: {err}"), None))?
        .ok_or_else(|| {
            McpError::invalid_params(format!("server '{server}' is not approved"), None)
        })?;

        let resolved = resolve_launch_command(&spec).map_err(|err| {
            McpError::internal_error(format!("failed to resolve launcher: {err}"), None)
        })?;
        let cmd = build_tokio_command(&resolved, &spec.env);
        let child = TokioChildProcess::new(cmd).map_err(|err| {
            McpError::internal_error(format!("failed to spawn upstream '{server}': {err}"), None)
        })?;
        let running = tokio::select! {
            res = ().serve(child) => res.map_err(|err| {
                McpError::internal_error(
                    format!("failed to initialize upstream '{server}': {err}"),
                    None,
                )
            })?,
            _ = shutdown_rx.changed() => {
                return Err(McpError::internal_error("kalari serve is shutting down", None));
            }
        };
        let client = Arc::new(running);
        *slot_guard = Some(Arc::clone(&client));
        Ok(client)
    }

    async fn evict_if_same(&self, server: &ServerName, client: &Arc<UpstreamClient>) {
        let slot = {
            let guard = self.clients.lock().await;
            guard.get(server).cloned()
        };
        if let Some(slot) = slot {
            let mut slot_guard = slot.lock().await;
            if slot_guard
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, client))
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
                    client.cancellation_token().cancel();
                    if let Ok(mut running) = Arc::try_unwrap(client) {
                        let _ = running.close_with_timeout(SHUTDOWN_TIMEOUT).await;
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

/// Per-session Passthrough MCP server backed by SQLite `approved_tools`.
#[derive(Clone)]
pub struct KalariServer {
    db_path: PathBuf,
    catalog: Arc<ToolCatalog>,
    exposed_tools: Arc<Vec<Tool>>,
    pool: Arc<UpstreamPool>,
}

impl KalariServer {
    /// Load approved tools from `db_path` without spawning any upstream processes.
    pub fn from_db_path(db_path: PathBuf) -> Result<Self, ServerError> {
        let db = Database::open(&db_path)?;
        let records = db.list_approved_tools()?;
        let catalog = ToolCatalog::from_approved_tools(records)?;
        let exposed_tools = catalog
            .entries()
            .iter()
            .map(catalog_entry_to_tool)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            db_path,
            catalog: Arc::new(catalog),
            exposed_tools: Arc::new(exposed_tools),
            pool: Arc::new(UpstreamPool::default()),
        })
    }
    /// Shut down all lazily spawned upstream child processes cleanly.
    pub async fn shutdown(&self) {
        self.pool.shutdown_all().await;
    }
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
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(
            (*self.exposed_tools).clone(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let entry = self.catalog.resolve(request.name.as_ref()).ok_or_else(|| {
            McpError::invalid_params(format!("unknown tool: {}", request.name), None)
        })?;

        let client = self
            .pool
            .get_or_spawn(&entry.server_name, &self.db_path)
            .await?;

        let mut upstream_params = CallToolRequestParams::new(entry.original_tool_name.clone());
        if let Some(args) = request.arguments {
            upstream_params = upstream_params.with_arguments(args);
        }

        let mut shutdown_rx = self.pool.subscribe_shutdown();
        let call_result = tokio::select! {
            res = client.call_tool_once(upstream_params) => res,
            _ = shutdown_rx.changed() => {
                return Err(McpError::internal_error("kalari serve is shutting down", None));
            }
        };

        match call_result {
            Ok(resp) => Ok(resp),
            Err(ServiceError::McpError(mcp_err)) => Err(mcp_err),
            Err(err @ (ServiceError::TransportClosed | ServiceError::TransportSend(_))) => {
                // Only evict and cancel when the transport itself broke; per-request
                // decode/shape errors must not abort unrelated in-flight calls.
                self.pool.evict_if_same(&entry.server_name, &client).await;
                client.cancellation_token().cancel();
                Err(McpError::internal_error(
                    format!(
                        "upstream tool '{}__{}' failed: {err}",
                        entry.server_name, entry.original_tool_name
                    ),
                    None,
                ))
            }
            Err(err) => Err(McpError::internal_error(
                format!(
                    "upstream tool '{}__{}' failed: {err}",
                    entry.server_name, entry.original_tool_name
                ),
                None,
            )),
        }
    }
}

/// Run `KalariServer` on process stdin/stdout until the client closes EOF,
/// then tear down all pooled upstream child processes.
pub async fn serve_stdio(db_path: PathBuf) -> Result<(), ServerError> {
    let server = KalariServer::from_db_path(db_path)?;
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
    use tempfile::TempDir;

    #[test]
    fn from_db_path_rejects_corrupt_tool_schema_or_annotations_json() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("bad_schema.db");
        let db = Database::open(&db_path).unwrap();
        db.connection()
            .execute(
                "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
                 VALUES ('srv', 'h1', '{\"command\":\"srv\"}', 'approved', 100)",
                [],
            )
            .unwrap();
        db.connection()
            .execute(
                "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, status, approved_at)
                 VALUES ('srv', 'broken', 't1', 'desc', '{not-json', 'approved', 100)",
                [],
            )
            .unwrap();
        drop(db);

        let err = KalariServer::from_db_path(db_path).err().unwrap();
        assert!(matches!(
            err,
            ServerError::InvalidToolMetadata {
                field: "schema_json",
                ..
            }
        ));

        let db_path2 = dir.path().join("bad_ann.db");
        let db2 = Database::open(&db_path2).unwrap();
        db2.connection()
            .execute(
                "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
                 VALUES ('srv', 'h1', '{\"command\":\"srv\"}', 'approved', 100)",
                [],
            )
            .unwrap();
        db2.connection()
            .execute(
                "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
                 VALUES ('srv', 'broken', 't1', 'desc', '{\"type\":\"object\"}', 'not-json', 'approved', 100)",
                [],
            )
            .unwrap();
        drop(db2);

        let err2 = KalariServer::from_db_path(db_path2).err().unwrap();
        assert!(matches!(
            err2,
            ServerError::InvalidToolMetadata {
                field: "annotations_json",
                ..
            }
        ));
    }
}
