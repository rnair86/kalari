//! Read-only inventory of the agent entries a migration would have to update.

use super::safe_fs::{read_optional_beneath, validate_beneath};
use super::sidecar::{ManagedConfig, backup_path_for, read_sidecar};
use super::{
    ADAPTER_NAMES, BypassContext, Format, KalariInvocation, format_for, locations_match,
    parse_kalari_invocation, parse_root, read_optional, require_format, root_object,
};
use jsonc_parser::cst::{CstObject, CstObjectProp, CstStringLit};
use kalari_core::sha256_hex;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf, Prefix};

/// What a migration would do with one managed agent entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetStatus {
    /// The entry is exactly what Kalari installed and starts the source.
    Ready,
    /// The entry was pointed at another database, so it stays as it is.
    Independent(PathBuf),
    /// The entry cannot be updated safely.
    Blocked(String),
}

/// One managed entry recorded in `managed-configs.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedTarget {
    pub agent: String,
    pub path: PathBuf,
    /// Dotted location of the server list, or `None` for an unknown agent.
    pub section: Option<&'static str>,
    pub key: String,
    /// SHA-256 of the config file now, for detecting later changes.
    pub expected_revision: Option<String>,
    pub status: TargetStatus,
}

/// A saved agent config beneath the source's `backups` folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    pub revision: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteInventory {
    pub targets: Vec<ManagedTarget>,
    pub backups: Vec<Backup>,
    /// Entries Kalari does not manage that start the source database, and
    /// configs that could not be checked for them.
    pub manual_references: Vec<String>,
}

/// List managed entries, their backups, and unmanaged entries that start
/// `source_db`. `context.state_dir` is the folder that holds the records.
pub fn inspect_routes(
    context: &BypassContext<'_>,
    source_db: &Path,
) -> Result<RouteInventory, String> {
    let records = read_sidecar(context.state_dir)?.entries;
    let mut inventory = RouteInventory::default();
    for record in &records {
        let inspected = inspect_record(record, context.state_dir, source_db);
        inventory.targets.extend(inspected.targets);
        inventory.backups.extend(inspected.backups);
    }
    for name in ADAPTER_NAMES {
        if let Some(format) = format_for(name) {
            find_manual_references(format, context, &records, source_db, &mut inventory);
        }
    }
    Ok(inventory)
}

/// List the entries and backup of one record.
pub(super) fn inspect_record(
    record: &ManagedConfig,
    state_dir: &Path,
    source_db: &Path,
) -> RouteInventory {
    let mut inventory = RouteInventory::default();
    let format = format_for(&record.agent);
    let backup = inspect_backup(record, state_dir);
    let config = require_format(&record.agent).and_then(|format| read_target(format, record));
    for key in &record.managed_keys {
        let status = match (&backup, format, &config) {
            (Err(reason), _, _) | (_, _, Err(reason)) => TargetStatus::Blocked(reason.clone()),
            (_, Some(format), Ok((_, root, servers))) => {
                match entry_status(format, record, key, servers.get(key), source_db) {
                    TargetStatus::Blocked(reason) => TargetStatus::Blocked(reason),
                    // Agents may start the copy that was not looked at.
                    _ if find_argument(format, root, key).is_none() => {
                        TargetStatus::Blocked("it is defined more than once".to_string())
                    }
                    status => status,
                }
            }
            // An unknown agent never has a readable config.
            (_, None, Ok(_)) => continue,
        };
        inventory.targets.push(ManagedTarget {
            agent: record.agent.clone(),
            path: PathBuf::from(&record.target_path),
            section: format.map(Format::servers_section),
            key: key.clone(),
            expected_revision: config.as_ref().ok().map(|(revision, ..)| revision.clone()),
            status,
        });
    }
    inventory.backups.extend(backup.ok().flatten());
    inventory
}

fn inspect_backup(record: &ManagedConfig, state_dir: &Path) -> Result<Option<Backup>, String> {
    let Some(recorded) = &record.backup_path else {
        return Ok(None);
    };
    let path = backup_path_for(state_dir, &record.agent, Path::new(&record.target_path));
    // The agent name is part of the file name, so it could leave the folder.
    if format_for(&record.agent).is_none() || !same_location(Path::new(recorded), &path) {
        return Err(format!(
            "its backup '{recorded}' is not in the backups folder"
        ));
    }
    validate_beneath(state_dir, &path)?;
    let text = read_optional_beneath(state_dir, &path)?
        .ok_or_else(|| format!("its backup '{}' is missing", path.display()))?;
    Ok(Some(Backup {
        path,
        revision: sha256_hex(text.as_bytes()),
    }))
}

type Servers = serde_json::Map<String, Value>;

/// Read a recorded agent config, returning its revision, root and server list.
fn read_target(
    format: &dyn Format,
    record: &ManagedConfig,
) -> Result<(String, CstObject, Servers), String> {
    let project_root = Path::new(&record.project_root);
    let target = Path::new(&record.target_path);
    if !project_root.is_absolute()
        || !format
            .project_configs(project_root)
            .iter()
            .any(|config| config == target)
    {
        return Err("the recorded path is not a config of the recorded project".to_string());
    }
    let text = read_optional_beneath(project_root, target)?
        .ok_or_else(|| "the file or its project folder no longer exists".to_string())?;
    let root = root_object(&parse_root(&text, target)?, target)?;
    let servers = parse_servers(format, &root, target)?;
    Ok((sha256_hex(text.as_bytes()), root, servers))
}

