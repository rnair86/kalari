//! Reversible field-level edit planning, sanitized previews, and locked atomic apply.

use super::document::ConfigDocument;
use super::inventory;
use super::safe_fs::{
    read_optional_beneath, remove_file_beneath, validate_beneath, write_atomic_beneath,
};
use super::scrub::{ensure_scrubbed_backup, ensure_scrubbed_entry};
use super::sidecar::{
    EditMode, ManagedConfig, PENDING_SIDECAR_VERSION, PendingSidecarCommit, SidecarFile,
    TargetSidecarCommit, backup_path_for, commit_target_and_sidecar, ensure_no_pending_commit,
    read_sidecar, write_sidecar,
};
use super::{
    ConnectRequest, Format, KALARI_SERVER_KEY, format_for, normalize_project_root, pretty, say,
    unknown_agent_error,
};
use crate::cmd_add::confirm;
use kalari_core::{KalariError, SecretRef, SecretStore, sha256_hex};
use kalari_storage::{AdvisoryLock, Database, LOCK_FILE};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

struct KeychainRollback<'a> {
    store: &'a dyn SecretStore,
    output: &'a mut dyn Write,
    created: Vec<SecretRef>,
}

impl<'a> KeychainRollback<'a> {
    fn new(store: &'a dyn SecretStore, output: &'a mut dyn Write) -> Self {
        Self {
            store,
            output,
            created: Vec::new(),
        }
    }

    fn set(&mut self, reference: &SecretRef, value: &str) -> Result<(), KalariError> {
        let previous = self.store.get(reference)?;
        if let Some(existing) = &previous {
            if existing == value {
                return Ok(());
            }
            return Err(KalariError::Storage(format!(
                "OS keychain entry '{reference}' already exists with a different value; refusing to overwrite it"
            )));
        }
        self.store.set(reference, value)?;
        self.created.push(reference.clone());
        Ok(())
    }

    fn keep(mut self) {
        self.created.clear();
    }
}

impl Drop for KeychainRollback<'_> {
    fn drop(&mut self) {
        for reference in &self.created {
            if self.store.delete(reference).is_err() {
                let _ = say(
                    self.output,
                    &format!("kalari connect: could not roll back keychain entry '{reference}'"),
                );
            }
        }
    }
}

/// Restore a target file to its pre-change state after a later write fails.
pub(super) fn restore_previous_target(
    project_root: &Path,
    target: &Path,
    previous: Option<&str>,
) -> Result<(), String> {
    match previous {
        Some(text) => write_atomic_beneath(project_root, target, text.as_bytes()),
        None => remove_file_beneath(project_root, target),
    }
}

/// Deterministic fault points for testing sidecar failure compensation and crash detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyFault {
    /// Fail the sidecar write after the target has been replaced, triggering compensation.
    SidecarWrite,
    /// Abort immediately after replacing the target without compensating, leaving an
    /// incomplete sidecar commit marker for restart conflict detection.
    CrashAfterTargetWrite,
}

/// One reversible field change in an agent config's server section.
/// Both `before` and `after` are sanitized and never contain plaintext secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldChange {
    pub section: &'static str,
    pub key: String,
    /// Scrubbed value before the edit (`None` when adding a new entry).
    pub before: Option<Value>,
    /// Proposed value after the edit (`None` when removing an entry).
    pub after: Option<Value>,
}

/// Normalized, reparsed, and reversible edit plan for a single agent config target.
#[derive(Clone)]
pub struct EditPlan {
    pub agent: &'static str,
    pub project_root: PathBuf,
    pub target_path: PathBuf,
    pub section: &'static str,
    pub mode: EditMode,
    /// Normalized server entries decoded from the target (unscrubbed; redacted by `Debug`).
    pub normalized_entries: BTreeMap<String, Value>,
    /// SHA-256 of the target file before editing (`None` if the file did not exist).
    pub original_revision: Option<String>,
    /// SHA-256 of the reparsed proposed target file.
    pub after_revision: String,
    /// Reversible field-level changes (secrets scrubbed).
    pub changed_fields: Vec<FieldChange>,
    /// Scrubbed full-file backup path (only used in `ReplaceServers` mode on existing files).
    pub backup_path: Option<PathBuf>,
    /// Keychain accounts to write (if missing) when applying this plan.
    pub secret_refs: Vec<String>,
    db_path: PathBuf,
    kalari_entry: Value,
    scrubbed_originals: BTreeMap<String, Value>,
    pending_secrets: BTreeMap<String, (SecretRef, String)>,
    rendered_target: String,
    rendered_backup: Option<String>,
    backup_comments_omitted: bool,
}

