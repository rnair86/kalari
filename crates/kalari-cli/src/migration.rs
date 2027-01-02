//! `kalari migrate-data`: move a legacy installation to `~/.kalari`.
//!
//! Previews with `--dry-run`, confirms and runs the leased stage/journal/switch/
//! verify pipeline on apply, retires the source root on completion, and recovers
//! interrupted runs with `--resume` or `--rollback`.

use crate::adapters::safe_fs::{read_optional_beneath, write_atomic_beneath};
use crate::adapters::{
    BypassContext, ManagedTarget, Rebind, RouteInventory, SIDECAR_FILE, TargetStatus,
    inspect_routes, locations_match, plan_rebind, resolve_location, say, sidecar_path,
};
use crate::cmd_review::escape_control_chars;
use crate::paths::{
    create_parent_dir, entry_metadata, has_installation, home_db_path, legacy_db_path,
    non_empty_var,
};
use kalari_core::sha256_hex;
use kalari_skills::store::SkillStore;
use kalari_storage::{
    CatalogInventory, ConfigSource, LEASE_FILE, LOCK_FILE, MIGRATION_JOURNAL_FILE, MigrationLease,
    check_migration_state, inspect_catalog, stage_catalog,
};
use std::io::{BufRead, Write};
use std::path::{Component, Path, PathBuf};

const DB_VAR: &str = "KALARI_DB_PATH";

pub struct PreviewRequest<'a> {
    /// Source database, when it is not the default of an earlier release.
    pub from: Option<PathBuf>,
    pub home: Option<&'a Path>,
    pub opencode_config_dir: Option<&'a Path>,
    pub muse_config_dir: Option<&'a Path>,
}

/// A file or folder beside the catalog that would move with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Companion {
    pub path: PathBuf,
    /// SHA-256 of a file now, for detecting later changes.
    pub expected_revision: Option<String>,
}

/// Everything a migration would touch. Equal plans mean nothing it covers
/// changed, except that catalog rows are compared by count only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    /// Source database with links resolved.
    pub source: PathBuf,
    /// Destination database with links resolved.
    pub destination: PathBuf,
    pub catalog: CatalogInventory,
    pub companions: Vec<Companion>,
    /// Whether agent entries could be listed. If not, `targets` and
    /// `manual_references` are incomplete and a blocker says why.
    pub routes_checked: bool,
    pub targets: Vec<ManagedTarget>,
    /// Places the user has to update by hand after the move.
    pub manual_references: Vec<String>,
    /// Problems with the source other than blocked targets.
    pub blockers: Vec<String>,
}

impl MigrationPlan {
    pub fn blocker_count(&self) -> usize {
        self.blockers.len()
            + self
                .targets
                .iter()
                .filter(|target| matches!(target.status, TargetStatus::Blocked(_)))
                .count()
    }
}

/// Print the plan, failing when anything blocks the move.
pub fn run_preview(request: &PreviewRequest<'_>, output: &mut dyn Write) -> Result<(), String> {
    let plan = plan_migration(request).map_err(|err| printable(&err))?;
    report_plan(&plan, output)?;
    require_unblocked(&plan)
}

/// Resume an interrupted migration recorded in the home installation folder.
pub fn run_resume(output: &mut dyn Write) -> Result<(), String> {
    let destination_root = resolved_home_root().map_err(|err| printable(&err))?;
    let outcome = crate::recovery::resume_migration(&destination_root, None)
        .map_err(|err| printable(&err))?;
    if outcome.already_completed {
        say(
            output,
            &one_line(&format!(
                "Migration '{}' is already completed.",
                outcome.operation_id
            )),
        )
    } else {
        say(
            output,
            &one_line(&format!(
                "Resumed migration '{}' to completion ({} published, {} updated).",
                outcome.operation_id,
                plural(outcome.files_applied as u64, "file"),
                plural(outcome.targets_applied as u64, "agent target"),
            )),
        )
    }
}

/// Roll back an interrupted migration recorded in the home installation folder.
pub fn run_rollback(output: &mut dyn Write) -> Result<(), String> {
    let destination_root = resolved_home_root().map_err(|err| printable(&err))?;
    let outcome =
        crate::recovery::rollback_migration(&destination_root).map_err(|err| printable(&err))?;
    say(
        output,
        &one_line(&format!(
            "Rolled back migration '{}' ({} reverted); legacy installation reopened.",
            outcome.operation_id,
            plural(outcome.targets_reverted as u64, "agent target"),
        )),
    )
}

