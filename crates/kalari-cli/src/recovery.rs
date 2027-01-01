//! Durable migration journaling, fault-injectable switching, and crash recovery.
//!
//! Records only versioned operation metadata, validated roots, safe SHA-256
//! revisions, and exact `--db` argument edits — never original config settings
//! or credentials.

use crate::adapters::safe_fs::{
    read_bytes_optional_beneath, read_optional_beneath, remove_file_beneath, validate_beneath,
    write_atomic_beneath,
};
use crate::adapters::{DatabaseEdit, Rebind, SIDECAR_FILE, TargetPatch, locations_match};
use crate::migration::MigrationPlan;
use kalari_core::sha256_hex;
use kalari_skills::store::SkillStore;
use kalari_storage::{
    MIGRATION_JOURNAL_FILE, MIGRATION_JOURNAL_VERSION, MigrationLease, inspect_catalog,
    sync_parent_dir,
};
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
struct SourceMarker {
    version: u32,
    operation_id: String,
    role: JournalRole,
    phase: MigrationPhase,
    journal_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultPoint {
    AfterPrepare,
    BeforeFile(usize),
    AfterFile(usize),
    BeforeTarget(usize),
    AfterTarget(usize),
    BeforeVerify,
    AfterVerifyBeforeComplete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOutcome {
    pub operation_id: String,
    pub phase: MigrationPhase,
    pub already_completed: bool,
    pub files_applied: usize,
    pub targets_applied: usize,
    pub targets_reverted: usize,
}

impl TargetStep {
    fn to_patch(&self) -> Result<TargetPatch, String> {
        let mut edits = Vec::with_capacity(self.edits.len());
        for edit in &self.edits {
            let section: &'static str = match (edit.agent.as_str(), edit.section.as_str()) {
                ("claude-code", "mcpServers") => "mcpServers",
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
    if !locations_match(staged_root, &expected_staged)
        || is_link(staged_root)
        || !staged_root.is_dir()
    {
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
    persist_markers(&journal)?;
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
    if let Some(marker_raw) = read_optional_beneath(source_root, &source_marker_path)? {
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

    Ok(journal)
}

/// Execute or resume the atomic switching pipeline under `lease`, persisting
/// progress before and after each replacement.
pub fn execute_switch(
    lease: &MigrationLease,
    journal: &mut MigrationJournal,
    fault: Option<&FaultPoint>,
) -> Result<RecoveryOutcome, String> {
    lease
        .require_held(&journal.source_db)
        .and_then(|()| lease.require_held(&journal.destination_db))
        .map_err(|err| err.to_string())?;

    let destination_root = parent_of(&journal.destination_db)?.to_path_buf();
    validate_journal(journal, &destination_root)?;

    if journal.phase == MigrationPhase::RollingBack {
        return Err(format!(
            "migration '{}' is rolling back; run 'kalari migrate-data --rollback' to finish compensation",
            journal.operation_id
        ));
    }

    if journal.phase == MigrationPhase::Completed {
        verify_completed_state(journal, &destination_root)?;
        return Ok(RecoveryOutcome {
            operation_id: journal.operation_id.clone(),
            phase: MigrationPhase::Completed,
            already_completed: true,
            files_applied: 0,
            targets_applied: 0,
            targets_reverted: 0,
        });
    }

    if journal.phase == MigrationPhase::Prepared && fault == Some(&FaultPoint::AfterPrepare) {
        return Err("injected fault: after_prepare".to_string());
    }

    let mut files_applied = 0usize;
    let mut targets_applied = 0usize;

    if matches!(
        journal.phase,
        MigrationPhase::Prepared | MigrationPhase::SwitchingFiles
    ) {
        journal.phase = MigrationPhase::SwitchingFiles;
        persist_markers(journal)?;

        let file_count = journal.files.len();
        for index in 0..file_count {
            if fault == Some(&FaultPoint::BeforeFile(index)) {
                return Err(format!("injected fault: before_file({index})"));
            }
            let applied_now = reconcile_and_publish_file(
                &journal.staged_root,
                &destination_root,
                &journal.files[index],
            )?;
            if applied_now {
                files_applied += 1;
            }
            journal.files[index].status = StepStatus::Applied;
            persist_markers(journal)?;
            if fault == Some(&FaultPoint::AfterFile(index)) {
                return Err(format!("injected fault: after_file({index})"));
            }
        }
    }

    if matches!(
        journal.phase,
        MigrationPhase::Prepared
            | MigrationPhase::SwitchingFiles
            | MigrationPhase::SwitchingTargets
    ) {
        journal.phase = MigrationPhase::SwitchingTargets;
        persist_markers(journal)?;

        let target_count = journal.targets.len();
        for index in 0..target_count {
            if fault == Some(&FaultPoint::BeforeTarget(index)) {
                return Err(format!("injected fault: before_target({index})"));
            }
            let applied_now = reconcile_and_apply_target(&journal.targets[index])?;
            if applied_now {
                targets_applied += 1;
            }
            journal.targets[index].status = StepStatus::Applied;
            persist_markers(journal)?;
            if fault == Some(&FaultPoint::AfterTarget(index)) {
                return Err(format!("injected fault: after_target({index})"));
            }
        }
    }

    if fault == Some(&FaultPoint::BeforeVerify) {
        return Err("injected fault: before_verify".to_string());
    }

    journal.phase = MigrationPhase::Verifying;
    persist_markers(journal)?;

    verify_switched_state(journal, &destination_root)?;
    remove_staging_dir(&journal.staged_root)?;

    if fault == Some(&FaultPoint::AfterVerifyBeforeComplete) {
        return Err("injected fault: after_verify_before_complete".to_string());
    }

    journal.phase = MigrationPhase::Completed;
    persist_markers(journal)?;

    Ok(RecoveryOutcome {
        operation_id: journal.operation_id.clone(),
        phase: MigrationPhase::Completed,
        already_completed: false,
        files_applied,
        targets_applied,
        targets_reverted: 0,
    })
}

/// Load the journal in `destination_root`, acquire leases if needed, and
/// idempotently resume the interrupted migration to verified completion.
pub fn resume_migration(
    destination_root: &Path,
    fault: Option<&FaultPoint>,
) -> Result<RecoveryOutcome, String> {
    let mut journal = load_journal(destination_root)?;
    if journal.phase == MigrationPhase::Completed {
        verify_completed_state(&journal, destination_root)?;
        return Ok(RecoveryOutcome {
            operation_id: journal.operation_id,
            phase: MigrationPhase::Completed,
            already_completed: true,
            files_applied: 0,
            targets_applied: 0,
            targets_reverted: 0,
        });
    }
    if journal.phase == MigrationPhase::RollingBack {
        return Err(format!(
            "migration '{}' is rolling back; run 'kalari migrate-data --rollback' to finish compensation",
            journal.operation_id
        ));
    }
    let lease = MigrationLease::acquire(&journal.source_db, &journal.destination_db)
        .map_err(|err| err.to_string())?;
    execute_switch(&lease, &mut journal, fault)
}

/// Compensate an interrupted migration in reverse order, preserving any
/// concurrently edited targets and reopening the legacy installation only
/// after all applied edits and destination artifacts are cleanly undone.
pub fn rollback_migration(destination_root: &Path) -> Result<RecoveryOutcome, String> {
    let mut journal = load_journal(destination_root)?;
    if journal.phase == MigrationPhase::Completed {
        return Err(format!(
            "migration '{}' is already completed; rollback is refused to avoid discarding newer data",
            journal.operation_id
        ));
    }

    let _lease = MigrationLease::acquire(&journal.source_db, &journal.destination_db)
        .map_err(|err| err.to_string())?;
    let source_root = parent_of(&journal.source_db)?.to_path_buf();

    journal.phase = MigrationPhase::RollingBack;
    persist_markers(&journal)?;

    let mut conflicts = Vec::new();
    let mut targets_reverted = 0usize;

    for index in (0..journal.targets.len()).rev() {
        match reconcile_and_revert_target(&journal.targets[index]) {
            Ok(reverted_now) => {
                if reverted_now {
                    targets_reverted += 1;
                }
                journal.targets[index].status = StepStatus::Reverted;
                persist_markers(&journal)?;
            }
            Err(conflict) => conflicts.push(conflict),
        }
    }

    if !conflicts.is_empty() {
        return Err(format!(
            "recovery conflict while rolling back '{}': {}",
            journal.operation_id,
            conflicts.join("; ")
        ));
    }

    for index in (0..journal.files.len()).rev() {
        match reconcile_and_remove_file(destination_root, &journal.files[index]) {
            Ok(()) => {
                journal.files[index].status = StepStatus::Reverted;
                persist_markers(&journal)?;
            }
            Err(conflict) => conflicts.push(conflict),
        }
    }

    if !conflicts.is_empty() {
        return Err(format!(
            "recovery conflict while rolling back '{}': {}",
            journal.operation_id,
            conflicts.join("; ")
        ));
    }

    for dir_name in ["backups", "skills"] {
        let dir = destination_root.join(dir_name);
        if dir.is_dir() && !is_link(&dir) {
            let _ = std::fs::remove_dir(&dir);
        }
    }

    remove_staging_dir(&journal.staged_root)?;

    // Clear source marker first, then destination journal, reopening legacy only after verified compensation.
    remove_file_beneath(&source_root, &source_root.join(MIGRATION_JOURNAL_FILE))?;
    remove_file_beneath(
        destination_root,
        &destination_root.join(MIGRATION_JOURNAL_FILE),
    )?;

    Ok(RecoveryOutcome {
        operation_id: journal.operation_id,
        phase: MigrationPhase::RollingBack,
        already_completed: false,
        files_applied: 0,
        targets_applied: 0,
        targets_reverted,
    })
}

fn reconcile_and_revert_target(target: &TargetStep) -> Result<bool, String> {
    let text = read_optional_beneath(&target.project_root, &target.path)?.ok_or_else(|| {
        format!(
            "target '{}' is missing; cannot verify rollback",
            target.path.display()
        )
    })?;
    let current = sha256_hex(text.as_bytes());
    if current == target.before_revision {
        return Ok(false);
    }
    if current != target.after_revision {
        return Err(format!(
            "'{}' was modified concurrently (preserved)",
            target.path.display()
        ));
    }
    let patch = target.to_patch()?;
    let reverted = patch.revert(&text)?;
    write_atomic_beneath(&target.project_root, &target.path, reverted.as_bytes())?;
    Ok(true)
}

fn reconcile_and_remove_file(destination_root: &Path, step: &FileStep) -> Result<(), String> {
    let dest_path = destination_root.join(&step.relative_path);
    match &step.kind {
        FileStepKind::Database | FileStepKind::Companion | FileStepKind::Sidecar => {
            let expected = step.expected_revision.as_deref().ok_or_else(|| {
                format!(
                    "corrupt recovery record: missing expected revision for '{}'",
                    step.relative_path.display()
                )
            })?;
            let Some(existing) = read_bytes_optional_beneath(destination_root, &dest_path)? else {
                return Ok(());
            };
            if sha256_hex(&existing) != expected {
                return Err(format!(
                    "'{}' was modified concurrently (preserved)",
                    dest_path.display()
                ));
            }
            remove_file_beneath(destination_root, &dest_path)?;
            Ok(())
        }
        FileStepKind::SkillPackage { digest } => {
            let meta = match std::fs::symlink_metadata(&dest_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => {
                    return Err(format!("cannot inspect '{}': {err}", dest_path.display()));
                }
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "'{}' is not a verified skill package directory (preserved)",
                    dest_path.display()
                ));
            }
            let dest_skills = skills_root_for(destination_root, &step.relative_path)?;
            SkillStore::new(dest_skills).verify(digest).map_err(|err| {
                format!(
                    "'{}' was modified concurrently (preserved): {err}",
                    dest_path.display()
                )
            })?;
            std::fs::remove_dir_all(&dest_path)
                .map_err(|err| format!("cannot remove '{}': {err}", dest_path.display()))?;
            let _ = sync_parent_dir(&dest_path);
            Ok(())
        }
    }
}

fn reconcile_and_publish_file(
    staged_root: &Path,
    destination_root: &Path,
    step: &FileStep,
) -> Result<bool, String> {
    let dest_path = destination_root.join(&step.relative_path);
    match &step.kind {
        FileStepKind::Database | FileStepKind::Companion | FileStepKind::Sidecar => {
            let expected = step.expected_revision.as_deref().ok_or_else(|| {
                format!(
                    "corrupt recovery record: missing expected revision for '{}'",
                    step.relative_path.display()
                )
            })?;
            if let Some(existing) = read_bytes_optional_beneath(destination_root, &dest_path)? {
                if sha256_hex(&existing) == expected {
                    return Ok(false);
                }
                return Err(format!(
                    "recovery conflict: '{}' has an unexpected revision",
                    dest_path.display()
                ));
            }
            let staged_path = staged_root.join(&step.relative_path);
            let staged_bytes =
                read_bytes_optional_beneath(staged_root, &staged_path)?.ok_or_else(|| {
                    format!(
                        "missing staged file '{}' needed to resume migration",
                        staged_path.display()
                    )
                })?;
            if sha256_hex(&staged_bytes) != expected {
                return Err(format!(
                    "recovery conflict: staged file '{}' does not match journal revision",
                    staged_path.display()
                ));
            }
            write_atomic_beneath(destination_root, &dest_path, &staged_bytes)?;
            Ok(true)
        }
        FileStepKind::SkillPackage { digest } => {
            let dest_skills = skills_root_for(destination_root, &step.relative_path)?;
            if let Ok(meta) = std::fs::symlink_metadata(&dest_path) {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!(
                        "recovery conflict: '{}' is not a valid skill package directory",
                        dest_path.display()
                    ));
                }
                SkillStore::new(dest_skills).verify(digest).map_err(|err| {
                    format!(
                        "recovery conflict: destination skill package '{}' failed verification: {err}",
                        dest_path.display()
                    )
                })?;
                return Ok(false);
            }
            let staged_pkg = staged_root.join(&step.relative_path);
            if is_link(&staged_pkg) || !staged_pkg.is_dir() {
                return Err(format!(
                    "missing staged skill package '{}' needed to resume migration",
                    staged_pkg.display()
                ));
            }
            let staged_skills = skills_root_for(staged_root, &step.relative_path)?;
            SkillStore::new(staged_skills)
                .verify(digest)
                .map_err(|err| format!("staged skill package '{digest}' is invalid: {err}"))?;
            copy_package_dir(&staged_pkg, destination_root, &dest_path)?;
            SkillStore::new(dest_skills).verify(digest).map_err(|err| {
                format!("published skill package '{digest}' failed verification: {err}")
            })?;
            Ok(true)
        }
    }
}

fn copy_package_dir(
    staged_pkg: &Path,
    destination_root: &Path,
    dest_pkg: &Path,
) -> Result<(), String> {
    let mut files = Vec::new();
    collect_regular_files(staged_pkg, staged_pkg, &mut files)?;
    if files.is_empty() {
        std::fs::create_dir_all(dest_pkg)
            .map_err(|err| format!("cannot create '{}': {err}", dest_pkg.display()))?;
        let _ = sync_parent_dir(dest_pkg);
        return Ok(());
    }
    for (relative, bytes) in files {
        write_atomic_beneath(destination_root, &dest_pkg.join(relative), &bytes)?;
    }
    Ok(())
}

fn collect_regular_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(PathBuf, Vec<u8>)>,
) -> Result<(), String> {
    let entries =
        std::fs::read_dir(dir).map_err(|err| format!("cannot read '{}': {err}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|err| format!("cannot read '{}': {err}", dir.display()))?
            .path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|err| format!("cannot inspect '{}': {err}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to follow symlink '{}'", path.display()));
        }
        if meta.is_dir() {
            collect_regular_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|_| format!("'{}' escapes '{}'", path.display(), root.display()))?;
            let bytes = std::fs::read(&path)
                .map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
            out.push((rel.to_path_buf(), bytes));
        } else {
            return Err(format!("refusing to copy non-file '{}'", path.display()));
        }
    }
    Ok(())
}

