//! Project-local agent config adapters for Claude Code, Muse Code and OpenCode.
//!
//! Keeps the authoritative managed state in `managed-configs.json` beside
//! `kalari.db`, guarded by `kalari.lock` and atomic replacement.

pub mod claude_code;
mod document;
mod edit;
mod inventory;
pub mod muse_code;
pub mod opencode;
mod rebind;
mod restore;
pub(crate) mod safe_fs;
mod scrub;
mod sidecar;

use crate::cmd_review::escape_control_chars;
use document::{ConfigDocument, DocumentFormat};
use edit::{connect_impl, restore_previous_target};
use kalari_core::{SecretRef, SecretStore};
use restore::restore_impl;
use scrub::{
    btreemap_to_json, map_strings_to_btree, scrub_env_map, scrub_launch_spec, scrub_server_name,
    vector_strings,
};
use serde_json::{Map, Value};
use sidecar::read_sidecar;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub use claude_code::ClaudeCodeAdapter;
pub use edit::{
    ApplyFault, EditPlan, FieldChange, apply_plan, apply_plan_with_fault, plan_edit, preview_plan,
};
pub use inventory::{Backup, ManagedTarget, RouteInventory, TargetStatus, inspect_routes};
pub use muse_code::MuseCodeAdapter;
pub use opencode::OpenCodeAdapter;
pub(crate) use rebind::plan_rebind;
pub use rebind::{DatabaseEdit, Rebind, TargetPatch};
pub use restore::disconnect_restore_with_fault;
pub use sidecar::{
    EditMode, ManagedConfig, PENDING_SIDECAR_FILE, SIDECAR_FILE, pending_sidecar_path, sidecar_path,
};
pub(crate) use sidecar::{backup_path_for, parse_sidecar};

/// Server key Kalari inserts into project-local agent configs.
pub const KALARI_SERVER_KEY: &str = "kalari";

pub const CLAUDE_CODE_AGENT: &str = "claude-code";
pub const MUSE_CODE_AGENT: &str = "muse-code";
pub const OPENCODE_AGENT: &str = "opencode";
const ADAPTER_NAMES: [&str; 3] = [CLAUDE_CODE_AGENT, MUSE_CODE_AGENT, OPENCODE_AGENT];

/// Connection request shared by all adapters.
pub struct ConnectRequest<'a> {
    pub project_root: &'a Path,
    pub state_dir: &'a Path,
    pub db_path: &'a Path,
    pub exe: &'a Path,
    pub store: &'a dyn SecretStore,
    pub assume_yes: bool,
}

/// Disconnect/restore request shared by all adapters.
pub struct RestoreRequest<'a> {
    pub project_root: &'a Path,
    pub state_dir: &'a Path,
    pub store: &'a dyn SecretStore,
}

/// Paths and inputs used for read-only bypass checks.
pub struct BypassContext<'a> {
    pub project_root: &'a Path,
    pub state_dir: &'a Path,
    pub home: Option<&'a Path>,
    pub opencode_config_dir: Option<&'a Path>,
    /// Muse config directory holding `settings.json` (read-only inventory).
    pub muse_config_dir: Option<&'a Path>,
    /// Database path used to verify unmanaged `kalari` entries.
    pub db_path: Option<&'a Path>,
    /// Trusted Kalari executable override for unmanaged entry verification
    /// (defaults to the current process executable).
    pub exe: Option<&'a Path>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BypassScope {
    Project,
    Global,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bypass {
    pub agent: &'static str,
    pub scope: BypassScope,
    pub path: PathBuf,
    pub server_key: String,
}

#[derive(Debug, Default)]
pub struct BypassReport {
    pub bypasses: Vec<Bypass>,
    pub errors: Vec<String>,
    /// Kalari entries for this project that start a different database.
    pub database_mismatches: Vec<String>,
}