/// Block ordinary CLI commands before dispatch when `db_path` (or the default
/// home root, when no explicit `--db`/`KALARI_DB_PATH` override was used) has
/// an interrupted, retired, or corrupt migration journal.
pub fn check_interrupted_operation(db_path: &Path, explicit_override: bool) -> Result<(), String> {
    check_migration_state(db_path).map_err(|err| printable(&err.to_string()))?;
    if !explicit_override
        && let Ok(home_db) = home_db_path()
        && !locations_match(&home_db, db_path)
    {
        check_migration_state(&home_db).map_err(|err| printable(&err.to_string()))?;
    }
    Ok(())
}

/// Check the default home root for an interrupted migration before `select_db`
/// runs when neither `--db` nor `KALARI_DB_PATH` is set.
pub fn check_default_interrupted_operation(explicit_db: Option<&Path>) -> Result<(), String> {
    if explicit_db.is_none()
        && non_empty_var(DB_VAR).is_none()
        && let Ok(home_db) = home_db_path()
    {
        check_migration_state(&home_db).map_err(|err| printable(&err.to_string()))?;
    }
    Ok(())
}

fn resolved_home_root() -> Result<PathBuf, String> {
    let destination = home_db_path()?;
    let root = parent_of(&destination)?;
    resolve_location(root)
        .map(without_verbatim_prefix)
        .ok_or_else(|| format!("cannot resolve '{}'", root.display()))
}

/// Check if `home_db` already has a migration journal. Returns `Ok(true)` and
/// reports already migrated without touching either root when completed for the
/// requested source. Returns `Err` when interrupted, corrupt, or from another source.
fn check_existing_migration(
    request: &PreviewRequest<'_>,
    output: &mut dyn Write,
) -> Result<bool, String> {
    let Ok(destination) = home_db_path() else {
        return Ok(false);
    };
    let root = parent_of(&destination)?;
    let Ok(Some(resolved_root)) =
        entry_metadata(root).map(|m| m.and_then(|_| resolve_location(root)))
    else {
        return Ok(false);
    };
    let resolved_root = without_verbatim_prefix(resolved_root);
    if !resolved_root.join(MIGRATION_JOURNAL_FILE).exists()
        && std::fs::symlink_metadata(resolved_root.join(MIGRATION_JOURNAL_FILE)).is_err()
    {
        return Ok(false);
    }
    let journal = crate::recovery::load_journal(&resolved_root)?;
    if journal.phase != crate::recovery::MigrationPhase::Completed {
        check_migration_state(&journal.destination_db).map_err(|err| err.to_string())?;
        return Err(format!(
            "migration '{}' is in phase '{:?}'; run 'kalari migrate-data --resume' or 'kalari migrate-data --rollback'",
            journal.operation_id, journal.phase
        ));
    }
    let expected_source = select_source(request.from.as_deref())?;
    if !locations_match(&journal.source_db, &expected_source) {
        return Err(format!(
            "destination '{}' was already migrated from '{}' (operation '{}'), not '{}'",
            journal.destination_db.display(),
            journal.source_db.display(),
            journal.operation_id,
            expected_source.display()
        ));
    }
    crate::recovery::verify_completed_migration(&journal)?;
    say(
        output,
        &one_line(&format!(
            "Already migrated by operation '{}'. Nothing was changed.",
            journal.operation_id
        )),
    )?;
    Ok(true)
}

fn new_operation_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("op-{nanos}-{}", std::process::id())
}