impl fmt::Debug for EditPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entry_keys: Vec<&str> = self.normalized_entries.keys().map(String::as_str).collect();
        f.debug_struct("EditPlan")
            .field("agent", &self.agent)
            .field("project_root", &self.project_root)
            .field("target_path", &self.target_path)
            .field("section", &self.section)
            .field("mode", &self.mode)
            .field("normalized_entry_keys", &entry_keys)
            .field("original_revision", &self.original_revision)
            .field("after_revision", &self.after_revision)
            .field("changed_fields", &self.changed_fields)
            .field("backup_path", &self.backup_path)
            .field("secret_refs", &self.secret_refs)
            .field("pending_secrets", &"<redacted>")
            .field("rendered_target", &"<redacted>")
            .finish()
    }
}

fn ensure_not_connected(
    sidecar: &SidecarFile,
    project_root: &Path,
    project_root_str: &str,
    agent: &str,
) -> Result<(), String> {
    if sidecar
        .entries
        .iter()
        .any(|entry| entry.project_root == project_root_str && entry.has_consumer(agent))
    {
        return Err(format!(
            "{agent} is already connected for '{}'; run 'kalari disconnect {agent} --restore' first",
            project_root.display(),
        ));
    }
    Ok(())
}

/// Build a validated, reparsed, reversible edit plan without modifying any files.
pub fn plan_edit(
    agent: &str,
    request: &ConnectRequest<'_>,
    mode: EditMode,
) -> Result<EditPlan, String> {
    let format = format_for(agent).ok_or_else(|| unknown_agent_error(agent))?;
    plan_edit_for(format, request, mode)
}

fn resolve_launch_paths(request: &ConnectRequest<'_>) -> Result<(PathBuf, PathBuf), String> {
    let project_root = normalize_project_root(request.project_root)?;
    let db_path = std::path::absolute(request.db_path).map_err(|err| {
        format!(
            "cannot resolve database path '{}': {err}",
            request.db_path.display()
        )
    })?;
    // JSON holds Unicode only. Replacing the invalid parts would make the agent
    // launch a different executable, project or database.
    for path in [request.exe, &project_root, &db_path] {
        if path.to_str().is_none() {
            return Err(format!(
                "'{}' is not valid Unicode, so an agent config cannot launch it; use another path",
                path.display()
            ));
        }
    }
    Ok((project_root, db_path))
}

struct AttachCandidate {
    record_index: usize,
    project_root: PathBuf,
    target: PathBuf,
    target_sha256: String,
    desired_entry: Value,
    existing_consumers: Vec<String>,
    warnings: Vec<String>,
}

fn conflicting_entry_reason(format: &dyn Format, actual: &Value, expected: &Value) -> &'static str {
    let (Some(actual_object), Some(expected_object)) = (actual.as_object(), expected.as_object())
    else {
        return "conflicting shape";
    };
    if !format.has_standard_kalari_shape(actual)
        || actual_object.len() != expected_object.len()
        || expected_object
            .keys()
            .any(|key| !actual_object.contains_key(key))
    {
        return "conflicting shape";
    }
    let (Some(actual_command), Some(expected_command)) = (
        format.kalari_command(actual),
        format.kalari_command(expected),
    ) else {
        return "conflicting shape";
    };
    if actual_command.0 != expected_command.0 {
        return "conflicting executable";
    }
    match (
        super::parse_kalari_invocation(format, actual),
        super::parse_kalari_invocation(format, expected),
    ) {
        (Some(actual), Some(expected)) => {
            if actual.project != expected.project {
                "conflicting project"
            } else if actual.db != expected.db {
                "conflicting database"
            } else {
                "conflicting shape"
            }
        }
        _ => "conflicting shape",
    }
}