impl Bypass {
    pub fn describe(&self) -> String {
        let scope = match self.scope {
            BypassScope::Project => "project",
            BypassScope::Global => "global",
        };
        format!(
            "bypassing direct MCP server '{}' in {} {} config '{}'",
            escape_control_chars(&self.server_key),
            self.agent,
            scope,
            escape_control_chars(&self.path.display().to_string())
        )
    }
}

/// Project-local agent adapter.
pub trait AgentAdapter {
    fn name(&self) -> &'static str;

    fn connect(
        &self,
        request: &ConnectRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String>;

    fn disconnect_restore(
        &self,
        request: &RestoreRequest<'_>,
        input: &mut dyn BufRead,
        output: &mut dyn Write,
    ) -> Result<(), String>;

    fn detect_bypasses(&self, context: &BypassContext<'_>) -> Result<BypassReport, String>;
}

/// Format-specific hooks used by the shared connect/restore/audit flows.
pub(super) trait Format: Sync {
    fn name(&self) -> &'static str;
    fn document_format(&self) -> DocumentFormat {
        DocumentFormat::Jsonc
    }
    fn target_path(&self, project_root: &Path) -> PathBuf;
    fn project_configs(&self, project_root: &Path) -> Vec<PathBuf>;
    fn global_configs(&self, context: &BypassContext<'_>) -> Vec<PathBuf>;
    /// Location of the server list, as property names separated by dots. Used
    /// in reports and to find an entry, so no name may contain a dot.
    fn servers_section(&self) -> &'static str;
    /// Further server lists in a parsed config that apply to one project each,
    /// as `(location, servers)`.
    fn per_project_servers<'a>(&self, _config: &'a Value) -> Vec<(String, &'a Map<String, Value>)> {
        Vec::new()
    }
    /// Field of a server entry holding the launch arguments.
    fn arguments_field(&self) -> &'static str;
    /// One-line caution shown before `connect` applies and in `doctor`,
    /// for client gates Kalari cannot verify (e.g. Muse workspace trust).
    /// Reporting only: never blocks or alters the edit.
    fn connect_note(&self) -> Option<&'static str> {
        None
    }
    fn kalari_entry(&self, exe: &Path, project_root: &Path, db_path: &Path) -> Value;
    /// Extract `(command, args)` from a Kalari-shaped entry, if present.
    fn kalari_command(&self, value: &Value) -> Option<(String, Vec<String>)>;
    /// Whether the entry contains only the fields `connect` writes for a
    /// Kalari entry (no remote URL, environment overrides, or extra settings).
    fn has_standard_kalari_shape(&self, value: &Value) -> bool;
    fn scrub_server_entry(&self, key: &str, value: &Value) -> Result<ScrubbedServer, String>;
}

pub(super) struct ScrubbedServer {
    pub value: Value,
    pub secrets: Vec<(SecretRef, String)>,
}

fn new_adapter(name: &str) -> Option<Box<dyn AgentAdapter>> {
    match name {
        CLAUDE_CODE_AGENT => Some(Box::new(ClaudeCodeAdapter)),
        MUSE_CODE_AGENT => Some(Box::new(MuseCodeAdapter)),
        OPENCODE_AGENT => Some(Box::new(OpenCodeAdapter)),
        _ => None,
    }
}

fn format_for(name: &str) -> Option<&'static dyn Format> {
    match name {
        CLAUDE_CODE_AGENT => Some(&claude_code::ClaudeFormat),
        MUSE_CODE_AGENT => Some(&muse_code::MuseCodeFormat),
        OPENCODE_AGENT => Some(&opencode::OpenCodeFormat),
        _ => None,
    }
}

fn require_format(name: &str) -> Result<&'static dyn Format, String> {
    format_for(name).ok_or_else(|| "this release does not support the agent".to_string())
}

pub(crate) fn connect_note_for(agent: &str) -> Option<&'static str> {
    format_for(agent).and_then(|format| format.connect_note())
}

/// All registered agent names, in stable audit order.
pub(crate) fn agent_names() -> &'static [&'static str] {
    &ADAPTER_NAMES
}

