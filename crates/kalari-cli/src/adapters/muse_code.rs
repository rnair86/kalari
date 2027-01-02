//! Project-local Muse Code `.mcp.json` adapter.
//!
//! Muse reads the same project `mcpServers` file shape as Claude Code,
//! including the `"type": "stdio"` entry form (verified against Muse
//! 1.5.5), so every shape method delegates to `ClaudeFormat` and shared
//! ownership between the two clients works by construction. The only
//! Muse-specific surface is the read-only user-settings inventory at
//! `$XDG_CONFIG_HOME/muse/settings.json` (or `~/.config/muse/settings.json`),
//! which Kalari never writes: there is no global fallback.

use super::{
    AgentAdapter, BypassContext, BypassReport, ConnectRequest, Format, MUSE_CODE_AGENT,
    RestoreRequest, ScrubbedServer, claude_code::ClaudeFormat, connect_impl, detect_bypasses_impl,
    restore_impl,
};
use serde_json::Value;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub struct MuseCodeAdapter;

impl AgentAdapter for MuseCodeAdapter {
    fn name(&self) -> &'static str {
        MUSE_CODE_AGENT
    }

    fn connect(
        &self,
        request: &ConnectRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String> {
        connect_impl(&MuseCodeFormat, request, input, output)
    }

    fn disconnect_restore(
        &self,
        request: &RestoreRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String> {
        restore_impl(&MuseCodeFormat, request, input, output)
    }

    fn detect_bypasses(&self, context: &BypassContext<'_>) -> Result<BypassReport, String> {
        detect_bypasses_impl(&MuseCodeFormat, context)
    }
}

pub(super) struct MuseCodeFormat;

impl Format for MuseCodeFormat {
    fn name(&self) -> &'static str {
        MUSE_CODE_AGENT
    }

    fn target_path(&self, project_root: &Path) -> PathBuf {
        ClaudeFormat.target_path(project_root)
    }

    fn project_configs(&self, project_root: &Path) -> Vec<PathBuf> {
        ClaudeFormat.project_configs(project_root)
    }

    fn global_configs(&self, context: &BypassContext<'_>) -> Vec<PathBuf> {
        // Read-only inventory of Muse user settings; connect never writes
        // here, so a project conflict can never fall back to a global entry.
        // Muse user settings use one flat `mcpServers` section (observed in
        // `muse mcp add` output, Muse 1.5.5); there is no per-project table
        // to audit, so `per_project_servers` keeps its empty default.
        let dir = context
            .muse_config_dir
            .map(PathBuf::from)
            .or_else(|| super::muse_config_dir(None, context.home));
        match dir {
            Some(dir) => vec![dir.join("settings.json")],
            None => Vec::new(),
        }
    }

    fn connect_note(&self) -> Option<&'static str> {
        // Muse loads project `.mcp.json` only in trusted workspaces, and
        // trust is granted interactively in Muse itself. Kalari cannot
        // verify or grant it, so it reports unknown instead of implying
        // the catalog is already visible.
        Some(
            "Muse trust: unknown \u{2014} Muse reads this project's .mcp.json only in a trusted workspace; trust the folder in Muse (Kalari never grants trust).",
        )
    }

    fn servers_section(&self) -> &'static str {
        ClaudeFormat.servers_section()
    }

    fn arguments_field(&self) -> &'static str {
        ClaudeFormat.arguments_field()
    }

    fn kalari_entry(&self, exe: &Path, project_root: &Path, db_path: &Path) -> Value {
        ClaudeFormat.kalari_entry(exe, project_root, db_path)
    }

    fn kalari_command(&self, value: &Value) -> Option<(String, Vec<String>)> {
        ClaudeFormat.kalari_command(value)
    }

    fn has_standard_kalari_shape(&self, value: &Value) -> bool {
        ClaudeFormat.has_standard_kalari_shape(value)
    }

    fn scrub_server_entry(&self, key: &str, value: &Value) -> Result<ScrubbedServer, String> {
        ClaudeFormat.scrub_server_entry(key, value)
    }
}
