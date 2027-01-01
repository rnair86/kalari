//! Project-local agent config adapters for Claude Code and OpenCode.
//!
//! Keeps the authoritative managed state in `managed-configs.json` beside
//! `kalari.db`, guarded by `kalari.lock` and atomic replacement.

pub mod claude_code;
mod inventory;
pub mod opencode;
mod rebind;
mod restore;
pub(crate) mod safe_fs;
mod scrub;
mod sidecar;

use crate::cmd_add::confirm;
use crate::cmd_review::escape_control_chars;
use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstObject, CstRootNode};
use kalari_core::{KalariError, SecretRef, SecretStore, sha256_hex};
use kalari_storage::{AdvisoryLock, Database, LOCK_FILE};
use restore::restore_impl;
use safe_fs::{read_optional_beneath, remove_file_beneath, write_atomic_beneath};
use scrub::{
    btreemap_to_json, map_strings_to_btree, scrub_env_map, scrub_launch_spec, scrub_server_name,
    vector_strings,
};
use serde_json::{Map, Value};
use sidecar::{read_sidecar, write_sidecar};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub use claude_code::ClaudeCodeAdapter;
pub use inventory::{Backup, ManagedTarget, RouteInventory, TargetStatus, inspect_routes};
pub use opencode::OpenCodeAdapter;
pub(crate) use rebind::plan_rebind;
pub use rebind::{DatabaseEdit, Rebind, TargetPatch};
pub use sidecar::{ManagedConfig, SIDECAR_FILE, sidecar_path};
pub(crate) use sidecar::{backup_path_for, parse_sidecar};

/// Server key Kalari inserts into project-local agent configs.
pub const KALARI_SERVER_KEY: &str = "kalari";

pub const CLAUDE_CODE_AGENT: &str = "claude-code";
pub const OPENCODE_AGENT: &str = "opencode";
const ADAPTER_NAMES: [&str; 2] = [CLAUDE_CODE_AGENT, OPENCODE_AGENT];

/// Connection request shared by both adapters.
pub struct ConnectRequest<'a> {
    pub project_root: &'a Path,
    pub state_dir: &'a Path,
    pub db_path: &'a Path,
    pub exe: &'a Path,
    pub store: &'a dyn SecretStore,
    pub assume_yes: bool,
}

/// Disconnect/restore request shared by both adapters.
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
    fn servers_cst(&self, root_obj: &CstObject, create: bool) -> Result<Option<CstObject>, String>;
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
        OPENCODE_AGENT => Some(Box::new(OpenCodeAdapter)),
        _ => None,
    }
}

fn format_for(name: &str) -> Option<&'static dyn Format> {
    match name {
        CLAUDE_CODE_AGENT => Some(&claude_code::ClaudeFormat),
        OPENCODE_AGENT => Some(&opencode::OpenCodeFormat),
        _ => None,
    }
}

fn require_format(name: &str) -> Result<&'static dyn Format, String> {
    format_for(name).ok_or_else(|| "this release does not support the agent".to_string())
}