/// Whether `agent` currently consumes a managed record for this project.
/// Consumer-only (D-031): a released original owner no longer counts,
/// while legacy records without a consumer list still resolve to the owner.
pub(crate) fn agent_connected_for(agent: &str, project_root: &Path, state_dir: &Path) -> bool {
    read_sidecar(state_dir).is_ok_and(|sidecar| {
        !record_indices_for_consumer(
            &sidecar.entries,
            agent,
            project_root,
            &project_root.to_string_lossy(),
        )
        .is_empty()
    })
}

/// The record covering `path` for `format`, if any: same physical target
/// and a validated section matching the format. Shared by the bypass audit
/// and migration inventory so sibling formats (Claude Code and Muse Code
/// on `.mcp.json`) agree on who owns a shared entry.
pub(super) fn record_covering<'a>(
    records: &'a [ManagedConfig],
    format: &dyn Format,
    path: &Path,
) -> Option<&'a ManagedConfig> {
    records.iter().find(|record| {
        inventory::same_location(Path::new(&record.target_path), path)
            && (record_matches_agent(record, format.name())
                || validate_managed_record(record)
                    .is_ok_and(|validation| validation.section == format.servers_section()))
    })
}

pub(super) fn unknown_agent_error(name: &str) -> String {
    let expected = ADAPTER_NAMES
        .iter()
        .map(|agent| format!("'{agent}'"))
        .collect::<Vec<_>>()
        .join(" or ");
    format!("unknown agent '{name}'; expected {expected}")
}

/// Look up an adapter by the CLI name (`claude-code`, `muse-code` or `opencode`).
pub fn adapter_for(name: &str) -> Result<Box<dyn AgentAdapter>, String> {
    new_adapter(name).ok_or_else(|| unknown_agent_error(name))
}

/// Disconnect a registered adapter, or release an unregistered consumer that
/// is explicitly listed on a validated shared ownership record.
pub(crate) fn disconnect_agent(
    agent: &str,
    request: &RestoreRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    match new_adapter(agent) {
        Some(adapter) => adapter.disconnect_restore(request, input, output),
        None => restore::disconnect_unregistered_consumer(agent, request, input, output),
    }
}

/// All adapters in stable order for read-only audits.
pub fn all_adapters() -> Vec<Box<dyn AgentAdapter>> {
    ADAPTER_NAMES
        .iter()
        .filter_map(|name| new_adapter(name))
        .collect()
}

pub fn state_dir_for(db_path: &Path) -> &Path {
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Locate the user's home directory from the environment.
pub fn home_dir_from_env() -> Option<PathBuf> {
    ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Resolve Muse's config directory from an `XDG_CONFIG_HOME` value and the
/// user's home. A nonempty absolute override wins; a nonempty relative
/// override is resolved against the actual home (never the process working
/// directory, which differs per launch on Windows). Relative overrides that
/// cannot be anchored safely (`..`, rooted, or drive-relative forms) and
/// empty or absent values fall back to `<home>/.config/muse` when home is
/// known (otherwise `None`) — deviating from the override rather than
/// auditing a path outside the intended config root, at the cost of
/// possibly missing Muse's own resolution there.
pub fn muse_config_dir(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home
        && !xdg.is_empty()
    {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path.join("muse"));
        }
        // Anchor relative overrides at home only when they cannot escape
        // it: `..`, rooted and drive-relative forms fall back below.
        let anchorable = path.components().all(|component| {
            matches!(
                component,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        });
        if anchorable {
            return home.map(|home| home.join(&path).join("muse"));
        }
    }
    home.map(|home| home.join(".config").join("muse"))
}

/// Locate Muse's config directory from the environment.
pub fn muse_config_dir_from_env(home: Option<&Path>) -> Option<PathBuf> {
    muse_config_dir(std::env::var_os("XDG_CONFIG_HOME").as_deref(), home)
}

/// Locate OpenCode's global config directory from the environment.
pub fn opencode_config_dir_from_env(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("opencode"));
    }
    home.map(|home| home.join(".config").join("opencode"))
}

