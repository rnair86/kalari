//! `managed-configs.json` sidecar state persisted beside `kalari.db`.

use kalari_storage::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
pub(super) struct SidecarFile {
    pub(super) version: u32,
    #[serde(default)]
    pub(super) entries: Vec<ManagedConfig>,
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

pub(super) fn read_sidecar(state_dir: &Path) -> Result<SidecarFile, String> {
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

pub(super) fn write_sidecar(state_dir: &Path, sidecar: &SidecarFile) -> Result<(), String> {
    let path = sidecar_path(state_dir);
    let mut text = serde_json::to_string_pretty(sidecar)
        .map_err(|err| format!("cannot serialize '{}': {err}", path.display()))?;
    text.push('\n');
    write_atomic(&path, text.as_bytes())
        .map_err(|err| format!("failed to write '{}': {err}", path.display()))
}
