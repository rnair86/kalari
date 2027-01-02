//! Journal schema, strict validation, and atomic marker persistence.

use crate::adapters::safe_fs::{
    read_bytes_optional_beneath, read_optional_beneath, validate_beneath, write_atomic_beneath,
};
use crate::adapters::{
    DatabaseEdit, Rebind, SIDECAR_FILE, TargetPatch, locations_match, resolve_location,
};
use crate::migration::MigrationPlan;
use kalari_core::sha256_hex;
use kalari_skills::store::SkillStore;
use kalari_storage::{MIGRATION_JOURNAL_FILE, MIGRATION_JOURNAL_VERSION, MigrationLease};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalRole {
    Destination,
    Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationPhase {
    Prepared,
    SwitchingFiles,
    SwitchingTargets,
    Verifying,
    Completed,
    RollingBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Applied,
    Reverted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileStepKind {
    Database,
    Companion,
    Sidecar,
    SkillPackage { digest: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStep {
    pub relative_path: PathBuf,
    #[serde(flatten)]
    pub kind: FileStepKind,
    pub expected_revision: Option<String>,
    pub status: StepStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetEdit {
    pub agent: String,
    pub section: String,
    pub key: String,
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetStep {
    pub project_root: PathBuf,
    pub path: PathBuf,
    pub before_revision: String,
    pub after_revision: String,
    pub edits: Vec<TargetEdit>,
    pub status: StepStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationJournal {
    pub version: u32,
    pub operation_id: String,
    pub role: JournalRole,
    pub phase: MigrationPhase,
    pub source_db: PathBuf,
    pub destination_db: PathBuf,
    pub staged_root: PathBuf,
    pub files: Vec<FileStep>,
    pub targets: Vec<TargetStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SourceMarker {
    pub version: u32,
    pub operation_id: String,
    pub role: JournalRole,
    pub phase: MigrationPhase,
    pub journal_path: PathBuf,
}

impl TargetStep {
    pub(super) fn to_patch(&self) -> Result<TargetPatch, String> {
        let mut edits = Vec::with_capacity(self.edits.len());
        for edit in &self.edits {
            let section: &'static str = match (edit.agent.as_str(), edit.section.as_str()) {
                ("claude-code", "mcpServers") => "mcpServers",
                ("muse-code", "mcpServers") => "mcpServers",
                ("opencode", "mcp.servers") => "mcp.servers",
                _ => {
                    return Err(format!(
                        "corrupt recovery record: unsupported agent section '{}.{}'",
                        edit.agent, edit.section
                    ));
                }
            };
            edits.push(DatabaseEdit {
                agent: edit.agent.clone(),
                section,
                key: edit.key.clone(),
                before: edit.before.clone(),
                after: edit.after.clone(),
            });
        }
        Ok(TargetPatch {
            project_root: self.project_root.clone(),
            path: self.path.clone(),
            before_revision: self.before_revision.clone(),
            after_revision: self.after_revision.clone(),
            edits,
        })
    }
}

/// Persist the initial migration journal and source marker after staging and
/// preparing agent edits, before any live file is replaced.
pub fn prepare_journal(
    lease: &MigrationLease,
    plan: &MigrationPlan,
    rebind: &Rebind,
    staged_root: &Path,
    operation_id: &str,
) -> Result<MigrationJournal, String> {
    lease
        .require_held(&plan.source)
        .and_then(|()| lease.require_held(&plan.destination))
        .map_err(|err| err.to_string())?;
    validate_operation_id(operation_id)?;

    let source_root = parent_of(&plan.source)?;
    let destination_root = parent_of(&plan.destination)?;
    let expected_staged = destination_root.join(format!(".staging-{operation_id}"));
    reject_link_chain(destination_root, staged_root)?;
    if !locations_match(staged_root, &expected_staged) || !staged_root.is_dir() {
        return Err(format!(
            "'{}' is not the verified staging folder for operation '{operation_id}'",
            staged_root.display()
        ));
    }

    if let Some(sidecar_text) = &rebind.sidecar {
        write_atomic_beneath(
            staged_root,
            &staged_root.join(SIDECAR_FILE),
            sidecar_text.as_bytes(),
        )?;
    }

    let mut files = Vec::new();
    let db_name = plan
        .destination
        .file_name()
        .ok_or_else(|| format!("'{}' does not name a file", plan.destination.display()))?;
    let db_rel = PathBuf::from(db_name);
    let staged_db = staged_root.join(&db_rel);
    let db_bytes = read_bytes_optional_beneath(staged_root, &staged_db)?
        .ok_or_else(|| format!("staged database '{}' is missing", staged_db.display()))?;
    files.push(FileStep {
        relative_path: db_rel,
        kind: FileStepKind::Database,
        expected_revision: Some(sha256_hex(&db_bytes)),
        status: StepStatus::Pending,
    });

    for companion in &plan.companions {
        let relative = strict_relative(source_root, &companion.path)?;
        if rebind.sidecar.is_some() && relative == Path::new(SIDECAR_FILE) {
            continue;
        }
        match &companion.expected_revision {
            Some(expected) => {
                validate_sha256(expected)?;
                let staged_path = staged_root.join(&relative);
                let bytes = read_bytes_optional_beneath(staged_root, &staged_path)?
                    .ok_or_else(|| format!("staged file '{}' is missing", staged_path.display()))?;
                if sha256_hex(&bytes) != *expected {
                    return Err(format!(
                        "staged file '{}' does not match expected revision",
                        staged_path.display()
                    ));
                }
                files.push(FileStep {
                    relative_path: relative,
                    kind: FileStepKind::Companion,
                    expected_revision: Some(expected.clone()),
                    status: StepStatus::Pending,
                });
            }
            None => {
                let digest = relative
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| format!("invalid skill package path '{}'", relative.display()))?
                    .to_string();
                validate_sha256(&digest)?;
                let skills_root = skills_root_for(staged_root, &relative)?;
                SkillStore::new(skills_root)
                    .verify(&digest)
                    .map_err(|err| format!("staged skill package '{digest}' is invalid: {err}"))?;
                files.push(FileStep {
                    relative_path: relative,
                    kind: FileStepKind::SkillPackage { digest },
                    expected_revision: None,
                    status: StepStatus::Pending,
                });
            }
        }
    }

    if let Some(sidecar_text) = &rebind.sidecar {
        files.push(FileStep {
            relative_path: PathBuf::from(SIDECAR_FILE),
            kind: FileStepKind::Sidecar,
            expected_revision: Some(sha256_hex(sidecar_text.as_bytes())),
            status: StepStatus::Pending,
        });
    }

    let mut targets = Vec::with_capacity(rebind.patches.len());
    for patch in &rebind.patches {
        validate_beneath(&patch.project_root, &patch.path)?;
        validate_sha256(&patch.before_revision)?;
        validate_sha256(&patch.after_revision)?;
        targets.push(TargetStep {
            project_root: patch.project_root.clone(),
            path: patch.path.clone(),
            before_revision: patch.before_revision.clone(),
            after_revision: patch.after_revision.clone(),
            edits: patch
                .edits
                .iter()
                .map(|edit| TargetEdit {
                    agent: edit.agent.clone(),
                    section: edit.section.to_string(),
                    key: edit.key.clone(),
                    before: edit.before.clone(),
                    after: edit.after.clone(),
                })
                .collect(),
            status: StepStatus::Pending,
        });
    }

    let journal = MigrationJournal {
        version: MIGRATION_JOURNAL_VERSION,
        operation_id: operation_id.to_string(),
        role: JournalRole::Destination,
        phase: MigrationPhase::Prepared,
        source_db: plan.source.clone(),
        destination_db: plan.destination.clone(),
        staged_root: expected_staged,
        files,
        targets,
    };
    validate_journal(&journal, destination_root)?;
    if let Err(err) = persist_markers(&journal) {
        if !destination_root.join(MIGRATION_JOURNAL_FILE).exists() {
            let _ = crate::adapters::safe_fs::remove_file_beneath(
                source_root,
                &source_root.join(MIGRATION_JOURNAL_FILE),
            );
        }
        return Err(err);
    }
    Ok(journal)
}

/// Load and validate the durable migration journal from `destination_root`.
pub fn load_journal(destination_root: &Path) -> Result<MigrationJournal, String> {
    let journal_path = destination_root.join(MIGRATION_JOURNAL_FILE);
    let raw = read_optional_beneath(destination_root, &journal_path)?.ok_or_else(|| {
        format!(
            "no migration recovery record found at '{}'",
            journal_path.display()
        )
    })?;
    let journal: MigrationJournal = serde_json::from_str(&raw).map_err(|_| {
        format!(
            "corrupt recovery record '{}': invalid JSON",
            journal_path.display()
        )
    })?;
    validate_journal(&journal, destination_root)?;

    let source_root = parent_of(&journal.source_db)?;
    let source_marker_path = source_root.join(MIGRATION_JOURNAL_FILE);
    match read_optional_beneath(source_root, &source_marker_path)? {
        Some(marker_raw) => {
            let marker: SourceMarker = serde_json::from_str(&marker_raw).map_err(|_| {
                format!(
                    "corrupt recovery record '{}': invalid JSON",
                    source_marker_path.display()
                )
            })?;
            if marker.version != MIGRATION_JOURNAL_VERSION
                || marker.role != JournalRole::Source
                || marker.operation_id != journal.operation_id
                || !locations_match(&marker.journal_path, &journal_path)
            {
                return Err(format!(
                    "recovery conflict: source marker '{}' does not match operation '{}'",
                    source_marker_path.display(),
                    journal.operation_id
                ));
            }
        }
        None if journal.phase == MigrationPhase::RollingBack
            && journal
                .files
                .iter()
                .all(|f| f.status == StepStatus::Reverted)
            && journal
                .targets
                .iter()
                .all(|t| t.status == StepStatus::Reverted) => {}
        None => {
            return Err(format!(
                "missing source recovery marker '{}' for operation '{}'",
                source_marker_path.display(),
                journal.operation_id
            ));
        }
    }

    Ok(journal)
}

/// Persist the source marker first, then the destination journal, so the source
/// root is always blocked before destination state advances and marked retired
/// before destination is marked completed.
pub(super) fn persist_markers(journal: &MigrationJournal) -> Result<(), String> {
    let destination_root = parent_of(&journal.destination_db)?;
    let source_root = parent_of(&journal.source_db)?;
    let dest_path = destination_root.join(MIGRATION_JOURNAL_FILE);
    let source_path = source_root.join(MIGRATION_JOURNAL_FILE);

    let marker = SourceMarker {
        version: journal.version,
        operation_id: journal.operation_id.clone(),
        role: JournalRole::Source,
        phase: journal.phase,
        journal_path: dest_path.clone(),
    };
    let source_bytes = serde_json::to_vec_pretty(&marker)
        .map_err(|err| format!("failed to serialize source migration marker: {err}"))?;
    write_atomic_beneath(source_root, &source_path, &source_bytes)?;

    let dest_bytes = serde_json::to_vec_pretty(journal)
        .map_err(|err| format!("failed to serialize migration journal: {err}"))?;
    write_atomic_beneath(destination_root, &dest_path, &dest_bytes)?;
    Ok(())
}

/// Ensure the source marker reflects `Completed` if a previous completion
/// crashed between writing the two markers.
pub(super) fn reconcile_completed_source_marker(journal: &MigrationJournal) -> Result<(), String> {
    let source_root = parent_of(&journal.source_db)?;
    let destination_root = parent_of(&journal.destination_db)?;
    let source_path = source_root.join(MIGRATION_JOURNAL_FILE);
    let needs_write = match read_optional_beneath(source_root, &source_path)? {
        Some(raw) => serde_json::from_str::<SourceMarker>(&raw)
            .map(|marker| marker.phase != MigrationPhase::Completed)
            .unwrap_or(true),
        None => true,
    };
    if needs_write {
        let marker = SourceMarker {
            version: journal.version,
            operation_id: journal.operation_id.clone(),
            role: JournalRole::Source,
            phase: MigrationPhase::Completed,
            journal_path: destination_root.join(MIGRATION_JOURNAL_FILE),
        };
        let bytes = serde_json::to_vec_pretty(&marker)
            .map_err(|err| format!("failed to serialize source migration marker: {err}"))?;
        write_atomic_beneath(source_root, &source_path, &bytes)?;
    }
    Ok(())
}

pub(super) fn validate_journal(
    journal: &MigrationJournal,
    destination_root: &Path,
) -> Result<(), String> {
    if journal.version != MIGRATION_JOURNAL_VERSION {
        return Err(format!(
            "corrupt recovery record: unsupported version {}",
            journal.version
        ));
    }
    validate_operation_id(&journal.operation_id)?;
    if journal.role != JournalRole::Destination {
        return Err("corrupt recovery record: expected destination journal role".to_string());
    }
    if !journal.source_db.is_absolute() || !journal.destination_db.is_absolute() {
        return Err("corrupt recovery record: database paths must be absolute".to_string());
    }
    let source_root = parent_of(&journal.source_db)?;
    let journal_dest_root = parent_of(&journal.destination_db)?;
    if !locations_match(journal_dest_root, destination_root) {
        return Err("corrupt recovery record: destination root mismatch".to_string());
    }
    if roots_overlap(source_root, journal_dest_root) {
        return Err("corrupt recovery record: source and destination roots overlap".to_string());
    }
    let expected_staged = destination_root.join(format!(".staging-{}", journal.operation_id));
    if !locations_match(&journal.staged_root, &expected_staged) {
        return Err("corrupt recovery record: staging root escapes destination".to_string());
    }
    if journal.files.is_empty() {
        return Err("corrupt recovery record: file list is empty".to_string());
    }
    for step in &journal.files {
        validate_relative_path(&step.relative_path)?;
        match &step.kind {
            FileStepKind::Database | FileStepKind::Companion | FileStepKind::Sidecar => {
                let rev = step.expected_revision.as_deref().ok_or_else(|| {
                    format!(
                        "corrupt recovery record: missing revision for '{}'",
                        step.relative_path.display()
                    )
                })?;
                validate_sha256(rev)?;
            }
            FileStepKind::SkillPackage { digest } => {
                validate_sha256(digest)?;
                let expected = Path::new("skills").join(digest);
                if step.relative_path != expected {
                    return Err(format!(
                        "corrupt recovery record: skill package path '{}' must be '{}'",
                        step.relative_path.display(),
                        expected.display()
                    ));
                }
            }
        }
    }
    for target in &journal.targets {
        if !target.project_root.is_absolute() || !target.path.is_absolute() {
            return Err("corrupt recovery record: target paths must be absolute".to_string());
        }
        validate_beneath(&target.project_root, &target.path)?;
        validate_sha256(&target.before_revision)?;
        validate_sha256(&target.after_revision)?;
        if target.edits.is_empty() {
            return Err("corrupt recovery record: target has no edits".to_string());
        }
        let _ = target.to_patch()?;
        let rel_target = target
            .path
            .strip_prefix(&target.project_root)
            .map_err(|_| {
                format!(
                    "corrupt recovery record: target '{}' escapes project root",
                    target.path.display()
                )
            })?;
        for edit in &target.edits {
            let valid_target = match edit.agent.as_str() {
                "claude-code" | "muse-code" => rel_target == Path::new(".mcp.json"),
                "opencode" => {
                    rel_target == Path::new("opencode.json")
                        || rel_target == Path::new("opencode.jsonc")
                }
                _ => false,
            };
            if !valid_target {
                return Err(format!(
                    "corrupt recovery record: unsupported target '{}' for agent '{}'",
                    target.path.display(),
                    edit.agent
                ));
            }
            let before_path: String = serde_json::from_str(&edit.before).map_err(|_| {
                "corrupt recovery record: edit 'before' is not a JSON string".to_string()
            })?;
            let after_path: String = serde_json::from_str(&edit.after).map_err(|_| {
                "corrupt recovery record: edit 'after' is not a JSON string".to_string()
            })?;
            if !locations_match(Path::new(&before_path), &journal.source_db)
                || !locations_match(Path::new(&after_path), &journal.destination_db)
            {
                return Err(
                    "corrupt recovery record: target edit does not match migration databases"
                        .to_string(),
                );
            }
        }
    }
    Ok(())
}

fn roots_overlap(a: &Path, b: &Path) -> bool {
    let a = resolve_location(a).unwrap_or_else(|| a.to_path_buf());
    let b = resolve_location(b).unwrap_or_else(|| b.to_path_buf());
    if locations_match(&a, &b) {
        return true;
    }
    #[cfg(windows)]
    {
        let a_str = a.to_string_lossy().to_ascii_lowercase();
        let b_str = b.to_string_lossy().to_ascii_lowercase();
        let a_norm = PathBuf::from(a_str);
        let b_norm = PathBuf::from(b_str);
        a_norm.starts_with(&b_norm) || b_norm.starts_with(&a_norm)
    }
    #[cfg(not(windows))]
    {
        a.starts_with(&b) || b.starts_with(&a)
    }
}

pub(super) fn validate_operation_id(operation_id: &str) -> Result<(), String> {
    if operation_id.is_empty()
        || !operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(format!("'{operation_id}' is not a valid operation ID"));
    }
    Ok(())
}

pub(super) fn validate_sha256(hash: &str) -> Result<(), String> {
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("corrupt recovery record: invalid SHA-256 digest".to_string());
    }
    Ok(())
}

pub(super) fn validate_relative_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("corrupt recovery record: empty relative path".to_string());
    }
    let has_invalid = path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)));
    if has_invalid {
        return Err(format!(
            "corrupt recovery record: '{}' escapes its root",
            path.display()
        ));
    }
    Ok(())
}

