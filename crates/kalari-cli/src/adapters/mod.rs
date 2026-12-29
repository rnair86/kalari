//! Project-local agent config adapters for Claude Code and OpenCode.
//!
//! Keeps the authoritative managed state in `managed-configs.json` beside
//! `kalari.db`, guarded by `kalari.lock` and atomic replacement.

pub mod claude_code;
pub mod opencode;

use crate::cmd_add::confirm;
use crate::cmd_review::escape_control_chars;
use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstNode, CstObject, CstRootNode};
use kalari_core::{
    KalariError, SecretRef, SecretStore, ServerLaunchSpec, ServerName, migrate_secrets, sha256_hex,
};
use kalari_storage::{AdvisoryLock, write_atomic};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub use claude_code::ClaudeCodeAdapter;
pub use opencode::OpenCodeAdapter;

/// Server key Kalari inserts into project-local agent configs.
pub const KALARI_SERVER_KEY: &str = "kalari";

pub const CLAUDE_CODE_AGENT: &str = "claude-code";
pub const OPENCODE_AGENT: &str = "opencode";
const ADAPTER_NAMES: [&str; 2] = [CLAUDE_CODE_AGENT, OPENCODE_AGENT];

/// File holding the sidecar state beside `kalari.db`.
pub const SIDECAR_FILE: &str = "managed-configs.json";

/// Lock file guarding `config.toml` and `managed-configs.json` writes.
pub const LOCK_FILE: &str = "kalari.lock";

const SIDECAR_VERSION: u32 = 1;

/// One connected project/agent target recorded in `managed-configs.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedConfig {
    pub project_root: String,
    pub agent: String,
    pub target_path: String,
    pub managed_keys: Vec<String>,
    pub scrubbed_originals: BTreeMap<String, Value>,
    /// `keychain:<server>/<var>` accounts created while scrubbing this config.
    #[serde(default)]
    pub secret_refs: Vec<String>,
    pub backup_path: Option<String>,
    pub synced_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct SidecarFile {
    version: u32,
    #[serde(default)]
    entries: Vec<ManagedConfig>,
}

impl Default for SidecarFile {
    fn default() -> Self {
        Self {
            version: SIDECAR_VERSION,
            entries: Vec::new(),
        }
    }
}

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

    fn detect_bypasses(&self, context: &BypassContext<'_>) -> Result<Vec<Bypass>, String>;
}

