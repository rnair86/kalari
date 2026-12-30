//! Validates a repository tarball and reads one skill folder out of it, in memory,
//! so nothing is written until the whole archive has passed.

use crate::error::SkillError;
use flate2::read::GzDecoder;
use kalari_core::frontmatter;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use tar::{Archive, Entry, EntryType};

/// Decompressed bytes scanned before the archive is treated as a decompression bomb.
const MAX_ARCHIVE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SKILL_BYTES: u64 = 20 * 1024 * 1024;
const MAX_SKILL_FILES: usize = 1000;
const MAX_BATCH_SKILLS: usize = 500;
/// Per-path work grows with the square of the depth, so both are capped.
const MAX_PATH_BYTES: usize = 1024;
const MAX_PATH_DEPTH: usize = 32;
/// Enough for any frontmatter; discovery must not fail on an unrelated huge file.
const FRONTMATTER_BYTES: u64 = 64 * 1024;

/// Which skill to take from a repository that may hold several.
#[derive(Debug, Default)]
pub struct Selector<'a> {
    /// Exact folder inside the repository.
    pub path: Option<&'a str>,
    /// Also match skills below `path`.
    pub nested: bool,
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

#[derive(Debug)]
pub struct SkillFailure {
    pub path: String,
    pub name: String,
    pub error: SkillError,
}

struct Found {
    path: String,
    name: String,
    description: String,
}

pub fn read_skill(tarball: &[u8], selector: &Selector<'_>) -> Result<SkillPackage, SkillError> {
    read_skill_within(tarball, selector, MAX_ARCHIVE_BYTES)
}

/// Read every skill matching `selector`, keeping per-skill read failures isolated.
pub fn read_all_skills(
    tarball: &[u8],
    selector: &Selector<'_>,
) -> Result<Vec<Result<SkillPackage, SkillFailure>>, SkillError> {
    read_all_skills_within(tarball, selector, MAX_ARCHIVE_BYTES)
}

fn read_skill_within(
    tarball: &[u8],
    selector: &Selector<'_>,
    max_bytes: u64,
) -> Result<SkillPackage, SkillError> {
    let all_found = find_skills(tarball, max_bytes)?;
    let skill_folders: HashMap<String, usize> = all_found
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.clone(), i))
        .collect();
    let found = select(all_found, selector)?;
    let files = read_folder(tarball, &found.path, &skill_folders, max_bytes)?;
    Ok(SkillPackage {
        path: found.path,
        name: found.name,
        description: found.description,
        files,
    })
}

fn read_all_skills_within(
    tarball: &[u8],
    selector: &Selector<'_>,
    max_bytes: u64,
) -> Result<Vec<Result<SkillPackage, SkillFailure>>, SkillError> {
    let (found, available) = filter_batch(find_skills(tarball, max_bytes)?, selector);
    if found.is_empty() {
        return Err(missing_skill_error(&available));
    }
    if found.len() > MAX_BATCH_SKILLS {
        return Err(SkillError::Unsafe(format!(
            "the repository has too many skills ({} > {MAX_BATCH_SKILLS}); narrow with a /tree/<ref>/<folder> URL",
            found.len()
        )));
    }

    let mut path_counts: HashMap<String, usize> = HashMap::with_capacity(found.len());
    for skill in &found {
        *path_counts.entry(skill.path.clone()).or_insert(0) += 1;
    }

    // Index every matched skill folder (including duplicate/rejected ones) so
    // files route to their nearest skill boundary in O(depth) time and a failed
    // child never leaks into its parent.
    let mut index: HashMap<String, usize> = HashMap::with_capacity(found.len());
    let mut states: Vec<FolderState> = Vec::with_capacity(found.len());
    for (idx, skill) in found.iter().enumerate() {
        let mut state = FolderState::new();
        if path_counts.get(&skill.path).copied().unwrap_or(0) > 1 {
            state.error = Some(SkillError::Unsafe(format!(
                "skill folder '{}' appears more than once",
                skill.path.escape_default()
            )));
        }
        index.entry(skill.path.clone()).or_insert(idx);
        states.push(state);
    }

    walk(tarball, max_bytes, |path, entry| {
        let Some((idx, relative)) = nearest_skill_folder(path, &index) else {
            return Ok(());
        };
        let state = &mut states[idx];
        if state.error.is_some() {
            return Ok(());
        }
        if let Err(err) = state.insert(relative, entry) {
            state.error = Some(err);
            state.files.clear();
        }
        Ok(())
    })?;

    Ok(found
        .into_iter()
        .zip(states)
        .map(|(skill, state)| match state.error {
            Some(error) => Err(SkillFailure {
                path: skill.path,
                name: skill.name,
                error,
            }),
            None => Ok(SkillPackage {
                path: skill.path,
                name: skill.name,
                description: skill.description,
                files: state.files,
            }),
        })
        .collect())
}

