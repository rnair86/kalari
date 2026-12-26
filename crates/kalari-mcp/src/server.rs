//! Dual-version Passthrough MCP server (`rmcp 3.17+`) with SQLite-backed
//! `tools/list` and lazy upstream stdio spawning on first `tools/call`.

use crate::SUPPORTED_PROTOCOL_VERSIONS;
use crate::launcher::{build_tokio_command, resolve_launch_command};
use crate::naming::{CatalogEntry, NamingError, ToolCatalog};
use kalari_core::{Database, KalariError, ServerName};
use rmcp::{
    ErrorData as McpError, RoleClient, RoleServer, ServerHandler, ServiceExt,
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
use thiserror::Error;
use tokio::sync::{Mutex, OnceCell};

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

#[derive(Default)]
struct UpstreamPool {
    clients: Mutex<HashMap<ServerName, Arc<OnceCell<Arc<UpstreamClient>>>>>,
}

impl UpstreamPool {
    async fn get_or_spawn(
        &self,
        server: &ServerName,
        db_path: &Path,
    ) -> Result<Arc<UpstreamClient>, McpError> {
        let cell = {
            let mut guard = self.clients.lock().await;
            guard
                .entry(server.clone())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };

        cell.get_or_try_init(|| async {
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
                McpError::internal_error(
                    format!("failed to spawn upstream '{server}': {err}"),
                    None,
                )
            })?;
            let running = ().serve(child).await.map_err(|err| {
                McpError::internal_error(
                    format!("failed to initialize upstream '{server}': {err}"),
                    None,
                )
            })?;
            Ok(Arc::new(running))
        })
        .await
        .map(Arc::clone)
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

        client.call_tool_once(upstream_params).await.map_err(|err| {
            McpError::internal_error(
                format!(
                    "upstream tool '{}__{}' failed: {err}",
                    entry.server_name, entry.original_tool_name
                ),
                None,
            )
        })
    }
}

/// Run `KalariServer` on process stdin/stdout until the client closes EOF.
pub async fn serve_stdio(db_path: PathBuf) -> Result<(), ServerError> {
    let server = KalariServer::from_db_path(db_path)?;
    let running = server
        .serve(stdio())
        .await
        .map_err(|err| ServerError::Transport(err.to_string()))?;
    running
        .waiting()
        .await
        .map_err(|err| ServerError::Transport(err.to_string()))?;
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
