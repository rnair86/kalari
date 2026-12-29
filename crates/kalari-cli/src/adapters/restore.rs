//! `disconnect --restore`: backup restore, hand-edit merge, and keychain refill.

use super::sidecar::{LOCK_FILE, backup_path_for, read_sidecar, write_sidecar};
use super::{
    Format, RestoreRequest, normalize_project_root, parse_root, read_optional, root_object, say,
    value_to_input, write_failed,
};
use jsonc_parser::cst::CstNode;
use kalari_core::{SecretRef, SecretStore, sha256_hex};
use kalari_storage::{AdvisoryLock, write_atomic};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

fn collect_refs_value(value: &Value, refs: &mut BTreeMap<String, SecretRef>) {
    match value {
        Value::String(text) => {
            if let Ok(Some(reference)) = SecretRef::parse(text) {
                refs.insert(reference.account(), reference);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs_value(item, refs);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_refs_value(item, refs);
            }
        }
        _ => {}
    }
}

fn rewrite_value_refs(value: &mut Value, replacements: &BTreeMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Ok(Some(reference)) = SecretRef::parse(text)
                && let Some(new_value) = replacements.get(&reference.account())
            {
                *text = new_value.clone();
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_value_refs(item, replacements);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                rewrite_value_refs(item, replacements);
            }
        }
        _ => {}
    }
}

fn rewrite_cst_refs(node: &CstNode, replacements: &BTreeMap<String, String>) {
    if let Some(literal) = node.as_string_lit() {
        if let Ok(decoded) = literal.decoded_value()
            && let Ok(Some(reference)) = SecretRef::parse(&decoded)
            && let Some(new_value) = replacements.get(&reference.account())
            && let Ok(raw) = serde_json::to_string(new_value)
        {
            literal.set_raw_value(raw);
        }
    } else if let Some(object) = node.as_object() {
        for prop in object.properties() {
            if let Some(value) = prop.value() {
                rewrite_cst_refs(&value, replacements);
            }
        }
    } else if let Some(array) = node.as_array() {
        for element in array.elements() {
            rewrite_cst_refs(&element, replacements);
        }
    }
}

fn prompt_refill(
    refs: &BTreeMap<String, SecretRef>,
    target: &Path,
    store: &dyn SecretStore,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<BTreeMap<String, String>, String> {
    if refs.is_empty() {
        return Ok(BTreeMap::new());
    }
    say(
        output,
        &format!(
            "The restored configuration contains {} scrubbed secret reference(s):",
            refs.len()
        ),
    )?;
    for account in refs.keys() {
        say(output, &format!("  keychain:{account}"))?;
    }
    say(
        output,
        &format!(
            "PLAINTEXT WARNING: refilling writes secret values into '{}' in plaintext.",
            target.display()
        ),
    )?;
    write!(output, "Refill secrets from the OS keychain? [y/N]: ").map_err(write_failed)?;
    output.flush().map_err(write_failed)?;
    let mut line = String::new();
    let bytes = input
        .read_line(&mut line)
        .map_err(|err| format!("failed to read input: {err}"))?;
    let accepted = bytes > 0 && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
    let mut replacements = BTreeMap::new();
    if !accepted {
        for account in refs.keys() {
            replacements.insert(account.clone(), String::new());
        }
        say(
            output,
            "Secrets will not be refilled; scrubbed values will be left empty.",
        )?;
        return Ok(replacements);
    }
    let mut refilled = 0usize;
    for (account, reference) in refs {
        match store.get(reference) {
            Ok(Some(secret)) => {
                replacements.insert(account.clone(), secret);
                refilled += 1;
            }
            Ok(None) => {
                say(
                    output,
                    &format!(
                        "Warning: no secret stored for 'keychain:{account}'; leaving it empty."
                    ),
                )?;
                replacements.insert(account.clone(), String::new());
            }
            Err(err) => {
                return Err(format!(
                    "cannot refill 'keychain:{account}' from the OS keychain: {err}"
                ));
            }
        }
    }
    say(
        output,
        &format!("Refilled {refilled} secret(s) from the OS keychain as plaintext."),
    )?;
    Ok(replacements)
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "refusing to operate on symlink path '{}'",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot inspect '{}': {err}", path.display())),
    }
}