fn parse_servers(format: &dyn Format, root: &CstObject, path: &Path) -> Result<Servers, String> {
    let Some(servers) = format.servers_cst(root, false)? else {
        return Ok(Servers::new());
    };
    match servers.to_serde_value() {
        Some(Value::Object(servers)) => Ok(servers),
        _ => Err(format!("invalid server section in '{}'", path.display())),
    }
}

fn entry_status(
    format: &dyn Format,
    record: &ManagedConfig,
    key: &str,
    current: Option<&Value>,
    source_db: &Path,
) -> TargetStatus {
    let blocked = |reason: &str| TargetStatus::Blocked(reason.to_string());
    let Some(current) = current else {
        return blocked("the entry was removed");
    };
    let database = match parse_kalari_invocation(format, current) {
        Some(KalariInvocation { db: Some(db), .. })
            if format.has_standard_kalari_shape(current) && Path::new(&db).is_absolute() =>
        {
            PathBuf::from(db)
        }
        _ => return blocked("the entry is not a plain Kalari launch with an absolute --db path"),
    };
    if !same_location(&database, source_db) {
        return TargetStatus::Independent(database);
    }
    if record.managed_entries.get(key) != Some(current) {
        return blocked("the entry changed since 'kalari connect'");
    }
    TargetStatus::Ready
}

/// The database path of an entry already known to be a plain Kalari launch,
/// which always ends with it. A name used twice on the way is refused, since
/// agents may read the copy that an edit leaves alone.
pub(super) fn find_argument(
    format: &dyn Format,
    root: &CstObject,
    key: &str,
) -> Option<CstStringLit> {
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

fn find_manual_references(
    format: &dyn Format,
    context: &BypassContext<'_>,
    records: &[ManagedConfig],
    source_db: &Path,
    inventory: &mut RouteInventory,
) {
    let projects: BTreeSet<&Path> = records
        .iter()
        .map(|record| Path::new(&record.project_root))
        .filter(|root| root.is_absolute())
        .collect();
    let configs = projects
        .into_iter()
        .flat_map(|root| format.project_configs(root))
        .chain(format.global_configs(context));
    for path in configs {
        let record = records
            .iter()
            .find(|record| record.agent == format.name() && Path::new(&record.target_path) == path);
        let text = match read_optional(&path) {
            Ok(Some(text)) => Ok(text),
            Ok(None) => continue,
            Err(err) => Err(err),
        };
        let found = text.and_then(|text| {
            let root = parse_root(&text, &path)?;
            let servers = parse_servers(format, &root_object(&root, &path)?, &path)?;
            let config = root.to_serde_value();
            let unmanaged = servers
                .iter()
                .filter(|(key, _)| !record.is_some_and(|r| r.managed_keys.contains(key)))
                .map(|(key, value)| (format!("{}.{key}", format.servers_section()), value));
            let per_project = config
                .iter()
                .flat_map(|config| format.per_project_servers(config))
                .flat_map(|(section, servers)| {
                    servers
                        .iter()
                        .map(move |(key, value)| (format!("{section}.{key}"), value))
                });
            Ok(unmanaged
                .chain(per_project)
                .filter(|(_, value)| names_database(value, source_db))
                .map(|(location, _)| {
                    format!("{} {location} in '{}'", format.name(), path.display())
                })
                .collect::<Vec<_>>())
        });
        match found {
            Ok(found) => inventory.manual_references.extend(found),
            // A managed config that cannot be read is already a blocker.
            Err(_) if record.is_some() => {}
            Err(err) => inventory.manual_references.push(format!(
                "{} config '{}' could not be checked: {err}",
                format.name(),
                path.display()
            )),
        }
    }
}

/// Whether any argument or setting in an entry names `database`. Hand-written
/// launchers vary too much to expect the exact form `connect` writes.
fn names_database(value: &Value, database: &Path) -> bool {
    match value {
        Value::String(text) => {
            let path = Path::new(text.strip_prefix("--db=").unwrap_or(text));
            path.is_absolute() && same_location(path, database)
        }
        Value::Array(items) => items.iter().any(|item| names_database(item, database)),
        Value::Object(fields) => fields.values().any(|item| names_database(item, database)),
        _ => false,
    }
}

/// Compare a path read from a file with a known one. Resolving a network path
/// contacts its host and may send it the user's credentials, so it is only
/// resolved when the known path is on a network too. Identical paths match
/// even where links cannot be resolved.
pub(super) fn same_location(path: &Path, known: &Path) -> bool {
    path == known
        || (!is_network_path(path) || is_network_path(known)) && locations_match(path, known)
}

/// Whether a Windows path names a host or device instead of a drive.
fn is_network_path(path: &Path) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => {
            !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        }
        _ => false,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn only_local_spellings_of_a_local_path_are_resolved() {
        let known = std::env::current_exe().unwrap();
        let text = known.to_str().unwrap();
        assert!(same_location(&known, &known));
        assert!(same_location(Path::new(&text.to_uppercase()), &known));
        // Resolves to the same file, so refusing it shows it was not resolved.
        let device = PathBuf::from(format!(r"\\.\{text}"));
        assert!(locations_match(&device, &known));
        assert!(!same_location(&device, &known));
    }

    #[test]
    fn paths_that_name_a_host_are_recognized() {
        for path in [
            r"\\host\share\kalari.db",
            "//host/share/kalari.db",
            r"\\?\UNC\host\share\kalari.db",
            r"\\.\pipe\kalari.db",
        ] {
            assert!(is_network_path(Path::new(path)), "{path}");
        }
        for path in [r"C:\data\kalari.db", r"\\?\C:\data\kalari.db", "kalari.db"] {
            assert!(!is_network_path(Path::new(path)), "{path}");
        }
    }
}