/// Return `(index, relative_path)` for the nearest skill folder containing `path`.
fn nearest_skill_folder<'a>(
    path: &'a str,
    index: &HashMap<String, usize>,
) -> Option<(usize, &'a str)> {
    let mut dir = path;
    while let Some((parent, _)) = dir.rsplit_once('/') {
        if let Some(&idx) = index.get(parent) {
            let relative = &path[parent.len() + 1..];
            return Some((idx, relative));
        }
        dir = parent;
    }
    index.get("").map(|&idx| (idx, path))
}

/// Run `visit` for every entry with its path below the archive's top folder.
fn walk(
    tarball: &[u8],
    max_bytes: u64,
    mut visit: impl FnMut(&str, &mut Entry<'_, &mut dyn Read>) -> Result<(), SkillError>,
) -> Result<(), SkillError> {
    // One spare byte tells a cut stream apart from one that ends on the limit.
    let mut limited = GzDecoder::new(tarball).take(max_bytes.saturating_add(1));
    let walked = walk_entries(&mut limited, &mut visit);
    // The cut itself surfaces as a read error, so report the real cause first.
    if limited.limit() == 0 {
        return Err(SkillError::Unsafe("the archive is too large".to_string()));
    }
    walked
}

fn walk_entries(
    reader: &mut dyn Read,
    visit: &mut impl FnMut(&str, &mut Entry<'_, &mut dyn Read>) -> Result<(), SkillError>,
) -> Result<(), SkillError> {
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
        if path.len() > MAX_PATH_BYTES || path.split('/').count() > MAX_PATH_DEPTH {
            return Err(SkillError::Unsafe("a path is too long".to_string()));
        }
        // Control characters would forge lines in the review and error messages.
        let traverses = path.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.contains(|c: char| c == '\\' || c.is_control())
        });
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

fn find_skills(tarball: &[u8], max_bytes: u64) -> Result<Vec<Found>, SkillError> {
    let mut found = Vec::new();
    walk(tarball, max_bytes, |path, entry| {
        let folder = match path.rsplit_once('/') {
            Some((folder, "SKILL.md")) => folder,
            None if path == "SKILL.md" => "",
            _ => return Ok(()),
        };
        if !entry.header().entry_type().is_file() {
            return Ok(());
        }
        let mut head = Vec::new();
        entry.take(FRONTMATTER_BYTES).read_to_end(&mut head)?;
        let text = String::from_utf8_lossy(&head);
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

fn filter_by_path(mut found: Vec<Found>, selector: &Selector<'_>) -> (Vec<Found>, String) {
    let available = found
        .iter()
        .map(|f| f.name.escape_default().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(path) = selector.path {
        found.retain(|f| {
            f.path == path
                || (selector.nested
                    && f.path
                        .strip_prefix(path)
                        .is_some_and(|rest| rest.starts_with('/')))
        });
    }
    (found, available)
}

fn filter_batch(found: Vec<Found>, selector: &Selector<'_>) -> (Vec<Found>, String) {
    let (mut found, available) = filter_by_path(found, selector);
    if selector.path.is_none() && found.len() > 1 && found.iter().any(|f| f.path.is_empty()) {
        found.retain(|f| f.path.is_empty());
    }
    (found, available)
}

fn filter_skills(found: Vec<Found>, selector: &Selector<'_>) -> (Vec<Found>, String) {
    let (mut found, available) = filter_by_path(found, selector);
    if selector.skill.is_none()
        && let Some(path) = selector.path
        && found.iter().any(|f| f.path == path)
    {
        found.retain(|f| f.path == path);
    }
    if let Some(skill) = selector.skill {
        found.retain(|f| f.name == skill || folder_name(&f.path) == skill);
    } else if found.len() > 1 && found.iter().any(|f| f.path.is_empty()) {
        found.retain(|f| f.path.is_empty());
    }
    (found, available)
}

fn missing_skill_error(available: &str) -> SkillError {
    SkillError::Invalid(if available.is_empty() {
        "the repository has no SKILL.md".to_string()
    } else {
        format!("no matching skill; available: {available}")
    })
}

fn select(found: Vec<Found>, selector: &Selector<'_>) -> Result<Found, SkillError> {
    let (mut found, available) = filter_skills(found, selector);
    if found.len() > 1 {
        return Err(SkillError::Invalid(format!(
            "several skills match; pick one with --skill or install every skill with --all: {available}"
        )));
    }
    found.pop().ok_or_else(|| missing_skill_error(&available))
}

/// A name that means the same file on Windows, macOS and Linux.
fn is_portable(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part);
    let stem = stem.trim_end().to_ascii_lowercase();
    let reserved = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    !reserved
        && !part.ends_with(['.', ' '])
        && !part.contains(|c: char| c.is_control() || ":*?\"<>|".contains(c))
}

struct FolderState {
    files: BTreeMap<String, Vec<u8>>,
    lowercase: HashSet<String>,
    spellings: HashMap<String, String>,
    total: u64,
    error: Option<SkillError>,
}

impl FolderState {
    fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            lowercase: HashSet::new(),
            spellings: HashMap::new(),
            total: 0,
            error: None,
        }
    }

    fn insert(
        &mut self,
        relative: &str,
        entry: &mut Entry<'_, &mut dyn Read>,
    ) -> Result<(), SkillError> {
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
        if !relative.split('/').all(is_portable) || !self.lowercase.insert(relative.to_lowercase())
        {
            return Err(SkillError::Unsafe(format!(
                "file name '{}' is not portable or is used twice",
                relative.escape_default()
            )));
        }
        for (end, _) in relative.match_indices('/') {
            let folder = &relative[..end];
            if self
                .spellings
                .insert(folder.to_lowercase(), folder.to_string())
                .is_some_and(|other| other != folder)
            {
                return Err(SkillError::Unsafe(format!(
                    "folder '{folder}' is spelled two ways"
                )));
            }
        }
        let data = read_file(entry, relative)?;
        self.total += data.len() as u64;
        if self.total > MAX_SKILL_BYTES || self.files.len() >= MAX_SKILL_FILES {
            return Err(SkillError::Unsafe("the skill is too large".to_string()));
        }
        self.files.insert(relative.to_string(), data);
        Ok(())
    }
}

fn read_folder(
    tarball: &[u8],
    folder: &str,
    skill_folders: &HashMap<String, usize>,
    max_bytes: u64,
) -> Result<BTreeMap<String, Vec<u8>>, SkillError> {
    let target_idx = skill_folders.get(folder).copied();
    let mut state = FolderState::new();
    walk(tarball, max_bytes, |path, entry| {
        let Some((idx, relative)) = nearest_skill_folder(path, skill_folders) else {
            return Ok(());
        };
        if Some(idx) == target_idx {
            state.insert(relative, entry)?;
        }
        Ok(())
    })?;
    Ok(state.files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use tar::{Builder, Header};

    #[test]
    fn a_cut_archive_is_an_error_not_a_smaller_skill() {
        let mut builder = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for name in ["r/SKILL.md", "r/extra.txt"] {
            let mut header = Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            builder
                .append_data(&mut header, name, "x".as_bytes())
                .unwrap();
        }
        let archive = builder.into_inner().unwrap().finish().unwrap();
        // Exactly the first header and its padded data block.
        let err = read_skill_within(&archive, &Selector::default(), 1024).unwrap_err();
        assert!(err.to_string().contains("too large"), "{err}");
    }
}
