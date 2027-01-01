//! Shared resolution of the Kalari SQLite database path.
//!
//! Kept in the library so CLI commands and adapter bypass checks agree on
//! what an omitted `--db` argument means.

use crate::adapters::state_dir_for;
use std::ffi::OsString;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const HOME_VAR: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
const DB_FILE: &str = "kalari.db";

/// Files that only exist beside a catalog. `kalari.lock` and `kalari.lease` are
/// left out because they hold no data and are recreated on demand.
const COMPANIONS: [&str; 7] = [
    "config.toml",
    "managed-configs.json",
    "skills",
    "backups",
    "kalari.db-wal",
    "kalari.db-shm",
    "kalari.db-journal",
];

/// What decided which database is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbOrigin {
    Flag,
    Environment,
    Home,
    Legacy,
}

/// The effective database path and what decided it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbSelection {
    pub path: PathBuf,
    pub origin: DbOrigin,
}

/// Resolve the database path used when `--db` is omitted, without writing.
///
/// `KALARI_DB_PATH` wins. Otherwise a sole installation in the OS data
/// directory used by earlier releases stays selected, and new installations
/// use `~/.kalari`. Anything unclear is an error, so a second catalog is never
/// created beside an existing one.
pub fn default_db_path() -> Result<PathBuf, String> {
    select_db(None).map(|selection| selection.path)
}

/// Resolve the database like every other command, keeping what decided it.
pub fn select_db(explicit: Option<PathBuf>) -> Result<DbSelection, String> {
    if let Some(path) = explicit {
        return Ok(DbSelection {
            path,
            origin: DbOrigin::Flag,
        });
    }
    select_without_flag().map_err(|reason| {
        format!(
            "cannot choose a Kalari database: {reason}; pass --db <path> or set KALARI_DB_PATH to choose one"
        )
    })
}

/// What Kalari would select if the active override were removed, or the reason
/// it could not choose. `None` when no override is active.
pub fn select_without_override(active: DbOrigin) -> Option<Result<DbSelection, String>> {
    match active {
        DbOrigin::Flag => Some(select_without_flag()),
        DbOrigin::Environment => Some(select_installation()),
        DbOrigin::Home | DbOrigin::Legacy => None,
    }
}

fn select_without_flag() -> Result<DbSelection, String> {
    match non_empty_var("KALARI_DB_PATH") {
        Some(env_path) => Ok(DbSelection {
            path: PathBuf::from(env_path),
            origin: DbOrigin::Environment,
        }),
        None => select_installation(),
    }
}

fn select_installation() -> Result<DbSelection, String> {
    let home_db = home_db_path()?;
    let legacy_db = legacy_db_path()?;
    let home_root = state_dir_for(&home_db);
    let legacy_root = state_dir_for(&legacy_db);
    match (has_installation(home_root)?, has_installation(legacy_root)?) {
        (true, true) => {
            if is_completed_migration_pair(legacy_root, home_root) {
                Ok(DbSelection {
                    path: home_db,
                    origin: DbOrigin::Home,
                })
            } else {
                Err(format!(
                    "both '{}' and '{}' exist",
                    home_db.display(),
                    legacy_db.display()
                ))
            }
        }
        (false, true) => Ok(DbSelection {
            path: legacy_db,
            origin: DbOrigin::Legacy,
        }),
        (_, false) => Ok(DbSelection {
            path: home_db,
            origin: DbOrigin::Home,
        }),
    }
}

/// Return true when `legacy_root` has a completed source migration marker
/// matching `home_root`'s completed destination journal.
fn is_completed_migration_pair(legacy_root: &Path, home_root: &Path) -> bool {
    let Ok(src_raw) =
        std::fs::read_to_string(legacy_root.join(kalari_storage::MIGRATION_JOURNAL_FILE))
    else {
        return false;
    };
    let Ok(dst_raw) =
        std::fs::read_to_string(home_root.join(kalari_storage::MIGRATION_JOURNAL_FILE))
    else {
        return false;
    };
    let (Ok(src), Ok(dst)) = (
        serde_json::from_str::<serde_json::Value>(&src_raw),
        serde_json::from_str::<serde_json::Value>(&dst_raw),
    ) else {
        return false;
    };
    src.get("role").and_then(|v| v.as_str()) == Some("source")
        && src.get("phase").and_then(|v| v.as_str()) == Some("completed")
        && dst.get("role").and_then(|v| v.as_str()) == Some("destination")
        && dst.get("phase").and_then(|v| v.as_str()) == Some("completed")
        && src.get("operation_id").is_some()
        && src.get("operation_id") == dst.get("operation_id")
}