fn find_shared_target_record(
    sidecar: &SidecarFile,
    format: &'static dyn Format,
    target: &Path,
) -> Result<Option<(usize, super::RecordValidation)>, String> {
    let mut found = None;
    for (index, record) in sidecar.entries.iter().enumerate() {
        if !inventory::same_location(Path::new(&record.target_path), target) {
            continue;
        }
        let validation = super::validate_managed_record(record).map_err(|err| {
            format!(
                "conflict: shared target '{}' has an invalid ownership record ({err}); review before attaching",
                target.display()
            )
        })?;
        if validation.section != format.servers_section()
            || validation.document_format != format.document_format()
        {
            return Err(format!(
                "conflict: shared target '{}' is managed for section '{}' with an incompatible format for {}; refusing to attach",
                target.display(),
                validation.section,
                format.name()
            ));
        }
        if found.replace((index, validation)).is_some() {
            return Err(format!(
                "conflict: multiple ownership records match shared target '{}'; review managed-configs.json before attaching",
                target.display()
            ));
        }
    }
    Ok(found)
}

fn prepare_attach(
    format: &'static dyn Format,
    request: &ConnectRequest<'_>,
    sidecar: &SidecarFile,
) -> Result<Option<AttachCandidate>, String> {
    let (project_root, db_path) = resolve_launch_paths(request)?;
    let target = format.target_path(&project_root);
    let Some((record_index, validation)) = find_shared_target_record(sidecar, format, &target)?
    else {
        return Ok(None);
    };
    let record = &sidecar.entries[record_index];
    if record.has_consumer(format.name()) {
        return Err(format!(
            "{} is already connected for '{}'; run 'kalari disconnect {} --restore' first",
            format.name(),
            project_root.display(),
            format.name()
        ));
    }
    let desired = format.kalari_entry(request.exe, &project_root, &db_path);
    let stored = record
        .managed_entries
        .get(KALARI_SERVER_KEY)
        .ok_or_else(|| {
            format!(
                "conflict: shared target '{}' has no stored '{}' entry; refusing to attach '{}'",
                target.display(),
                KALARI_SERVER_KEY,
                format.name()
            )
        })?;
    if stored != &desired {
        let reason = conflicting_entry_reason(format, stored, &desired);
        return Err(format!(
            "conflict: shared target '{}' has a {reason} for '{}' (existing consumers: {}); refusing to attach '{}'",
            target.display(),
            KALARI_SERVER_KEY,
            record.effective_consumers().join(", "),
            format.name()
        ));
    }
    let target_text = read_optional_beneath(&project_root, &target)?.ok_or_else(|| {
        format!(
            "conflict: shared target '{}' is missing; refusing to attach '{}'",
            target.display(),
            format.name()
        )
    })?;
    let target_sha256 = sha256_hex(target_text.as_bytes());
    let doc = ConfigDocument::parse(format.document_format(), &target_text, &target)?;
    if doc
        .find_unique_last_argument_raw(
            format.servers_section(),
            KALARI_SERVER_KEY,
            format.arguments_field(),
        )
        .is_none()
    {
        return Err(format!(
            "conflict: shared entry '{}' in '{}' is missing or defined more than once; refusing to attach '{}'",
            KALARI_SERVER_KEY,
            target.display(),
            format.name()
        ));
    }
    let servers = doc
        .servers(format.servers_section(), &target)?
        .ok_or_else(|| {
            format!(
                "conflict: shared target '{}' has no '{}' server section; refusing to attach '{}'",
                target.display(),
                format.servers_section(),
                format.name()
            )
        })?;
    let actual = servers.get(KALARI_SERVER_KEY).ok_or_else(|| {
        format!(
            "conflict: shared entry '{}' in '{}' is missing; refusing to attach '{}'",
            KALARI_SERVER_KEY,
            target.display(),
            format.name()
        )
    })?;
    if actual != stored {
        let reason = conflicting_entry_reason(format, actual, stored);
        return Err(format!(
            "conflict: shared target '{}' has a {reason} for '{}'; refusing to attach '{}'",
            target.display(),
            KALARI_SERVER_KEY,
            format.name()
        ));
    }
    let warnings = validation
        .unrecognized_consumers
        .into_iter()
        .map(|consumer| {
            format!(
                "shared target '{}' lists unrecognized consumer '{}'; preserving it for review",
                target.display(),
                consumer
            )
        })
        .collect();
    Ok(Some(AttachCandidate {
        record_index,
        project_root,
        target,
        target_sha256,
        desired_entry: desired,
        existing_consumers: record.effective_consumers(),
        warnings,
    }))
}

