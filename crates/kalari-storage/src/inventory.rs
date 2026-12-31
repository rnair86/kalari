//! Read-only inventory of an existing catalog, for previewing a migration.

use crate::db::map_sqlite_err;
use kalari_core::{KalariError, Result};
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const SCHEMA_VERSION: i64 = 1;

/// What a catalog holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogInventory {
    pub servers: u64,
    pub held_servers: u64,
    pub tools: u64,
    pub held_tools: u64,
    pub skills: u64,
    pub skill_versions: u64,
    pub history_events: u64,
    /// Content digests of every package an installed skill version refers to.
    pub skill_digests: Vec<String>,
}

/// Count what the catalog at `path` holds without creating or changing a file.
///
/// An ordinary open, even a read-only one, may create `-wal` and `-shm` files.
pub fn inspect_catalog(path: &Path) -> Result<CatalogInventory> {
    read_unchanged(path, read_inventory)
}

/// Run `read` on one snapshot of the database at `path`, without creating or
/// changing a file, and fail if the files changed meanwhile.
pub(crate) fn read_unchanged<T>(
    path: &Path,
    read: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let before = file_states(path)?;
    let conn = open_without_writing(path)?;
    let found = conn
        .unchecked_transaction()
        .map_err(map_sqlite_err)
        .and_then(|snapshot| read(&snapshot));
    drop(conn);
    // An immutable read takes no locks, so a concurrent writer could tear it.
    if file_states(path)? != before {
        return Err(KalariError::Storage(
            "the database changed while it was being read; stop every Kalari session and retry"
                .to_string(),
        ));
    }
    found
}

fn open_without_writing(path: &Path) -> Result<Connection> {
    let size = |suffix| Ok::<_, KalariError>(file_state(&beside(path, suffix))?.map(|s| s.0));
    let access = if size("-shm")?.is_some() && size("-wal")?.is_some() {
        "readonly_shm=1"
    } else if size("-wal")?.unwrap_or(0) == 0 && size("-journal")?.unwrap_or(0) == 0 {
        "immutable=1"
    } else {
        return Err(KalariError::Storage(
            "an interrupted session left changes that cannot be read without writing; \
             run 'kalari history --db <path>' once to recover them, then retry"
                .to_string(),
        ));
    };
    let path = path
        .to_str()
        .ok_or_else(|| KalariError::Storage("the path is not valid Unicode".to_string()))?;
    Connection::open_with_flags(
        format!("file:{}?mode=ro&{access}", percent_encode(path)),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(map_sqlite_err)
}

pub(crate) fn read_inventory(conn: &Connection) -> Result<CatalogInventory> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    if version != SCHEMA_VERSION {
        return Err(KalariError::Storage(format!(
            "not a Kalari database this release can read (schema version {version}, expected {SCHEMA_VERSION})"
        )));
    }
    let count = |from: &str| {
        conn.query_row(&format!("SELECT COUNT(*) FROM {from}"), [], |row| {
            row.get::<_, i64>(0)
        })
        .map(i64::unsigned_abs)
        .map_err(map_sqlite_err)
    };
    let mut digests = conn
        .prepare(
            "SELECT content_digest FROM skill_versions
             UNION SELECT active_digest FROM installed_skills ORDER BY 1",
        )
        .map_err(map_sqlite_err)?;
    Ok(CatalogInventory {
        servers: count("approved_servers")?,
        held_servers: count("approved_servers WHERE status = 'changed_held'")?,
        tools: count("approved_tools")?,
        held_tools: count("approved_tools WHERE status IN ('new_held', 'changed_held')")?,
        skills: count("installed_skills")?,
        skill_versions: count("skill_versions")?,
        history_events: count("activity_events")?,
        skill_digests: digests
            .query_map([], |row| row.get(0))
            .and_then(Iterator::collect)
            .map_err(map_sqlite_err)?,
    })
}

type FileState = Option<(u64, Option<SystemTime>)>;

fn file_states(path: &Path) -> Result<[FileState; 3]> {
    Ok([
        file_state(path)?,
        file_state(&beside(path, "-wal"))?,
        file_state(&beside(path, "-journal"))?,
    ])
}

