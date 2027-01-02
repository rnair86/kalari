//! Project-local agent config adapters for Claude Code and OpenCode.
//!
//! Keeps the authoritative managed state in `managed-configs.json` beside
//! `kalari.db`, guarded by `kalari.lock` and atomic replacement.

pub mod claude_code;
mod document;
mod inventory;
pub mod opencode;
mod rebind;
mod restore;
pub(crate) mod safe_fs;
mod scrub;
mod sidecar;

use crate::cmd_add::confirm;
use crate::cmd_review::escape_control_chars;
use document::{ConfigDocument, DocumentFormat};
use kalari_core::{KalariError, SecretRef, SecretStore, sha256_hex};
use kalari_storage::{AdvisoryLock, Database, LOCK_FILE};
use restore::restore_impl;
use safe_fs::{read_optional_beneath, remove_file_beneath, validate_beneath, write_atomic_beneath};
use scrub::{
    btreemap_to_json, ensure_scrubbed_entry, map_strings_to_btree, scrub_env_map,
    scrub_launch_spec, scrub_server_name, vector_strings,
};
use serde_json::{Map, Value};
use sidecar::{
    PendingSidecarCommit, SIDECAR_VERSION, clear_pending_commit, ensure_no_pending_commit,
    read_sidecar, write_pending_commit, write_sidecar,
};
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
pub use sidecar::{
    EditMode, ManagedConfig, PENDING_SIDECAR_FILE, SIDECAR_FILE, pending_sidecar_path, sidecar_path,
};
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
                if Path::new(&record.target_path) == path.as_path() =>
            {
                Some(record)
            }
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
pub(super) fn restore_previous_target(
    project_root: &Path,
    target: &Path,
    previous: Option<&str>,
) -> Result<(), String> {
    match previous {
        Some(text) => write_atomic_beneath(project_root, target, text.as_bytes()),
        None => remove_file_beneath(project_root, target),
    }
}

/// Deterministic fault points for testing sidecar failure compensation and crash detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyFault {
    /// Fail the sidecar write after the target has been replaced, triggering compensation.
    SidecarWrite,
    /// Abort immediately after replacing the target without compensating, leaving an
    /// incomplete sidecar commit marker for restart conflict detection.
    CrashAfterTargetWrite,
}

/// One reversible field change in an agent config's server section.
/// Both `before` and `after` are sanitized and never contain plaintext secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldChange {
    pub section: &'static str,
    pub key: String,
    /// Scrubbed value before the edit (`None` when adding a new entry).
    pub before: Option<Value>,
    /// Proposed value after the edit (`None` when removing an entry).
    pub after: Option<Value>,
}

/// Normalized, reparsed, and reversible edit plan for a single agent config target.
#[derive(Debug, Clone)]
pub struct EditPlan {
    pub agent: &'static str,
    pub project_root: PathBuf,
    pub target_path: PathBuf,
    pub section: &'static str,
    pub mode: EditMode,
    /// Normalized server entries currently decoded from the target.
    pub normalized_entries: BTreeMap<String, Value>,
    /// SHA-256 of the target file before editing (`None` if the file did not exist).
    pub original_revision: Option<String>,
    /// SHA-256 of the reparsed proposed target file.
    pub after_revision: String,
    /// Reversible field-level changes (secrets scrubbed).
    pub changed_fields: Vec<FieldChange>,
    /// Scrubbed full-file backup path (only used in `ReplaceServers` mode on existing files).
    pub backup_path: Option<PathBuf>,
    /// Keychain accounts to write (if missing) when applying this plan.
    pub secret_refs: Vec<String>,
    db_path: PathBuf,
    kalari_entry: Value,
    scrubbed_originals: BTreeMap<String, Value>,
    pending_secrets: BTreeMap<String, (SecretRef, String)>,
    rendered_target: String,
    rendered_backup: Option<String>,
}

/// Build a validated, reparsed, reversible edit plan without modifying any files.
pub fn plan_edit(
    agent: &str,
    request: &ConnectRequest<'_>,
    mode: EditMode,
) -> Result<EditPlan, String> {
    let format = format_for(agent).ok_or_else(|| {
        format!("unknown agent '{agent}'; expected '{CLAUDE_CODE_AGENT}' or '{OPENCODE_AGENT}'")
    })?;
    plan_edit_for(format, request, mode)
}

