use crate::db::Database;
use kalari_core::{KalariError, Result};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Guards single writes to `config.toml` and `managed-configs.json`.
pub const LOCK_FILE: &str = "kalari.lock";

/// Guards the whole installation for as long as a process uses it.
pub const LEASE_FILE: &str = "kalari.lease";

/// Keeps an installation in place while a process uses it.
///
/// Every ordinary user shares the lease of the database's folder, and a
/// migration needs it alone. Neither ever waits, so nothing can deadlock and an
/// agent starting `serve` gets an error instead of hanging. Released on drop.
#[derive(Debug)]
pub struct Lease {
    files: Vec<File>,
}

impl Lease {
    /// Share the folder that holds `db_path`, which must exist. Several leases
    /// can be held by one process.
    pub fn shared(db_path: &Path) -> Result<Self> {
        let root = lease_root(db_path)?;
        let mut lease = Self { files: Vec::new() };
        lease.take(&root.join(LEASE_FILE), File::try_lock_shared, || {
            format!(
                "'{}' is being migrated; retry when 'kalari migrate-data' has finished",
                root.display()
            )
        })?;
        Ok(())
    }

    fn take(
        &mut self,
        path: &Path,
        lock: impl FnOnce(&File) -> std::result::Result<(), TryLockError>,
        busy: impl FnOnce() -> String,
    ) -> Result<()> {
        let failed = |action, err: std::io::Error| {
            KalariError::Storage(format!("cannot {action} '{path}': {err}", path.display()))
        };
        let file = open_lock_file(path).map_err(|err| failed("open", err))?;
        match lock(&file) {
            Ok(()) => {
                self.files.push(file);
                Ok(())
            }
            Err(TryLockError::WouldBlock) => Err(KalariError::Storage(busy())),
            Err(TryLockError::Error(err)) => Err(failed("lock", err)),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        for file in &self.files {
            let _ = file.unlock();
        }
    }
}

/// Exclusive use of two installations, for moving one to the other.
#[derive(Debug)]
pub struct MigrationLease {
    roots: [PathBuf; 2],
    lease: Arc<Lease>,
}

impl MigrationLease {
    /// Take both folders, which must exist, or neither. Fails at once while any
    /// session, command or config write is using one of them.
    ///
    /// Releases before this lease existed do not take part, so they have to be
    /// stopped by the user.
    pub fn acquire(source_db: &Path, destination_db: &Path) -> Result<Self> {
        // Canonical roots order and compare; the plain ones are for messages.
        let root = |db| Ok::<_, KalariError>((canonical_root(db)?, lease_root(db)?));
        let mut roots = [root(source_db)?, root(destination_db)?];
        if roots[0].0 == roots[1].0 {
            return Err(KalariError::Storage(format!(
                "'{}' cannot be both source and destination",
                roots[0].1.display()
            )));
        }
        // One order for every caller, whichever root is the source.
        roots.sort();
        let mut lease = Lease { files: Vec::new() };
        for (_, root) in &roots {
            for name in [LEASE_FILE, LOCK_FILE] {
                // An early return drops `lease`, which releases earlier roots.
                lease.take(&root.join(name), File::try_lock, || {
                    format!(
                        "'{}' is in use; stop every agent session and Kalari command that uses it, then retry",
                        root.display()
                    )
                })?;
            }
        }
        Ok(Self {
            roots: roots.map(|(canonical, _)| canonical),
            lease: Arc::new(lease),
        })
    }

    /// Open a database in one of the held folders. An ordinary open would be
    /// refused, because this lease excludes the shared one it needs. The folders
    /// stay held until the database closes too.
    pub fn open_database(&self, db_path: &Path) -> Result<Database> {
        self.require_held(db_path)?;
        Database::open_leased(db_path, Arc::clone(&self.lease))
    }

    /// Fail unless `db_path` lives in one of the folders this migration holds.
    /// Migration steps outside this crate call this before touching the
    /// source, so an unheld staging call fails instead of racing a session.
    pub fn require_held(&self, db_path: &Path) -> Result<()> {
        let root = canonical_root(db_path)?;
        if !self.roots.contains(&root) {
            return Err(KalariError::Storage(format!(
                "'{}' is not part of this migration",
                root.display()
            )));
        }
        Ok(())
    }
}

/// The folder whose lease covers `db_path`. A linked database belongs to the
/// folder it really lives in. Links in parent folders need no care here,
/// because they lead to the same lease file.
fn lease_root(db_path: &Path) -> Result<PathBuf> {
    let is_link = fs::symlink_metadata(db_path).is_ok_and(|m| m.file_type().is_symlink());
    let db_path = if is_link {
        fs::canonicalize(db_path).map_err(|err| cannot_resolve(db_path, &err))?
    } else {
        db_path.to_path_buf()
    };
    Ok(match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    })
}

/// [`lease_root`] with every alias resolved, for ordering and comparing.
fn canonical_root(db_path: &Path) -> Result<PathBuf> {
    let root = lease_root(db_path)?;
    fs::canonicalize(&root).map_err(|err| cannot_resolve(&root, &err))
}

fn cannot_resolve(path: &Path, err: &std::io::Error) -> KalariError {
    KalariError::Storage(format!("cannot resolve '{path}': {err}", path.display()))
}

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

/// Cross-platform OS advisory file lock guarding `config.toml` and
/// `managed-configs.json` writes. Released automatically when dropped.
pub struct AdvisoryLock {
    file: PathBuf,
    path: PathBuf,
}

impl AdvisoryLock {
    /// Acquire an exclusive advisory lock on `lock_path`, blocking until available.
    pub fn acquire(lock_path: impl AsRef<Path>) -> Result<Self> {
        let path = lock_path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = open_lock_file(&path)?;
        file.lock()?;
        Ok(Self { file: path.clone(), path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AdvisoryLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