fn strict_relative(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| format!("'{}' is outside '{}'", path.display(), root.display()))?;
    validate_relative_path(relative)?;
    Ok(relative.to_path_buf())
}

pub(super) fn skills_root_for(root: &Path, relative_pkg: &Path) -> Result<PathBuf, String> {
    let first = relative_pkg
        .components()
        .next()
        .ok_or_else(|| format!("invalid skill package path '{}'", relative_pkg.display()))?;
    Ok(root.join(first))
}

pub(super) fn parent_of(path: &Path) -> Result<&Path, String> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("'{}' does not have a parent folder", path.display()))
}

pub(super) fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Reject symlinks or Windows reparse points on every component from `root`
/// through `path`, ensuring directory operations cannot escape `root`.
pub(super) fn reject_link_chain(root: &Path, path: &Path) -> Result<(), String> {
    let root_abs = std::path::absolute(root)
        .map_err(|err| format!("cannot resolve '{}': {err}", root.display()))?;
    let path_abs = std::path::absolute(path)
        .map_err(|err| format!("cannot resolve '{}': {err}", path.display()))?;
    let relative = path_abs.strip_prefix(&root_abs).map_err(|_| {
        format!(
            "path '{}' is outside '{}'",
            path_abs.display(),
            root_abs.display()
        )
    })?;
    let mut current = root_abs;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                current.push(name);
                match std::fs::symlink_metadata(&current) {
                    Ok(meta) if is_symlink_or_reparse(&meta) => {
                        return Err(format!(
                            "refusing to traverse symlink or reparse point '{}'",
                            current.display()
                        ));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => {
                        return Err(format!("cannot inspect '{}': {err}", current.display()));
                    }
                }
            }
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "path '{}' contains an unsupported component",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Check that the source marker for a completed migration also records
/// `MigrationPhase::Completed`, failing if it is missing, corrupt, or still in
/// an earlier phase.
pub fn verify_source_completed(journal: &MigrationJournal) -> Result<(), String> {
    let source_root = parent_of(&journal.source_db)?;
    let source_path = source_root.join(MIGRATION_JOURNAL_FILE);
    let raw = read_optional_beneath(source_root, &source_path)?.ok_or_else(|| {
        format!(
            "missing source recovery marker '{}' for operation '{}'",
            source_path.display(),
            journal.operation_id
        )
    })?;
    let marker: SourceMarker = serde_json::from_str(&raw).map_err(|_| {
        format!(
            "corrupt recovery record '{}': invalid JSON",
            source_path.display()
        )
    })?;
    if marker.phase != MigrationPhase::Completed {
        return Err(format!(
            "recovery conflict: source marker '{}' is in phase '{:?}', expected 'Completed'; run 'kalari migrate-data --resume'",
            source_path.display(),
            marker.phase
        ));
    }
    Ok(())
}

/// Remove a directory strictly beneath `root` after verifying no component is a
/// symlink or Windows reparse point.
pub fn remove_dir_beneath(root: &Path, dir: &Path) -> Result<(), String> {
    reject_link_chain(root, dir)?;
    match std::fs::symlink_metadata(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot inspect '{}': {err}", dir.display())),
        Ok(meta) if is_symlink_or_reparse(&meta) => Err(format!(
            "refusing to remove symlink or reparse point '{}'",
            dir.display()
        )),
        Ok(_) => {
            std::fs::remove_dir_all(dir)
                .map_err(|err| format!("cannot remove '{}': {err}", dir.display()))?;
            kalari_storage::sync_parent_dir(dir)
                .map_err(|err| format!("cannot sync parent of '{}': {err}", dir.display()))?;
            Ok(())
        }
    }
}
