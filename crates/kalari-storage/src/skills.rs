//! `installed_skills` and `skill_versions` access.

use crate::db::{CachedDatabase, Database, map_sqlite_err, now_unix_secs};
use kalari_core::{InstalledSkill, KalariError, Result, SkillCatalog};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use std::path::PathBuf;

const COLUMNS: &str = "skill_name, source_repo, source_path, active_commit, active_digest";

fn read_skill_row(row: &Row<'_>) -> rusqlite::Result<InstalledSkill> {
    Ok(InstalledSkill {
        skill_name: row.get(0)?,
        source_repo: row.get(1)?,
        source_path: row.get(2)?,
        active_commit: row.get(3)?,
        active_digest: row.get(4)?,
    })
}

fn get(conn: &Connection, name: &str) -> Result<Option<InstalledSkill>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM installed_skills WHERE skill_name = ?1"),
        [name],
        read_skill_row,
    )
    .optional()
    .map_err(map_sqlite_err)
}

fn record_version(conn: &Connection, skill: &InstalledSkill) -> Result<()> {
    // Keeping the first row per commit preserves the order rollback walks.
    conn.execute(
        "INSERT INTO skill_versions (skill_name, commit_sha, content_digest, installed_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (skill_name, commit_sha) DO UPDATE SET content_digest = ?3",
        params![
            skill.skill_name,
            skill.active_commit,
            skill.active_digest,
            now_unix_secs()
        ],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

fn activate(conn: &Connection, name: &str, commit: &str, digest: &str) -> Result<()> {
    conn.execute(
        "UPDATE installed_skills SET active_commit = ?2, active_digest = ?3 WHERE skill_name = ?1",
        params![name, commit, digest],
    )
    .map_err(map_sqlite_err)?;
    Ok(())
}

fn not_installed(name: &str) -> KalariError {
    KalariError::Skill(format!("skill '{name}' is not installed"))
}

impl Database {
    fn write_transaction(&self) -> Result<rusqlite::Transaction<'_>> {
        rusqlite::Transaction::new_unchecked(self.connection(), TransactionBehavior::Immediate)
            .map_err(map_sqlite_err)
    }

    pub fn get_skill(&self, name: &str) -> Result<Option<InstalledSkill>> {
        get(self.connection(), name)
    }

    pub fn list_skills(&self) -> Result<Vec<InstalledSkill>> {
        let mut stmt = self
            .connection()
            .prepare(&format!(
                "SELECT {COLUMNS} FROM installed_skills ORDER BY skill_name"
            ))
            .map_err(map_sqlite_err)?;
        let rows = stmt.query_map([], read_skill_row).map_err(map_sqlite_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(map_sqlite_err)
    }

    /// Record a new skill and its first version. Fails if the name is taken.
    pub fn insert_skill(&self, skill: &InstalledSkill) -> Result<()> {
        let tx = self.write_transaction()?;
        if get(&tx, &skill.skill_name)?.is_some() {
            return Err(KalariError::Skill(format!(
                "skill '{}' already exists; pass --as <alias>",
                skill.skill_name
            )));
        }
        tx.execute(
            "INSERT INTO installed_skills
               (skill_name, source_repo, source_path, active_commit, active_digest, installed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                skill.skill_name,
                skill.source_repo,
                skill.source_path,
                skill.active_commit,
                skill.active_digest,
                now_unix_secs()
            ],
        )
        .map_err(map_sqlite_err)?;
        record_version(&tx, skill)?;
        tx.commit().map_err(map_sqlite_err)
    }

    /// Switch to `next`, only if `expected_commit` is still the active one.
    pub fn update_skill(&self, next: &InstalledSkill, expected_commit: &str) -> Result<()> {
        let tx = self.write_transaction()?;
        let current = get(&tx, &next.skill_name)?.ok_or_else(|| not_installed(&next.skill_name))?;
        if current.active_commit != expected_commit {
            return Err(KalariError::Skill(format!(
                "skill '{}' changed during the update; run it again",
                next.skill_name
            )));
        }
        record_version(&tx, next)?;
        activate(
            &tx,
            &next.skill_name,
            &next.active_commit,
            &next.active_digest,
        )?;
        tx.commit().map_err(map_sqlite_err)
    }

    /// Activate an installed version: `target` (a commit or unique prefix), or
    /// the one installed before the active version.
    /// `check` vets the chosen version's digest before anything is switched.
    pub fn rollback_skill(
        &self,
        name: &str,
        target: Option<&str>,
        check: impl FnOnce(&str) -> Result<()>,
    ) -> Result<InstalledSkill> {
        let tx = self.write_transaction()?;
        let mut current = get(&tx, name)?.ok_or_else(|| not_installed(name))?;
        let versions: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT commit_sha, content_digest FROM skill_versions
                     WHERE skill_name = ?1 ORDER BY rowid",
                )
                .map_err(map_sqlite_err)?;
            let rows = stmt
                .query_map([name], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(map_sqlite_err)?;
            rows.collect::<rusqlite::Result<_>>()
                .map_err(map_sqlite_err)?
        };
        let found = match target {
            Some(prefix) => {
                let mut matches = versions.iter().filter(|(sha, _)| sha.starts_with(prefix));
                match (matches.next(), matches.next()) {
                    (Some(one), None) if !prefix.is_empty() => Some(one),
                    _ => None,
                }
            }
            None => versions
                .iter()
                .position(|(sha, _)| *sha == current.active_commit)
                .and_then(|active| versions[..active].last()),
        };
        let (commit, digest) = found.ok_or_else(|| {
            let known: Vec<&str> = versions.iter().map(|(sha, _)| sha.as_str()).collect();
            KalariError::Skill(format!(
                "no such earlier version of '{name}'; installed commits: {}",
                known.join(", ")
            ))
        })?;
        check(digest)?;
        activate(&tx, name, commit, digest)?;
        tx.commit().map_err(map_sqlite_err)?;
        current.active_commit = commit.clone();
        current.active_digest = digest.clone();
        Ok(current)
    }

    pub fn remove_skill(&self, name: &str) -> Result<()> {
        let removed = self
            .connection()
            .execute("DELETE FROM installed_skills WHERE skill_name = ?1", [name])
            .map_err(map_sqlite_err)?;
        if removed == 0 {
            return Err(not_installed(name));
        }
        Ok(())
    }
}

/// `SkillCatalog` backed by a lazily opened shared SQLite connection.
pub struct SqliteSkillCatalog {
    cache: CachedDatabase,
}

impl SqliteSkillCatalog {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            cache: CachedDatabase::new(db_path),
        }
    }
}

impl SkillCatalog for SqliteSkillCatalog {
    fn list_skills(&self) -> Result<Vec<InstalledSkill>> {
        self.cache.with_db(|db| db.list_skills())
    }
}
