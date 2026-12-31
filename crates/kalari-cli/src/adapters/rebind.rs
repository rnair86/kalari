//! Edits that point managed agent entries at a migrated database.
//!
//! Nothing here writes. Each edit replaces one string in one agent config and
//! can be undone exactly, so an interrupted migration can finish or go back.

use super::inventory::{ManagedTarget, TargetStatus, inspect_record};
use super::safe_fs::read_optional_beneath;
use super::sidecar::parse_sidecar;
use super::{Format, format_for, parse_root, root_object};
use jsonc_parser::cst::CstStringLit;
use kalari_core::sha256_hex;
use serde_json::Value;
use std::path::{Path, PathBuf};

const BYTE_ORDER_MARK: char = '\u{feff}';

/// The `--db` argument of one managed entry, before and after the move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseEdit {
    pub agent: String,
    /// Dotted location of the server list.
    pub section: &'static str,
    pub key: String,
    /// JSON text of the argument, kept as written so undoing is exact.
    pub before: String,
    pub after: String,
}

/// Every edit to one agent config file. Holds revisions and the edited
/// arguments, never other settings, which may contain secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetPatch {
    pub project_root: PathBuf,
    pub path: PathBuf,
    /// SHA-256 of the file before and after the edits.
    pub before_revision: String,
    pub after_revision: String,
    pub edits: Vec<DatabaseEdit>,
}

/// The agent edits of one migration.
pub struct Rebind {
    pub patches: Vec<TargetPatch>,
}

impl TargetPatch {
    /// The edited file, given its text before the move.
    pub fn apply(&self, text: &str) -> Result<String, String> {
        self.require_revision(text, &self.before_revision)?;
        let after = self.replace(text, |edit| (&edit.before, &edit.after))?;
        self.require_revision(&after, &self.after_revision)?;
        Ok(after)
    }

    /// The original file, given its text after the move.
    pub fn revert(&self, text: &str) -> Result<String, String> {
        self.require_revision(text, &self.after_revision)?;
        let before = self.replace(text, |edit| (&edit.after, &edit.before))?;
        self.require_revision(&before, &self.before_revision)?;
        Ok(before)
    }

    fn require_revision(&self, text: &str, revision: &str) -> Result<(), String> {
        if sha256_hex(text.as_bytes()) == revision {
            Ok(())
        } else {
            Err(format!(
                "'{}' is not the revision this edit was prepared for",
                self.path.display()
            ))
        }
    }

    fn replace<'a>(
        &'a self,
        text: &str,
        change: impl Fn(&'a DatabaseEdit) -> (&'a String, &'a String),
    ) -> Result<String, String> {
        let root = parse_root(text, &self.path)?;
        for edit in &self.edits {
            let (from, to) = change(edit);
            let format = format_for(&edit.agent)
                .ok_or_else(|| "this release does not support the agent".to_string())?;
            let servers = format.servers_cst(&root_object(&root, &self.path)?, false)?;
            let argument = servers
                .and_then(|servers| servers.get(&edit.key))
                .and_then(|entry| database_argument(format, &entry.value()?.as_object()?))
                .filter(|argument| argument.raw_value() == *from)
                .ok_or_else(|| drifted(edit.section, &edit.key, &self.path))?;
            argument.set_raw_value(to.clone());
        }
        // The parser drops the mark, which would make undoing inexact.
        let mark = if text.starts_with(BYTE_ORDER_MARK) {
            "\u{feff}"
        } else {
            ""
        };
        Ok(format!("{mark}{root}"))
    }
}

fn drifted(section: &str, key: &str, path: &Path) -> String {
    format!(
        "{section}.{key} in '{}' is not the entry Kalari installed",
        path.display()
    )
}

/// The database path of an entry already known to be a plain Kalari launch,
/// which always ends with it.
fn database_argument(
    format: &dyn Format,
    entry: &jsonc_parser::cst::CstObject,
) -> Option<CstStringLit> {
    entry
        .get(format.arguments_field())?
        .array_value()?
        .elements()
        .last()?
        .as_string_lit()
}

/// Prepare the edits for every recorded entry that starts `source_db`.
/// `expected` is what the preview found, which must still be true.
pub(crate) fn plan_rebind(
    sidecar_text: &str,
    state_dir: &Path,
    source_db: &Path,
    destination_db: &str,
    expected: &[ManagedTarget],
) -> Result<Rebind, String> {
    let sidecar = parse_sidecar(sidecar_text, state_dir)?;
    let mut patches = Vec::new();
    let mut found = Vec::new();
    for record in &sidecar.entries {
        let inspected = inspect_record(record, state_dir, source_db);
        for target in &inspected.targets {
            if target.status == TargetStatus::Ready {
                let project_root = Path::new(&record.project_root);
                patches.push(plan_patch(project_root, target, destination_db)?);
            }
        }
        found.extend(inspected.targets);
    }
    if found != expected {
        return Err("the agent entries changed since the preview; retry".to_string());
    }
    Ok(Rebind { patches })
}

fn plan_patch(
    project_root: &Path,
    target: &ManagedTarget,
    destination_db: &str,
) -> Result<TargetPatch, String> {
    let path = &target.path;
    let format = format_for(&target.agent)
        .ok_or_else(|| "this release does not support the agent".to_string())?;
    let text = read_optional_beneath(project_root, path)?
        .ok_or_else(|| format!("'{}' no longer exists", path.display()))?;
    let section = format.servers_section();
    let before = format
        .servers_cst(&root_object(&parse_root(&text, path)?, path)?, false)?
        .and_then(|servers| servers.get(&target.key))
        .and_then(|entry| database_argument(format, &entry.value()?.as_object()?))
        .ok_or_else(|| drifted(section, &target.key, path))?
        .raw_value();
    let mut patch = TargetPatch {
        project_root: project_root.to_path_buf(),
        path: path.clone(),
        before_revision: sha256_hex(text.as_bytes()),
        after_revision: String::new(),
        edits: vec![DatabaseEdit {
            agent: target.agent.clone(),
            section,
            key: target.key.clone(),
            before,
            after: Value::from(destination_db).to_string(),
        }],
    };
    let after = patch.replace(&text, |edit| (&edit.before, &edit.after))?;
    patch.after_revision = sha256_hex(after.as_bytes());
    if patch.revert(&after)? != text {
        return Err(format!("'{}' cannot be edited reversibly", path.display()));
    }
    Ok(patch)
}