/// Look up an adapter by the CLI name (`claude-code` or `opencode`).
pub fn adapter_for(name: &str) -> Result<Box<dyn AgentAdapter>, String> {
    new_adapter(name).ok_or_else(|| {
        format!("unknown agent '{name}'; expected '{CLAUDE_CODE_AGENT}' or '{OPENCODE_AGENT}'")
    })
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
    for adapter in all_adapters() {
        match adapter.detect_bypasses(context) {
            Ok(report) => {
                for bypass in report.bypasses {
                    warnings.push(format!(
                        "{}; direct entries bypass Kalari's rules and history",
                        bypass.describe()
                    ));
                }
                for error in report.errors {
                    warnings.push(format!(
                        "could not check one {} config for bypasses: {error}",
                        adapter.name()
                    ));
                }
            }
            Err(err) => warnings.push(format!(
                "could not check {} configs for bypasses: {err}",
                adapter.name()
            )),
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

/// `parse_root` drops this, so edits that must be exact put it back.
const BYTE_ORDER_MARK: &str = "\u{feff}";

fn parse_root(text: &str, path: &Path) -> Result<CstRootNode, String> {
    let text = text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text);
    CstRootNode::parse(text, &ParseOptions::default())
        .map_err(|err| format!("invalid JSON in '{}': {err}", path.display()))
}

fn root_object(root: &CstRootNode, path: &Path) -> Result<CstObject, String> {
    root.object_value()
        .ok_or_else(|| format!("expected a JSON object in '{}'", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot read '{}': {err}", path.display())),
    }
}

fn value_to_input(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(flag) => CstInputValue::Bool(*flag),
        Value::Number(number) => CstInputValue::Number(number.to_string()),
        Value::String(text) => CstInputValue::String(text.clone()),
        Value::Array(items) => CstInputValue::Array(items.iter().map(value_to_input).collect()),
        Value::Object(map) => CstInputValue::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), value_to_input(item)))
                .collect(),
        ),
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
    let managed = sidecar
        .entries
        .iter()
        .find(|entry| entry.project_root == project_root_str && entry.agent == format.name());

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
        let root = match parse_root(&text, &path) {
            Ok(root) => root,
            Err(err) => {
                report.errors.push(err);
                continue;
            }
        };
        let Some(root_obj) = root.object_value() else {
            report
                .errors
                .push(format!("expected a JSON object in '{}'", path.display()));
            continue;
        };
        let servers = match format.servers_cst(&root_obj, false) {
            Ok(Some(servers)) => servers,
            Ok(None) => continue,
            Err(err) => {
                report.errors.push(format!("{}: {err}", path.display()));
                continue;
            }
        };
        let managed_record = match (scope, managed) {
            (BypassScope::Project, Some(record))
                if Path::new(&record.target_path) == path.as_path() =>
            {
                Some(record)
            }
            _ => None,
        };
        for prop in servers.properties() {
            let Some(key) = prop.decoded_name() else {
                continue;
            };
            let value = prop.to_serde_value().unwrap_or(Value::Null);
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

fn preview(
    format: &dyn Format,
    target: &Path,
    backup_path: Option<&Path>,
    scrubbed_originals: &BTreeMap<String, Value>,
    secret_refs: &[String],
    kalari_entry: &Value,
    output: &mut dyn Write,
) -> Result<(), String> {
    say(
        output,
        &format!("Connect {}: {}", format.name(), target.display()),
    )?;
    if let Some(backup) = backup_path {
        say(output, &format!("Scrubbed backup: {}", backup.display()))?;
    }
    say(output, "--- existing servers (secrets scrubbed)")?;
    if scrubbed_originals.is_empty() {
        say(output, "  (none)")?;
    }
    for (key, value) in scrubbed_originals {
        say(output, &format!("- {key}: {}", pretty(value)))?;
    }
    if !secret_refs.is_empty() {
        say(
            output,
            "Keychain entries (written only if missing; existing entries are never overwritten):",
        )?;
        for account in secret_refs {
            say(output, &format!("  + keychain:{account}"))?;
        }
    }
    say(output, "+++ proposed")?;
    say(
        output,
        &format!("+ {KALARI_SERVER_KEY}: {}", pretty(kalari_entry)),
    )?;
    Ok(())
}

struct KeychainRollback<'a> {
    store: &'a dyn SecretStore,
    output: &'a mut dyn Write,
    created: Vec<SecretRef>,
}

impl<'a> KeychainRollback<'a> {
    fn new(store: &'a dyn SecretStore, output: &'a mut dyn Write) -> Self {
        Self {
            store,
            output,
            created: Vec::new(),
        }
    }

    fn set(&mut self, reference: &SecretRef, value: &str) -> Result<(), KalariError> {
        let previous = self.store.get(reference)?;
        if let Some(existing) = &previous {
            if existing == value {
                return Ok(());
            }
            return Err(KalariError::Storage(format!(
                "OS keychain entry '{reference}' already exists with a different value; refusing to overwrite it"
            )));
        }
        self.store.set(reference, value)?;
        self.created.push(reference.clone());
        Ok(())
    }