/// Preview, confirm, stage, journal, verify, and activate an offline migration.
pub fn run_migration(
    request: &PreviewRequest<'_>,
    assume_yes: bool,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    if check_existing_migration(request, output).map_err(|err| printable(&err))? {
        return Ok(());
    }
    let plan = plan_migration(request).map_err(|err| printable(&err))?;
    report_plan(&plan, output)?;
    require_unblocked(&plan).map_err(|err| format!("{err}; pass --dry-run to list them"))?;
    crate::cmd_add::confirm("Apply this migration?", assume_yes, input, output)
        .map_err(|err| printable(&err))?;
    create_parent_dir(plan.destination.clone()).map_err(|err| printable(&err))?;
    let lease = lock_plan(request, &plan).map_err(|err| printable(&err))?;

    let operation_id = new_operation_id();
    let staged_db = stage_catalog(&lease, &plan.source, &plan.destination, &operation_id)
        .map_err(|err| printable(&err.to_string()))?;
    let staged_root = parent_of(&staged_db)?.to_path_buf();

    let prepared = (|| -> Result<crate::recovery::MigrationJournal, String> {
        stage_companions(&lease, &plan, &staged_root)?;
        let rebind = prepare_rebind(&lease, &plan)?;
        crate::recovery::prepare_journal(&lease, &plan, &rebind, &staged_root, &operation_id)
    })();
    let mut journal = match prepared {
        Ok(journal) => journal,
        Err(err) => {
            if !parent_of(&plan.destination)?
                .join(MIGRATION_JOURNAL_FILE)
                .exists()
            {
                let _ = crate::recovery::remove_dir_beneath(
                    parent_of(&plan.destination)?,
                    &staged_root,
                );
            }
            return Err(printable(&err));
        }
    };

    let outcome = crate::recovery::execute_switch(&lease, &mut journal, None)
        .map_err(|err| printable(&err))?;
    say(
        output,
        &one_line(&format!(
            "Migration '{}' completed ({} published, {} updated).",
            outcome.operation_id,
            plural(outcome.files_applied as u64, "file"),
            plural(outcome.targets_applied as u64, "agent target"),
        )),
    )?;
    say(
        output,
        &one_line(&format!(
            "Legacy installation at '{}' is retired.",
            plan.source.display()
        )),
    )
}

/// Lock both folders of `plan`, then check that it still describes them. The
/// destination folder must exist.
pub fn lock_plan(
    request: &PreviewRequest<'_>,
    plan: &MigrationPlan,
) -> Result<MigrationLease, String> {
    let lease =
        MigrationLease::acquire(&plan.source, &plan.destination).map_err(|err| err.to_string())?;
    check_migration_state(&plan.source).map_err(|err| err.to_string())?;
    check_migration_state(&plan.destination).map_err(|err| err.to_string())?;
    if plan_migration(request)? != *plan {
        return Err("the installation changed while preparing to move it; retry".to_string());
    }
    Ok(lease)
}

/// Copy the plan's companions beneath the staged root and verify them there.
///
/// Call after `stage_catalog`, while the migration lease is held: every
/// companion is re-read, compared with the revision the preview recorded,
/// then written beneath `staged_root` and read back. Skill packages are
/// checked with the `SkillStore` digest convention on both sides. The first
/// drifted, missing, linked or escaping companion aborts staging; the active
/// installation is only ever read, while the operation-owned staged folder
/// keeps whatever verified before for the next recovery step.
pub fn stage_companions(
    lease: &MigrationLease,
    plan: &MigrationPlan,
    staged_root: &Path,
) -> Result<(), String> {
    lease
        .require_held(&plan.source)
        .map_err(|err| err.to_string())?;
    require_unblocked(plan)?;
    if !staged_root.is_dir() {
        return Err(format!(
            "'{}' is not a staged folder; stage the catalog first",
            staged_root.display()
        ));
    }
    let source_root = parent_of(&plan.source)?;
    for companion in &plan.companions {
        let relative = relative_path(source_root, &companion.path)?;
        let staged = staged_root.join(&relative);
        let result = match &companion.expected_revision {
            Some(revision) => {
                stage_file(source_root, &companion.path, staged_root, &staged, revision)
            }
            None => stage_package(&companion.path, staged_root, &staged),
        };
        if let Err(reason) = result {
            let leftover = match remove_staged(&staged) {
                Ok(()) => String::new(),
                Err(err) => format!("; remove '{}' by hand: {err}", staged.display()),
            };
            return Err(format!("{reason}{leftover}"));
        }
    }
    Ok(())
}