fn reconcile_and_apply_target(target: &TargetStep) -> Result<bool, String> {
    let text = read_optional_beneath(&target.project_root, &target.path)?.ok_or_else(|| {
        format!(
            "recovery conflict: target '{}' is missing",
            target.path.display()
        )
    })?;
    let current = sha256_hex(text.as_bytes());
    if current == target.after_revision {
        return Ok(false);
    }
    if current != target.before_revision {
        return Err(format!(
            "recovery conflict: '{}' was modified concurrently; refusing to overwrite",
            target.path.display()
        ));
    }
    let patch = target.to_patch()?;
    let updated = patch.apply(&text)?;
    write_atomic_beneath(&target.project_root, &target.path, updated.as_bytes())?;
    Ok(true)
}

fn verify_switched_state(
    journal: &MigrationJournal,
    destination_root: &Path,
) -> Result<(), String> {
    for step in &journal.files {
        let dest_path = destination_root.join(&step.relative_path);
        match &step.kind {
            FileStepKind::Database | FileStepKind::Companion | FileStepKind::Sidecar => {
                let expected = step.expected_revision.as_deref().ok_or_else(|| {
                    format!(
                        "corrupt recovery record: missing expected revision for '{}'",
                        step.relative_path.display()
                    )
                })?;
                let bytes = read_bytes_optional_beneath(destination_root, &dest_path)?.ok_or_else(
                    || format!("verification failed: '{}' is missing", dest_path.display()),
                )?;
                if sha256_hex(&bytes) != expected {
                    return Err(format!(
                        "verification failed: '{}' does not match expected revision",
                        dest_path.display()
                    ));
                }
            }
            FileStepKind::SkillPackage { digest } => {
                let dest_skills = skills_root_for(destination_root, &step.relative_path)?;
                SkillStore::new(dest_skills).verify(digest).map_err(|err| {
                    format!("verification failed for skill package '{digest}': {err}")
                })?;
            }
        }
    }
    inspect_catalog(&journal.destination_db).map_err(|err| {
        format!(
            "verification failed: destination catalog '{}' is unreadable: {err}",
            journal.destination_db.display()
        )
    })?;
    for target in &journal.targets {
        let text = read_optional_beneath(&target.project_root, &target.path)?.ok_or_else(|| {
            format!(
                "verification failed: target '{}' is missing",
                target.path.display()
            )
        })?;
        if sha256_hex(text.as_bytes()) != target.after_revision {
            return Err(format!(
                "verification failed: target '{}' does not match expected post-migration revision",
                target.path.display()
            ));
        }
    }
    Ok(())
}

