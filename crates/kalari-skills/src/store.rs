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

fn digest(files: &BTreeMap<String, Vec<u8>>) -> String {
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
        let digest = digest(&package.files);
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