fn preview_attach(
    format: &dyn Format,
    candidate: &AttachCandidate,
    output: &mut dyn Write,
) -> Result<(), String> {
    say(
        output,
        &format!(
            "Attaching {} to shared target '{}': '{}' is already managed for {} (no file or backup rewrite).",
            format.name(),
            candidate.target.display(),
            KALARI_SERVER_KEY,
            candidate.existing_consumers.join(", ")
        ),
    )
}

fn write_attach(
    format: &'static dyn Format,
    request: &ConnectRequest<'_>,
    candidate: &AttachCandidate,
    output: &mut dyn Write,
) -> Result<(), String> {
    ensure_no_pending_commit(request.state_dir)?;
    let mut sidecar = read_sidecar(request.state_dir)?;
    let Some(fresh) = prepare_attach(format, request, &sidecar)? else {
        return Err(
            "shared ownership changed during confirmation; rerun 'kalari connect'".to_string(),
        );
    };
    if fresh.project_root != candidate.project_root
        || fresh.target != candidate.target
        || fresh.target_sha256 != candidate.target_sha256
        || fresh.desired_entry != candidate.desired_entry
        || fresh.existing_consumers != candidate.existing_consumers
    {
        return Err(
            "shared target changed during confirmation; rerun 'kalari connect'".to_string(),
        );
    }
    let consumers = {
        let record = &mut sidecar.entries[fresh.record_index];
        record.ensure_consumers_upgraded();
        if !record
            .consumers
            .iter()
            .any(|consumer| consumer == format.name())
        {
            record.consumers.push(format.name().to_string());
        }
        record.effective_consumers()
    };
    write_sidecar(request.state_dir, &sidecar)?;
    for warning in &fresh.warnings {
        say(output, &format!("Warning: {warning}"))?;
    }
    say(
        output,
        &format!(
            "Attached {} to shared target '{}'; consumers: {}.",
            format.name(),
            fresh.target.display(),
            consumers.join(", ")
        ),
    )
}