/// Warning strings for bypassing direct server entries, best-effort for serve startup.
pub fn bypass_warnings(context: &BypassContext<'_>) -> Vec<String> {
    let mut warnings = Vec::new();
    // Formats sharing one physical file (Claude Code and Muse Code on
    // `.mcp.json`) report the same entry once per client; warn once.
    let mut seen_bypasses: BTreeSet<(PathBuf, String)> = BTreeSet::new();
    let mut seen_errors: BTreeSet<String> = BTreeSet::new();
    for adapter in all_adapters() {
        match adapter.detect_bypasses(context) {
            Ok(report) => {
                for bypass in report.bypasses {
                    if !seen_bypasses.insert((bypass.path.clone(), bypass.server_key.clone())) {
                        continue;
                    }
                    warnings.push(format!(
                        "{}; direct entries bypass Kalari's rules and history",
                        bypass.describe()
                    ));
                }
                for error in report.errors {
                    if !seen_errors.insert(error.clone()) {
                        continue;
                    }
                    warnings.push(format!(
                        "could not check one {} config for bypasses: {error}",
                        adapter.name()
                    ));
                }
            }
            Err(err) => {
                if seen_errors.insert(err.clone()) {
                    warnings.push(format!(
                        "could not check {} configs for bypasses: {err}",
                        adapter.name()
                    ));
                }
            }
        }
    }
    warnings
}

/// Normalize a project root into an absolute path string used as the sidecar key.
pub fn normalize_project_root(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err(format!(
            "project root '{}' is not an existing directory",
            path.display()
        ));
    }
    std::path::absolute(path)
        .map_err(|err| format!("cannot resolve project root '{}': {err}", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot read '{}': {err}", path.display())),
    }
}

fn write_failed(err: std::io::Error) -> String {
    format!("failed to write output: {err}")
}

pub(crate) fn say(output: &mut dyn Write, text: &str) -> Result<(), String> {
    writeln!(output, "{}", escape_control_chars(text)).map_err(write_failed)
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| "<unprintable>".to_string())
}

pub(crate) fn absolute_path_string(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

struct KalariInvocation {
    command: String,
    project: String,
    db: Option<String>,
}

fn parse_kalari_invocation(format: &dyn Format, value: &Value) -> Option<KalariInvocation> {
    let (command, args) = format.kalari_command(value)?;
    let file_name = Path::new(&command)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_ascii_lowercase);
    if !matches!(file_name.as_deref(), Some("kalari" | "kalari.exe")) {
        return None;
    }
    match args.as_slice() {
        [serve, project_flag, project]
            if serve == "serve" && project_flag == "--project" && !project.is_empty() =>
        {
            Some(KalariInvocation {
                command,
                project: project.clone(),
                db: None,
            })
        }
        [serve, project_flag, project, db_flag, db]
            if serve == "serve"
                && project_flag == "--project"
                && !project.is_empty()
                && db_flag == "--db"
                && !db.is_empty() =>
        {
            Some(KalariInvocation {
                command,
                project: project.clone(),
                db: Some(db.clone()),
            })
        }
        _ => None,
    }
}

fn is_kalari_entry(format: &dyn Format, value: &Value) -> bool {
    format.has_standard_kalari_shape(value) && parse_kalari_invocation(format, value).is_some()
}

/// Classify why a live or stored entry differs from another exact entry.
pub(super) fn conflicting_entry_reason(
    format: &dyn Format,
    actual: &Value,
    expected: &Value,
) -> &'static str {
    let (Some(actual_object), Some(expected_object)) = (actual.as_object(), expected.as_object())
    else {
        return "conflicting shape";
    };
    if !format.has_standard_kalari_shape(actual)
        || actual_object.len() != expected_object.len()
        || expected_object
            .keys()
            .any(|key| !actual_object.contains_key(key))
    {
        return "conflicting shape";
    }
    let (Some(actual_command), Some(expected_command)) = (
        format.kalari_command(actual),
        format.kalari_command(expected),
    ) else {
        return "conflicting shape";
    };
    if actual_command.0 != expected_command.0 {
        return "conflicting executable";
    }
    match (
        parse_kalari_invocation(format, actual),
        parse_kalari_invocation(format, expected),
    ) {
        (Some(actual), Some(expected)) => {
            if actual.project != expected.project {
                "conflicting project"
            } else if actual.db != expected.db {
                "conflicting database"
            } else {
                "conflicting shape"
            }
        }
        _ => "conflicting shape",
    }
}