/// Prepare the edits that point the plan's agent entries at the destination.
///
/// Call while the migration lease is held. Nothing is written: publishing the
/// edits needs a journal that can finish or undo them.
pub fn prepare_rebind(lease: &MigrationLease, plan: &MigrationPlan) -> Result<Rebind, String> {
    lease
        .require_held(&plan.source)
        .and_then(|()| lease.require_held(&plan.destination))
        .map_err(|err| err.to_string())?;
    let source_root = parent_of(&plan.source)?;
    let destination = plan.destination.to_str().ok_or_else(|| {
        format!(
            "'{}' is not valid Unicode, so an agent config cannot name it",
            plan.destination.display()
        )
    })?;
    let records = sidecar_path(source_root);
    let text = read_optional_beneath(source_root, &records)?;
    let planned = plan.companions.iter().find(|found| found.path == records);
    if text.as_ref().map(|text| sha256_hex(text.as_bytes()))
        != planned.and_then(|found| found.expected_revision.clone())
    {
        return Err(format!("'{}' changed since the preview", records.display()));
    }
    let rebind = match text {
        // Names the entry that drifted, so it comes before the general check.
        Some(text) => plan_rebind(&text, source_root, &plan.source, destination, &plan.targets)?,
        None => Rebind::default(),
    };
    require_unblocked(plan)?;
    Ok(rebind)
}

/// The companion's path relative to the source root, refusing escapes.
fn relative_path(source_root: &Path, companion: &Path) -> Result<PathBuf, String> {
    let relative = companion.strip_prefix(source_root).map_err(|_| {
        format!(
            "'{}' is outside the source folder '{}'",
            companion.display(),
            source_root.display()
        )
    })?;
    let escapes = relative.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    });
    if relative.as_os_str().is_empty() || escapes {
        return Err(format!(
            "'{}' escapes the source folder '{}'",
            companion.display(),
            source_root.display()
        ));
    }
    Ok(relative.to_path_buf())
}

