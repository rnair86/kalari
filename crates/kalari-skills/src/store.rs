//! Immutable content-addressed `skills/<sha256>/` directories.

use crate::archive::SkillPackage;
use crate::error::SkillError;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct SkillStore {
    root: PathBuf,
}

fn content_digest(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hasher = Sha256::new();
    for (path, data) in files {
        for part in [path.as_bytes(), data] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl SkillStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// `skills/` next to the Kalari database.
    pub fn root_for(db_path: &Path) -> PathBuf {
        db_path.with_file_name("skills")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Write `package` under its content digest and return the digest.
    pub fn put(&self, package: &SkillPackage) -> Result<String, SkillError> {
        let digest = content_digest(&package.files);
        let target = self.root.join(&digest);
        if target.exists() {
            if self.files(&digest)? != package.files {
                return Err(SkillError::Invalid(format!(
                    "'{}' was modified on disk; delete it and retry",
                    target.display()
                )));
            }
            return Ok(digest);
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let staging = self
            .root
            .join(format!(".tmp-{}-{nanos}", std::process::id()));
        let written = (|| {
            for (path, data) in &package.files {
                let file = staging.join(path);
                if let Some(parent) = file.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(file, data)?;
            }
            fs::rename(&staging, &target)
        })();
        if let Err(err) = written {
            let _ = fs::remove_dir_all(&staging);
            // Another process may have stored the same content first.
            if !target.exists() {
                return Err(err.into());
            }
        }
        Ok(digest)
    }

    /// Check that the stored package `digest` still matches its content digest.
    pub fn verify(&self, digest: &str) -> Result<(), SkillError> {
        // It becomes part of a path, so it must be a plain digest.
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(SkillError::Invalid(format!(
                "skill package digest '{digest}' is not valid"
            )));
        }
        reject_links(&self.root.join(digest))?;
        if content_digest(&self.files(digest)?) == digest {
            return Ok(());
        }
        Err(SkillError::Invalid(format!(
            "'{}' was modified on disk; delete it and retry",
            self.root.join(digest).display()
        )))
    }

    /// Read every file of a stored version.
    pub fn files(&self, digest: &str) -> Result<BTreeMap<String, Vec<u8>>, SkillError> {
        let root = self.root.join(digest);
        let mut files = BTreeMap::new();
        let mut pending = vec![root.clone()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    pending.push(path);
                } else if let Ok(relative) = path.strip_prefix(&root) {
                    let key = relative
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/");
                    files.insert(key, fs::read(&path)?);
                }
            }
        }
        Ok(files)
    }
}

/// Refuse symlinks anywhere beneath `path`, so verification never attests
/// bytes from outside the package.
fn reject_links(path: &Path) -> Result<(), SkillError> {
    let kind = std::fs::symlink_metadata(path)
        .map_err(SkillError::Io)?
        .file_type();
    if kind.is_symlink() {
        return Err(SkillError::Invalid(format!(
            "'{}' is a link; only real files and folders can move",
            path.display()
        )));
    }
    if kind.is_dir() {
        for entry in std::fs::read_dir(path).map_err(SkillError::Io)? {
            reject_links(&entry.map_err(SkillError::Io)?.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::SkillPackage;

    fn package() -> SkillPackage {
        SkillPackage {
            path: "demo".to_string(),
            name: "demo".to_string(),
            description: "demo".to_string(),
            files: BTreeMap::from([
                ("SKILL.md".to_string(), b"# demo".to_vec()),
                ("refs/a.md".to_string(), b"a".to_vec()),
            ]),
        }
    }

    #[test]
    fn a_stored_package_verifies_and_drift_does_not() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = SkillStore::new(dir.path().to_path_buf());
        let digest = store.put(&package()).unwrap();
        store.verify(&digest).unwrap();
        // Drift on disk no longer matches the recorded digest.
        std::fs::write(dir.path().join(&digest).join("SKILL.md"), b"# edited").unwrap();
        let message = store.verify(&digest).unwrap_err().to_string();
        assert!(message.contains(&digest), "{message}");
        // Unknown digests fail without creating anything.
        assert!(store.verify(&"ab".repeat(32)).is_err());
        assert!(!dir.path().join("ab".repeat(32)).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_package_does_not_verify() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = SkillStore::new(dir.path().to_path_buf());
        let digest = store.put(&package()).unwrap();
        let package = dir.path().join(&digest);
        let elsewhere = dir.path().join("elsewhere.md");
        std::fs::rename(package.join("SKILL.md"), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, package.join("SKILL.md")).unwrap();
        let message = store.verify(&digest).unwrap_err().to_string();
        assert!(message.contains("is a link"), "{message}");
    }
}