/// Verify that the live target file still contains the exact stored managed
/// entry for this record, uniquely defined in the validated section.
pub(super) fn verify_live_managed_entry(
    format: &dyn Format,
    record: &ManagedConfig,
    target: &Path,
    target_text: &str,
) -> Result<(), String> {
    let doc = ConfigDocument::parse(format.document_format(), target_text, target)?;
    if doc
        .find_unique_last_argument_raw(
            format.servers_section(),
            KALARI_SERVER_KEY,
            format.arguments_field(),
        )
        .is_none()
    {
        return Err(format!(
            "shared entry '{}' in '{}' is missing or defined more than once",
            KALARI_SERVER_KEY,
            escape_control_chars(&target.display().to_string())
        ));
    }
    let servers = doc.servers(format.servers_section(), target)?;
    let actual = servers
        .as_ref()
        .and_then(|servers| servers.get(KALARI_SERVER_KEY))
        .ok_or_else(|| {
            format!(
                "shared entry '{}' in '{}' is missing",
                KALARI_SERVER_KEY,
                escape_control_chars(&target.display().to_string())
            )
        })?;
    let stored = record
        .managed_entries
        .get(KALARI_SERVER_KEY)
        .ok_or_else(|| {
            format!(
                "record for '{}' does not own the '{}' entry",
                escape_control_chars(&target.display().to_string()),
                KALARI_SERVER_KEY
            )
        })?;
    if actual != stored {
        let reason = conflicting_entry_reason(format, actual, stored);
        return Err(format!(
            "shared entry '{}' in '{}' has a {reason} compared with the stored managed entry",
            KALARI_SERVER_KEY,
            escape_control_chars(&target.display().to_string())
        ));
    }
    Ok(())
}

pub(super) fn record_matches_agent(record: &ManagedConfig, agent: &str) -> bool {
    record.agent == agent || record.has_consumer(agent)
}

/// Indices for records consumed by `agent`, preferring an exact recorded
/// project root before falling back to a physical path match.
pub(super) fn record_indices_for_consumer(
    entries: &[ManagedConfig],
    agent: &str,
    project_root: &Path,
    project_root_str: &str,
) -> Vec<usize> {
    let exact: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.has_consumer(agent) && entry.project_root == project_root_str)
        .map(|(index, _)| index)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.has_consumer(agent)
                && inventory::same_location(Path::new(&entry.project_root), project_root)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Matching record for read-only audit, preferring an exact project root.
pub(super) fn find_record_for_audit<'a>(
    entries: &'a [ManagedConfig],
    agent: &str,
    project_root: &Path,
    project_root_str: &str,
) -> Option<&'a ManagedConfig> {
    entries
        .iter()
        .find(|entry| record_matches_agent(entry, agent) && entry.project_root == project_root_str)
        .or_else(|| {
            entries.iter().find(|entry| {
                record_matches_agent(entry, agent)
                    && inventory::same_location(Path::new(&entry.project_root), project_root)
            })
        })
}

/// Result of validating one sidecar ownership record.
pub(super) struct RecordValidation {
    pub section: String,
    pub document_format: DocumentFormat,
    /// Consumers this build cannot resolve; kept for review, never dropped.
    pub unrecognized_consumers: Vec<String>,
}