fn plan_edit_for(
    format: &'static dyn Format,
    request: &ConnectRequest<'_>,
    mode: EditMode,
) -> Result<EditPlan, String> {
    ensure_no_pending_commit(request.state_dir)?;
    let (project_root, db_path) = resolve_launch_paths(request)?;
    let target = format.target_path(&project_root);
    for other in format.project_configs(&project_root) {
        if other == target {
            continue;
        }
        let Some(text) = read_optional_beneath(&project_root, &other)? else {
            continue;
        };
        let doc = ConfigDocument::parse(format.document_format(), &text, &other)?;
        if doc.has_any_servers(format.servers_section(), &other)? {
            return Err(format!(
                "another {} project config '{}' also defines servers; consolidate them before connecting",
                format.name(),
                other.display()
            ));
        }
    }

    let original_text = read_optional_beneath(&project_root, &target)?;
    let original_revision = original_text
        .as_ref()
        .map(|text| sha256_hex(text.as_bytes()));
    let original_doc = match &original_text {
        Some(text) => ConfigDocument::parse(format.document_format(), text, &target)?,
        None => ConfigDocument::empty(format.document_format(), &target)?,
    };
    let section = format.servers_section();
    let original_servers = original_doc.servers(section, &target)?.unwrap_or_default();
    let normalized_entries: BTreeMap<String, Value> = original_servers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut scrubbed_originals = BTreeMap::new();
    let mut pending_secrets: BTreeMap<String, (SecretRef, String)> = BTreeMap::new();
    let entries_to_scrub: Vec<(&String, &Value)> = match mode {
        EditMode::ReplaceServers => original_servers.iter().collect(),
        EditMode::Additive => original_servers
            .get_key_value(KALARI_SERVER_KEY)
            .into_iter()
            .collect(),
    };
    for (key, value) in entries_to_scrub {
        let scrubbed = format.scrub_server_entry(key, value)?;
        ensure_scrubbed_entry(key, &scrubbed.value)?;
        for (reference, secret) in scrubbed.secrets {
            let account = reference.account();
            if let Some((_, existing)) = pending_secrets.get(&account) {
                if existing != &secret {
                    return Err(format!(
                        "server keys collide on keychain account '{account}' with different secrets; rename one of the servers"
                    ));
                }
            } else {
                pending_secrets.insert(account, (reference, secret));
            }
        }
        scrubbed_originals.insert(key.clone(), scrubbed.value);
    }

    let kalari_entry = format.kalari_entry(request.exe, &project_root, &db_path);
    let mut changed_fields = Vec::new();
    for (key, value) in &scrubbed_originals {
        if key == KALARI_SERVER_KEY {
            changed_fields.push(FieldChange {
                section,
                key: key.clone(),
                before: Some(value.clone()),
                after: Some(kalari_entry.clone()),
            });
        } else {
            changed_fields.push(FieldChange {
                section,
                key: key.clone(),
                before: Some(value.clone()),
                after: None,
            });
        }
    }
    if !scrubbed_originals.contains_key(KALARI_SERVER_KEY) {
        changed_fields.push(FieldChange {
            section,
            key: KALARI_SERVER_KEY.to_string(),
            before: None,
            after: Some(kalari_entry.clone()),
        });
    }

    let backup_path = match mode {
        EditMode::ReplaceServers => original_text
            .as_ref()
            .map(|_| backup_path_for(request.state_dir, format.name(), &target)),
        EditMode::Additive => None,
    };

    let (rendered_backup, backup_comments_omitted) = match (&mode, &original_text) {
        (EditMode::ReplaceServers, Some(original)) => {
            let backup_doc = ConfigDocument::parse(format.document_format(), original, &target)?;
            let had_comments = backup_doc.has_comments();
            backup_doc.scrub_servers_in_place(section, &scrubbed_originals, &target)?;
            ensure_scrubbed_backup(
                backup_doc.to_serde_value().as_ref(),
                &target.display().to_string(),
            )?;
            // Strip comments from the persisted backup so commented-out credentials
            // can never leak into `state/backups`; comments remain intact in the live target.
            let rendered = backup_doc.render_without_comments_and_verify(
                section,
                &target,
                &scrubbed_originals,
            )?;
            (Some(rendered), had_comments)
        }
        _ => (None, false),
    };

    let rendered_target = {
        let doc = match &original_text {
            Some(original) => ConfigDocument::parse(format.document_format(), original, &target)?,
            None => ConfigDocument::empty(format.document_format(), &target)?,
        };
        match mode {
            EditMode::ReplaceServers => {
                let desired =
                    BTreeMap::from([(KALARI_SERVER_KEY.to_string(), kalari_entry.clone())]);
                doc.replace_all_servers(section, &desired, &target)?;
                let removed: Vec<String> = original_servers
                    .keys()
                    .filter(|k| k.as_str() != KALARI_SERVER_KEY)
                    .cloned()
                    .collect();
                doc.render_and_verify(section, &target, &desired, &removed)?
            }
            EditMode::Additive => {
                doc.set_server(section, KALARI_SERVER_KEY, &kalari_entry, &target)?;
                let mut expected_present = normalized_entries.clone();
                expected_present.insert(KALARI_SERVER_KEY.to_string(), kalari_entry.clone());
                doc.render_and_verify(section, &target, &expected_present, &[])?
            }
        }
    };

    let after_revision = sha256_hex(rendered_target.as_bytes());
    let secret_refs: Vec<String> = pending_secrets.keys().cloned().collect();

    Ok(EditPlan {
        agent: format.name(),
        project_root,
        target_path: target,
        section,
        mode,
        normalized_entries,
        original_revision,
        after_revision,
        changed_fields,
        backup_path,
        secret_refs,
        db_path,
        kalari_entry,
        scrubbed_originals,
        pending_secrets,
        rendered_target,
        rendered_backup,
        backup_comments_omitted,
    })
}

