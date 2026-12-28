//! Validates a repository tarball and reads one skill folder out of it, in memory,
//! so nothing is written until the whole archive has passed.

use crate::error::SkillError;
use flate2::read::GzDecoder;
use kalari_core::frontmatter;
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use tar::{Archive, Entry, EntryType};

/// Decompressed bytes scanned before the archive is treated as a decompression bomb.
const MAX_ARCHIVE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SKILL_BYTES: u64 = 20 * 1024 * 1024;
const MAX_SKILL_FILES: usize = 1000;

/// Which skill to take from a repository that may hold several.
#[derive(Debug, Default)]
pub struct Selector<'a> {
    /// Exact folder inside the repository.
    pub path: Option<&'a str>,
    /// Frontmatter name or folder name.
    pub skill: Option<&'a str>,
}

#[derive(Debug)]
pub struct SkillPackage {
    pub path: String,
    pub name: String,
    pub description: String,
    /// Contents keyed by `/`-separated path inside the skill folder.
    pub files: BTreeMap<String, Vec<u8>>,
}

struct Found {
    path: String,
    name: String,
    description: String,
}

pub fn read_skill(tarball: &[u8], selector: &Selector<'_>) -> Result<SkillPackage, SkillError> {
    let found = select(find_skills(tarball)?, selector)?;
    let files = read_folder(tarball, &found.path)?;
    Ok(SkillPackage {
        path: found.path,
        name: found.name,
        description: found.description,
        files,
    })
}

/// Run `visit` for every entry with its path below the archive's top folder.
fn walk(
    tarball: &[u8],
    mut visit: impl FnMut(&str, &mut Entry<'_, &mut dyn Read>) -> Result<(), SkillError>,
) -> Result<(), SkillError> {
    let mut limited = GzDecoder::new(tarball).take(MAX_ARCHIVE_BYTES);
    let reader: &mut dyn Read = &mut limited;
    let mut archive = Archive::new(reader);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type() == EntryType::XGlobalHeader {
            continue;
        }
        let raw = entry.path_bytes().into_owned();
        let path = String::from_utf8(raw)
            .map_err(|_| SkillError::Unsafe("a path is not UTF-8".to_string()))?;
        let path = path.strip_suffix('/').unwrap_or(&path);
        let traverses = path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == ".." || part.contains('\\'));
        if traverses {
            return Err(SkillError::Unsafe(format!(
                "path '{}' escapes the archive",
                path.escape_default()
            )));
        }
        if let Some((_, inner)) = path.split_once('/') {
            visit(inner, &mut entry)?;
        }
    }
    Ok(())
}

fn read_file(entry: &mut Entry<'_, &mut dyn Read>, path: &str) -> Result<Vec<u8>, SkillError> {
    if entry.size() > MAX_FILE_BYTES {
        return Err(SkillError::Unsafe(format!("'{path}' is too large")));
    }
    let mut data = Vec::new();
    entry.read_to_end(&mut data)?;
    Ok(data)
}

fn find_skills(tarball: &[u8]) -> Result<Vec<Found>, SkillError> {
    let mut found = Vec::new();
    walk(tarball, |path, entry| {
        let folder = match path.rsplit_once('/') {
            Some((folder, "SKILL.md")) => folder,
            None if path == "SKILL.md" => "",
            _ => return Ok(()),
        };
        if !entry.header().entry_type().is_file() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&read_file(entry, path)?).into_owned();
        let (name, description) = frontmatter(&text);
        found.push(Found {
            path: folder.to_string(),
            name: name.unwrap_or_else(|| folder_name(folder).to_string()),
            description: description.unwrap_or_default(),
        });
        Ok(())
    })?;
    Ok(found)
}

fn folder_name(folder: &str) -> &str {
    folder.rsplit('/').next().unwrap_or(folder)
}

fn select(mut found: Vec<Found>, selector: &Selector<'_>) -> Result<Found, SkillError> {
    let available = found
        .iter()
        .map(|f| f.name.escape_default().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(path) = selector.path {
        found.retain(|f| f.path == path);
    }
    if let Some(skill) = selector.skill {
        found.retain(|f| f.name == skill || folder_name(&f.path) == skill);
    } else if found.len() > 1 && found.iter().any(|f| f.path.is_empty()) {
        found.retain(|f| f.path.is_empty());
    }
    if found.len() > 1 {
        return Err(SkillError::Invalid(format!(
            "several skills match; pick one with --skill: {available}"
        )));
    }
    found.pop().ok_or_else(|| {
        SkillError::Invalid(if available.is_empty() {
            "the repository has no SKILL.md".to_string()
        } else {
            format!("no matching skill; available: {available}")
        })
    })
}

/// A name that means the same file on Windows, macOS and Linux.
fn is_portable(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).to_ascii_lowercase();
    let reserved = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    !reserved
        && !part.ends_with(['.', ' '])
        && !part.contains(|c: char| c.is_control() || ":*?\"<>|".contains(c))
}

fn read_folder(tarball: &[u8], folder: &str) -> Result<BTreeMap<String, Vec<u8>>, SkillError> {
    let mut files = BTreeMap::new();
    let mut lowercase = HashSet::new();
    let mut total = 0u64;
    walk(tarball, |path, entry| {
        let relative = if folder.is_empty() {
            path
        } else {
            match path.strip_prefix(folder).and_then(|r| r.strip_prefix('/')) {
                Some(relative) => relative,
                None => return Ok(()),
            }
        };
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            return Ok(());
        }
        if !kind.is_file() {
            return Err(SkillError::Unsafe(format!(
                "'{}' is a link or special file",
                relative.escape_default()
            )));
        }
        if !relative.split('/').all(is_portable) || !lowercase.insert(relative.to_lowercase()) {
            return Err(SkillError::Unsafe(format!(
                "file name '{}' is not portable or is used twice",
                relative.escape_default()
            )));
        }
        let data = read_file(entry, relative)?;
        total += data.len() as u64;
        if total > MAX_SKILL_BYTES || files.len() >= MAX_SKILL_FILES {
            return Err(SkillError::Unsafe("the skill is too large".to_string()));
        }
        files.insert(relative.to_string(), data);
        Ok(())
    })?;
    Ok(files)
}
