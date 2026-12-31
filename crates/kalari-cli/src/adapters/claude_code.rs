//! Project-local Claude Code `.mcp.json` adapter.

use super::{
    AgentAdapter, BypassContext, BypassReport, CLAUDE_CODE_AGENT, ConnectRequest, Format,
    RestoreRequest, ScrubbedServer, absolute_path_string, btreemap_to_json, connect_impl,
    detect_bypasses_impl, map_strings_to_btree, restore_impl, scrub_env_map, scrub_launch_spec,
    scrub_server_name, vector_strings,
};
use jsonc_parser::cst::{CstInputValue, CstObject};
use kalari_core::ServerLaunchSpec;
use serde_json::{Map, Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub struct ClaudeCodeAdapter;

impl AgentAdapter for ClaudeCodeAdapter {
    fn name(&self) -> &'static str {
        CLAUDE_CODE_AGENT
    }

    fn connect(
        &self,
        request: &ConnectRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String> {
        connect_impl(&ClaudeFormat, request, input, output)
    }

    fn disconnect_restore(
        &self,
        request: &RestoreRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String> {
        restore_impl(&ClaudeFormat, request, input, output)
    }

    fn detect_bypasses(&self, context: &BypassContext<'_>) -> Result<BypassReport, String> {
        detect_bypasses_impl(&ClaudeFormat, context)
    }
}

pub(super) struct ClaudeFormat;

impl Format for ClaudeFormat {
    fn name(&self) -> &'static str {
        CLAUDE_CODE_AGENT
    }

    fn target_path(&self, project_root: &Path) -> PathBuf {
        project_root.join(".mcp.json")
    }

    fn project_configs(&self, project_root: &Path) -> Vec<PathBuf> {
        vec![project_root.join(".mcp.json")]
    }

    fn global_configs(&self, context: &BypassContext<'_>) -> Vec<PathBuf> {
        context
            .home
            .map(|home| vec![home.join(".claude.json")])
            .unwrap_or_default()
    }

    fn servers_section(&self) -> &'static str {
        "mcpServers"
    }

    /// `claude mcp add` writes to `projects.<path>.mcpServers` by default.
    fn per_project_servers<'a>(&self, config: &'a Value) -> Vec<(String, &'a Map<String, Value>)> {
        config
            .get("projects")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(project, settings)| {
                let servers = settings.get("mcpServers")?.as_object()?;
                Some((format!("projects['{project}'].mcpServers"), servers))
            })
            .collect()
    }

    fn arguments_field(&self) -> &'static str {
        "args"
    }

    fn servers_cst(&self, root_obj: &CstObject, create: bool) -> Result<Option<CstObject>, String> {
        match root_obj.get("mcpServers") {
            Some(prop) => prop
                .object_value()
                .map(Some)
                .ok_or_else(|| "'mcpServers' must be an object".to_string()),
            None if create => root_obj
                .append("mcpServers", CstInputValue::Object(Vec::new()))
                .object_value()
                .map(Some)
                .ok_or_else(|| "cannot create 'mcpServers'".to_string()),
            None => Ok(None),
        }
    }

    fn kalari_entry(&self, exe: &Path, project_root: &Path, db_path: &Path) -> Value {
        json!({
            "type": "stdio",
            "command": exe.to_string_lossy(),
            "args": [
                "serve",
                "--project",
                project_root.to_string_lossy(),
                "--db",
                absolute_path_string(db_path)
            ]
        })
    }

    fn kalari_command(&self, value: &Value) -> Option<(String, Vec<String>)> {
        let entry = value.as_object()?;
        let command = entry.get("command")?.as_str()?.to_string();
        let args = match entry.get("args") {
            Some(value) => value
                .as_array()?
                .iter()
                .map(|arg| arg.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?,
            None => Vec::new(),
        };
        Some((command, args))
    }

    fn has_standard_kalari_shape(&self, value: &Value) -> bool {
        let Some(entry) = value.as_object() else {
            return false;
        };
        entry
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "command" | "args"))
            && entry
                .get("type")
                .is_none_or(|kind| kind.as_str() == Some("stdio"))
            && entry.get("command").is_some_and(Value::is_string)
            && entry.get("args").is_some_and(Value::is_array)
    }

    fn scrub_server_entry(&self, key: &str, value: &Value) -> Result<ScrubbedServer, String> {
        let Some(raw_entry) = value.as_object() else {
            return Err(format!("server '{key}' must be an object"));
        };
        if let Some(kind) = raw_entry.get("type")
            && kind.as_str() != Some("stdio")
        {
            return Err(format!(
                "server '{key}' is not a local stdio server; Kalari v1 only routes local stdio servers"
            ));
        }
        if raw_entry.contains_key("url") {
            return Err(format!(
                "server '{key}' is a remote server; Kalari v1 only routes local stdio servers"
            ));
        }
        let Some(command) = raw_entry.get("command").and_then(Value::as_str) else {
            return Err(format!("server '{key}' must have a string 'command'"));
        };
        let args = vector_strings(raw_entry.get("args"), "args", key)?;
        let env = map_strings_to_btree(raw_entry.get("env"), "env", key)?;
        let headers = map_strings_to_btree(raw_entry.get("headers"), "headers", key)?;

        let mut out = value.clone();
        let entry = out
            .as_object_mut()
            .ok_or_else(|| format!("server '{key}' must be an object"))?;
        let server = scrub_server_name(key);
        let spec = ServerLaunchSpec {
            command: command.to_string(),
            args,
            env: env.clone(),
        };
        let (scrubbed, mut secrets) = scrub_launch_spec(&server, &spec);
        if raw_entry.contains_key("args") && scrubbed.args != spec.args {
            entry.insert(
                "args".to_string(),
                Value::Array(scrubbed.args.iter().cloned().map(Value::String).collect()),
            );
        }
        if raw_entry.contains_key("env") {
            entry.insert("env".to_string(), btreemap_to_json(&scrubbed.env));
        }
        if raw_entry.contains_key("headers") {
            let (cleaned, header_secrets) = scrub_env_map(&server, &headers);
            secrets.extend(header_secrets);
            if cleaned != headers {
                entry.insert("headers".to_string(), btreemap_to_json(&cleaned));
            }
        }
        Ok(ScrubbedServer {
            value: out,
            secrets,
        })
    }
}
