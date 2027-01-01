//! `managed-configs.json` sidecar state persisted beside `kalari.db`.

use kalari_core::sha256_hex;
use kalari_storage::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// File holding the sidecar state beside `kalari.db`.
pub const SIDECAR_FILE: &str = "managed-configs.json";

const SIDECAR_VERSION: u32 = 1;

/// One connected project/agent target recorded in `managed-configs.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedConfig {
    pub project_root: String,
    pub agent: String,
    pub target_path: String,
    pub managed_keys: Vec<String>,
    /// Exact server entries Kalari installed, keyed by managed server key.
    #[serde(default)]
    pub managed_entries: BTreeMap<String, Value>,
    pub scrubbed_originals: BTreeMap<String, Value>,
    /// `keychain:<server>/<var>` accounts created while scrubbing this config.
    #[serde(default)]
    pub secret_refs: Vec<String>,
    pub backup_path: Option<String>,
    pub synced_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SidecarFile {
    pub(super) version: u32,
    #[serde(default)]
    pub(crate) entries: Vec<ManagedConfig>,
}

impl Default for SidecarFile {
    fn default() -> Self {
        Self {
            version: SIDECAR_VERSION,
            entries: Vec::new(),
        }
    }
}

/// Path of the sidecar file under the Kalari state directory.
pub fn sidecar_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SIDECAR_FILE)
}

/// Expected backup path for an agent target under `state_dir/backups`.
pub(crate) fn backup_path_for(state_dir: &Path, agent: &str, target: &Path) -> PathBuf {
    let extension = target
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| *ext == "jsonc")
        .unwrap_or("json");
    let target_hash = sha256_hex(target.to_string_lossy().as_bytes());
    let state_dir = std::path::absolute(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
    state_dir
        .join("backups")
        .join(format!("{}-{}.{}", agent, &target_hash[..12], extension))
}

pub(super) fn read_sidecar(state_dir: &Path) -> Result<SidecarFile, String> {
    let path = sidecar_path(state_dir);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SidecarFile::default());
        }
        Err(err) => return Err(format!("cannot read '{}': {err}", path.display())),
    };
    parse_sidecar(&text, state_dir)
}

pub(crate) fn parse_sidecar(text: &str, state_dir: &Path) -> Result<SidecarFile, String> {
    let path = sidecar_path(state_dir);
    let sidecar: SidecarFile = serde_json::from_str(text).map_err(|err| {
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

/// The text `write_sidecar` stores.
pub(super) fn sidecar_text_for(sidecar: &SidecarFile) -> Result<String, String> {
    let mut text = serde_json::to_string_pretty(sidecar)
        .map_err(|err| format!("cannot serialize '{SIDECAR_FILE}': {err}"))?;
    text.push('\n');
    Ok(text)
}

pub(super) fn write_sidecar(state_dir: &Path, sidecar: &SidecarFile) -> Result<(), String> {
    let path = sidecar_path(state_dir);
    let text = sidecar_text_for(sidecar)?;
    write_atomic(&path, text.as_bytes())
        .map_err(|err| format!("failed to write '{}': {err}", path.display()))
}