/// Validate that a sidecar record describes a supported owned entry and that
/// every recognized consumer still supports the same physical target/section.
pub(super) fn validate_managed_record(record: &ManagedConfig) -> Result<RecordValidation, String> {
    let owner = format_for(&record.agent).ok_or_else(|| {
        format!(
            "managed-configs.json record for '{}' names unknown owner agent '{}'",
            escape_control_chars(&record.target_path),
            escape_control_chars(&record.agent)
        )
    })?;
    let project_root = Path::new(&record.project_root);
    if !project_root.is_absolute() {
        return Err(format!(
            "managed-configs.json project_root '{}' is not absolute for '{}'",
            escape_control_chars(&record.project_root),
            escape_control_chars(&record.target_path)
        ));
    }
    let target = Path::new(&record.target_path);
    if !target.is_absolute()
        || !owner
            .project_configs(project_root)
            .iter()
            .any(|candidate| candidate == target)
    {
        return Err(format!(
            "managed-configs.json target_path '{}' is not a supported {} project config",
            escape_control_chars(&record.target_path),
            owner.name()
        ));
    }
    let section = match &record.owned_section {
        Some(section) if section == owner.servers_section() => section.clone(),
        Some(section) => {
            return Err(format!(
                "managed-configs.json owned_section '{}' does not match {} section '{}'",
                escape_control_chars(section),
                owner.name(),
                owner.servers_section()
            ));
        }
        None => owner.servers_section().to_string(),
    };
    if !record
        .managed_keys
        .iter()
        .any(|key| key == KALARI_SERVER_KEY)
        || (!record.consumers.is_empty() && !record.managed_entries.contains_key(KALARI_SERVER_KEY))
    {
        return Err(format!(
            "managed-configs.json record for '{}' does not own the '{}' entry",
            escape_control_chars(&record.target_path),
            KALARI_SERVER_KEY
        ));
    }
    if !record.consumers.is_empty() {
        let mut seen = BTreeSet::new();
        for consumer in &record.consumers {
            if consumer.is_empty() || !seen.insert(consumer.as_str()) {
                return Err(format!(
                    "managed-configs.json record for '{}' has an invalid consumer list",
                    escape_control_chars(&record.target_path)
                ));
            }
        }
    }
    let mut unrecognized_consumers = Vec::new();
    for consumer in record.effective_consumers() {
        if consumer == record.agent {
            continue;
        }
        match format_for(&consumer) {
            Some(format) => {
                if format.servers_section() != section
                    || !format
                        .project_configs(project_root)
                        .iter()
                        .any(|candidate| candidate == target)
                {
                    return Err(format!(
                        "conflict: stale consumer '{}' does not support shared target '{}' section '{}'; review the shared ownership record",
                        escape_control_chars(&consumer),
                        escape_control_chars(&record.target_path),
                        escape_control_chars(&section)
                    ));
                }
            }
            None => unrecognized_consumers.push(consumer),
        }
    }
    Ok(RecordValidation {
        section,
        document_format: owner.document_format(),
        unrecognized_consumers,
    })
}

pub(crate) fn resolve_location(path: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    let mut existing = absolute.as_path();
    let mut missing: Vec<OsString> = Vec::new();
    while !existing.exists() {
        missing.push(existing.file_name()?.to_os_string());
        existing = existing.parent()?;
    }
    let mut resolved = fs::canonicalize(existing).ok()?;
    for part in missing.iter().rev() {
        resolved.push(part);
    }
    Some(resolved)
}

pub(crate) fn locations_match(actual: &Path, expected: &Path) -> bool {
    let (Some(actual), Some(expected)) = (resolve_location(actual), resolve_location(expected))
    else {
        return false;
    };
    #[cfg(windows)]
    {
        actual
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        actual == expected
    }
}

fn is_trusted_unmanaged_kalari(
    format: &dyn Format,
    value: &Value,
    context: &BypassContext<'_>,
    project_root: &Path,
) -> bool {
    if !format.has_standard_kalari_shape(value) {
        return false;
    }
    let Some(invocation) = parse_kalari_invocation(format, value) else {
        return false;
    };
    let command_path = Path::new(&invocation.command);
    let project_path = Path::new(&invocation.project);
    if !command_path.is_absolute() || !project_path.is_absolute() {
        return false;
    }
    let Some(db_path) = context.db_path else {
        return false;
    };
    let entry_db = match &invocation.db {
        Some(db) => {
            let path = Path::new(db);
            if !path.is_absolute() {
                return false;
            }
            path.to_path_buf()
        }
        None => match crate::paths::default_db_path() {
            Ok(path) if path.is_absolute() => path,
            _ => return false,
        },
    };
    let trusted_exe = match context.exe {
        Some(path) => Some(path.to_path_buf()),
        None => std::env::current_exe().ok(),
    };
    let Some(trusted_exe) = trusted_exe else {
        return false;
    };
    locations_match(command_path, &trusted_exe)
        && locations_match(project_path, project_root)
        && locations_match(&entry_db, db_path)
}