fn verify_completed_state(
    journal: &MigrationJournal,
    destination_root: &Path,
) -> Result<(), String> {
    inspect_catalog(&journal.destination_db).map_err(|err| {
        format!(
            "completed migration verification failed: destination catalog '{}' is unreadable: {err}",
            journal.destination_db.display()
        )
    })?;
    for step in &journal.files {
        if let FileStepKind::SkillPackage { digest } = &step.kind {
            let dest_skills = skills_root_for(destination_root, &step.relative_path)?;
            SkillStore::new(dest_skills).verify(digest).map_err(|err| {
                format!("completed migration verification failed for skill '{digest}': {err}")
            })?;
        } else {
            let dest_path = destination_root.join(&step.relative_path);
            validate_beneath(destination_root, &dest_path)?;
            if !dest_path.exists() {
                return Err(format!(
                    "completed migration verification failed: '{}' is missing",
                    dest_path.display()
                ));
            }
        }
    }
    Ok(())
}

fn remove_staging_dir(staged_root: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(staged_root) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "cannot inspect staging folder '{}': {err}",
            staged_root.display()
        )),
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "refusing to remove symlinked staging folder '{}'",
            staged_root.display()
        )),
        Ok(_) => {
            std::fs::remove_dir_all(staged_root).map_err(|err| {
                format!(
                    "cannot remove staging folder '{}': {err}",
                    staged_root.display()
                )
            })?;
            let _ = sync_parent_dir(staged_root);
            Ok(())
        }
    }
}

