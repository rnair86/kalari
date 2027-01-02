//! `disconnect --restore`: backup restore, hand-edit merge, and keychain refill.

use super::document::ConfigDocument;
use super::inventory::same_location;
use super::safe_fs::{read_optional_beneath, remove_file_beneath, validate_beneath};
use super::sidecar::{
    EditMode, PENDING_SIDECAR_VERSION, PendingSidecarCommit, TargetSidecarCommit, backup_path_for,
    commit_target_and_sidecar, ensure_no_pending_commit, read_sidecar, write_sidecar,
};
use super::{
    ApplyFault, Format, KALARI_SERVER_KEY, RestoreRequest, format_for, normalize_project_root, say,
    unknown_agent_error, write_failed,
};
use kalari_core::{SecretRef, SecretStore, sha256_hex};
use kalari_storage::{AdvisoryLock, LOCK_FILE};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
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

fn managed_refs(
    all_refs: BTreeMap<String, SecretRef>,
    allowed: &[String],
) -> BTreeMap<String, SecretRef> {
    all_refs
        .into_iter()
        .filter(|(account, _)| allowed.contains(account))
        .collect()
}

enum RestoreStrategy {
    RestoreBackup,
    RemoveCreatedFile,
    EditInPlace,
}

/// Restore an agent config with an optional deterministic fault point for
/// verifying restore sidecar compensation and crash-restart conflict detection.
pub fn disconnect_restore_with_fault(
    agent: &str,
    request: &RestoreRequest<'_>,
    fault: Option<ApplyFault>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    let format = format_for(agent).ok_or_else(|| unknown_agent_error(agent))?;
    restore_impl_with_fault(Some(format), agent, request, fault, input, output)
}

/// Release a consumer that has no registered adapter when it is listed on a
/// validated shared ownership record. Unlisted names remain unknown agents.
pub(crate) fn disconnect_unregistered_consumer(
    agent: &str,
    request: &RestoreRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    restore_impl_with_fault(None, agent, request, None, input, output)
}

pub(super) fn restore_impl(
    format: &'static dyn Format,
    request: &RestoreRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    restore_impl_with_fault(Some(format), format.name(), request, None, input, output)
}