    fn keep(mut self) {
        self.created.clear();
    }
}

impl Drop for KeychainRollback<'_> {
    fn drop(&mut self) {
        for reference in &self.created {
            if self.store.delete(reference).is_err() {
                let _ = say(
                    self.output,
                    &format!("kalari connect: could not roll back keychain entry '{reference}'"),
                );
            }
        }
    }
}

/// Restore a target file to its pre-change state after a later write fails.
pub(super) fn restore_previous_target(project_root: &Path, target: &Path, previous: Option<&str>) {
    match previous {
        Some(text) => {
            let _ = write_atomic_beneath(project_root, target, text.as_bytes());
        }
        None => {
            let _ = remove_file_beneath(project_root, target);
        }
    }
}

pub(super) fn connect_impl(
    format: &dyn Format,
    request: &ConnectRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    let project_root = normalize_project_root(request.project_root)?;
    let db_path = std::path::absolute(request.db_path).map_err(|err| {
        format!(
            "cannot resolve database path '{}': {err}",
            request.db_path.display()
        )
    })?;
    // JSON holds Unicode only. Replacing the invalid parts would make the agent
    // launch a different executable, project or database.
    for path in [request.exe, &project_root, &db_path] {
        if path.to_str().is_none() {
            return Err(format!(
                "'{}' is not valid Unicode, so an agent config cannot launch it; use another path",
                path.display()
            ));
        }
    }
    let project_root_str = project_root.to_string_lossy().into_owned();
    let target = format.target_path(&project_root);
    let _lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    let mut sidecar = read_sidecar(request.state_dir)?;
    if sidecar
        .entries
        .iter()
        .any(|entry| entry.project_root == project_root_str && entry.agent == format.name())
    {
        return Err(format!(
            "{} is already connected for '{}'; run 'kalari disconnect {} --restore' first",
            format.name(),
            project_root.display(),
            format.name()
        ));
    }

    for other in format.project_configs(&project_root) {
        if other == target {
            continue;
        }
        let Some(text) = read_optional_beneath(&project_root, &other)? else {
            continue;
        };
        let root = parse_root(&text, &other)?;
        let root_obj = root_object(&root, &other)?;
        if let Some(servers) = format.servers_cst(&root_obj, false)?
            && servers
                .properties()
                .iter()
                .any(|prop| prop.decoded_name().is_some())
        {
            return Err(format!(
                "another {} project config '{}' also defines servers; consolidate them before connecting",
                format.name(),
                other.display()
            ));
        }
    }

    let original_text = read_optional_beneath(&project_root, &target)?;
    let original_doc_text = original_text.as_deref().unwrap_or("{}\n");
    let original_root = parse_root(original_doc_text, &target)?;
    let original_root_obj = root_object(&original_root, &target)?;
    let original_servers: Map<String, Value> =
        match format.servers_cst(&original_root_obj, false)? {
            Some(servers) => match servers.to_serde_value() {
                Some(Value::Object(map)) => map,
                _ => return Err(format!("invalid server section in '{}'", target.display())),
            },
            None => Map::new(),
        };

    let mut scrubbed_originals = BTreeMap::new();
    let mut pending_secrets: BTreeMap<String, (SecretRef, String)> = BTreeMap::new();
    for (key, value) in &original_servers {
        let scrubbed = format.scrub_server_entry(key, value)?;
        for (reference, secret) in scrubbed.secrets {
            let account = reference.account();
            if let Some((_, existing)) = pending_secrets.get(&account) {
                if existing != &secret {
                    return Err(format!(
                        "server keys collide on keychain account '{account}' with different secrets; rename one of the servers"
                    ));
                }
            } else {
                pending_secrets.insert(account, (reference, secret));
            }
        }
        scrubbed_originals.insert(key.clone(), scrubbed.value);
    }

    let backup_path = original_text
        .as_ref()
        .map(|_| backup_path_for(request.state_dir, format.name(), &target));

    let secret_refs: Vec<String> = pending_secrets.keys().cloned().collect();
    let kalari_entry = format.kalari_entry(request.exe, &project_root, &db_path);
    preview(
        format,
        &target,
        backup_path.as_deref(),
        &scrubbed_originals,
        &secret_refs,
        &kalari_entry,
        output,
    )?;
    confirm(
        "Apply this configuration change?",
        request.assume_yes,
        input,
        output,
    )?;
    if read_optional_beneath(&project_root, &target)? != original_text {
        return Err(
            "configuration file changed during confirmation; rerun 'kalari connect'".to_string(),
        );
    }

    let backup_text = match &original_text {
        Some(original) => {
            let backup_root = parse_root(original, &target)?;
            let backup_obj = root_object(&backup_root, &target)?;
            if let Some(servers) = format.servers_cst(&backup_obj, false)? {
                for prop in servers.properties() {
                    if let Some(key) = prop.decoded_name()
                        && let Some(value) = scrubbed_originals.get(&key)
                    {
                        prop.set_value(value_to_input(value));
                    }
                }
            }
            Some(backup_root.to_string())
        }
        None => None,
    };

    let new_text = {
        let root = parse_root(original_doc_text, &target)?;
        let root_obj = root_object(&root, &target)?;
        let servers = format
            .servers_cst(&root_obj, true)?
            .ok_or_else(|| format!("cannot create server section in '{}'", target.display()))?;
        let keys: Vec<String> = servers
            .properties()
            .iter()
            .filter_map(|prop| prop.decoded_name())
            .collect();
        for key in keys {
            if let Some(prop) = servers.get(&key) {
                prop.remove();
            }
        }
        servers.append(KALARI_SERVER_KEY, value_to_input(&kalari_entry));
        root.to_string()
    };

    // Default selection rejects companion files without a catalog, so the
    // catalog must exist before the backup and sidecar are written.
    Database::open(request.db_path)
        .map_err(|err| format!("cannot open '{}': {err}", request.db_path.display()))?;

    let mut stored_secrets = KeychainRollback::new(request.store, output);
    for (reference, secret) in pending_secrets.values() {
        stored_secrets.set(reference, secret).map_err(|err| {
            format!("cannot store secret '{reference}' in the OS keychain: {err}")
        })?;
    }

    if let (Some(path), Some(text)) = (&backup_path, &backup_text) {
        write_atomic_beneath(request.state_dir, path, text.as_bytes())
            .map_err(|err| format!("failed to write backup '{}': {err}", path.display()))?;
    }
    if let Err(err) = write_atomic_beneath(&project_root, &target, new_text.as_bytes()) {
        if let Some(path) = &backup_path {
            let _ = remove_file_beneath(request.state_dir, path);
        }
        return Err(format!("failed to write '{}': {err}", target.display()));
    }

    let record = ManagedConfig {
        project_root: project_root_str,
        agent: format.name().to_string(),
        target_path: target.to_string_lossy().into_owned(),
        managed_keys: vec![KALARI_SERVER_KEY.to_string()],
        managed_entries: BTreeMap::from([(KALARI_SERVER_KEY.to_string(), kalari_entry.clone())]),
        scrubbed_originals,
        secret_refs,
        backup_path: backup_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        synced_sha256: sha256_hex(new_text.as_bytes()),
    };
    sidecar.entries.push(record);
    if let Err(err) = write_sidecar(request.state_dir, &sidecar) {
        restore_previous_target(&project_root, &target, original_text.as_deref());
        if let Some(path) = &backup_path {
            let _ = remove_file_beneath(request.state_dir, path);
        }
        return Err(err);
    }
    stored_secrets.keep();

    say(
        output,
        &format!(
            "Connected {}: {} now starts 'kalari serve --project {}'.",
            format.name(),
            target.display(),
            project_root.display()
        ),
    )
}