/// Database of a new installation.
pub(crate) fn home_db_path() -> Result<PathBuf, String> {
    Ok(absolute_dir_var(HOME_VAR)?.join(".kalari").join(DB_FILE))
}

/// Database of an installation made by an earlier release.
pub(crate) fn legacy_db_path() -> Result<PathBuf, String> {
    Ok(legacy_root(&absolute_dir_var(HOME_VAR)?)?.join(DB_FILE))
}

#[cfg(windows)]
fn legacy_root(_home: &Path) -> Result<PathBuf, String> {
    Ok(absolute_dir_var("LOCALAPPDATA")?.join("kalari"))
}

#[cfg(target_os = "macos")]
fn legacy_root(home: &Path) -> Result<PathBuf, String> {
    Ok(home
        .join("Library")
        .join("Application Support")
        .join("kalari"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn legacy_root(home: &Path) -> Result<PathBuf, String> {
    let data_home = match non_empty_var("XDG_DATA_HOME") {
        Some(_) => absolute_dir_var("XDG_DATA_HOME")?,
        None => home.join(".local").join("share"),
    };
    Ok(data_home.join("kalari"))
}

/// Report whether `root` holds a catalog, rejecting partial or unclear state.
pub(crate) fn has_installation(root: &Path) -> Result<bool, String> {
    match entry_metadata(root)? {
        None => return Ok(false),
        Some(metadata) if !metadata.is_dir() => {
            return Err(format!("'{}' is not a directory", root.display()));
        }
        Some(_) => {}
    }
    if has_database(root)? {
        return Ok(true);
    }
    for name in COMPANIONS {
        if entry_metadata(&root.join(name))?.is_some() {
            // Another process may have started a first run since the check
            // above, and it creates the database before any companion.
            return if has_database(root)? {
                Ok(true)
            } else {
                Err(format!(
                    "'{}' contains {name} but no {DB_FILE}",
                    root.display()
                ))
            };
        }
    }
    Ok(false)
}

fn has_database(root: &Path) -> Result<bool, String> {
    let db_path = root.join(DB_FILE);
    match entry_metadata(&db_path)? {
        None => Ok(false),
        Some(metadata) if metadata.is_file() => Ok(true),
        Some(_) => Err(format!("'{}' is not a file", db_path.display())),
    }
}

/// Follow links to an entry's metadata. A dangling link is an error, since its
/// target may be an unavailable installation rather than a missing one.
pub(crate) fn entry_metadata(path: &Path) -> Result<Option<Metadata>, String> {
    let inspect_error = |err| format!("cannot inspect '{}': {err}", path.display());
    match std::fs::symlink_metadata(path) {
        Ok(_) => std::fs::metadata(path).map(Some).map_err(inspect_error),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(inspect_error(err)),
    }
}

pub(crate) fn non_empty_var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn absolute_dir_var(name: &str) -> Result<PathBuf, String> {
    non_empty_var(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| format!("{name} is not set to an absolute path"))
}

/// Resolve an explicit `--db` value or fall back to [`default_db_path`].
pub fn resolve_db_path(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    select_db(explicit).map(|selection| selection.path)
}

/// Ensure the parent directory of a database path exists. On Unix, directories
/// created here are private to the user, since they hold history and config.
pub fn create_parent_dir(db_path: PathBuf) -> Result<PathBuf, String> {
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(parent).map_err(|err| {
            format!(
                "failed to create database directory '{}': {err}",
                parent.display()
            )
        })?;
    }
    Ok(db_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    const RESULT_FILE: &str = "KALARI_TEST_RESULT_FILE";

    /// Isolated profile whose variables reach only a child process.
    struct Profile {
        dir: TempDir,
        vars: Vec<(&'static str, PathBuf)>,
    }

    impl Profile {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir(&home).unwrap();
            let mut vars = vec![(if cfg!(windows) { "USERPROFILE" } else { "HOME" }, home)];
            if cfg!(windows) {
                vars.push(("LOCALAPPDATA", dir.path().join("data")));
            } else if cfg!(not(target_os = "macos")) {
                vars.push(("XDG_DATA_HOME", dir.path().join("data")));
            }
            Self { dir, vars }
        }

        fn set(&mut self, name: &'static str, value: impl Into<PathBuf>) {
            self.unset(name);
            self.vars.push((name, value.into()));
        }

        fn unset(&mut self, name: &str) {
            self.vars.retain(|(existing, _)| *existing != name);
        }

        fn new_root(&self) -> PathBuf {
            self.dir.path().join("home").join(".kalari")
        }

        fn legacy_root(&self) -> PathBuf {
            if cfg!(target_os = "macos") {
                self.dir
                    .path()
                    .join("home/Library/Application Support/kalari")
            } else {
                self.dir.path().join("data").join("kalari")
            }
        }

        /// Resolve in a child process and check that resolution wrote nothing.
        fn resolve(&self, explicit: Option<&Path>) -> Result<PathBuf, String> {
            let before = tree(self.dir.path());
            let scratch = TempDir::new().unwrap();
            let result_file = scratch.path().join("result.json");
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "paths::tests::resolve_in_child"])
                .current_dir(scratch.path())
                .env(RESULT_FILE, &result_file);
            for name in [
                "KALARI_DB_PATH",
                "HOME",
                "USERPROFILE",
                "LOCALAPPDATA",
                "XDG_DATA_HOME",
            ] {
                command.env_remove(name);
            }
            command.envs(self.vars.iter().map(|(name, value)| (name, value)));
            if let Some(path) = explicit {
                command.env("KALARI_TEST_EXPLICIT", path);
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(tree(self.dir.path()), before, "resolution changed the disk");
            serde_json::from_slice(&std::fs::read(result_file).unwrap()).unwrap()
        }
    }

    fn tree(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            found.push(entry.path());
            if entry.file_type().unwrap().is_dir() {
                found.extend(tree(&entry.path()));
            }
        }
        found.sort();
        found
    }

    /// Child half of [`Profile::resolve`]; does nothing in a normal test run.
    #[test]
    fn resolve_in_child() {
        let Some(result_file) = std::env::var_os(RESULT_FILE) else {
            return;
        };
        let explicit = std::env::var_os("KALARI_TEST_EXPLICIT").map(PathBuf::from);
        let result = resolve_db_path(explicit);
        std::fs::write(result_file, serde_json::to_vec(&result).unwrap()).unwrap();
    }

    #[test]
    fn fresh_profile_selects_the_home_directory() {
        let profile = Profile::new();
        assert_eq!(
            profile.resolve(None),
            Ok(profile.new_root().join("kalari.db"))
        );
    }

    fn write(path: PathBuf) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"fixture").unwrap();
    }

    fn assert_selection_error(result: Result<PathBuf, String>, mentions: &[&str]) {
        let message = result.expect_err("selection should fail");
        for text in ["--db <path>", "KALARI_DB_PATH"].iter().chain(mentions) {
            assert!(message.contains(text), "missing {text:?} in: {message}");
        }
    }

    #[test]
    fn sole_legacy_installation_stays_selected() {
        let profile = Profile::new();
        let legacy_db = profile.legacy_root().join("kalari.db");
        write(legacy_db.clone());
        assert_eq!(profile.resolve(None), Ok(legacy_db));
    }

    #[test]
    fn existing_home_installation_is_selected() {
        let profile = Profile::new();
        let db = profile.new_root().join("kalari.db");
        write(db.clone());
        assert_eq!(profile.resolve(None), Ok(db));
    }

    #[test]
    fn directories_without_kalari_state_do_not_count_as_installations() {
        let profile = Profile::new();
        write(profile.new_root().join("kalari.lock"));
        write(profile.new_root().join("notes.txt"));
        let legacy_db = profile.legacy_root().join("kalari.db");
        write(legacy_db.clone());
        assert_eq!(profile.resolve(None), Ok(legacy_db));
    }

    #[test]
    fn two_installations_are_ambiguous() {
        let profile = Profile::new();
        let home_db = profile.new_root().join("kalari.db");
        let legacy_db = profile.legacy_root().join("kalari.db");
        write(home_db.clone());
        write(legacy_db.clone());
        assert_selection_error(
            profile.resolve(None),
            &[&home_db.to_string_lossy(), &legacy_db.to_string_lossy()],
        );
    }

    #[test]
    fn partial_state_in_either_root_is_rejected() {
        for companion in [
            "config.toml",
            "managed-configs.json",
            "kalari.db-wal",
            "skills/abc/SKILL.md",
            "backups/claude-code.json",
        ] {
            for legacy in [false, true] {
                let profile = Profile::new();
                let root = if legacy {
                    profile.legacy_root()
                } else {
                    profile.new_root()
                };
                write(root.join(companion));
                assert_selection_error(profile.resolve(None), &[&root.to_string_lossy()]);
            }
        }
    }

    #[test]
    fn partial_home_state_is_not_hidden_by_a_legacy_installation() {
        let profile = Profile::new();
        write(profile.new_root().join("config.toml"));
        write(profile.legacy_root().join("kalari.db"));
        assert_selection_error(
            profile.resolve(None),
            &[&profile.new_root().to_string_lossy()],
        );
    }

    #[test]
    fn roots_that_cannot_be_inspected_are_rejected() {
        let not_a_directory = Profile::new();
        write(not_a_directory.new_root());
        assert_selection_error(
            not_a_directory.resolve(None),
            &[&not_a_directory.new_root().to_string_lossy()],
        );

        let db_is_a_directory = Profile::new();
        std::fs::create_dir_all(db_is_a_directory.legacy_root().join("kalari.db")).unwrap();
        assert_selection_error(
            db_is_a_directory.resolve(None),
            &[&db_is_a_directory.legacy_root().to_string_lossy()],
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_links_are_not_treated_as_missing_state() {
        for link in ["", "kalari.db"] {
            let profile = Profile::new();
            let path = profile.new_root().join(link);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let link_path = path.components().collect::<PathBuf>();
            std::os::unix::fs::symlink("unmounted-target", link_path).unwrap();
            assert_selection_error(
                profile.resolve(None),
                &[&profile.new_root().to_string_lossy()],
            );
        }
    }

    #[test]
    fn unresolved_home_is_rejected() {
        for value in [None, Some(""), Some("relative/home")] {
            let mut profile = Profile::new();
            match value {
                Some(value) => profile.set(HOME_VAR, value),
                None => profile.unset(HOME_VAR),
            }
            assert_selection_error(profile.resolve(None), &[HOME_VAR]);
        }
    }

    #[cfg(windows)]
    #[test]
    fn unknown_legacy_location_is_not_assumed_empty() {
        let mut profile = Profile::new();
        profile.unset("LOCALAPPDATA");
        assert_selection_error(profile.resolve(None), &["LOCALAPPDATA"]);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unset_xdg_data_home_falls_back_to_the_home_data_directory() {
        let mut profile = Profile::new();
        profile.unset("XDG_DATA_HOME");
        let legacy_db = profile
            .dir
            .path()
            .join("home/.local/share/kalari/kalari.db");
        write(legacy_db.clone());
        assert_eq!(profile.resolve(None), Ok(legacy_db));

        profile.set("XDG_DATA_HOME", "relative");
        assert_selection_error(profile.resolve(None), &["XDG_DATA_HOME"]);
    }

    #[test]
    fn overrides_win_without_inspecting_either_root() {
        let mut profile = Profile::new();
        write(profile.new_root().join("config.toml"));
        write(profile.legacy_root().join("kalari.db"));
        let from_env = profile.dir.path().join("env.db");
        let from_flag = profile.dir.path().join("flag.db");

        assert_eq!(profile.resolve(Some(&from_flag)), Ok(from_flag.clone()));
        profile.set("KALARI_DB_PATH", &from_env);
        assert_eq!(profile.resolve(None), Ok(from_env));
        assert_eq!(profile.resolve(Some(&from_flag)), Ok(from_flag.clone()));

        // Managed launches pass `--db` and may run without any profile variables.
        profile.vars.clear();
        assert_eq!(profile.resolve(Some(&from_flag)), Ok(from_flag));
    }

    #[test]
    fn empty_environment_override_is_ignored() {
        let mut profile = Profile::new();
        profile.set("KALARI_DB_PATH", "");
        assert_eq!(
            profile.resolve(None),
            Ok(profile.new_root().join("kalari.db"))
        );
    }

    #[test]
    fn explicit_db_path_wins() {
        let path = PathBuf::from("explicit/kalari.db");
        assert_eq!(resolve_db_path(Some(path.clone())).unwrap(), path);
    }

    #[test]
    fn create_parent_dir_creates_missing_parents() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = dir.path().join("nested").join("kalari.db");
        let resolved = create_parent_dir(db.clone()).unwrap();
        assert_eq!(resolved, db);
        assert!(db.parent().unwrap().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn created_directories_are_private_and_existing_ones_are_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = TempDir::new().unwrap();
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();

        create_parent_dir(existing.join("kalari.db")).unwrap();
        create_parent_dir(existing.join("new/kalari.db")).unwrap();

        assert_eq!(mode(&existing), 0o755);
        assert_eq!(mode(&existing.join("new")), 0o700);
    }
}