fn restore_impl_with_fault(
    explicit_format: Option<&'static dyn Format>,
    consumer: &str,
    request: &RestoreRequest<'_>,
    fault: Option<ApplyFault>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    let project_root = normalize_project_root(request.project_root)?;
    let project_root_str = project_root.to_string_lossy().into_owned();
    let _lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    ensure_no_pending_commit(request.state_dir)?;
    let mut sidecar = read_sidecar(request.state_dir)?;
    let matching: Vec<usize> = sidecar
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.project_root == project_root_str && entry.has_consumer(consumer))
        .map(|(index, _)| index)
        .collect();
    let format = match explicit_format {
        Some(format) => {
            if matching.is_empty() {
                return Err(format!(
                    "no managed {} config recorded for '{}'; nothing to disconnect",
                    format.name(),
                    project_root.display()
                ));
            }
            if matching.len() > 1 {
                return Err(format!(
                    "managed-configs.json has multiple {} records for '{}'; review before restoring",
                    format.name(),
                    project_root.display()
                ));
            }
            format
        }
        None => {
            if matching.is_empty() {
                return Err(unknown_agent_error(consumer));
            }
            if matching.len() > 1 {
                return Err(format!(
                    "managed-configs.json has multiple shared records for '{}' in '{}'; review before restoring",
                    consumer,
                    project_root.display()
                ));
            }
            let record = &sidecar.entries[matching[0]];
            if record.consumers.is_empty() {
                return Err(unknown_agent_error(consumer));
            }
            format_for(&record.agent).ok_or_else(|| unknown_agent_error(consumer))?
        }
    };
    let index = matching[0];
    let entry = sidecar.entries[index].clone();
    let target = PathBuf::from(&entry.target_path);
    if !format
        .project_configs(&project_root)
        .iter()
        .any(|candidate| candidate == &target)
    {
        return Err(format!(
            "managed-configs.json target_path '{}' is not a supported {} project config; refusing to restore",
            target.display(),
            format.name()
        ));
    }
    let validated = super::validate_managed_record(&entry)
        .map_err(|err| format!("refusing to restore: {err}"))?;
    if validated.section != format.servers_section()
        || validated.document_format != format.document_format()
    {
        return Err(format!(
            "managed-configs.json section '{}' does not match {} support for '{}'; refusing to restore",
            validated.section,
            format.name(),
            target.display()
        ));
    }
    let mut backup_path = None;
    if let Some(recorded) = &entry.backup_path {
        let actual = PathBuf::from(recorded);
        let expected = backup_path_for(request.state_dir, &entry.agent, &target);
        // A migration records the resolved folder, while the default database
        // can lead to it through a link. Only the expected path is ever used.
        if !same_location(&actual, &expected) {
            return Err(format!(
                "managed-configs.json backup_path '{}' is not the expected backup path; refusing to restore",
                actual.display()
            ));
        }
        // Validate every component of the backup path before touching the
        // target, even when a hand-edited target will not read the backup.
        validate_beneath(request.state_dir, &expected)?;
        backup_path = Some(expected);
    }
    let current_text = read_optional_beneath(&project_root, &target)?;
    let consumers = entry.effective_consumers();
    if consumers.len() > 1 {
        let target_text = current_text.as_deref().ok_or_else(|| {
            format!(
                "conflict: shared target '{}' is missing; review before disconnecting '{}'",
                target.display(),
                consumer
            )
        })?;
        let doc = ConfigDocument::parse(format.document_format(), target_text, &target)?;
        if doc
            .find_unique_last_argument_raw(
                format.servers_section(),
                KALARI_SERVER_KEY,
                format.arguments_field(),
            )
            .is_none()
        {
            return Err(format!(
                "conflict: shared entry '{}' in '{}' is missing or defined more than once; review before disconnecting '{}'",
                KALARI_SERVER_KEY,
                target.display(),
                consumer
            ));
        }
        let servers = doc
            .servers(format.servers_section(), &target)?
            .unwrap_or_default();
        if servers.get(KALARI_SERVER_KEY) != entry.managed_entries.get(KALARI_SERVER_KEY) {
            return Err(format!(
                "conflict: shared entry '{}' in '{}' no longer matches the stored managed entry; review before disconnecting '{}'",
                KALARI_SERVER_KEY,
                target.display(),
                consumer
            ));
        }
        let remaining: Vec<String> = consumers
            .into_iter()
            .filter(|listed| listed != consumer)
            .collect();
        if remaining.is_empty() {
            return Err(format!(
                "conflict: shared record for '{}' has no remaining consumers; review before disconnecting '{}'",
                target.display(),
                consumer
            ));
        }
        sidecar.entries[index].consumers = remaining.clone();
        write_sidecar(request.state_dir, &sidecar)?;
        for stale in &validated.unrecognized_consumers {
            if remaining.contains(stale) {
                say(
                    output,
                    &format!(
                        "Warning: shared target '{}' lists unrecognized consumer '{}'; keeping it for review",
                        target.display(),
                        stale
                    ),
                )?;
            }
        }
        return say(
            output,
            &format!(
                "Disconnected {} from shared target '{}'; kept the Kalari entry for remaining consumer(s): {}. Clients that read this shared file may still see the Kalari route.",
                consumer,
                target.display(),
                remaining.join(", ")
            ),
        );
    }
    let current_sha = current_text
        .as_ref()
        .map(|text| sha256_hex(text.as_bytes()));
    let untouched = current_sha.as_deref() == Some(entry.synced_sha256.as_str());
    let mut conflicts: Vec<String> = Vec::new();

    let strategy = if untouched
        && backup_path.is_none()
        && (entry.target_existed == Some(false)
            || (entry.edit_mode != EditMode::Additive && entry.target_existed.is_none()))
    {
        RestoreStrategy::RemoveCreatedFile
    } else if current_text.is_none() && backup_path.is_some() {
        RestoreStrategy::RestoreBackup
    } else {
        // Edit the live config in place (whether untouched or hand-edited) so
        // comments, key order, BOM, and unrelated formatting are preserved while
        // the comment-free backup remains available for manual recovery.
        RestoreStrategy::EditInPlace
    };

    let (restored_text, summary) = match strategy {
        RestoreStrategy::RestoreBackup => {
            let backup_path = backup_path
                .as_ref()
                .expect("RestoreBackup strategy requires backup_path");
            let backup_text =
                read_optional_beneath(request.state_dir, backup_path)?.ok_or_else(|| {
                    format!(
                        "backup file '{}' is missing; cannot restore untouched config",
                        backup_path.display()
                    )
                })?;
            let doc = ConfigDocument::parse(format.document_format(), &backup_text, backup_path)?;
            let mut all_refs = BTreeMap::new();
            if let Some(value) = doc.to_serde_value() {
                collect_refs_value(&value, &mut all_refs);
            }
            let refs = managed_refs(all_refs, &entry.secret_refs);
            let replacements = prompt_refill(&refs, &target, request.store, input, output)?;
            if refs.is_empty() {
                (Some(backup_text), "restored untouched backup")
            } else {
                doc.rewrite_secret_refs(&replacements);
                let rendered = doc.render();
                ConfigDocument::parse(format.document_format(), &rendered, &target).map_err(
                    |err| {
                        format!(
                            "reparse check failed for restored '{}': {err}",
                            target.display()
                        )
                    },
                )?;
                (Some(rendered), "restored untouched backup")
            }
        }
        RestoreStrategy::RemoveCreatedFile => (None, "removed Kalari-created config"),
        RestoreStrategy::EditInPlace => {
            let doc = match &current_text {
                Some(current) => ConfigDocument::parse(format.document_format(), current, &target)?,
                None => ConfigDocument::empty(format.document_format(), &target)?,
            };
            let section = format.servers_section();
            let current_servers = doc.servers(section, &target)?;
            let managed_ours: BTreeSet<String> = current_servers
                .as_ref()
                .map(|servers| {
                    entry
                        .managed_keys
                        .iter()
                        .filter(|key| {
                            servers.get(*key).is_some_and(|current| {
                                match entry.managed_entries.get(*key) {
                                    Some(expected) => expected == current,
                                    None => super::is_kalari_entry(format, current),
                                }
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
                        .is_some_and(|servers| servers.contains_key(*key))
                        && !managed_ours.contains(*key)
                })
                .cloned()
                .collect();
            let existing_keys: BTreeSet<String> = current_servers
                .as_ref()
                .map(|servers| {
                    servers
                        .keys()
                        .filter(|key| !managed_ours.contains(*key))
                        .cloned()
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
            let refs = managed_refs(all_refs, &entry.secret_refs);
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
                for key in &managed_ours {
                    doc.remove_server(section, key, &target)?;
                }
                for (key, value) in &originals {
                    doc.set_server(section, key, value, &target)?;
                }
                let expected_absent: Vec<String> = managed_ours
                    .iter()
                    .filter(|key| !originals.contains_key(*key))
                    .cloned()
                    .collect();
                let rendered =
                    doc.render_and_verify(section, &target, &originals, &expected_absent)?;
                let summary = if untouched && entry.edit_mode == EditMode::Additive {
                    "removed Kalari entry and preserved existing settings"
                } else {
                    "removed Kalari entries and preserved hand edits"
                };
                (Some(rendered), summary)
            }
        }
    };

    if read_optional_beneath(&project_root, &target)? != current_text {
        return Err(
            "configuration file changed during restore prompt; rerun 'kalari disconnect --restore'"
                .to_string(),
        );
    }

    let pending = PendingSidecarCommit {
        version: PENDING_SIDECAR_VERSION,
        operation: "restore".to_string(),
        agent: format.name().to_string(),
        project_root: project_root_str,
        target_path: target.to_string_lossy().into_owned(),
        section: format.servers_section().to_string(),
        managed_keys: entry.managed_keys.clone(),
        backup_path: backup_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        before_revision: current_sha,
        after_revision: restored_text
            .as_ref()
            .map(|text| sha256_hex(text.as_bytes())),
    };

    sidecar.entries.remove(index);
    commit_target_and_sidecar(TargetSidecarCommit {
        state_dir: request.state_dir,
        project_root: &project_root,
        target_path: &target,
        previous_text: current_text.as_deref(),
        new_text: restored_text.as_deref(),
        new_backup: None,
        pending,
        sidecar: &sidecar,
        fault,
    })
    .map_err(|err| err.message)?;
    if let Some(backup_path) = &backup_path
        && let Err(err) = remove_file_beneath(request.state_dir, backup_path)
    {
        say(
            output,
            &format!(
                "Warning: could not remove backup '{}': {err}",
                backup_path.display()
            ),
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
