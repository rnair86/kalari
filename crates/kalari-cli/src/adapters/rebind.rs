//! Edits that point managed agent entries at a migrated database.
//!
//! Nothing here writes. Each edit replaces one string in one agent config and
//! can be undone exactly, so an interrupted migration can finish or go back.

use super::inventory::{ManagedTarget, RouteInventory, TargetStatus, inspect_record};
use super::safe_fs::read_optional_beneath;
use super::sidecar::{ManagedConfig, backup_path_for, parse_sidecar, sidecar_text_for};
use super::{Format, format_for, parse_root, resolve_location, root_object, state_dir_for};
use jsonc_parser::cst::{CstObject, CstObjectProp, CstStringLit};
use kalari_core::sha256_hex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const BYTE_ORDER_MARK: char = '\u{feff}';

/// The `--db` argument of one managed entry, before and after the move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseEdit {
    pub agent: String,
    /// Dotted location of the server list.
    pub section: &'static str,
    pub key: String,
    /// JSON text of the argument, kept as written so undoing is exact.
    pub before: String,
    pub after: String,
}

/// Every edit to one agent config file. Holds revisions and the edited
/// arguments, never other settings, which may contain secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPatch {
    pub project_root: PathBuf,
    pub path: PathBuf,
    /// SHA-256 of the file before and after the edits.
    pub before_revision: String,
    pub after_revision: String,
    pub edits: Vec<DatabaseEdit>,
}

/// The agent edits of one migration.
#[derive(Default)]
pub struct Rebind {
    /// Text of the records file for the destination, if the source has one.
    pub sidecar: Option<String>,
    pub patches: Vec<TargetPatch>,
}

impl TargetPatch {
    /// The edited file, given its text before the move.
    pub fn apply(&self, text: &str) -> Result<String, String> {
        self.require_revision(text, &self.before_revision)?;
        let after = self.replace(text, |edit| (&edit.before, &edit.after))?;
        self.require_revision(&after, &self.after_revision)?;
        Ok(after)
    }

    /// The original file, given its text after the move.
    pub fn revert(&self, text: &str) -> Result<String, String> {
        self.require_revision(text, &self.after_revision)?;
        let before = self.replace(text, |edit| (&edit.after, &edit.before))?;
        self.require_revision(&before, &self.before_revision)?;
        Ok(before)
    }

    fn require_revision(&self, text: &str, revision: &str) -> Result<(), String> {
        if sha256_hex(text.as_bytes()) == revision {
            Ok(())
        } else {
            Err(format!(
                "'{}' is not the revision this edit was prepared for",
                self.path.display()
            ))
        }
    }

    fn replace<'a>(
        &'a self,
        text: &str,
        change: impl Fn(&'a DatabaseEdit) -> (&'a String, &'a String),
    ) -> Result<String, String> {
        let root = parse_root(text, &self.path)?;
        for edit in &self.edits {
            let (from, to) = change(edit);
            let format = format_for(&edit.agent)
                .ok_or_else(|| "this release does not support the agent".to_string())?;
            let argument = find_argument(format, &root_object(&root, &self.path)?, &edit.key)
                .filter(|argument| argument.raw_value() == *from)
                .ok_or_else(|| not_unique(edit.section, &edit.key, &self.path))?;
            argument.set_raw_value(to.clone());
        }
        // The parser drops the mark, which would make undoing inexact.
        let mark = if text.starts_with(BYTE_ORDER_MARK) {
            "\u{feff}"
        } else {
            ""
        };
        Ok(format!("{mark}{root}"))
    }
}

fn not_unique(section: &str, key: &str, path: &Path) -> String {
    format!(
        "{section}.{key} in '{}' is missing or defined more than once",
        path.display()
    )
}

/// The database path of an entry already known to be a plain Kalari launch,
/// which always ends with it. A name used twice on the way is refused, since
/// agents may read the copy that an edit leaves alone.
fn find_argument(format: &dyn Format, root: &CstObject, key: &str) -> Option<CstStringLit> {
    let mut object = root.clone();
    for name in format.servers_section().split('.').chain([key]) {
        object = only_property(&object, name)?.object_value()?;
    }
    only_property(&object, format.arguments_field())?
        .array_value()?
        .elements()
        .last()?
        .as_string_lit()
}

fn only_property(object: &CstObject, name: &str) -> Option<CstObjectProp> {
    let mut found = object
        .properties()
        .into_iter()
        .filter(|property| property.decoded_name().as_deref() == Some(name));
    found.next().filter(|_| found.next().is_none())
}