/// Remove a staged companion that failed verification. Only operation-owned
/// staged copies are ever removed; the source is never touched.
fn remove_staged(staged: &Path) -> Result<(), std::io::Error> {
    let removed = if !is_link(staged) && staged.is_dir() {
        std::fs::remove_dir_all(staged)
    } else {
        std::fs::remove_file(staged)
    };
    match removed {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn short_revision(sha256: &str) -> &str {
    sha256.get(..12).unwrap_or(sha256)
}

/// Copy one revisioned companion file and check what reached the staged copy.
fn stage_file(
    source_root: &Path,
    source: &Path,
    staged_root: &Path,
    staged: &Path,
    revision: &str,
) -> Result<(), String> {
    if is_link(source) {
        return Err(link_blocker(source));
    }
    let text = read_optional_beneath(source_root, source)?
        .ok_or_else(|| format!("'{}' is missing", source.display()))?;
    if sha256_hex(text.as_bytes()) != revision {
        return Err(format!(
            "'{}' changed since the preview (revision {})",
            source.display(),
            short_revision(&sha256_hex(text.as_bytes()))
        ));
    }
    write_atomic_beneath(staged_root, staged, text.as_bytes())?;
    let staged_text = read_optional_beneath(staged_root, staged)?
        .ok_or_else(|| format!("the staged copy of '{}' is missing", source.display()))?;
    if sha256_hex(staged_text.as_bytes()) != revision {
        return Err(format!(
            "the staged copy of '{}' does not match the preview (revision {})",
            source.display(),
            short_revision(revision)
        ));
    }
    Ok(())
}

/// Copy one skill package and check it with the `SkillStore` digest convention.
fn stage_package(source: &Path, staged_root: &Path, staged: &Path) -> Result<(), String> {
    let digest = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| format!("skill package digest '{}' is not valid", source.display()))?;
    if is_link(source) {
        return Err(link_blocker(source));
    }
    if !source.is_dir() {
        return Err(format!("'{}' is missing", source.display()));
    }
    // The source tree must still be the package the catalog names.
    let skills = source
        .parent()
        .ok_or_else(|| format!("'{}' does not name a package", source.display()))?;
    SkillStore::new(skills.to_path_buf())
        .verify(digest)
        .map_err(|err| err.to_string())?;
    let mut files = Vec::new();
    collect_package(source, source, &mut files)?;
    if files.is_empty() {
        // The staged root is private to this operation, so its folders are ours.
        std::fs::create_dir_all(staged)
            .map_err(|err| format!("cannot create '{}': {err}", staged.display()))?;
    }
    for (relative, bytes) in &files {
        write_atomic_beneath(staged_root, &staged.join(relative), bytes)?;
    }
    SkillStore::new(staged_skills_root(staged_root, staged)?)
        .verify(digest)
        .map_err(|err| format!("the staged copy failed verification: {err}"))?;
    Ok(())
}

/// The staged `skills` folder holding a staged package.
fn staged_skills_root(staged_root: &Path, staged: &Path) -> Result<PathBuf, String> {
    let relative = relative_path(staged_root, staged)?;
    let skills = relative.components().next().ok_or_else(|| {
        format!(
            "'{}' is not beneath '{}'",
            staged.display(),
            staged_root.display()
        )
    })?;
    Ok(staged_root.join(skills))
}

/// List every regular file in a skill package, refusing links.
fn collect_package(
    root: &Path,
    dir: &Path,
    files: &mut Vec<(PathBuf, Vec<u8>)>,
) -> Result<(), String> {
    let entries =
        std::fs::read_dir(dir).map_err(|err| format!("cannot read '{}': {err}", dir.display()))?;
    for entry in entries {
        let path = entry
            .map_err(|err| format!("cannot read '{}': {err}", dir.display()))?
            .path();
        let kind = std::fs::symlink_metadata(&path)
            .map_err(|err| format!("cannot inspect '{}': {err}", path.display()))?
            .file_type();
        if kind.is_symlink() {
            return Err(link_blocker(&path));
        }
        if kind.is_dir() {
            collect_package(root, &path, files)?;
        } else if kind.is_file() {
            let relative = path.strip_prefix(root).map_err(|_| {
                format!(
                    "'{}' escapes the package '{}'",
                    path.display(),
                    root.display()
                )
            })?;
            let bytes = std::fs::read(&path)
                .map_err(|err| format!("cannot read '{}': {err}", path.display()))?;
            files.push((relative.to_path_buf(), bytes));
        } else {
            return Err(format!("refusing to stage non-file '{}'", path.display()));
        }
    }
    Ok(())
}

fn require_unblocked(plan: &MigrationPlan) -> Result<(), String> {
    match plan.blocker_count() {
        0 => Ok(()),
        count => Err(format!(
            "{} must be resolved before moving",
            plural(count as u64, "blocker")
        )),
    }
}

fn printable(err: &str) -> String {
    one_line(&escape_control_chars(err))
}

/// Paths and keys come from editable files, so they must not forge lines.
fn one_line(text: &str) -> String {
    text.replace('\n', "\\n")
}

/// Inventory a legacy installation. An error means the source or destination
/// is unusable; problems inside a usable source are blockers in the plan.
pub fn plan_migration(request: &PreviewRequest<'_>) -> Result<MigrationPlan, String> {
    let source = select_source(request.from.as_deref())?;
    let destination = home_db_path()?;
    let (source, destination) = resolve_roots(&source, &destination)?;
    require_source(&source, request.from.is_some())?;
    check_migration_state(&source).map_err(|err| err.to_string())?;
    let source_root = parent_of(&source)?;
    require_unused(parent_of(&destination)?)?;

    let mut blockers = Vec::new();
    if is_link(&source) {
        blockers.push(link_blocker(&source));
    }
    let catalog = inspect_catalog(&source)
        .map_err(|err| format!("cannot read '{}': {err}", source.display()))?;

    let mut companions = Vec::new();
    let config = source_root.join("config.toml");
    match inspect_file(&config) {
        Ok(found) => companions.extend(found),
        Err(reason) => blockers.push(reason),
    }
    if ConfigSource::open(&config).is_err() {
        // The parser quotes the offending line, which may hold a secret.
        blockers.push(format!(
            "'{}' is not a valid Kalari config; run kalari doctor --db \"{}\" to see why",
            config.display(),
            source.display()
        ));
    }

    let context = BypassContext {
        project_root: source_root,
        state_dir: source_root,
        home: request.home,
        opencode_config_dir: request.opencode_config_dir,
        muse_config_dir: request.muse_config_dir,
        db_path: None,
        exe: None,
    };
    let routes = inspect_file(&sidecar_path(source_root)).and_then(|found| {
        companions.extend(found);
        inspect_routes(&context, &source)
    });
    let routes_checked = routes.is_ok();
    let mut routes = routes.unwrap_or_else(|reason| {
        blockers.push(reason);
        RouteInventory::default()
    });
    companions.extend(routes.backups.into_iter().map(|backup| Companion {
        path: backup.path,
        expected_revision: Some(backup.revision),
    }));
    inspect_packages(&source, &catalog, &mut companions, &mut blockers);

    if non_empty_var(DB_VAR).is_some() {
        routes
            .manual_references
            .push(format!("{DB_VAR} selects this database"));
    }
    Ok(MigrationPlan {
        source,
        destination,
        catalog,
        companions,
        routes_checked,
        targets: routes.targets,
        manual_references: routes.manual_references,
        blockers,
    })
}

fn select_source(from: Option<&Path>) -> Result<PathBuf, String> {
    let override_path = non_empty_var(DB_VAR).map(PathBuf::from);
    match (from, override_path) {
        (Some(from), _) if !from.is_absolute() => Err(format!(
            "--from '{}' is not an absolute path",
            from.display()
        )),
        (Some(from), Some(active)) if !locations_match(from, &active) => Err(format!(
            "{DB_VAR} selects '{}' but --from names '{}'; unset {DB_VAR} or make them match",
            active.display(),
            from.display()
        )),
        (Some(from), _) => Ok(from.to_path_buf()),
        (None, Some(active)) => Err(format!(
            "{DB_VAR} selects '{}', so the installation to move is unclear; unset it or pass --from <absolute-db>",
            active.display()
        )),
        (None, None) => legacy_db_path().map_err(|reason| {
            format!("cannot locate the earlier installation: {reason}; pass --from <absolute-db>")
        }),
    }
}

/// Resolve links in both roots and require that neither contains the other.
fn resolve_roots(source: &Path, destination: &Path) -> Result<(PathBuf, PathBuf), String> {
    let resolve = |db: &Path| {
        let root = parent_of(db)?;
        let name = db
            .file_name()
            .ok_or_else(|| format!("'{}' does not name a file", db.display()))?;
        resolve_location(root)
            .map(|resolved| without_verbatim_prefix(resolved).join(name))
            .ok_or_else(|| format!("cannot resolve '{}'", root.display()))
    };
    let (source, destination) = (resolve(source)?, resolve(destination)?);
    let (source_root, destination_root) = (parent_of(&source)?, parent_of(&destination)?);
    if source_root.starts_with(destination_root) || destination_root.starts_with(source_root) {
        return Err(format!(
            "the source folder '{}' and the destination '{}' overlap",
            source_root.display(),
            destination_root.display()
        ));
    }
    Ok((source, destination))
}

/// Canonical Windows paths start with `\\?\`, which users do not recognize.
fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        Some(plain) if plain.as_bytes().get(1) == Some(&b':') => PathBuf::from(plain),
        _ => path,
    }
}

