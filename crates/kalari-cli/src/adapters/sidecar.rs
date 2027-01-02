//! `managed-configs.json` sidecar state persisted beside `kalari.db`.

use super::safe_fs::{read_optional_beneath, remove_file_beneath, write_atomic_beneath};
use kalari_core::sha256_hex;
use kalari_storage::write_atomic;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// File holding the sidecar state beside `kalari.db`.
pub const SIDECAR_FILE: &str = "managed-configs.json";

/// Secret-free marker written while a target file and sidecar commit are in flight.
pub const PENDING_SIDECAR_FILE: &str = "managed-configs.pending.json";

const SIDECAR_VERSION: u32 = 1;
pub(super) const PENDING_SIDECAR_VERSION: u32 = 1;

/// How Kalari edits a target configuration file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditMode {
    /// Replace all entries in the server section with Kalari and keep a scrubbed backup.
    #[default]
    ReplaceServers,
    /// Insert or update only Kalari's owned route without removing unrelated servers
    /// or creating a full mixed-settings backup.
    Additive,
}

/// One connected project/agent target recorded in `managed-configs.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedConfig {
    pub project_root: String,
    /// Original owner agent. Also names the backup file for this record.
    pub agent: String,
    /// Connected consumers of the owned entry. Empty on legacy single-owner
    /// records, where `agent` is the only consumer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumers: Vec<String>,
    pub target_path: String,
    /// Dotted location of the owned server section (e.g. `"mcpServers"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_section: Option<String>,
    /// Whether this target was edited in replace-servers or additive mode.
    #[serde(default)]
    pub edit_mode: EditMode,
    /// Whether the target file already existed before Kalari edited it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_existed: Option<bool>,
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

impl ManagedConfig {
    /// Unique connected consumers, falling back to the legacy owner agent.
    pub fn effective_consumers(&self) -> Vec<String> {
        let mut consumers = Vec::new();
        if self.consumers.is_empty() {
            if !self.agent.is_empty() {
                consumers.push(self.agent.clone());
            }
        } else {
            for consumer in &self.consumers {
                if !consumer.is_empty() && !consumers.contains(consumer) {
                    consumers.push(consumer.clone());
                }
            }
        }
        consumers
    }

    pub fn has_consumer(&self, agent: &str) -> bool {
        self.effective_consumers()
            .iter()
            .any(|consumer| consumer == agent)
    }

    /// Upgrade a verified legacy single-owner record to an explicit consumer list.
    pub fn ensure_consumers_upgraded(&mut self) {
        if self.consumers.is_empty() {
            self.consumers = self.effective_consumers();
        }
    }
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

/// Path of the pending sidecar commit marker under the Kalari state directory.
pub fn pending_sidecar_path(state_dir: &Path) -> PathBuf {
    state_dir.join(PENDING_SIDECAR_FILE)
}

/// Secret-free marker persisted before mutating a target file so a crash
/// before the sidecar write is detected on restart as a conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PendingSidecarCommit {
    pub version: u32,
    pub operation: String,
    pub agent: String,
    pub project_root: String,
    pub target_path: String,
    pub section: String,
    pub managed_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub before_revision: Option<String>,
    pub after_revision: Option<String>,
}

/// Refuse to rewrite any target if an incomplete sidecar commit marker remains.
pub(super) fn ensure_no_pending_commit(state_dir: &Path) -> Result<(), String> {
    let path = pending_sidecar_path(state_dir);
    let Some(raw) = read_optional_beneath(state_dir, &path)? else {
        return Ok(());
    };
    match serde_json::from_str::<PendingSidecarCommit>(&raw) {
        Ok(pending) if pending.version == PENDING_SIDECAR_VERSION => {
            let target_state = describe_pending_target_state(&pending);
            let backup_note = match &pending.backup_path {
                Some(backup) => format!("; backup path '{backup}'"),
                None => String::new(),
            };
            Err(format!(
                "conflict: incomplete sidecar commit detected for {} target '{}' (operation '{}', {target_state}{backup_note}); inspect the target and backup, restore or confirm the desired state, then remove '{}' before retrying",
                pending.agent,
                pending.target_path,
                pending.operation,
                path.display()
            ))
        }
        Ok(pending) => Err(format!(
            "conflict: incomplete sidecar commit marker '{}' has unsupported version {} (expected {PENDING_SIDECAR_VERSION}); inspect and resolve it before rewriting",
            path.display(),
            pending.version
        )),
        Err(_) => Err(format!(
            "conflict: incomplete sidecar commit marker '{}' is present and unreadable; inspect and resolve it before rewriting",
            path.display()
        )),
    }
}

fn describe_pending_target_state(pending: &PendingSidecarCommit) -> &'static str {
    let project_root = Path::new(&pending.project_root);
    let target = Path::new(&pending.target_path);
    let current_rev = match read_optional_beneath(project_root, target) {
        Ok(Some(text)) => Some(sha256_hex(text.as_bytes())),
        Ok(None) => None,
        Err(_) => return "target could not be inspected",
    };
    if current_rev == pending.after_revision {
        "target matches post-edit revision"
    } else if current_rev == pending.before_revision {
        "target still matches pre-edit revision"
    } else {
        "target differs from both recorded revisions"
    }
}