/// The database a Kalari entry for this project starts, when it is not the one
/// being audited. Applies to managed entries too, since moving a data directory
/// carries its records along but leaves the agent on the old path.
fn other_database(
    format: &dyn Format,
    value: &Value,
    context: &BypassContext<'_>,
    project_root: &Path,
) -> Option<PathBuf> {
    if !format.has_standard_kalari_shape(value) {
        return None;
    }
    let invocation = parse_kalari_invocation(format, value)?;
    let entry_db = PathBuf::from(invocation.db?);
    (entry_db.is_absolute()
        && locations_match(Path::new(&invocation.project), project_root)
        && !locations_match(&entry_db, context.db_path?))
    .then_some(entry_db)
}

pub(super) fn detect_bypasses_impl(
    format: &dyn Format,
    context: &BypassContext<'_>,
) -> Result<BypassReport, String> {
    let project_root = normalize_project_root(context.project_root)?;
    let project_root_str = project_root.to_string_lossy().into_owned();
    let sidecar = read_sidecar(context.state_dir)?;
    let managed = find_record_for_audit(
        &sidecar.entries,
        format.name(),
        &project_root,
        &project_root_str,
    );

    let mut targets: Vec<(PathBuf, BypassScope)> = Vec::new();
    for path in format.project_configs(&project_root) {
        targets.push((path, BypassScope::Project));
    }
    for path in format.global_configs(context) {
        targets.push((path, BypassScope::Global));
    }

    let mut report = BypassReport::default();
    for (path, scope) in targets {
        let text = match read_optional(&path) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(err) => {
                report.errors.push(err);
                continue;
            }
        };
        let doc = match ConfigDocument::parse(format.document_format(), &text, &path) {
            Ok(doc) => doc,
            Err(err) => {
                report.errors.push(err);
                continue;
            }
        };
        let servers = match doc.servers(format.servers_section(), &path) {
            Ok(Some(servers)) => servers,
            Ok(None) => continue,
            Err(err) => {
                report.errors.push(format!("{}: {err}", path.display()));
                continue;
            }
        };
        let managed_record = match (scope, managed) {
            (BypassScope::Project, Some(record))
                if inventory::same_location(Path::new(&record.target_path), &path) =>
            {
                Some(record)
            }
            // A sibling format sharing this physical target (Claude Code
            // and Muse Code on `.mcp.json`) manages the entry once; the
            // other client's audit must not flag its owner's entry.
            (BypassScope::Project, _) => record_covering(&sidecar.entries, format, &path),
            _ => None,
        };
        for (key, value) in servers {
            if let Some(entry_db) = other_database(format, &value, context, &project_root) {
                report.database_mismatches.push(format!(
                    "{} config '{}' starts '{key}' with database '{}'",
                    format.name(),
                    path.display(),
                    entry_db.display()
                ));
            }
            let allowed = match managed_record {
                Some(record) if record.managed_keys.iter().any(|managed| managed == &key) => {
                    is_kalari_entry(format, &value)
                        && record
                            .managed_entries
                            .get(&key)
                            .is_none_or(|expected| expected == &value)
                }
                _ => is_trusted_unmanaged_kalari(format, &value, context, &project_root),
            };
            if !allowed {
                report.bypasses.push(Bypass {
                    agent: format.name(),
                    scope,
                    path: path.clone(),
                    server_key: key,
                });
            }
        }
    }
    Ok(report)
}
