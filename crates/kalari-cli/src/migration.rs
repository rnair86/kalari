//! `kalari migrate-data`: move a legacy installation to `~/.kalari`.
//!
//! The preview never writes, locks, launches or reads the keychain. Moving
//! stops after locking both installations, since only the catalog can be staged
//! so far and nothing publishes it.

use crate::adapters::{
    BypassContext, ManagedTarget, RouteInventory, SIDECAR_FILE, TargetStatus, inspect_routes,
    locations_match, resolve_location, say, sidecar_path,
};
use crate::cmd_review::escape_control_chars;
use crate::paths::{
    create_parent_dir, entry_metadata, has_installation, home_db_path, legacy_db_path,
    non_empty_var,
};
use kalari_core::sha256_hex;
use kalari_skills::store::SkillStore;
use kalari_storage::{
    CatalogInventory, ConfigSource, LEASE_FILE, LOCK_FILE, MigrationLease, inspect_catalog,
};
use std::io::Write;
use std::path::{Path, PathBuf};

const DB_VAR: &str = "KALARI_DB_PATH";

pub struct PreviewRequest<'a> {
    /// Source database, when it is not the default of an earlier release.
    pub from: Option<PathBuf>,
    pub home: Option<&'a Path>,
    pub opencode_config_dir: Option<&'a Path>,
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

/// Take exclusive use of both installations, as moving one requires, then stop.
pub fn run_migration(request: &PreviewRequest<'_>) -> Result<(), String> {
    let plan = plan_migration(request).map_err(|err| printable(&err))?;
    require_unblocked(&plan).map_err(|err| format!("{err}; pass --dry-run to list them"))?;
    create_parent_dir(plan.destination.clone())
        .and_then(|_| lock_plan(request, &plan))
        .map_err(|err| printable(&err))?;
    Err("this release cannot move data yet, and nothing was moved; pass --dry-run to preview the move".to_string())
}

/// Lock both folders of `plan`, then check that it still describes them. The
/// destination folder must exist.
pub fn lock_plan(
    request: &PreviewRequest<'_>,
    plan: &MigrationPlan,
) -> Result<MigrationLease, String> {
    let lease =
        MigrationLease::acquire(&plan.source, &plan.destination).map_err(|err| err.to_string())?;
    if plan_migration(request)? != *plan {
        return Err("the installation changed while preparing to move it; retry".to_string());
    }
    Ok(lease)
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