pub(super) fn restore_impl(
    format: &dyn Format,
    request: &RestoreRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    let project_root = normalize_project_root(request.project_root)?;
    let project_root_str = project_root.to_string_lossy().into_owned();
    let _lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    let mut sidecar = read_sidecar(request.state_dir)?;
    let Some(index) = sidecar
        .entries
        .iter()
        .position(|entry| entry.project_root == project_root_str && entry.agent == format.name())
    else {
        return Err(format!(
            "no managed {} config recorded for '{}'; nothing to disconnect",
            format.name(),
            project_root.display()
        ));
    };
    let entry = sidecar.entries[index].clone();
    let target = PathBuf::from(&entry.target_path);
    let expected_target = format.target_path(&project_root);
    if target != expected_target {
        return Err(format!(
            "managed-configs.json target_path '{}' does not match expected '{}'; refusing to restore",
            target.display(),
            expected_target.display()
        ));
    }
    reject_symlink(&target)?;
    if let Some(backup_path) = &entry.backup_path {
        let actual = PathBuf::from(backup_path);
        let expected = backup_path_for(request.state_dir, format.name(), &target);
        if actual != expected {
            return Err(format!(
                "managed-configs.json backup_path '{}' is not the expected backup path; refusing to restore",
                actual.display()
            ));
        }
        reject_symlink(&actual)?;
        reject_symlink(&request.state_dir.join("backups"))?;
    }
    let current_text = read_optional(&target)?;
    let current_sha = current_text
        .as_ref()
        .map(|text| sha256_hex(text.as_bytes()));
    let untouched = current_sha.as_deref() == Some(entry.synced_sha256.as_str());
    let mut conflicts: Vec<String> = Vec::new();

    let (restored_text, summary) = if untouched {
        match &entry.backup_path {
            Some(backup_path) => {
                let backup_path = PathBuf::from(backup_path);
                let backup_text = read_optional(&backup_path)?.ok_or_else(|| {
                    format!(
                        "backup file '{}' is missing; cannot restore untouched config",
                        backup_path.display()
                    )
                })?;
                let root = parse_root(&backup_text, &backup_path)?;
                let _ = root_object(&root, &backup_path)?;
                let mut all_refs = BTreeMap::new();
                if let Some(value) = root.to_serde_value() {
                    collect_refs_value(&value, &mut all_refs);
                }
                let refs: BTreeMap<String, SecretRef> = all_refs
                    .into_iter()
                    .filter(|(account, _)| entry.secret_refs.contains(account))
                    .collect();
                let replacements = prompt_refill(&refs, &target, request.store, input, output)?;
                if refs.is_empty() {
                    (Some(backup_text), "restored untouched backup")
                } else {
                    if let Some(value) = root.value() {
                        rewrite_cst_refs(&value, &replacements);
                    }
                    (Some(root.to_string()), "restored untouched backup")
                }
            }
            None => (None, "removed Kalari-created config"),
        }
    } else {
        let current = current_text.as_deref().unwrap_or("{}\n");
        let root = parse_root(current, &target)?;
        let root_obj = root_object(&root, &target)?;
        let current_servers = format.servers_cst(&root_obj, false)?;
        let managed_ours: BTreeSet<String> = current_servers
            .as_ref()
            .map(|servers| {
                entry
                    .managed_keys
                    .iter()
                    .filter(|key| {
                        servers
                            .get(key)
                            .and_then(|prop| prop.to_serde_value())
                            .is_some_and(|current| match entry.managed_entries.get(*key) {
                                Some(expected) => *expected == current,
                                None => format.is_kalari_entry(&current),
                            })
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        conflicts = entry
            .managed_keys
            .iter()
            .filter(|key| {
                current_servers
                    .as_ref()
                    .is_some_and(|servers| servers.get(key).is_some())
                    && !managed_ours.contains(*key)
            })
            .cloned()
            .collect();
        let existing_keys: BTreeSet<String> = current_servers
            .as_ref()
            .map(|servers| {
                servers
                    .properties()
                    .iter()
                    .filter_map(|prop| prop.decoded_name())
                    .filter(|key| !managed_ours.contains(key))
                    .collect()
            })
            .unwrap_or_default();
        let originals_to_add: BTreeMap<String, Value> = entry
            .scrubbed_originals
            .iter()
            .filter(|(key, _)| !existing_keys.contains(*key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut all_refs = BTreeMap::new();
        for value in originals_to_add.values() {
            collect_refs_value(value, &mut all_refs);
        }
        let refs: BTreeMap<String, SecretRef> = all_refs
            .into_iter()
            .filter(|(account, _)| entry.secret_refs.contains(account))
            .collect();
        let replacements = prompt_refill(&refs, &target, request.store, input, output)?;
        let originals: BTreeMap<String, Value> = originals_to_add
            .into_iter()
            .map(|(key, mut value)| {
                rewrite_value_refs(&mut value, &replacements);
                (key, value)
            })
            .collect();
        if current_servers.is_none() && originals.is_empty() {
            match &current_text {
                Some(text) => (
                    Some(text.clone()),
                    "removed Kalari entries and preserved hand edits",
                ),
                None => (None, "removed Kalari-created config"),
            }
        } else {
            let servers = match current_servers {
                Some(servers) => servers,
                None => format.servers_cst(&root_obj, true)?.ok_or_else(|| {
                    format!("cannot create server section in '{}'", target.display())
                })?,
            };
            for key in &managed_ours {
                if let Some(prop) = servers.get(key) {
                    prop.remove();
                }
            }
            for (key, value) in &originals {
                servers.append(key, value_to_input(value));
            }
            (
                Some(root.to_string()),
                "removed Kalari entries and preserved hand edits",
            )
        }
    };

    if read_optional(&target)? != current_text {
        return Err(
            "configuration file changed during restore prompt; rerun 'kalari disconnect --restore'"
                .to_string(),
        );
    }

    match &restored_text {
        Some(text) => {
            write_atomic(&target, text.as_bytes())
                .map_err(|err| format!("failed to write '{}': {err}", target.display()))?;
        }
        None => match fs::remove_file(&target) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("failed to remove '{}': {err}", target.display())),
        },
    }

    sidecar.entries.remove(index);
    if let Err(err) = write_sidecar(request.state_dir, &sidecar) {
        // Keep target and sidecar consistent if the sidecar update fails.
        match &current_text {
            Some(current) => {
                let _ = write_atomic(&target, current.as_bytes());
            }
            None => {
                let _ = fs::remove_file(&target);
            }
        }
        return Err(err);
    }
    if let Some(backup_path) = &entry.backup_path
        && let Err(err) = fs::remove_file(backup_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        say(
            output,
            &format!("Warning: could not remove backup '{}': {err}", backup_path),
        )?;
    }
    for key in &conflicts {
        say(
            output,
            &format!(
                "Warning: preserved modified managed entry '{key}' in '{}' because it no longer matches Kalari's installed entry",
                target.display()
            ),
        )?;
    }

    say(
        output,
        &format!(
            "Restored {} config at '{}' ({summary}).",
            format.name(),
            target.display()
        ),
    )
}
