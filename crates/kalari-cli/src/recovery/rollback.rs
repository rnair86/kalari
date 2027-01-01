//! Reverse compensation and rollback of interrupted migrations.

use super::RecoveryOutcome;
use super::journal::{
    FileStep, FileStepKind, MigrationPhase, StepStatus, TargetStep, is_symlink_or_reparse,
    load_journal, parent_of, persist_markers, reject_link_chain, remove_dir_beneath,
    skills_root_for,
};
use crate::adapters::safe_fs::{
    read_bytes_optional_beneath, read_optional_beneath, remove_file_beneath, write_atomic_beneath,
};
use kalari_core::sha256_hex;
use kalari_skills::store::SkillStore;
use kalari_storage::{MIGRATION_JOURNAL_FILE, MigrationLease};
use std::path::Path;

/// Compensate an interrupted migration in reverse order, preserving any
/// concurrently edited targets and reopening the legacy installation only
/// after all applied edits and destination artifacts are cleanly undone.
pub fn rollback_migration(destination_root: &Path) -> Result<RecoveryOutcome, String> {
    let initial = load_journal(destination_root)?;
    if initial.phase == MigrationPhase::Completed {
        return Err(format!(
            "migration '{}' is already completed; rollback is refused to avoid discarding newer data",
            initial.operation_id
        ));
    }

    let _lease = MigrationLease::acquire(&initial.source_db, &initial.destination_db)
        .map_err(|err| err.to_string())?;
    let mut journal = load_journal(destination_root)?;
    if journal.phase == MigrationPhase::Completed {
        return Err(format!(
            "migration '{}' is already completed; rollback is refused to avoid discarding newer data",
            journal.operation_id
        ));
    }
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

    // Clean up any leftover atomic skill staging temp directory before checking files.
    let tmp_skills = destination_root
        .join("skills")
        .join(format!(".tmp-{}", journal.operation_id));
    remove_dir_beneath(destination_root, &tmp_skills)?;

    for index in (0..journal.files.len()).rev() {
        match reconcile_and_remove_file(
            &journal.operation_id,
            destination_root,
            &journal.files[index],
        ) {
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
        if reject_link_chain(destination_root, &dir).is_ok() && dir.is_dir() {
            let _ = std::fs::remove_dir(&dir);
        }
    }

    remove_dir_beneath(destination_root, &journal.staged_root)?;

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

fn reconcile_and_remove_file(
    operation_id: &str,
    destination_root: &Path,
    step: &FileStep,
) -> Result<(), String> {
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
            reject_link_chain(destination_root, &dest_path)?;
            let meta = match std::fs::symlink_metadata(&dest_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => {
                    return Err(format!("cannot inspect '{}': {err}", dest_path.display()));
                }
            };
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(format!(
                    "'{}' is not a verified skill package directory (preserved)",
                    dest_path.display()
                ));
            }
            let dest_skills = skills_root_for(destination_root, &step.relative_path)?;
            SkillStore::new(dest_skills.clone())
                .verify(digest)
                .map_err(|err| {
                    format!(
                        "'{}' was modified concurrently (preserved): {err}",
                        dest_path.display()
                    )
                })?;
            // Atomically move the verified package into an operation-owned cleanup directory
            // before deleting, so a mid-delete crash never leaves a partial package at `dest_path`.
            let tmp_parent = dest_skills.join(format!(".tmp-{operation_id}"));
            remove_dir_beneath(destination_root, &tmp_parent)?;
            std::fs::create_dir_all(&tmp_parent)
                .map_err(|err| format!("cannot create '{}': {err}", tmp_parent.display()))?;
            let tmp_pkg = tmp_parent.join(digest);
            std::fs::rename(&dest_path, &tmp_pkg).map_err(|err| {
                format!("cannot stage '{}' for cleanup: {err}", dest_path.display())
            })?;
            kalari_storage::sync_parent_dir(&dest_path)
                .map_err(|err| format!("cannot sync parent of '{}': {err}", dest_path.display()))?;
            remove_dir_beneath(destination_root, &tmp_parent)
        }
    }
}