/// Write a sanitized preview of `plan` (never prints plaintext secrets).
pub fn preview_plan(plan: &EditPlan, output: &mut dyn Write) -> Result<(), String> {
    say(
        output,
        &format!("Connect {}: {}", plan.agent, plan.target_path.display()),
    )?;
    if let Some(backup) = &plan.backup_path {
        say(output, &format!("Scrubbed backup: {}", backup.display()))?;
        if plan.backup_comments_omitted {
            say(
                output,
                "Note: comments are preserved in the active config but omitted from the scrubbed backup.",
            )?;
        }
    }
    let removals_header = match plan.mode {
        EditMode::ReplaceServers => "--- existing servers (secrets scrubbed)",
        EditMode::Additive => "--- owned field changes (unrelated servers kept)",
    };
    say(output, removals_header)?;
    let mut had_before = false;
    for change in &plan.changed_fields {
        if let Some(before) = &change.before {
            had_before = true;
            say(output, &format!("- {}: {}", change.key, pretty(before)))?;
        }
    }
    if !had_before && plan.mode == EditMode::ReplaceServers {
        say(output, "  (none)")?;
    }
    if !plan.secret_refs.is_empty() {
        say(
            output,
            "Keychain entries (written only if missing; existing entries are never overwritten):",
        )?;
        for account in &plan.secret_refs {
            say(output, &format!("  + keychain:{account}"))?;
        }
    }
    say(output, "+++ proposed")?;
    for change in &plan.changed_fields {
        if let Some(after) = &change.after {
            say(output, &format!("+ {}: {}", change.key, pretty(after)))?;
        }
    }
    Ok(())
}

/// Apply a prepared `EditPlan` under `kalari.lock` with revision checking,
/// backup validation, atomic replacement, and sidecar failure compensation.
pub fn apply_plan(
    plan: &EditPlan,
    request: &ConnectRequest<'_>,
    output: &mut dyn Write,
) -> Result<(), String> {
    apply_plan_with_fault(plan, request, None, output)
}

/// Apply a prepared `EditPlan` with an optional deterministic fault point for
/// verifying compensation and crash-restart conflict detection.
pub fn apply_plan_with_fault(
    plan: &EditPlan,
    request: &ConnectRequest<'_>,
    fault: Option<ApplyFault>,
    output: &mut dyn Write,
) -> Result<(), String> {
    let lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    apply_plan_locked(plan, request, fault, output, &lock)
}