fn parent_of(db: &Path) -> Result<&Path, String> {
    db.parent()
        .ok_or_else(|| format!("'{}' does not name a file", db.display()))
}

fn require_source(source: &Path, explicit: bool) -> Result<(), String> {
    if !explicit {
        return if has_installation(parent_of(source)?)? {
            Ok(())
        } else {
            Err(format!(
                "no earlier installation at '{}'; pass --from <absolute-db> if it is elsewhere",
                source.display()
            ))
        };
    }
    match entry_metadata(source)? {
        Some(metadata) if metadata.is_file() => Ok(()),
        Some(_) => Err(format!("'{}' is not a file", source.display())),
        None => Err(format!("no database at '{}'", source.display())),
    }
}

/// Anything in the destination is either an installation or not ours to touch.
fn require_unused(root: &Path) -> Result<(), String> {
    let inspect_error = |err| format!("cannot inspect '{}': {err}", root.display());
    match entry_metadata(root)? {
        None => return Ok(()),
        Some(metadata) if !metadata.is_dir() => {
            return Err(format!("'{}' is not a directory", root.display()));
        }
        Some(_) => {}
    }
    for entry in std::fs::read_dir(root).map_err(inspect_error)? {
        let entry = entry.map_err(inspect_error)?;
        // Refused commands can leave these behind, and they hold no data.
        if entry.file_name() != LOCK_FILE && entry.file_name() != LEASE_FILE {
            return Err(format!(
                "the destination is already in use: '{}' exists",
                entry.path().display()
            ));
        }
    }
    Ok(())
}

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

