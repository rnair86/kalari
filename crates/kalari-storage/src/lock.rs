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

/// Durable journal/marker file tracking an offline migration in a root folder.
pub const MIGRATION_JOURNAL_FILE: &str = "migration-journal.json";

/// Current schema version for [`MIGRATION_JOURNAL_FILE`].
pub const MIGRATION_JOURNAL_VERSION: u32 = 1;

/// Verify that `db_path`'s installation folder is not blocked by an active,
/// interrupted, retired, or corrupt migration journal.
pub fn check_migration_state(db_path: &Path) -> Result<()> {
    let root = lease_root(db_path)?;
    let marker_path = root.join(MIGRATION_JOURNAL_FILE);
    let metadata = match fs::symlink_metadata(&marker_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(KalariError::Storage(format!(
                "cannot inspect recovery record '{}': {err}",
                marker_path.display()
            )));
        }
    };
    if is_symlink_or_reparse(&metadata) {
        return Err(KalariError::Storage(format!(
            "corrupt recovery record '{}': links are not allowed",
            marker_path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(KalariError::Storage(format!(
            "corrupt recovery record '{}': expected a regular file",
            marker_path.display()
        )));
    }
    let raw = fs::read_to_string(&marker_path).map_err(|err| {
        KalariError::Storage(format!(
            "cannot read recovery record '{}': {err}",
            marker_path.display()
        ))
    })?;
    let corrupt = |reason: &str| {
        KalariError::Storage(format!(
            "corrupt recovery record '{}': {reason}; resolve or inspect before reopening",
            marker_path.display()
        ))
    };
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|_| corrupt("invalid JSON"))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| corrupt("expected a JSON object"))?;

    let version = obj
        .get("version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| corrupt("missing or invalid version"))?;
    if version != u64::from(MIGRATION_JOURNAL_VERSION) {
        return Err(corrupt(&format!("unsupported version {version}")));
    }

    let operation_id = obj
        .get("operation_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| corrupt("missing operation_id"))?;
    if operation_id.is_empty()
        || !operation_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(corrupt("invalid operation_id"));
    }

    let role = obj
        .get("role")
        .and_then(|v| v.as_str())
        .ok_or_else(|| corrupt("missing role"))?;
    if role != "destination" && role != "source" {
        return Err(corrupt("invalid role"));
    }

    let phase = obj
        .get("phase")
        .and_then(|v| v.as_str())
        .ok_or_else(|| corrupt("missing phase"))?;
    match phase {
        "completed" => {
            if role == "destination" {
                let non_empty_str = |key: &str| {
                    obj.get(key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.is_empty())
                };
                let dest_matches_root = obj
                    .get("destination_db")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .and_then(|s| Path::new(s).parent())
                    .is_some_and(|p| {
                        p == root || fs::canonicalize(p).ok() == fs::canonicalize(&root).ok()
                    });
                let valid_files =
                    obj.get("files")
                        .and_then(|v| v.as_array())
                        .is_some_and(|files| {
                            !files.is_empty()
                                && files.iter().all(|f| {
                                    f.as_object().is_some_and(|o| {
                                        o.get("relative_path")
                                            .and_then(|v| v.as_str())
                                            .is_some_and(|s| !s.is_empty())
                                            && o.get("status").and_then(|v| v.as_str())
                                                == Some("applied")
                                    })
                                })
                        });
                let valid_targets =
                    obj.get("targets")
                        .and_then(|v| v.as_array())
                        .is_some_and(|targets| {
                            targets.iter().all(|t| {
                                t.as_object().is_some_and(|o| {
                                    o.get("status").and_then(|v| v.as_str()) == Some("applied")
                                })
                            })
                        });
                if !non_empty_str("source_db")
                    || !dest_matches_root
                    || !non_empty_str("staged_root")
                    || !valid_files
                    || !valid_targets
                {
                    return Err(corrupt("incomplete or invalid destination journal"));
                }
                Ok(())
            } else {
                Err(KalariError::Storage(format!(
                    "'{}' was migrated by operation '{operation_id}'; use the migrated installation instead",
                    root.display()
                )))
            }
        }
        "prepared" | "switching_files" | "switching_targets" | "verifying" => {
            Err(KalariError::Storage(format!(
                "interrupted migration '{operation_id}' (phase '{phase}') in '{}'; run 'kalari migrate-data --resume' or 'kalari migrate-data --rollback'",
                root.display()
            )))
        }
        "rolling_back" => Err(KalariError::Storage(format!(
            "interrupted migration rollback '{operation_id}' in '{}'; run 'kalari migrate-data --rollback' to finish compensation",
            root.display()
        ))),
        _ => Err(corrupt("unknown phase")),
    }
}

fn is_symlink_or_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_type().is_symlink()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Flush parent directory metadata where supported by the OS.
pub fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            let dir = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            File::open(dir)?.sync_all()?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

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
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x0002_0000;
        options.custom_flags(O_NOFOLLOW);
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        const O_NOFOLLOW: i32 = 0x0100;
        options.custom_flags(O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if is_symlink_or_reparse(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to follow symlink or reparse point for lock file",
        ));
    }
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lock file path is not a regular file",
        ));
    }
    Ok(file)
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

    sync_parent_dir(target)?;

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

    #[test]
    fn check_migration_state_allows_clear_and_completed_destination_and_blocks_interrupted_or_corrupt()
     {
        let dir = TempDir::new().unwrap();
        let db = root(&dir, "inst");
        let journal = db.with_file_name(MIGRATION_JOURNAL_FILE);

        // No journal -> allowed.
        check_migration_state(&db).unwrap();

        // Active / interrupted phases -> blocked on both roles.
        for role in ["destination", "source"] {
            for phase in [
                "prepared",
                "switching_files",
                "switching_targets",
                "verifying",
            ] {
                fs::write(
                    &journal,
                    format!(
                        r#"{{"version":1,"operation_id":"op-123","role":"{role}","phase":"{phase}"}}"#
                    ),
                )
                .unwrap();
                let err = check_migration_state(&db).unwrap_err().to_string();
                assert!(err.contains("op-123"), "{err}");
                assert!(err.contains("--resume"), "{err}");
                assert!(err.contains("--rollback"), "{err}");
            }

            // Rolling back directs only to --rollback (not --resume).
            fs::write(
                &journal,
                format!(
                    r#"{{"version":1,"operation_id":"op-123","role":"{role}","phase":"rolling_back"}}"#
                ),
            )
            .unwrap();
            let err = check_migration_state(&db).unwrap_err().to_string();
            assert!(err.contains("op-123"), "{err}");
            assert!(err.contains("--rollback"), "{err}");
            assert!(!err.contains("--resume"), "{err}");
        }

        // Completed destination -> allowed only when required journal fields are valid and bound to this root.
        let dest_str = serde_json::to_string(&db).unwrap();
        let staged_str = serde_json::to_string(&db.with_file_name(".staging-op-123")).unwrap();
        fs::write(
            &journal,
            format!(
                r#"{{"version":1,"operation_id":"op-123","role":"destination","phase":"completed","source_db":"/a/kalari.db","destination_db":{dest_str},"staged_root":{staged_str},"files":[{{"relative_path":"kalari.db","kind":"database","status":"applied"}}],"targets":[]}}"#
            ),
        )
        .unwrap();
        check_migration_state(&db).unwrap();

        // Truncated or malformed completed destination -> blocked.
        for bad_completed in [
            r#"{"version":1,"operation_id":"op-123","role":"destination","phase":"completed"}"#,
            r#"{"version":1,"operation_id":"op-123","role":"destination","phase":"completed","source_db":"","destination_db":"","staged_root":"","files":[null],"targets":[]}"#,
        ] {
            fs::write(&journal, bad_completed).unwrap();
            assert!(check_migration_state(&db).is_err());
        }

        // Completed source -> blocked as retired/stale.
        fs::write(
            &journal,
            r#"{"version":1,"operation_id":"op-123","role":"source","phase":"completed"}"#,
        )
        .unwrap();
        let err = check_migration_state(&db).unwrap_err().to_string();
        assert!(err.contains("op-123"), "{err}");

        // Corrupt JSON, bad version, bad role, bad phase, bad operation_id -> blocked.
        for bad in [
            "not json",
            "{}",
            r#"{"version":2,"operation_id":"op-123","role":"destination","phase":"completed"}"#,
            r#"{"version":1,"operation_id":"../escape","role":"destination","phase":"completed"}"#,
            r#"{"version":1,"operation_id":"op-123","role":"other","phase":"completed"}"#,
            r#"{"version":1,"operation_id":"op-123","role":"destination","phase":"unknown"}"#,
        ] {
            fs::write(&journal, bad).unwrap();
            assert!(
                check_migration_state(&db).is_err(),
                "expected corrupt journal to fail: {bad}"
            );
        }

        // Directory in place of journal -> blocked.
        fs::remove_file(&journal).unwrap();
        fs::create_dir(&journal).unwrap();
        assert!(check_migration_state(&db).is_err());
    }
}