fn persist_markers(journal: &MigrationJournal) -> Result<(), String> {
    let destination_root = parent_of(&journal.destination_db)?;
    let source_root = parent_of(&journal.source_db)?;
    let dest_path = destination_root.join(MIGRATION_JOURNAL_FILE);
    let source_path = source_root.join(MIGRATION_JOURNAL_FILE);

    let dest_bytes = serde_json::to_vec_pretty(journal)
        .map_err(|err| format!("failed to serialize migration journal: {err}"))?;
    write_atomic_beneath(destination_root, &dest_path, &dest_bytes)?;

    let marker = SourceMarker {
        version: journal.version,
        operation_id: journal.operation_id.clone(),
        role: JournalRole::Source,
        phase: journal.phase,
        journal_path: dest_path,
    };
    let source_bytes = serde_json::to_vec_pretty(&marker)
        .map_err(|err| format!("failed to serialize source migration marker: {err}"))?;
    write_atomic_beneath(source_root, &source_path, &source_bytes)?;
    Ok(())
}

fn validate_journal(journal: &MigrationJournal, destination_root: &Path) -> Result<(), String> {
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
    if source_root.starts_with(journal_dest_root) || journal_dest_root.starts_with(source_root) {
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
    }
    Ok(())
}

fn validate_operation_id(operation_id: &str) -> Result<(), String> {
    if operation_id.is_empty()
        || !operation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(format!("'{operation_id}' is not a valid operation ID"));
    }
    Ok(())
}

fn validate_sha256(hash: &str) -> Result<(), String> {
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("corrupt recovery record: invalid SHA-256 digest".to_string());
    }
    Ok(())
}

fn validate_relative_path(path: &Path) -> Result<(), String> {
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

fn skills_root_for(root: &Path, relative_pkg: &Path) -> Result<PathBuf, String> {
    let first = relative_pkg
        .components()
        .next()
        .ok_or_else(|| format!("invalid skill package path '{}'", relative_pkg.display()))?;
    Ok(root.join(first))
}

fn parent_of(path: &Path) -> Result<&Path, String> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("'{}' does not have a parent folder", path.display()))
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}
