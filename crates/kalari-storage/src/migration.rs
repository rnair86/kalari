//! Staging a verified copy of the catalog for an offline migration.

use crate::db::map_sqlite_err;
use crate::inventory::{CatalogInventory, read_inventory, read_unchanged};
use crate::lock::MigrationLease;
use kalari_core::{KalariError, Result};
use rusqlite::{Connection, MAIN_DB, OpenFlags, backup::NO_PROGRESS};
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Copy the catalog at `source` into a new private folder beside `destination`
/// and return the path of the copy, once its integrity, tables and row counts
/// are verified.
///
/// The source is only read, including changes that are still in its write-ahead
/// log. On failure the new folder is removed again. `operation_id` names that
/// folder, so it must be unique and use only ASCII letters, digits and hyphens.
pub fn stage_catalog(
    lease: &MigrationLease,
    source: &Path,
    destination: &Path,
    operation_id: &str,
) -> Result<PathBuf> {
    lease.require_held(source)?;
    lease.require_held(destination)?;
    // It becomes part of a path that is deleted on failure.
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    if operation_id.is_empty() || !operation_id.bytes().all(is_plain) {
        return Err(KalariError::Storage(format!(
            "'{operation_id}' is not a valid operation ID"
        )));
    }
    let folder = destination.with_file_name(format!(".staging-{operation_id}"));
    let staged = folder.join(destination.file_name().unwrap_or_default());
    stage_with(source, &folder, &staged, copy_database)?;
    Ok(staged)
}

fn stage_with(
    source: &Path,
    folder: &Path,
    staged: &Path,
    copy: impl FnOnce(&Connection, &Path) -> Result<()>,
) -> Result<()> {
    if !fs::exists(source)? {
        return Err(KalariError::Storage(format!(
            "no database at '{}'",
            source.display()
        )));
    }
    // Failing when the folder exists means that everything in it is ours.
    create_private_dir(folder).map_err(|err| {
        KalariError::Storage(format!("cannot create '{}': {err}", folder.display()))
    })?;
    copy_and_verify(source, staged, copy).map_err(|err| {
        let leftover = match fs::remove_dir_all(folder) {
            Ok(()) => String::new(),
            Err(err) => format!("; remove '{}' by hand: {err}", folder.display()),
        };
        let reason = match err {
            KalariError::Storage(reason) => reason,
            other => other.to_string(),
        };
        KalariError::Storage(format!(
            "cannot copy '{}': {reason}{leftover}",
            source.display()
        ))
    })
}

fn copy_and_verify(
    source: &Path,
    staged: &Path,
    copy: impl FnOnce(&Connection, &Path) -> Result<()>,
) -> Result<()> {
    let expected = read_unchanged(source, |source| {
        let contents = read_contents(source)?;
        require_space(source, staged)?;
        copy(source, staged)?;
        Ok(contents)
    })?;
    // Reopened, so this checks what reached the file.
    let staged = Connection::open_with_flags(staged, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(map_sqlite_err)?;
    require_integrity(&staged)?;
    if read_contents(&staged)? != expected {
        return Err(KalariError::Storage(
            "the copy does not match the original".to_string(),
        ));
    }
    Ok(())
}

/// Row counts, and the definition of every table and index Kalari created.
#[derive(PartialEq, Eq)]
struct Contents {
    inventory: CatalogInventory,
    schema: Vec<(String, Option<String>)>,
}

/// Damage in the original shows up here too, because the copy has the same
/// pages. SQLite skips CHECK constraints on a read-only connection, which is
/// all the original gets, so checking that one instead would miss some.
fn require_integrity(staged: &Connection) -> Result<()> {
    let integrity: String = staged
        .pragma_query_value(None, "integrity_check", |row| row.get(0))
        .map_err(map_sqlite_err)?;
    if integrity != "ok" {
        return Err(KalariError::Storage(format!(
            "the copied database failed its integrity check: {integrity}"
        )));
    }
    Ok(())
}

fn read_contents(conn: &Connection) -> Result<Contents> {
    let mut schema = conn
        .prepare(
            r"SELECT name, sql FROM sqlite_schema
              WHERE name NOT LIKE 'sqlite\_%' ESCAPE '\' ORDER BY name",
        )
        .map_err(map_sqlite_err)?;
    Ok(Contents {
        inventory: read_inventory(conn)?,
        schema: schema
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .and_then(Iterator::collect)
            .map_err(map_sqlite_err)?,
    })
}

/// Fail early unless a file as large as the database fits, by writing one. The
/// standard library cannot ask for free space, which would miss quotas anyway.
fn require_space(source: &Connection, staged: &Path) -> Result<()> {
    let pragma = |name| {
        source
            .pragma_query_value(None, name, |row| row.get::<_, i64>(0))
            .map(i64::unsigned_abs)
            .map_err(map_sqlite_err)
    };
    let size = pragma("page_count")? * pragma("page_size")?;
    File::create_new(staged)
        .and_then(|mut file| io::copy(&mut io::repeat(0).take(size), &mut file))
        .and_then(|_| fs::remove_file(staged))
        .map_err(|err| {
            KalariError::Storage(format!(
                "cannot write {size} bytes to '{}': {err}",
                staged.display()
            ))
        })
}

fn copy_database(source: &Connection, target: &Path) -> Result<()> {
    source
        .backup(MAIN_DB, target, NO_PROGRESS)
        .map_err(map_sqlite_err)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), expect(unused_mut, reason = "only Unix sets a mode"))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use tempfile::TempDir;

    /// Stage with a faulty `copy` and require that nothing is left of it.
    fn refused(copy: impl FnOnce(&Connection, &Path) -> Result<()>) -> String {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("kalari.db");
        Database::open(&source)
            .unwrap()
            .connection()
            .execute_batch(
                "INSERT INTO activity_events (ts, session_id, project_root, event_kind, outcome)
                   VALUES (1, 's', 'p', 'call', 'ok');",
            )
            .unwrap();
        let before = fs::read(&source).unwrap();
        let folder = dir.path().join("staging");
        let result = stage_with(&source, &folder, &folder.join("kalari.db"), copy);
        assert_eq!(fs::read(&source).unwrap(), before);
        assert!(!folder.exists(), "an unusable copy was left behind");
        result.unwrap_err().to_string()
    }

    /// Copy faithfully, then change the copy.
    fn altered(sql: &str) -> String {
        refused(|source, target| {
            copy_database(source, target)?;
            let copy = Connection::open(target).unwrap();
            copy.execute_batch(sql).unwrap();
            Ok(())
        })
    }

    #[test]
    fn a_copy_that_fails_midway_is_removed() {
        let message = refused(|_, target| {
            fs::write(target, "partial")?;
            Err(KalariError::Storage("disk is full".to_string()))
        });
        assert!(message.contains("disk is full"), "{message}");
    }

    #[test]
    fn a_copy_that_differs_from_the_source_is_rejected() {
        for sql in [
            "DELETE FROM activity_events",
            "DROP INDEX idx_activity_ts",
            "PRAGMA user_version = 2",
        ] {
            let message = altered(sql);
            assert!(message.contains("cannot copy"), "{message}");
        }
        let message = altered(
            "PRAGMA ignore_check_constraints = ON; UPDATE activity_events SET outcome = 'bogus'",
        );
        assert!(message.contains("integrity"), "{message}");
    }

    #[test]
    fn a_truncated_copy_is_rejected() {
        refused(|source, target| {
            copy_database(source, target)?;
            let bytes = fs::read(target)?;
            Ok(fs::write(target, &bytes[..bytes.len() / 2])?)
        });
    }
}