fn apply_plan_locked(
    plan: &EditPlan,
    request: &ConnectRequest<'_>,
    fault: Option<ApplyFault>,
    output: &mut dyn Write,
    _lock: &AdvisoryLock,
) -> Result<(), String> {
    ensure_no_pending_commit(request.state_dir)?;
    let project_root_str = plan.project_root.to_string_lossy().into_owned();
    let mut sidecar = read_sidecar(request.state_dir)?;
    ensure_not_connected(&sidecar, &plan.project_root, &project_root_str, plan.agent)?;

    let current_text = read_optional_beneath(&plan.project_root, &plan.target_path)?;
    let current_revision = current_text
        .as_ref()
        .map(|text| sha256_hex(text.as_bytes()));
    if current_revision != plan.original_revision {
        return Err(
            "configuration file changed during confirmation; rerun 'kalari connect'".to_string(),
        );
    }

    if let Some(format) = format_for(plan.agent)
        && let Some(candidate) = prepare_attach(format, request, &sidecar)?
    {
        if candidate.project_root != plan.project_root
            || candidate.target != plan.target_path
            || candidate.desired_entry != plan.kalari_entry
            || plan.section != format.servers_section()
        {
            return Err(
                "shared ownership changed since the plan was prepared; rerun 'kalari connect'"
                    .to_string(),
            );
        }
        write_attach(format, request, &candidate, output)?;
        return Ok(());
    }

    let validated_backup = if let Some(backup_path) = &plan.backup_path {
        let expected = backup_path_for(request.state_dir, plan.agent, &plan.target_path);
        if !inventory::same_location(backup_path, &expected) {
            return Err(format!(
                "backup path '{}' is not the expected backup path; refusing to apply",
                backup_path.display()
            ));
        }
        validate_beneath(request.state_dir, &expected)?;
        Some(expected)
    } else {
        None
    };

    // Default selection rejects companion files without a catalog, so the
    // catalog must exist before the backup and sidecar are written.
    Database::open(&plan.db_path)
        .map_err(|err| format!("cannot open '{}': {err}", plan.db_path.display()))?;

    let mut stored_secrets = KeychainRollback::new(request.store, output);
    for (reference, secret) in plan.pending_secrets.values() {
        stored_secrets.set(reference, secret).map_err(|err| {
            format!("cannot store secret '{reference}' in the OS keychain: {err}")
        })?;
    }

    let pending = PendingSidecarCommit {
        version: PENDING_SIDECAR_VERSION,
        operation: "connect".to_string(),
        agent: plan.agent.to_string(),
        project_root: project_root_str.clone(),
        target_path: plan.target_path.to_string_lossy().into_owned(),
        section: plan.section.to_string(),
        managed_keys: vec![KALARI_SERVER_KEY.to_string()],
        backup_path: validated_backup
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        before_revision: plan.original_revision.clone(),
        after_revision: Some(plan.after_revision.clone()),
    };

    let record = ManagedConfig {
        project_root: project_root_str,
        agent: plan.agent.to_string(),
        consumers: vec![plan.agent.to_string()],
        target_path: plan.target_path.to_string_lossy().into_owned(),
        owned_section: Some(plan.section.to_string()),
        edit_mode: plan.mode,
        target_existed: Some(plan.original_revision.is_some()),
        managed_keys: vec![KALARI_SERVER_KEY.to_string()],
        managed_entries: BTreeMap::from([(
            KALARI_SERVER_KEY.to_string(),
            plan.kalari_entry.clone(),
        )]),
        scrubbed_originals: plan.scrubbed_originals.clone(),
        secret_refs: plan.secret_refs.clone(),
        backup_path: validated_backup
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        synced_sha256: plan.after_revision.clone(),
    };
    sidecar.entries.push(record);

    let new_backup = match (&validated_backup, &plan.rendered_backup) {
        (Some(path), Some(text)) => Some((path.as_path(), text.as_str())),
        _ => None,
    };
    if let Err(err) = commit_target_and_sidecar(TargetSidecarCommit {
        state_dir: request.state_dir,
        project_root: &plan.project_root,
        target_path: &plan.target_path,
        previous_text: current_text.as_deref(),
        new_text: Some(plan.rendered_target.as_str()),
        new_backup,
        pending,
        sidecar: &sidecar,
        fault,
    }) {
        if err.keep_secrets {
            stored_secrets.keep();
        }
        return Err(err.message);
    }
    stored_secrets.keep();

    say(
        output,
        &format!(
            "Connected {}: {} now starts 'kalari serve --project {}'.",
            plan.agent,
            plan.target_path.display(),
            plan.project_root.display()
        ),
    )
}

pub(super) fn connect_impl(
    format: &'static dyn Format,
    request: &ConnectRequest<'_>,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<(), String> {
    let project_root = normalize_project_root(request.project_root)?;
    let project_root_str = project_root.to_string_lossy().into_owned();
    let lock = AdvisoryLock::acquire(request.state_dir.join(LOCK_FILE))
        .map_err(|err| format!("failed to lock Kalari state: {err}"))?;
    ensure_no_pending_commit(request.state_dir)?;
    let sidecar = read_sidecar(request.state_dir)?;
    ensure_not_connected(&sidecar, &project_root, &project_root_str, format.name())?;
    if let Some(candidate) = prepare_attach(format, request, &sidecar)? {
        preview_attach(format, &candidate, output)?;
        confirm(
            "Attach this consumer to the shared configuration?",
            request.assume_yes,
            input,
            output,
        )?;
        return write_attach(format, request, &candidate, output);
    }

    let plan = plan_edit_for(format, request, EditMode::ReplaceServers)?;
    preview_plan(&plan, output)?;
    confirm(
        "Apply this configuration change?",
        request.assume_yes,
        input,
        output,
    )?;
    apply_plan_locked(&plan, request, None, output, &lock)
}
