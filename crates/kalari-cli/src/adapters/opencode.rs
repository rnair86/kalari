//! Project-local OpenCode (`opencode.json` / `.opencode/opencode.jsonc`) adapter.

use super::{
    AgentAdapter, Bypass, BypassContext, ConnectRequest, Format, OPENCODE_AGENT, RestoreRequest,
    ScrubbedServer, absolute_path_string, btreemap_to_json, connect_impl, detect_bypasses_impl,
    is_kalari_command, map_strings_to_btree, restore_impl, scrub_launch_spec, scrub_server_name,
};
use jsonc_parser::cst::{CstInputValue, CstObject};
use kalari_core::ServerLaunchSpec;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub struct OpenCodeAdapter;

impl AgentAdapter for OpenCodeAdapter {
    fn name(&self) -> &'static str {
        OPENCODE_AGENT
    }

    fn connect(
        &self,
        request: &ConnectRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String> {
        connect_impl(&OpenCodeFormat, request, input, output)
    }

    fn disconnect_restore(
        &self,
        request: &RestoreRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String> {
        restore_impl(&OpenCodeFormat, request, input, output)
    }

    fn detect_bypasses(&self, context: &BypassContext<'_>) -> Result<Vec<Bypass>, String> {
        detect_bypasses_impl(&OpenCodeFormat, context)
    }
}

struct OpenCodeFormat;

impl Format for OpenCodeFormat {
    fn name(&self) -> &'static str {
        OPENCODE_AGENT
    }

    fn target_path(&self, project_root: &Path) -> PathBuf {
        // `.opencode/` overrides a direct project config in OpenCode.
        let ordered = [
            project_root.join(".opencode").join("opencode.jsonc"),
            project_root.join(".opencode").join("opencode.json"),
            project_root.join("opencode.jsonc"),
            project_root.join("opencode.json"),
        ];
        ordered
            .into_iter()
            .find(|path| path.is_file())
            .unwrap_or_else(|| project_root.join("opencode.json"))
    }

    fn project_configs(&self, project_root: &Path) -> Vec<PathBuf> {
        vec![
            project_root.join("opencode.json"),
            project_root.join("opencode.jsonc"),
            project_root.join(".opencode").join("opencode.json"),
            project_root.join(".opencode").join("opencode.jsonc"),
        ]
    }

    fn global_configs(&self, context: &BypassContext<'_>) -> Vec<PathBuf> {
        let dir = context.opencode_config_dir.map(PathBuf::from).or_else(|| {
            context
                .home
                .map(|home| home.join(".config").join("opencode"))
        });
        match dir {
            Some(dir) => vec![dir.join("opencode.json"), dir.join("opencode.jsonc")],
            None => Vec::new(),
        }
    }

    fn servers_cst(&self, root_obj: &CstObject, create: bool) -> Result<Option<CstObject>, String> {
        let mcp = match root_obj.get("mcp") {
            Some(prop) => prop
                .object_value()
                .ok_or_else(|| "'mcp' must be an object".to_string())?,
            None if create => root_obj
                .append("mcp", CstInputValue::Object(Vec::new()))
                .object_value()
                .ok_or_else(|| "cannot create 'mcp'".to_string())?,
            None => return Ok(None),
        };
        match mcp.get("servers") {
            Some(prop) => prop
                .object_value()
                .map(Some)
                .ok_or_else(|| "'mcp.servers' must be an object".to_string()),
            None if create => mcp
                .append("servers", CstInputValue::Object(Vec::new()))
                .object_value()
                .map(Some)
                .ok_or_else(|| "cannot create 'mcp.servers'".to_string()),
            None => Ok(None),
        }
    }

    fn kalari_entry(&self, exe: &Path, project_root: &Path, db_path: &Path) -> Value {
        json!({
            "type": "local",
            "command": [
                exe.to_string_lossy(),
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
        if entry.get("type").and_then(Value::as_str) != Some("local") {
            return Err(format!(
                "server '{key}' is not a local OpenCode server; Kalari v1 only routes local stdio servers"
            ));
        }
        let command = entry.get("command").and_then(Value::as_array);
        if command.is_none_or(|parts| {
            parts.is_empty() || parts.iter().any(|part| part.as_str().is_none())
        }) {
            return Err(format!(
                "server '{key}': 'command' must be a non-empty list of strings"
            ));
        }
        let _ = map_strings_to_btree(entry.get("environment"), "environment", key)?;
        Ok(())
    }

    fn scrub_server_entry(&self, key: &str, value: &Value) -> ScrubbedServer {
        let mut out = value.clone();
        let mut secrets = Vec::new();
        if let Some(entry) = out.as_object_mut() {
            let server = scrub_server_name(key);
            let parts: Vec<String> = entry
                .get("command")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut parts = parts.into_iter();
            let command = parts.next().unwrap_or_default();
            let args: Vec<String> = parts.collect();
            let env = entry
                .get("environment")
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
            let (scrubbed, spec_secrets) = scrub_launch_spec(&server, &spec);
            secrets.extend(spec_secrets);
            let original_parts = [spec.command.clone()]
                .into_iter()
                .chain(spec.args.iter().cloned())
                .collect::<Vec<_>>();
            let mut new_parts = vec![scrubbed.command];
            new_parts.extend(scrubbed.args);
            if entry.contains_key("command") && new_parts != original_parts {
                entry.insert(
                    "command".to_string(),
                    Value::Array(new_parts.into_iter().map(Value::String).collect()),
                );
            }
            if entry.contains_key("environment") {
                entry.insert("environment".to_string(), btreemap_to_json(&scrubbed.env));
            }
        }
        ScrubbedServer {
            value: out,
            secrets,
        }
    }
}

pub(super) fn is_kalari_entry(value: &Value) -> bool {
    let Some(entry) = value.as_object() else {
        return false;
    };
    let Some(parts) = entry.get("command").and_then(Value::as_array) else {
        return false;
    };
    let mut parts = parts.iter().filter_map(Value::as_str);
    let Some(command) = parts.next() else {
        return false;
    };
    let args: Vec<String> = parts.map(str::to_string).collect();
    is_kalari_command(command, &args)
}
