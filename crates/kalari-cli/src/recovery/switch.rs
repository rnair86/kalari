//! Forward switching, atomic skill package publishing, verification, and resume.

use super::RecoveryOutcome;
use super::journal::{
    FileStep, FileStepKind, MigrationJournal, MigrationPhase, StepStatus, TargetStep,
    is_symlink_or_reparse, load_journal, parent_of, persist_markers,
    reconcile_completed_source_marker, reject_link_chain, remove_dir_beneath, skills_root_for,
    validate_journal,
};
use crate::adapters::safe_fs::{
    read_bytes_optional_beneath, read_optional_beneath, validate_beneath, write_atomic_beneath,
};
use kalari_core::sha256_hex;
use kalari_skills::store::SkillStore;
use kalari_storage::{MigrationLease, inspect_catalog, sync_parent_dir};
use std::path::{Path, PathBuf};

/// Deterministic interruption points for testing crash recovery.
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
        verify_config_and_backups(&destination_root)?;
        reconcile_completed_source_marker(journal)?;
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
                &journal.operation_id,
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
    remove_dir_beneath(&destination_root, &journal.staged_root)?;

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

/// Load the journal in `destination_root`, acquire leases, reload under lock,
/// and idempotently resume the interrupted migration to verified completion.
pub fn resume_migration(
    destination_root: &Path,
    fault: Option<&FaultPoint>,
) -> Result<RecoveryOutcome, String> {
    let initial = load_journal(destination_root)?;
    let lease = MigrationLease::acquire(&initial.source_db, &initial.destination_db)
        .map_err(|err| err.to_string())?;
    let mut journal = load_journal(destination_root)?;
    execute_switch(&lease, &mut journal, fault)
}

fn reconcile_and_publish_file(
    operation_id: &str,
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
            reject_link_chain(destination_root, &dest_path)?;
            let dest_skills = skills_root_for(destination_root, &step.relative_path)?;
            let tmp_parent = dest_skills.join(format!(".tmp-{operation_id}"));
            // Clean up any partial sibling staging directory left by an earlier interrupted copy.
            remove_dir_beneath(destination_root, &tmp_parent)?;

            if let Ok(meta) = std::fs::symlink_metadata(&dest_path) {
                if is_symlink_or_reparse(&meta) || !meta.is_dir() {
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
            reject_link_chain(staged_root, &staged_pkg)?;
            if !staged_pkg.is_dir() {
                return Err(format!(
                    "missing staged skill package '{}' needed to resume migration",
                    staged_pkg.display()
                ));
            }
            let staged_skills = skills_root_for(staged_root, &step.relative_path)?;
            SkillStore::new(staged_skills)
                .verify(digest)
                .map_err(|err| format!("staged skill package '{digest}' is invalid: {err}"))?;

            // Stage into a sibling temporary directory, verify, then atomically rename into place.
            let tmp_pkg = tmp_parent.join(digest);
            copy_package_dir(&staged_pkg, destination_root, &tmp_pkg)?;
            if let Err(err) = SkillStore::new(tmp_parent.clone()).verify(digest) {
                let _ = remove_dir_beneath(destination_root, &tmp_parent);
                return Err(format!(
                    "staged skill package '{digest}' failed pre-publish verification: {err}"
                ));
            }
            if let Err(err) = std::fs::rename(&tmp_pkg, &dest_path) {
                let _ = remove_dir_beneath(destination_root, &tmp_parent);
                return Err(format!(
                    "failed to publish skill package '{}': {err}",
                    dest_path.display()
                ));
            }
            sync_parent_dir(&dest_path).map_err(|err| {
                format!("failed to sync parent of '{}': {err}", dest_path.display())
            })?;
            let _ = remove_dir_beneath(destination_root, &tmp_parent);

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
        reject_link_chain(destination_root, dest_pkg)?;
        std::fs::create_dir_all(dest_pkg)
            .map_err(|err| format!("cannot create '{}': {err}", dest_pkg.display()))?;
        sync_parent_dir(dest_pkg)
            .map_err(|err| format!("cannot sync parent of '{}': {err}", dest_pkg.display()))?;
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
    reject_link_chain(root, dir)?;
    let entries =
        std::fs::read_dir(dir).map_err(|err| format!("cannot read '{}': {err}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|err| format!("cannot read '{}': {err}", dir.display()))?
            .path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|err| format!("cannot inspect '{}': {err}", path.display()))?;
        if is_symlink_or_reparse(&meta) {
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
                reject_link_chain(destination_root, &dest_path)?;
                let dest_skills = skills_root_for(destination_root, &step.relative_path)?;
                SkillStore::new(dest_skills).verify(digest).map_err(|err| {
                    format!("verification failed for skill package '{digest}': {err}")
                })?;
            }
        }
    }
    let dest_catalog = inspect_catalog(&journal.destination_db).map_err(|err| {
        format!(
            "verification failed: destination catalog '{}' is unreadable: {err}",
            journal.destination_db.display()
        )
    })?;
    let source_catalog = inspect_catalog(&journal.source_db).map_err(|err| {
        format!(
            "verification failed: source catalog '{}' is unreadable: {err}",
            journal.source_db.display()
        )
    })?;
    if dest_catalog != source_catalog {
        return Err(format!(
            "verification failed: destination catalog '{}' does not match source '{}'",
            journal.destination_db.display(),
            journal.source_db.display()
        ));
    }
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
    verify_config_and_backups(destination_root)?;
    Ok(())
}

fn verify_config_and_backups(destination_root: &Path) -> Result<(), String> {
    let config_path = destination_root.join("config.toml");
    validate_beneath(destination_root, &config_path)?;
    if config_path.exists() && kalari_storage::ConfigSource::open(&config_path).is_err() {
        return Err(format!(
            "verification failed: '{}' is not a valid Kalari config",
            config_path.display()
        ));
    }
    let sidecar_path = crate::adapters::sidecar_path(destination_root);
    if let Some(raw) = read_optional_beneath(destination_root, &sidecar_path)? {
        let sidecar = crate::adapters::parse_sidecar(&raw, destination_root)
            .map_err(|err| format!("verification failed: {err}"))?;
        for entry in sidecar.entries {
            if let Some(backup) = entry.backup_path {
                let backup_path = Path::new(&backup);
                if !backup_path.is_absolute() {
                    return Err(format!(
                        "verification failed: backup '{}' must be an absolute path",
                        backup_path.display()
                    ));
                }
                validate_beneath(destination_root, backup_path)
                    .map_err(|err| format!("verification failed: {err}"))?;
                if !backup_path.is_file() {
                    return Err(format!(
                        "verification failed: backup '{}' is missing",
                        backup_path.display()
                    ));
                }
                let expected_backup = crate::adapters::backup_path_for(
                    destination_root,
                    &entry.agent,
                    Path::new(&entry.target_path),
                );
                if !crate::adapters::locations_match(backup_path, &expected_backup) {
                    return Err(format!(
                        "verification failed: backup '{}' does not match expected restore path '{}'",
                        backup_path.display(),
                        expected_backup.display()
                    ));
                }
            }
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
            let dest_path = destination_root.join(&step.relative_path);
            reject_link_chain(destination_root, &dest_path)?;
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

/// Read-only verification that a completed migration's destination catalog,
/// companions, skills, config, sidecar backups, and source marker are intact.
pub fn verify_completed_migration(journal: &MigrationJournal) -> Result<(), String> {
    let destination_root = parent_of(&journal.destination_db)?;
    super::journal::verify_source_completed(journal)?;
    verify_completed_state(journal, destination_root)?;
    verify_config_and_backups(destination_root)
}