/// Prepare the edits for every recorded entry that starts `source_db`.
/// `expected` is what the preview found, which must still be true.
pub(crate) fn plan_rebind(
    sidecar_text: &str,
    state_dir: &Path,
    source_db: &Path,
    destination_db: &str,
    expected: &[ManagedTarget],
) -> Result<Rebind, String> {
    let mut sidecar = parse_sidecar(sidecar_text, state_dir)?;
    let inspected: Vec<_> = sidecar
        .entries
        .iter()
        .map(|record| inspect_record(record, state_dir, source_db))
        .collect();
    // Several records can own one file, even through different spellings.
    let mut files: BTreeMap<PathBuf, (&Path, Vec<ManagedTarget>)> = BTreeMap::new();
    for (record, routes) in sidecar.entries.iter().zip(&inspected) {
        for target in &routes.targets {
            if let TargetStatus::Blocked(reason) = &target.status {
                let section = format_for(&target.agent).map_or("", Format::servers_section);
                return Err(format!(
                    "{section}.{} in '{}' cannot be updated: {reason}",
                    target.key,
                    target.path.display()
                ));
            }
            if target.status != TargetStatus::Ready {
                continue;
            }
            let (_, targets) = files
                .entry(physical_file(&target.path)?)
                .or_insert_with(|| (Path::new(&record.project_root), Vec::new()));
            let same_entry = |other: &ManagedTarget| {
                (other.section, &other.key) == (target.section, &target.key)
            };
            if !targets.iter().any(same_entry) {
                targets.push(target.clone());
            }
        }
    }
    if !inspected
        .iter()
        .flat_map(|routes| &routes.targets)
        .eq(expected)
    {
        return Err("the agent entries changed since the preview; retry".to_string());
    }
    let mut rebind = Rebind::default();
    let mut patched = BTreeMap::new();
    for (file, (project_root, targets)) in files {
        let patch = plan_patch(project_root, &targets, destination_db)?;
        let revisions = (patch.before_revision.clone(), patch.after_revision.clone());
        patched.insert(file, revisions);
        rebind.patches.push(patch);
    }
    for (record, routes) in sidecar.entries.iter_mut().zip(&inspected) {
        rebind_record(record, routes, destination_db, &patched)?;
    }
    rebind.sidecar = Some(sidecar_text_for(&sidecar)?);
    Ok(rebind)
}

/// Make a record describe the destination and the edited agent config.
fn rebind_record(
    record: &mut ManagedConfig,
    inspected: &RouteInventory,
    destination_db: &str,
    patched: &BTreeMap<PathBuf, (String, String)>,
) -> Result<(), String> {
    if record.backup_path.is_some() {
        if inspected.backups.is_empty() {
            return Err(format!(
                "the backup of '{}' cannot be verified",
                record.target_path
            ));
        }
        let destination_root = state_dir_for(Path::new(destination_db));
        let target = Path::new(&record.target_path);
        let backup = backup_path_for(destination_root, &record.agent, target);
        record.backup_path = Some(backup.to_string_lossy().into_owned());
    }
    for target in &inspected.targets {
        if target.status != TargetStatus::Ready {
            continue;
        }
        if let (Some(format), Some(entry)) = (
            format_for(&target.agent),
            record.managed_entries.get_mut(&target.key),
        ) {
            set_database(format, entry, destination_db);
        }
    }
    // A file edited after the last sync must stay out of sync, or a restore
    // would replace those edits with the backup.
    if let Some((before, after)) = patched.get(&physical_file(Path::new(&record.target_path))?)
        && record.synced_sha256 == *before
    {
        record.synced_sha256 = after.clone();
    }
    Ok(())
}

/// Change the database of a parsed entry, as `find_argument` does in text.
fn set_database(format: &dyn Format, entry: &mut Value, database: &str) {
    if let Some(argument) = entry
        .get_mut(format.arguments_field())
        .and_then(Value::as_array_mut)
        .and_then(|arguments| arguments.last_mut())
    {
        *argument = Value::from(database);
    }
}

fn physical_file(path: &Path) -> Result<PathBuf, String> {
    resolve_location(path).ok_or_else(|| format!("cannot resolve '{}'", path.display()))
}

/// Prepare every edit to one file. `targets` is never empty.
fn plan_patch(
    project_root: &Path,
    targets: &[ManagedTarget],
    destination_db: &str,
) -> Result<TargetPatch, String> {
    let path = &targets[0].path;
    let text = read_optional_beneath(project_root, path)?
        .ok_or_else(|| format!("'{}' no longer exists", path.display()))?;
    let before_revision = sha256_hex(text.as_bytes());
    // Editors do not take part in the migration lease.
    if targets
        .iter()
        .any(|target| target.expected_revision.as_ref() != Some(&before_revision))
    {
        return Err(format!("'{}' is being edited; retry", path.display()));
    }
    let root = root_object(&parse_root(&text, path)?, path)?;
    let mut edits = Vec::new();
    for target in targets {
        let format = format_for(&target.agent)
            .ok_or_else(|| "this release does not support the agent".to_string())?;
        let section = format.servers_section();
        edits.push(DatabaseEdit {
            agent: target.agent.clone(),
            section,
            key: target.key.clone(),
            before: find_argument(format, &root, &target.key)
                .ok_or_else(|| not_unique(section, &target.key, path))?
                .raw_value(),
            after: Value::from(destination_db).to_string(),
        });
    }
    let mut patch = TargetPatch {
        project_root: project_root.to_path_buf(),
        path: path.clone(),
        before_revision,
        after_revision: String::new(),
        edits,
    };
    let after = patch.replace(&text, |edit| (&edit.before, &edit.after))?;
    patch.after_revision = sha256_hex(after.as_bytes());
    patch.revert(&after)?;
    Ok(patch)
}
