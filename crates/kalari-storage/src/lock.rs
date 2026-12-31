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
        Ok(lease)
    }

    fn take(
        &mut self,
        path: &Path,
        lock: impl FnOnce(&File) -> std::result::Result<(), TryLockError>,
        busy: impl FnOnce() -> String,
    ) -> Result<()> {
        let failed = |action, err: std::io::Error| {
            KalariError::Storage(format!("cannot {action} '{}': {err}", path.display()))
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
    KalariError::Storage(format!("cannot resolve '{}': {err}", path.display()))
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
    file: File,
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
        Ok(Self { file, path })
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

/// Atomically replace `target` by writing to a sibling temporary file, flushing
/// to disk, and renaming into place.
pub fn write_atomic(target: impl AsRef<Path>, bytes: &[u8]) -> Result<()> {
    let target = target.as_ref();
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let unique = format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp_path = parent.join(unique);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use tempfile::TempDir;

    fn root(dir: &TempDir, name: &str) -> PathBuf {
        let root = dir.path().join(name);
        fs::create_dir(&root).unwrap();
        root.join("kalari.db")
    }

    fn busy<T>(result: Result<T>) -> String {
        match result {
            Ok(_) => panic!("expected a busy error"),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn ordinary_sessions_share_a_root_and_keep_a_migration_out() {
        let dir = TempDir::new().unwrap();
        let (source, destination) = (root(&dir, "a"), root(&dir, "b"));
        let first = Lease::shared(&source).unwrap();
        let second = Lease::shared(&source).unwrap();
        for session in [first, second] {
            let message = busy(MigrationLease::acquire(&source, &destination));
            assert!(message.contains("in use"), "{message}");
            drop(session);
        }
        let migration = MigrationLease::acquire(&source, &destination).unwrap();
        for db in [&source, &destination] {
            let message = busy(Lease::shared(db));
            assert!(message.contains("being migrated"), "{message}");
        }
        drop(migration);
        Lease::shared(&source).unwrap();
    }

    #[test]
    fn a_failed_migration_lease_releases_the_root_it_already_held() {
        let dir = TempDir::new().unwrap();
        let (first, second) = (root(&dir, "a"), root(&dir, "b"));
        let missing = dir.path().join("missing").join("kalari.db");
        for (source, destination) in [(&first, &second), (&second, &first)] {
            let session = Lease::shared(&second).unwrap();
            busy(MigrationLease::acquire(source, destination));
            Lease::shared(&first).unwrap();
            drop(session);

            let writer = AdvisoryLock::acquire(second.with_file_name(LOCK_FILE)).unwrap();
            busy(MigrationLease::acquire(source, destination));
            Lease::shared(&first).unwrap();
            Lease::shared(&second).unwrap();
            drop(writer);
        }
        assert!(MigrationLease::acquire(&first, &missing).is_err());
        assert!(!missing.parent().unwrap().exists());
        Lease::shared(&first).unwrap();
        MigrationLease::acquire(&first, &second).unwrap();
    }

    #[test]
    fn argument_order_does_not_decide_which_root_is_locked_first() {
        let dir = TempDir::new().unwrap();
        let (a, b) = (root(&dir, "a"), root(&dir, "b"));
        let _sessions = [&a, &b].map(|db| Lease::shared(db).unwrap());
        // With both roots in use, the error names the one tried first.
        let first = a.parent().unwrap().display().to_string();
        for (source, destination) in [(&a, &b), (&b, &a)] {
            let message = busy(MigrationLease::acquire(source, destination));
            assert!(message.contains(&format!("'{first}'")), "{message}");
        }
    }

    #[test]
    fn opposite_migrations_never_wait_for_each_other() {
        let dir = TempDir::new().unwrap();
        let (a, b) = (root(&dir, "a"), root(&dir, "b"));
        thread::scope(|scope| {
            for (source, destination) in [(&a, &b), (&b, &a)] {
                scope.spawn(move || {
                    for _ in 0..200 {
                        let _ = MigrationLease::acquire(source, destination);
                    }
                });
            }
        });
        MigrationLease::acquire(&a, &b).unwrap();
    }

    #[test]
    fn one_folder_cannot_be_both_roots() {
        let dir = TempDir::new().unwrap();
        let db = root(&dir, "a");
        let alias = dir.path().join("a").join("..").join("a").join("other.db");
        // Locking the same file twice would fail too, but with advice to stop
        // sessions that do not exist.
        let message = busy(MigrationLease::acquire(&db, &alias));
        assert!(message.contains("both source and destination"), "{message}");
        Lease::shared(&db).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_database_is_leased_where_it_really_lives() {
        let dir = TempDir::new().unwrap();
        let (real, link) = (root(&dir, "a"), root(&dir, "b"));
        let destination = root(&dir, "c");
        fs::write(&real, "").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let _session = Lease::shared(&link).unwrap();
        busy(MigrationLease::acquire(&real, &destination));
    }

    #[test]
    fn advisory_lock_serializes_concurrent_writers() {
        let dir = TempDir::new().unwrap();
        let lock_path = dir.path().join("kalari.lock");
        let counter_path = dir.path().join("counter.txt");
        write_atomic(&counter_path, b"0").unwrap();

        let in_critical = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        for _ in 0..4 {
            let lp = lock_path.clone();
            let cp = counter_path.clone();
            let active = Arc::clone(&in_critical);
            handles.push(thread::spawn(move || {
                for _ in 0..10 {
                    let _guard = AdvisoryLock::acquire(&lp).unwrap();
                    let prev = active.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(prev, 0, "two threads entered critical section at once");

                    let val: usize = fs::read_to_string(&cp).unwrap().trim().parse().unwrap();
                    write_atomic(&cp, (val + 1).to_string().as_bytes()).unwrap();

                    active.fetch_sub(1, Ordering::SeqCst);
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let final_val: usize = fs::read_to_string(&counter_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(final_val, 40);
    }
}