fn file_state(path: &Path) -> Result<FileState> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some((metadata.len(), metadata.modified().ok()))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Encode a whole path for a `file:` URI, separators included, so SQLite
/// decodes exactly the same path whatever its prefix looks like.
fn percent_encode(path: &str) -> String {
    path.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use tempfile::TempDir;

    fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect();
        files.sort();
        files
    }

    fn names(dir: &Path) -> Vec<PathBuf> {
        snapshot(dir).into_iter().map(|(path, _)| path).collect()
    }

    fn seed(path: &Path) -> Database {
        let db = Database::open(path).unwrap();
        db.connection()
            .execute_batch(
                "INSERT INTO approved_servers VALUES
                   ('one', 'h', '{}', NULL, NULL, 'approved', 1),
                   ('two', 'h', '{}', 'p', '{}', 'changed_held', 1);
                 INSERT INTO approved_tools (server_name, tool_name, status) VALUES
                   ('one', 'a', 'approved'), ('one', 'b', 'new_held'),
                   ('one', 'c', 'changed_held'), ('one', 'd', 'rejected');
                 INSERT INTO installed_skills VALUES ('s', 'r', 'p', 'c2', 'd2', 1);
                 INSERT INTO skill_versions VALUES ('s', 'c1', 'd1', 1), ('s', 'c2', 'd2', 1);
                 INSERT INTO activity_events (ts, session_id, project_root, event_kind, outcome)
                   VALUES (1, 's', 'p', 'call', 'ok');",
            )
            .unwrap();
        db
    }

    fn expected() -> CatalogInventory {
        CatalogInventory {
            servers: 2,
            held_servers: 1,
            tools: 4,
            held_tools: 2,
            skills: 1,
            skill_versions: 2,
            history_events: 1,
            skill_digests: vec!["d1".to_string(), "d2".to_string()],
        }
    }

    #[test]
    fn a_closed_catalog_is_counted_without_creating_files() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("odd name %41#.db");
        drop(seed(&path));
        let before = snapshot(dir.path());
        assert!(!beside(&path, "-wal").exists() && !beside(&path, "-shm").exists());

        assert_eq!(inspect_catalog(&path).unwrap(), expected());
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn changes_still_in_the_wal_of_an_open_session_are_counted() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("kalari.db");
        let session = seed(&path);
        let before = names(dir.path());
        assert!(beside(&path, "-wal").exists() && beside(&path, "-shm").exists());

        assert_eq!(inspect_catalog(&path).unwrap(), expected());
        assert_eq!(names(dir.path()), before);
        drop(session);
    }

    /// Copy an open catalog's files, as an interrupted session leaves them.
    fn interrupted(names: &[&str]) -> (TempDir, PathBuf) {
        let live = TempDir::new().unwrap();
        let session = seed(&live.path().join("kalari.db"));
        let dir = TempDir::new().unwrap();
        for name in names {
            fs::copy(live.path().join(name), dir.path().join(name)).unwrap();
        }
        drop(session);
        let path = dir.path().join("kalari.db");
        (dir, path)
    }

    #[test]
    fn changes_left_by_an_interrupted_session_are_counted_and_left_in_place() {
        let (dir, path) = interrupted(&["kalari.db", "kalari.db-wal", "kalari.db-shm"]);
        let before = snapshot(dir.path());

        assert_eq!(inspect_catalog(&path).unwrap(), expected());
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn changes_that_need_recovery_are_reported_instead_of_missed() {
        let (dir, path) = interrupted(&["kalari.db", "kalari.db-wal"]);
        let before = snapshot(dir.path());

        let err = inspect_catalog(&path).unwrap_err().to_string();
        assert!(err.contains("interrupted session"), "{err}");
        assert_eq!(snapshot(dir.path()), before);

        // The advice in the message is an ordinary open.
        drop(Database::open(&path).unwrap());
        assert_eq!(inspect_catalog(&path).unwrap(), expected());
    }

    #[test]
    fn files_that_are_not_a_readable_catalog_are_rejected_unchanged() {
        for contents in [&b""[..], b"not a database, but long enough to be one"] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("kalari.db");
            fs::write(&path, contents).unwrap();
            assert!(inspect_catalog(&path).is_err());
            assert_eq!(snapshot(dir.path()), [(path, contents.to_vec())]);
        }
        let dir = TempDir::new().unwrap();
        assert!(inspect_catalog(&dir.path().join("missing.db")).is_err());
        assert!(names(dir.path()).is_empty());
    }
}