fn plan_edit_for(
    format: &'static dyn Format,
    request: &ConnectRequest<'_>,
    mode: EditMode,
) -> Result<EditPlan, String> {
    ensure_no_pending_commit(request.state_dir)?;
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
    let target = format.target_path(&project_root);
    for other in format.project_configs(&project_root) {
        if other == target {
            continue;
        }
        let Some(text) = read_optional_beneath(&project_root, &other)? else {
            continue;
        };
        let doc = ConfigDocument::parse(format.document_format(), &text, &other)?;
        if doc.has_any_servers(format.servers_section(), &other)? {
            return Err(format!(
                "another {} project config '{}' also defines servers; consolidate them before connecting",
                format.name(),
                other.display()
            ));
        }
    }

    let original_text = read_optional_beneath(&project_root, &target)?;
    let original_revision = original_text
        .as_ref()
        .map(|text| sha256_hex(text.as_bytes()));
    let original_doc = match &original_text {
        Some(text) => ConfigDocument::parse(format.document_format(), text, &target)?,
        None => ConfigDocument::empty(format.document_format(), &target)?,
    };
    let section = format.servers_section();
    let original_servers = original_doc.servers(section, &target)?.unwrap_or_default();
    let normalized_entries: BTreeMap<String, Value> = original_servers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut scrubbed_originals = BTreeMap::new();
    let mut pending_secrets: BTreeMap<String, (SecretRef, String)> = BTreeMap::new();
    let entries_to_scrub: Vec<(&String, &Value)> = match mode {
        EditMode::ReplaceServers => original_servers.iter().collect(),
        EditMode::Additive => original_servers
            .get_key_value(KALARI_SERVER_KEY)
            .into_iter()
            .collect(),
    };
    for (key, value) in entries_to_scrub {
        let scrubbed = format.scrub_server_entry(key, value)?;
        ensure_scrubbed_entry(key, &scrubbed.value)?;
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

    let kalari_entry = format.kalari_entry(request.exe, &project_root, &db_path);
    let mut changed_fields = Vec::new();
    for (key, value) in &scrubbed_originals {
        if key == KALARI_SERVER_KEY {
            changed_fields.push(FieldChange {
                section,
                key: key.clone(),
                before: Some(value.clone()),
                after: Some(kalari_entry.clone()),
            });
        } else {
            changed_fields.push(FieldChange {
                section,
                key: key.clone(),
                before: Some(value.clone()),
                after: None,
            });
        }
    }
    if !scrubbed_originals.contains_key(KALARI_SERVER_KEY) {
        changed_fields.push(FieldChange {
            section,
            key: KALARI_SERVER_KEY.to_string(),
            before: None,
            after: Some(kalari_entry.clone()),
        });
    }

    let backup_path = match mode {
        EditMode::ReplaceServers => original_text
            .as_ref()
            .map(|_| backup_path_for(request.state_dir, format.name(), &target)),
        EditMode::Additive => None,
    };

    let rendered_backup = match (&mode, &original_text) {
        (EditMode::ReplaceServers, Some(original)) => {
            let backup_doc = ConfigDocument::parse(format.document_format(), original, &target)?;
            backup_doc.scrub_servers_in_place(section, &scrubbed_originals, &target)?;
            Some(backup_doc.render_and_verify(section, &target, &scrubbed_originals, &[])?)
        }
        _ => None,
    };

    let rendered_target = {
        let doc = match &original_text {
            Some(original) => ConfigDocument::parse(format.document_format(), original, &target)?,
            None => ConfigDocument::empty(format.document_format(), &target)?,
        };
        match mode {
            EditMode::ReplaceServers => {
                let desired =
                    BTreeMap::from([(KALARI_SERVER_KEY.to_string(), kalari_entry.clone())]);
                doc.replace_all_servers(section, &desired, &target)?;
                let removed: Vec<String> = original_servers
                    .keys()
                    .filter(|k| k.as_str() != KALARI_SERVER_KEY)
                    .cloned()
                    .collect();
                doc.render_and_verify(section, &target, &desired, &removed)?
            }
            EditMode::Additive => {
                doc.set_server(section, KALARI_SERVER_KEY, &kalari_entry, &target)?;
                let mut expected_present = normalized_entries.clone();
                expected_present.insert(KALARI_SERVER_KEY.to_string(), kalari_entry.clone());
                doc.render_and_verify(section, &target, &expected_present, &[])?
            }
        }
    };

    let after_revision = sha256_hex(rendered_target.as_bytes());
    let secret_refs: Vec<String> = pending_secrets.keys().cloned().collect();

    Ok(EditPlan {
        agent: format.name(),
        project_root,
        target_path: target,
        section,
        mode,
        normalized_entries,
        original_revision,
        after_revision,
        changed_fields,
        backup_path,
        secret_refs,
        db_path,
        kalari_entry,
        scrubbed_originals,
        pending_secrets,
        rendered_target,
        rendered_backup,
    })
}

/// Write a sanitized preview of `plan` (never prints plaintext secrets).
pub fn preview_plan(plan: &EditPlan, output: &mut dyn Write) -> Result<(), String> {
    say(
        output,
        &format!("Connect {}: {}", plan.agent, plan.target_path.display()),
    )?;
    if let Some(backup) = &plan.backup_path {
        say(output, &format!("Scrubbed backup: {}", backup.display()))?;
    }
    match plan.mode {
        EditMode::ReplaceServers => {
            say(output, "--- existing servers (secrets scrubbed)")?;
            if plan.scrubbed_originals.is_empty() {
                say(output, "  (none)")?;
            }
            for (key, value) in &plan.scrubbed_originals {
                say(output, &format!("- {key}: {}", pretty(value)))?;
            }
        }
        EditMode::Additive => {
            say(output, "--- owned field changes (unrelated servers kept)")?;
            for change in &plan.changed_fields {
                if let Some(before) = &change.before {
                    say(output, &format!("- {}: {}", change.key, pretty(before)))?;
                }
            }
        }
    }
    if !plan.secret_refs.is_empty() {
        say(
            output,
            "Keychain entries (written only if missing; existing entries are never overwritten):",
        )?;
        for account in &plan.secret_refs {
            say(output, &format!("  + keychain:{account}"))?;
        }
    }
    say(output, "+++ proposed")?;
    say(
        output,
        &format!("+ {KALARI_SERVER_KEY}: {}", pretty(&plan.kalari_entry)),
    )?;
    Ok(())
}

/// Apply a prepared `EditPlan` under `kalari.lock` with revision checking,
/// backup validation, atomic replacement, and sidecar failure compensation.
pub fn apply_plan(
    plan: &EditPlan,
    request: &ConnectRequest<'_>,
    output: &mut dyn Write,
) -> Result<(), String> {
    apply_plan_with_fault(plan, request, None, output)
}

/// Apply a prepared `EditPlan` with an optional deterministic fault point for
/// verifying compensation and crash-restart conflict detection.
pub fn apply_plan_with_fault(
    plan: &EditPlan,
    request: &ConnectRequest<'_>,
    fault: Option<ApplyFault>,
    output: &mut dyn Write,
) -> Result<(), String> {
    let lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    apply_plan_locked(plan, request, fault, output, &lock)
}

fn apply_plan_locked(
    plan: &EditPlan,
    request: &ConnectRequest<'_>,
    fault: Option<ApplyFault>,
    output: &mut dyn Write,
    _lock: &AdvisoryLock,
) -> Result<(), String> {
    ensure_no_pending_commit(request.state_dir)?;
    let project_root_str = plan.project_root.to_string_lossy().into_owned();
    let mut sidecar = read_sidecar(request.state_dir)?;
    if sidecar
        .entries
        .iter()
        .any(|entry| entry.project_root == project_root_str && entry.agent == plan.agent)
    {
        return Err(format!(
            "{} is already connected for '{}'; run 'kalari disconnect {} --restore' first",
            plan.agent,
            plan.project_root.display(),
            plan.agent
        ));
    }

    let current_text = read_optional_beneath(&plan.project_root, &plan.target_path)?;
    let current_revision = current_text
        .as_ref()
        .map(|text| sha256_hex(text.as_bytes()));
    if current_revision != plan.original_revision {
        return Err(
            "configuration file changed during confirmation; rerun 'kalari connect'".to_string(),
        );
    }

    if let Some(backup_path) = &plan.backup_path {
        let expected = backup_path_for(request.state_dir, plan.agent, &plan.target_path);
        if !inventory::same_location(backup_path, &expected) {
            return Err(format!(
                "backup path '{}' is not the expected backup path; refusing to apply",
                backup_path.display()
            ));
        }
        validate_beneath(request.state_dir, &expected)?;
    }

    // Default selection rejects companion files without a catalog, so the
    // catalog must exist before the backup and sidecar are written.
    Database::open(&plan.db_path)
        .map_err(|err| format!("cannot open '{}': {err}", plan.db_path.display()))?;

    let mut stored_secrets = KeychainRollback::new(request.store, output);
    for (reference, secret) in plan.pending_secrets.values() {
        stored_secrets.set(reference, secret).map_err(|err| {
            format!("cannot store secret '{reference}' in the OS keychain: {err}")
        })?;
    }

    let pending = PendingSidecarCommit {
        version: SIDECAR_VERSION,
        operation: "connect".to_string(),
        agent: plan.agent.to_string(),
        project_root: project_root_str.clone(),
        target_path: plan.target_path.to_string_lossy().into_owned(),
        section: plan.section.to_string(),
        managed_keys: vec![KALARI_SERVER_KEY.to_string()],
        before_revision: plan.original_revision.clone(),
        after_revision: Some(plan.after_revision.clone()),
    };
    write_pending_commit(request.state_dir, &pending)?;

    if let (Some(path), Some(text)) = (&plan.backup_path, &plan.rendered_backup)
        && let Err(err) = write_atomic_beneath(request.state_dir, path, text.as_bytes())
    {
        let _ = clear_pending_commit(request.state_dir);
        return Err(format!(
            "failed to write backup '{}': {err}",
            path.display()
        ));
    }
    if let Err(err) = write_atomic_beneath(
        &plan.project_root,
        &plan.target_path,
        plan.rendered_target.as_bytes(),
    ) {
        if let Some(path) = &plan.backup_path {
            let _ = remove_file_beneath(request.state_dir, path);
        }
        let _ = clear_pending_commit(request.state_dir);
        return Err(format!(
            "failed to write '{}': {err}",
            plan.target_path.display()
        ));
    }

    if fault == Some(ApplyFault::CrashAfterTargetWrite) {
        return Err("simulated crash after target write (incomplete sidecar commit)".to_string());
    }

    let record = ManagedConfig {
        project_root: project_root_str,
        agent: plan.agent.to_string(),
        target_path: plan.target_path.to_string_lossy().into_owned(),
        owned_section: Some(plan.section.to_string()),
        edit_mode: plan.mode,
        target_existed: Some(plan.original_revision.is_some()),
        managed_keys: vec![KALARI_SERVER_KEY.to_string()],
        managed_entries: BTreeMap::from([(
            KALARI_SERVER_KEY.to_string(),
            plan.kalari_entry.clone(),
        )]),
        scrubbed_originals: plan.scrubbed_originals.clone(),
        secret_refs: plan.secret_refs.clone(),
        backup_path: plan
            .backup_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        synced_sha256: plan.after_revision.clone(),
    };
    sidecar.entries.push(record);
    let sidecar_result = match fault {
        Some(ApplyFault::SidecarWrite) => Err("simulated sidecar write failure".to_string()),
        _ => write_sidecar(request.state_dir, &sidecar),
    };
    if let Err(err) = sidecar_result {
        let restored = restore_previous_target(
            &plan.project_root,
            &plan.target_path,
            current_text.as_deref(),
        );
        if let Some(path) = &plan.backup_path {
            let _ = remove_file_beneath(request.state_dir, path);
        }
        if restored.is_ok() {
            let _ = clear_pending_commit(request.state_dir);
        }
        return Err(err);
    }
    stored_secrets.keep();
    clear_pending_commit(request.state_dir)?;

    say(
        output,
        &format!(
            "Connected {}: {} now starts 'kalari serve --project {}'.",
            plan.agent,
            plan.target_path.display(),
            plan.project_root.display()
        ),
    )
}

pub(super) fn connect_impl(
    format: &'static dyn Format,
    request: &ConnectRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    let project_root = normalize_project_root(request.project_root)?;
    let project_root_str = project_root.to_string_lossy().into_owned();
    let lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    ensure_no_pending_commit(request.state_dir)?;
    let sidecar = read_sidecar(request.state_dir)?;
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

    let plan = plan_edit_for(format, request, EditMode::ReplaceServers)?;
    preview_plan(&plan, output)?;
    confirm(
        "Apply this configuration change?",
        request.assume_yes,
        input,
        output,
    )?;
    apply_plan_locked(&plan, request, None, output, &lock)
}