/// Format-specific hooks used by the shared connect/restore/audit flows.
pub(super) trait Format: Sync {
    fn name(&self) -> &'static str;
    fn target_path(&self, project_root: &Path) -> PathBuf;
    fn project_configs(&self, project_root: &Path) -> Vec<PathBuf>;
    fn global_configs(&self, context: &BypassContext<'_>) -> Vec<PathBuf>;
    fn servers_cst(&self, root_obj: &CstObject, create: bool) -> Result<Option<CstObject>, String>;
    fn kalari_entry(&self, exe: &Path, project_root: &Path, db_path: &Path) -> Value;
    fn is_kalari_entry(&self, value: &Value) -> bool;
    fn validate_server_entry(&self, key: &str, value: &Value) -> Result<(), String>;
    fn scrub_server_entry(&self, key: &str, value: &Value) -> ScrubbedServer;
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
            Ok(found) => {
                for bypass in found {
                    warnings.push(format!(
                        "{}; direct entries bypass Kalari's rules and history",
                        bypass.describe()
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

/// Path of the sidecar file under the Kalari state directory.
pub fn sidecar_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SIDECAR_FILE)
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

fn read_sidecar(state_dir: &Path) -> Result<SidecarFile, String> {
    let path = sidecar_path(state_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SidecarFile::default());
        }
        Err(err) => return Err(format!("cannot read '{}': {err}", path.display())),
    };
    let sidecar: SidecarFile = serde_json::from_str(&text).map_err(|err| {
        format!(
            "invalid '{}': JSON error at line {} column {}",
            path.display(),
            err.line(),
            err.column()
        )
    })?;
    if sidecar.version != SIDECAR_VERSION {
        return Err(format!(
            "unsupported '{}' version {} (expected {SIDECAR_VERSION})",
            path.display(),
            sidecar.version
        ));
    }
    Ok(sidecar)
}

fn write_sidecar(state_dir: &Path, sidecar: &SidecarFile) -> Result<(), String> {
    let path = sidecar_path(state_dir);
    let mut text = serde_json::to_string_pretty(sidecar)
        .map_err(|err| format!("cannot serialize '{}': {err}", path.display()))?;
    text.push('\n');
    write_atomic(&path, text.as_bytes())
        .map_err(|err| format!("failed to write '{}': {err}", path.display()))
}

fn parse_root(text: &str, path: &Path) -> Result<CstRootNode, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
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

/// The server name used for scrub keychain accounts; falls back to a
/// deterministic safe name for keys that are not valid Kalari server names.
fn scrub_server_name(key: &str) -> ServerName {
    if let Ok(name) = ServerName::parse(key) {
        return name;
    }
    let mut sanitized: String = key
        .chars()
        .map(|ch| {
            let lower = ch.to_ascii_lowercase();
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '-' {
                lower
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized = "server".to_string();
    }
    ServerName::parse(sanitized).unwrap_or_else(|_| ServerName::parse("server").unwrap())
}

fn is_brace_placeholder(value: &str) -> bool {
    let Some(inner) = value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    if inner.contains("${") || inner.contains('}') {
        return false;
    }
    let name = inner.split_once(":-").map_or(inner, |(name, _)| name);
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

fn is_template_placeholder(value: &str) -> bool {
    match value
        .strip_prefix("{env:")
        .or_else(|| value.strip_prefix("{file:"))
    {
        Some(rest) => {
            rest.len() > 1 && rest.ends_with('}') && !rest[..rest.len() - 1].contains('}')
        }
        None => false,
    }
}

fn is_placeholder(value: &str) -> bool {
    if value.starts_with("keychain:")
        || is_brace_placeholder(value)
        || is_template_placeholder(value)
    {
        return true;
    }
    if let Some((flag, rest)) = value.split_once('=')
        && flag.starts_with('-')
    {
        if is_brace_placeholder(rest) || is_template_placeholder(rest) {
            return true;
        }
        if let Some((scheme, token)) = rest.split_once(' ')
            && matches!(scheme, "Bearer" | "Basic")
            && is_brace_placeholder(token)
        {
            return true;
        }
    }
    false
}

/// Replace detected secrets in a launch spec with `keychain:` markers while
/// leaving variable placeholders and existing references untouched.
pub(super) fn scrub_launch_spec(
    server: &ServerName,
    spec: &ServerLaunchSpec,
) -> (ServerLaunchSpec, Vec<(SecretRef, String)>) {
    let (mut scrubbed, secrets) = migrate_secrets(server, spec);
    for (key, original) in &spec.env {
        if is_placeholder(original) {
            scrubbed.env.insert(key.clone(), original.clone());
        }
    }
    for (index, original) in spec.args.iter().enumerate() {
        if is_placeholder(original) && index < scrubbed.args.len() {
            scrubbed.args[index] = original.clone();
        }
    }
    let secrets = secrets
        .into_iter()
        .filter(|(_, value)| !is_placeholder(value))
        .collect();
    (scrubbed, secrets)
}

pub(super) fn scrub_env_map(
    server: &ServerName,
    env: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<(SecretRef, String)>) {
    let spec = ServerLaunchSpec {
        command: String::new(),
        args: Vec::new(),
        env: env.clone(),
    };
    let (scrubbed, secrets) = scrub_launch_spec(server, &spec);
    (scrubbed.env, secrets)
}

fn map_strings_to_btree(
    value: Option<&Value>,
    field: &str,
    key: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let Some(value) = value else {
        return Ok(out);
    };
    let Some(map) = value.as_object() else {
        return Err(format!(
            "server '{key}': '{field}' must be an object of strings"
        ));
    };
    for (name, item) in map {
        let Some(text) = item.as_str() else {
            return Err(format!(
                "server '{key}': '{field}' must be an object of strings"
            ));
        };
        out.insert(name.clone(), text.to_string());
    }
    Ok(out)
}

pub(super) fn btreemap_to_json(map: &BTreeMap<String, String>) -> Value {
    Value::Object(
        map.iter()
            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
            .collect(),
    )
}

fn vector_strings(value: Option<&Value>, field: &str, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(format!(
            "server '{key}': '{field}' must be a list of strings"
        ));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("server '{key}': '{field}' must be a list of strings"))
        })
        .collect()
}

pub(super) fn absolute_path_string(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn is_kalari_command(command: &str, args: &[String]) -> bool {
    let is_kalari = Path::new(command)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("kalari"));
    is_kalari && args.first().is_some_and(|arg| arg == "serve")
}

pub(super) fn detect_bypasses_impl(
    format: &dyn Format,
    context: &BypassContext<'_>,
) -> Result<Vec<Bypass>, String> {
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

    let mut bypasses = Vec::new();
    for (path, scope) in targets {
        let Some(text) = read_optional(&path)? else {
            continue;
        };
        let root = parse_root(&text, &path)?;
        let root_obj = root
            .object_value()
            .ok_or_else(|| format!("expected a JSON object in '{}'", path.display()))?;
        let servers = match format.servers_cst(&root_obj, false) {
            Ok(Some(servers)) => servers,
            Ok(None) => continue,
            Err(err) => return Err(format!("{}: {err}", path.display())),
        };
        let managed_keys = match (scope, managed) {
            (BypassScope::Project, Some(record))
                if Path::new(&record.target_path) == path.as_path() =>
            {
                Some(record.managed_keys.as_slice())
            }
            _ => None,
        };
        for prop in servers.properties() {
            let Some(key) = prop.decoded_name() else {
                continue;
            };
            let value = prop.to_serde_value().unwrap_or(Value::Null);
            let is_managed_kalari = format.is_kalari_entry(&value)
                && managed_keys.is_none_or(|keys| keys.iter().any(|managed| managed == &key));
            if !is_managed_kalari {
                bypasses.push(Bypass {
                    agent: format.name(),
                    scope,
                    path: path.clone(),
                    server_key: key,
                });
            }
        }
    }
    Ok(bypasses)
}

fn preview(
    format: &dyn Format,
    target: &Path,
    backup_path: Option<&Path>,
    scrubbed_originals: &BTreeMap<String, Value>,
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
    say(output, "+++ proposed")?;
    say(
        output,
        &format!("+ {KALARI_SERVER_KEY}: {}", pretty(kalari_entry)),
    )?;
    Ok(())
}

struct KeychainRollback<'a> {
    store: &'a dyn SecretStore,
    previous: Vec<(SecretRef, Option<String>)>,
}

impl<'a> KeychainRollback<'a> {
    fn new(store: &'a dyn SecretStore) -> Self {
        Self {
            store,
            previous: Vec::new(),
        }
    }

    fn set(&mut self, reference: &SecretRef, value: &str) -> Result<(), KalariError> {
        let previous = self.store.get(reference)?;
        self.store.set(reference, value)?;
        self.previous.push((reference.clone(), previous));
        Ok(())
    }

    fn keep(mut self) {
        self.previous.clear();
    }
}

impl Drop for KeychainRollback<'_> {
    fn drop(&mut self) {
        for (reference, previous) in &self.previous {
            let restored = match previous {
                Some(value) => self.store.set(reference, value),
                None => self.store.delete(reference),
            };
            if restored.is_err() {
                eprintln!("kalari connect: could not roll back keychain entry '{reference}'");
            }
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

    let original_text = read_optional(&target)?;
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
        format.validate_server_entry(key, value)?;
        let scrubbed = format.scrub_server_entry(key, value);
        for (reference, secret) in scrubbed.secrets {
            pending_secrets.insert(reference.account(), (reference, secret));
        }
        scrubbed_originals.insert(key.clone(), scrubbed.value);
    }

    let backup_path = original_text.as_ref().map(|_| {
        let extension = target
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| *ext == "jsonc")
            .unwrap_or("json");
        let target_hash = sha256_hex(target.to_string_lossy().as_bytes());
        let state_dir = std::path::absolute(request.state_dir)
            .unwrap_or_else(|_| request.state_dir.to_path_buf());
        state_dir.join("backups").join(format!(
            "{}-{}.{}",
            format.name(),
            &target_hash[..12],
            extension
        ))
    });

    let kalari_entry = format.kalari_entry(request.exe, &project_root, request.db_path);
    preview(
        format,
        &target,
        backup_path.as_deref(),
        &scrubbed_originals,
        &kalari_entry,
        output,
    )?;
    confirm(
        "Apply this configuration change?",
        request.assume_yes,
        input,
        output,
    )?;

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

    let mut stored_secrets = KeychainRollback::new(request.store);
    for (reference, secret) in pending_secrets.values() {
        stored_secrets.set(reference, secret).map_err(|err| {
            format!("cannot store secret '{reference}' in the OS keychain: {err}")
        })?;
    }

    if let (Some(path), Some(text)) = (&backup_path, &backup_text) {
        write_atomic(path, text.as_bytes())
            .map_err(|err| format!("failed to write backup '{}': {err}", path.display()))?;
    }
    if let Err(err) = write_atomic(&target, new_text.as_bytes()) {
        if let Some(path) = &backup_path {
            let _ = fs::remove_file(path);
        }
        return Err(format!("failed to write '{}': {err}", target.display()));
    }

    let record = ManagedConfig {
        project_root: project_root_str,
        agent: format.name().to_string(),
        target_path: target.to_string_lossy().into_owned(),
        managed_keys: vec![KALARI_SERVER_KEY.to_string()],
        scrubbed_originals,
        secret_refs: pending_secrets.keys().cloned().collect(),
        backup_path: backup_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        synced_sha256: sha256_hex(new_text.as_bytes()),
    };
    sidecar.entries.push(record);
    if let Err(err) = write_sidecar(request.state_dir, &sidecar) {
        match &original_text {
            Some(original) => {
                let _ = write_atomic(&target, original.as_bytes());
            }
            None => {
                let _ = fs::remove_file(&target);
            }
        }
        if let Some(path) = &backup_path {
            let _ = fs::remove_file(path);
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

fn collect_refs_value(value: &Value, refs: &mut BTreeMap<String, SecretRef>) {
    match value {
        Value::String(text) => {
            if let Ok(Some(reference)) = SecretRef::parse(text) {
                refs.insert(reference.account(), reference);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs_value(item, refs);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_refs_value(item, refs);
            }
        }
        _ => {}
    }
}

fn rewrite_value_refs(value: &mut Value, replacements: &BTreeMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Ok(Some(reference)) = SecretRef::parse(text)
                && let Some(new_value) = replacements.get(&reference.account())
            {
                *text = new_value.clone();
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_value_refs(item, replacements);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                rewrite_value_refs(item, replacements);
            }
        }
        _ => {}
    }
}

fn rewrite_cst_refs(node: &CstNode, replacements: &BTreeMap<String, String>) {
    if let Some(literal) = node.as_string_lit() {
        if let Ok(decoded) = literal.decoded_value()
            && let Ok(Some(reference)) = SecretRef::parse(&decoded)
            && let Some(new_value) = replacements.get(&reference.account())
            && let Ok(raw) = serde_json::to_string(new_value)
        {
            literal.set_raw_value(raw);
        }
    } else if let Some(object) = node.as_object() {
        for prop in object.properties() {
            if let Some(value) = prop.value() {
                rewrite_cst_refs(&value, replacements);
            }
        }
    } else if let Some(array) = node.as_array() {
        for element in array.elements() {
            rewrite_cst_refs(&element, replacements);
        }
    }
}

fn prompt_refill(
    refs: &BTreeMap<String, SecretRef>,
    target: &Path,
    store: &dyn SecretStore,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<BTreeMap<String, String>, String> {
    if refs.is_empty() {
        return Ok(BTreeMap::new());
    }
    say(
        output,
        &format!(
            "The restored configuration contains {} scrubbed secret reference(s):",
            refs.len()
        ),
    )?;
    for account in refs.keys() {
        say(output, &format!("  keychain:{account}"))?;
    }
    say(
        output,
        &format!(
            "PLAINTEXT WARNING: refilling writes secret values into '{}' in plaintext.",
            target.display()
        ),
    )?;
    write!(output, "Refill secrets from the OS keychain? [y/N]: ").map_err(write_failed)?;
    output.flush().map_err(write_failed)?;
    let mut line = String::new();
    let bytes = input
        .read_line(&mut line)
        .map_err(|err| format!("failed to read input: {err}"))?;
    let accepted = bytes > 0 && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    let mut replacements = BTreeMap::new();
    if !accepted {
        for account in refs.keys() {
            replacements.insert(account.clone(), String::new());
        }
        say(
            output,
            "Secrets will not be refilled; scrubbed values will be left empty.",
        )?;
        return Ok(replacements);
    }
    let mut refilled = 0usize;
    for (account, reference) in refs {
        match store.get(reference) {
            Ok(Some(secret)) => {
                replacements.insert(account.clone(), secret);
                refilled += 1;
            }
            Ok(None) => {
                say(
                    output,
                    &format!(
                        "Warning: no secret stored for 'keychain:{account}'; leaving it empty."
                    ),
                )?;
                replacements.insert(account.clone(), String::new());
            }
            Err(err) => {
                return Err(format!(
                    "cannot refill 'keychain:{account}' from the OS keychain: {err}"
                ));
            }
        }
    }
    say(
        output,
        &format!("Refilled {refilled} secret(s) from the OS keychain as plaintext."),
    )?;
    Ok(replacements)
}

pub(super) fn restore_impl(
    format: &dyn Format,
    request: &RestoreRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    let project_root = normalize_project_root(request.project_root)?;
    let project_root_str = project_root.to_string_lossy().into_owned();
    let _lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    let mut sidecar = read_sidecar(request.state_dir)?;
    let Some(index) = sidecar
        .entries
        .iter()
        .position(|entry| entry.project_root == project_root_str && entry.agent == format.name())
    else {
        return Err(format!(
            "no managed {} config recorded for '{}'; nothing to disconnect",
            format.name(),
            project_root.display()
        ));
    };
    let entry = sidecar.entries[index].clone();
    let target = PathBuf::from(&entry.target_path);
    let current_text = read_optional(&target)?;
    let current_sha = current_text
        .as_ref()
        .map(|text| sha256_hex(text.as_bytes()));
    let untouched = current_sha.as_deref() == Some(entry.synced_sha256.as_str());

    let (restored_text, summary) = if untouched {
        match &entry.backup_path {
            Some(backup_path) => {
                let backup_path = PathBuf::from(backup_path);
                let backup_text = read_optional(&backup_path)?.ok_or_else(|| {
                    format!(
                        "backup file '{}' is missing; cannot restore untouched config",
                        backup_path.display()
                    )
                })?;
                let root = parse_root(&backup_text, &backup_path)?;
                let _ = root_object(&root, &backup_path)?;
                let mut all_refs = BTreeMap::new();
                if let Some(value) = root.to_serde_value() {
                    collect_refs_value(&value, &mut all_refs);
                }
                let refs: BTreeMap<String, SecretRef> = all_refs
                    .into_iter()
                    .filter(|(account, _)| entry.secret_refs.contains(account))
                    .collect();
                let replacements = prompt_refill(&refs, &target, request.store, input, output)?;
                if refs.is_empty() {
                    (Some(backup_text), "restored untouched backup")
                } else {
                    if let Some(value) = root.value() {
                        rewrite_cst_refs(&value, &replacements);
                    }
                    (Some(root.to_string()), "restored untouched backup")
                }
            }
            None => (None, "removed Kalari-created config"),
        }
    } else {
        let current = current_text.as_deref().unwrap_or("{}\n");
        let root = parse_root(current, &target)?;
        let root_obj = root_object(&root, &target)?;
        let current_servers = format.servers_cst(&root_obj, false)?;
        let existing_keys: BTreeSet<String> = current_servers
            .as_ref()
            .map(|servers| {
                servers
                    .properties()
                    .iter()
                    .filter_map(|prop| prop.decoded_name())
                    .filter(|key| !entry.managed_keys.contains(key))
                    .collect()
            })
            .unwrap_or_default();
        let originals_to_add: BTreeMap<String, Value> = entry
            .scrubbed_originals
            .iter()
            .filter(|(key, _)| !existing_keys.contains(*key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut all_refs = BTreeMap::new();
        for value in originals_to_add.values() {
            collect_refs_value(value, &mut all_refs);
        }
        let refs: BTreeMap<String, SecretRef> = all_refs
            .into_iter()
            .filter(|(account, _)| entry.secret_refs.contains(account))
            .collect();
        let replacements = prompt_refill(&refs, &target, request.store, input, output)?;
        let originals: BTreeMap<String, Value> = originals_to_add
            .into_iter()
            .map(|(key, mut value)| {
                rewrite_value_refs(&mut value, &replacements);
                (key, value)
            })
            .collect();
        if current_servers.is_none() && originals.is_empty() {
            match &current_text {
                Some(text) => (
                    Some(text.clone()),
                    "removed Kalari entries and preserved hand edits",
                ),
                None => (None, "removed Kalari-created config"),
            }
        } else {
            let servers = match current_servers {
                Some(servers) => servers,
                None => format.servers_cst(&root_obj, true)?.ok_or_else(|| {
                    format!("cannot create server section in '{}'", target.display())
                })?,
            };
            for key in &entry.managed_keys {
                if let Some(prop) = servers.get(key) {
                    prop.remove();
                }
            }
            for (key, value) in &originals {
                servers.append(key, value_to_input(value));
            }
            (
                Some(root.to_string()),
                "removed Kalari entries and preserved hand edits",
            )
        }
    };

    match &restored_text {
        Some(text) => {
            write_atomic(&target, text.as_bytes())
                .map_err(|err| format!("failed to write '{}': {err}", target.display()))?;
        }
        None => match fs::remove_file(&target) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("failed to remove '{}': {err}", target.display())),
        },
    }

    sidecar.entries.remove(index);
    if let Err(err) = write_sidecar(request.state_dir, &sidecar) {
        // Keep target and sidecar consistent if the sidecar update fails.
        match &current_text {
            Some(current) => {
                let _ = write_atomic(&target, current.as_bytes());
            }
            None => {
                let _ = fs::remove_file(&target);
            }
        }
        return Err(err);
    }
    if let Some(backup_path) = &entry.backup_path
        && let Err(err) = fs::remove_file(backup_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        say(
            output,
            &format!("Warning: could not remove backup '{}': {err}", backup_path),
        )?;
    }

    say(
        output,
        &format!(
            "Restored {} config at '{}' ({summary}).",
            format.name(),
            target.display()
        ),
    )
}