/// Parameters for the shared three-step commit protocol (pending marker, target write,
/// sidecar write) with deterministic fault injection and safe compensation.
pub(super) struct TargetSidecarCommit<'a> {
    pub state_dir: &'a Path,
    pub project_root: &'a Path,
    pub target_path: &'a Path,
    pub previous_text: Option<&'a str>,
    pub new_text: Option<&'a str>,
    pub new_backup: Option<(&'a Path, &'a str)>,
    pub pending: PendingSidecarCommit,
    pub sidecar: &'a SidecarFile,
    pub fault: Option<super::ApplyFault>,
}

/// Result of `commit_target_and_sidecar` when an error occurs: indicates whether
/// compensation restored the previous target (so callers may roll back keychain writes)
/// or whether recovery artifacts and keychain secrets must be preserved.
pub(super) struct CommitError {
    pub message: String,
    pub keep_secrets: bool,
}

/// Atomically persist the pending marker, optional new backup, target file, and sidecar.
/// Compensates the target and cleans up newly created backup/marker only when compensation
/// succeeds; preserves all recovery state if compensation fails or a crash is simulated.
pub(super) fn commit_target_and_sidecar(
    commit: TargetSidecarCommit<'_>,
) -> Result<(), CommitError> {
    let fail = |message: String, keep_secrets: bool| CommitError {
        message,
        keep_secrets,
    };

    if let Some((backup_path, _)) = commit.new_backup
        && backup_path.exists()
    {
        return Err(fail(
            format!(
                "refusing to overwrite existing unowned backup '{}'; inspect or remove it before retrying",
                backup_path.display()
            ),
            false,
        ));
    }

    write_pending_commit(commit.state_dir, &commit.pending).map_err(|err| fail(err, false))?;

    if let Some((path, text)) = commit.new_backup
        && let Err(err) = write_atomic_beneath(commit.state_dir, path, text.as_bytes())
    {
        let _ = clear_pending_commit(commit.state_dir);
        return Err(fail(
            format!("failed to write backup '{}': {err}", path.display()),
            false,
        ));
    }

    let target_result = match commit.new_text {
        Some(text) => {
            write_atomic_beneath(commit.project_root, commit.target_path, text.as_bytes())
                .map_err(|err| format!("failed to write '{}': {err}", commit.target_path.display()))
        }
        None => remove_file_beneath(commit.project_root, commit.target_path),
    };
    if let Err(err) = target_result {
        // `write_atomic_beneath` can fail after rename (e.g. directory sync), so
        // compensate before removing any backup or marker.
        return Err(compensate_after_target_mutation(&commit, err));
    }

    if commit.fault == Some(super::ApplyFault::CrashAfterTargetWrite) {
        return Err(fail(
            "simulated crash after target write (incomplete sidecar commit)".to_string(),
            true,
        ));
    }

    let sidecar_result = match commit.fault {
        Some(super::ApplyFault::SidecarWrite) => Err("simulated sidecar write failure".to_string()),
        _ => write_sidecar(commit.state_dir, commit.sidecar),
    };
    if let Err(err) = sidecar_result {
        return Err(compensate_after_target_mutation(&commit, err));
    }

    clear_pending_commit(commit.state_dir).map_err(|err| fail(err, true))?;
    Ok(())
}

fn compensate_after_target_mutation(commit: &TargetSidecarCommit<'_>, err: String) -> CommitError {
    // If the target still equals the pre-edit text (e.g. a transient file lock
    // blocked the rename before anything changed), skip rewriting and clean up.
    let already_unchanged = read_optional_beneath(commit.project_root, commit.target_path)
        .ok()
        .is_some_and(|current| current.as_deref() == commit.previous_text);
    let restored = if already_unchanged {
        Ok(())
    } else {
        super::restore_previous_target(
            commit.project_root,
            commit.target_path,
            commit.previous_text,
        )
    };
    match restored {
        Ok(()) => {
            if let Some((path, _)) = commit.new_backup {
                let _ = remove_file_beneath(commit.state_dir, path);
            }
            let _ = clear_pending_commit(commit.state_dir);
            CommitError {
                message: err,
                keep_secrets: false,
            }
        }
        Err(restore_err) => CommitError {
            message: format!(
                "{err}; compensation also failed ({restore_err}); backup and pending commit marker were preserved"
            ),
            keep_secrets: true,
        },
    }
}

pub(super) fn write_pending_commit(
    state_dir: &Path,
    pending: &PendingSidecarCommit,
) -> Result<(), String> {
    let path = pending_sidecar_path(state_dir);
    let mut text = serde_json::to_string_pretty(pending)
        .map_err(|err| format!("cannot serialize '{PENDING_SIDECAR_FILE}': {err}"))?;
    text.push('\n');
    write_atomic_beneath(state_dir, &path, text.as_bytes())
        .map_err(|err| format!("failed to write '{}': {err}", path.display()))
}

pub(super) fn clear_pending_commit(state_dir: &Path) -> Result<(), String> {
    let path = pending_sidecar_path(state_dir);
    remove_file_beneath(state_dir, &path)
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
