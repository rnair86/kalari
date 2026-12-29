//! Project-local Claude Code `.mcp.json` adapter.

use super::{
    AgentAdapter, Bypass, BypassContext, ConnectRequest, Format, RestoreRequest,
    absolute_path_string, btreemap_to_json, connect_impl, detect_bypasses_impl, is_kalari_command,
    map_strings_to_btree, restore_impl, scrub_env_map, scrub_launch_spec, scrub_server_name,
    vector_strings,
};
use jsonc_parser::cst::{CstInputValue, CstObject};
use kalari_core::ServerLaunchSpec;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub struct ClaudeCodeAdapter;

impl AgentAdapter for ClaudeCodeAdapter {
    fn name(&self) -> &'static str {
        "claude-code"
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

    fn detect_bypasses(&self, context: &BypassContext<'_>) -> Result<Vec<Bypass>, String> {
        detect_bypasses_impl(&ClaudeFormat, context)
    }
}

struct ClaudeFormat;

impl Format for ClaudeFormat {
    fn name(&self) -> &'static str {
        "claude-code"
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

    fn is_kalari_entry(&self, value: &Value) -> bool {
        is_kalari_entry(value)
    }

    fn validate_server_entry(&self, key: &str, value: &Value) -> Result<(), String> {
        let Some(entry) = value.as_object() else {
            return Err(format!("server '{key}' must be an object"));
        };
        if let Some(kind) = entry.get("type")
            && kind.as_str() != Some("stdio")
        {
            return Err(format!(
                "server '{key}' is not a local stdio server; Kalari v1 only routes local stdio servers"
            ));
        }
        if entry.contains_key("url") {
            return Err(format!(
                "server '{key}' is a remote server; Kalari v1 only routes local stdio servers"
            ));
        }
        if entry.get("command").and_then(Value::as_str).is_none() {
            return Err(format!("server '{key}' must have a string 'command'"));
        }
        let _ = vector_strings(entry.get("args"), "args", key)?;
        let _ = map_strings_to_btree(entry.get("env"), "env", key)?;
        Ok(())
    }

    fn scrub_server_entry(&self, key: &str, value: &Value) -> Value {
        let mut out = value.clone();
        let Some(entry) = out.as_object_mut() else {
            return out;
        };
        let server = scrub_server_name(key);
        let command = entry
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let args = entry
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let env = entry
            .get("env")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(name, val)| {
                        val.as_str().map(|text| (name.clone(), text.to_string()))
                    })
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let spec = ServerLaunchSpec {
            command,
            args,
            env: env.clone(),
        };
        let scrubbed = scrub_launch_spec(&server, &spec);
        if entry.contains_key("args") && scrubbed.args != spec.args {
            entry.insert(
                "args".to_string(),
                Value::Array(scrubbed.args.iter().cloned().map(Value::String).collect()),
            );
        }
        if entry.contains_key("env") {
            entry.insert("env".to_string(), btreemap_to_json(&scrubbed.env));
        }
        if let Some(headers) = entry.get("headers").and_then(Value::as_object).map(|map| {
            map.iter()
                .filter_map(|(name, val)| val.as_str().map(|text| (name.clone(), text.to_string())))
                .collect::<BTreeMap<_, _>>()
        }) {
            let cleaned = scrub_env_map(&server, &headers);
            if cleaned != headers {
                entry.insert("headers".to_string(), btreemap_to_json(&cleaned));
            }
        }
        if let Some(url) = entry.get("url").and_then(Value::as_str).map(str::to_string) {
            let url_spec = ServerLaunchSpec {
                command: String::new(),
                args: vec![url.clone()],
                env: BTreeMap::new(),
            };
            let cleaned = scrub_launch_spec(&server, &url_spec);
            if cleaned.args.first() != Some(&url)
                && let Some(new_url) = cleaned.args.first()
            {
                entry.insert("url".to_string(), Value::String(new_url.clone()));
            }
        }
        out
    }
}

pub(super) fn is_kalari_entry(value: &Value) -> bool {
    let Some(entry) = value.as_object() else {
        return false;
    };
    let Some(command) = entry.get("command").and_then(Value::as_str) else {
        return false;
    };
    let args: Vec<String> = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    is_kalari_command(command, &args)
}