fn link_blocker(path: &Path) -> String {
    format!(
        "'{}' is a link; only real files and folders can move",
        path.display()
    )
}

fn inspect_file(path: &Path) -> Result<Option<Companion>, String> {
    if is_link(path) {
        return Err(link_blocker(path));
    }
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(Companion {
            path: path.to_path_buf(),
            expected_revision: Some(sha256_hex(&bytes)),
        })),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("cannot read '{}': {err}", path.display())),
    }
}

fn inspect_packages(
    source: &Path,
    catalog: &CatalogInventory,
    found: &mut Vec<Companion>,
    blockers: &mut Vec<String>,
) {
    let root = SkillStore::root_for(source);
    if is_link(&root) {
        blockers.push(link_blocker(&root));
        return;
    }
    for digest in &catalog.skill_digests {
        // The digest comes from the catalog and becomes part of a path.
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            blockers.push(format!("skill package digest '{digest}' is not valid"));
            continue;
        }
        let path = root.join(digest);
        if is_link(&path) {
            blockers.push(link_blocker(&path));
        } else if path.is_dir() {
            found.push(Companion {
                path,
                expected_revision: None,
            });
        } else {
            blockers.push(format!("skill package '{}' is missing", path.display()));
        }
    }
}

/// Print a plan. File contents never appear, only paths, keys and revisions.
fn report_plan(plan: &MigrationPlan, output: &mut dyn Write) -> Result<(), String> {
    let mut line = |text: String| say(output, &one_line(&text));
    let catalog = &plan.catalog;
    line("Migration preview. Nothing was changed.".to_string())?;
    line(format!("From: '{}'", plan.source.display()))?;
    line(format!("To:   '{}'", plan.destination.display()))?;
    line(format!(
        "Catalog: {} ({} held), {} ({} held), {} ({}), {}",
        plural(catalog.servers, "server"),
        catalog.held_servers,
        plural(catalog.tools, "tool"),
        catalog.held_tools,
        plural(catalog.skills, "skill"),
        plural(catalog.skill_versions, "version"),
        plural(catalog.history_events, "history event"),
    ))?;

    line("Other files to move:".to_string())?;
    if plan.companions.is_empty() {
        line("  none".to_string())?;
    }
    for companion in &plan.companions {
        line(format!(
            "  '{}'{}",
            companion.path.display(),
            revision(companion.expected_revision.as_deref())
        ))?;
    }

    line(format!("Agent entries recorded in {SIDECAR_FILE}:"))?;
    if !plan.routes_checked {
        line("  not checked".to_string())?;
    } else if plan.targets.is_empty() {
        line("  none".to_string())?;
    }
    for target in &plan.targets {
        let (status, detail) = match &target.status {
            TargetStatus::Ready => ("ready", String::new()),
            TargetStatus::Independent(database) => (
                "keep",
                format!(": starts another database '{}'", database.display()),
            ),
            TargetStatus::Blocked(reason) => ("blocked", format!(": {reason}")),
        };
        let section = target
            .section
            .map(|section| format!("{section}."))
            .unwrap_or_default();
        line(format!(
            "  {status}  {} {section}{} in '{}'{}{detail}",
            target.agent,
            target.key,
            target.path.display(),
            revision(target.expected_revision.as_deref())
        ))?;
    }

    line(
        "Update by hand after moving (config files in unconnected projects are not searched):"
            .to_string(),
    )?;
    if !plan.routes_checked {
        line("  not checked".to_string())?;
    } else if plan.manual_references.is_empty() {
        line("  none found".to_string())?;
    }
    for reference in &plan.manual_references {
        line(format!("  {reference}"))?;
    }

    match plan.blocker_count() {
        0 => line("Blockers: none".to_string()),
        count => {
            line(format!(
                "Blockers: {count}, including blocked entries above"
            ))?;
            for blocker in &plan.blockers {
                line(format!("  {blocker}"))?;
            }
            Ok(())
        }
    }
}

fn plural(count: u64, noun: &str) -> String {
    let ending = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{ending}")
}

fn revision(sha256: Option<&str>) -> String {
    sha256
        .and_then(|hash| hash.get(..12))
        .map(|short| format!(" (revision {short})"))
        .unwrap_or_default()
}
