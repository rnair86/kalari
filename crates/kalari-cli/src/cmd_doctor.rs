//! `kalari doctor`: audit keychain health, config validity, and bypassing
//! direct server entries in project and global agent configs.

use crate::adapters::{
    BypassContext, absolute_path_string, all_adapters, locations_match, say, state_dir_for,
};
use crate::paths::{DbOrigin, DbSelection, select_without_override};
use kalari_core::{SecretRef, SecretStore};
use kalari_storage::ConfigSource;
use std::io::{ErrorKind, Write};
use std::path::Path;

pub struct DoctorRequest<'a> {
    pub project_root: &'a Path,
    pub db_path: &'a Path,
    pub home: Option<&'a Path>,
    pub opencode_config_dir: Option<&'a Path>,
    pub muse_config_dir: Option<&'a Path>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoctorReport {
    pub healthy: bool,
}

/// Report the database every other command would use, before auditing it. An
/// override that hides a different default is noted, because a healthy but
/// unexpected database makes registered tools look missing.
pub fn report_storage(selection: &DbSelection, output: &mut dyn Write) -> Result<(), String> {
    say(output, &format!("Database: {}", describe(selection)))?;
    let name = if selection.origin == DbOrigin::Flag {
        "--db"
    } else {
        "KALARI_DB_PATH"
    };
    match select_without_override(selection.origin) {
        Some(Ok(other)) if !locations_match(&other.path, &selection.path) => say(
            output,
            &format!(
                "Note: without {name}, Kalari would use {}",
                describe(&other)
            ),
        ),
        Some(Err(reason)) => say(
            output,
            &format!("Note: without {name}, Kalari could not choose a database: {reason}"),
        ),
        _ => Ok(()),
    }
}

fn describe(selection: &DbSelection) -> String {
    let origin = match selection.origin {
        DbOrigin::Flag => "from --db",
        DbOrigin::Environment => "from KALARI_DB_PATH",
        DbOrigin::Home => "default home location",
        DbOrigin::Legacy => "legacy location from an earlier release",
    };
    // A dangling link may point at an unavailable volume, so it is not missing.
    let missing = if std::fs::symlink_metadata(&selection.path)
        .is_err_and(|err| err.kind() == ErrorKind::NotFound)
    {
        ", not created yet"
    } else {
        ""
    };
    format!(
        "'{}' ({origin}{missing})",
        absolute_path_string(&selection.path)
    )
}

pub fn run_doctor(
    request: &DoctorRequest<'_>,
    store: &dyn SecretStore,
    output: &mut dyn Write,
) -> Result<DoctorReport, String> {
    let mut healthy = true;

    let state_dir = state_dir_for(request.db_path);
    let trusted_exe = std::env::current_exe().ok();
    let context = BypassContext {
        project_root: request.project_root,
        state_dir,
        home: request.home,
        opencode_config_dir: request.opencode_config_dir,
        muse_config_dir: request.muse_config_dir,
        db_path: Some(request.db_path),
        exe: trusted_exe.as_deref(),
    };
    let audits: Vec<_> = all_adapters()
        .into_iter()
        .map(|adapter| (adapter.name(), adapter.detect_bypasses(&context)))
        .collect();
    // Formats sharing one physical file report the same finding once per
    // client; deduplicate by location/key below, keeping the first report.
    let mut seen_mismatches = std::collections::BTreeSet::new();
    for mismatch in audits
        .iter()
        .filter_map(|(_, audit)| audit.as_ref().ok())
        .flat_map(|report| &report.database_mismatches)
    {
        healthy = false;
        let key = mismatch
            .split_once(' ')
            .map_or(mismatch.as_str(), |x| x.1)
            .to_string();
        if !seen_mismatches.insert(key) {
            continue;
        }
        // Names from a project's config must not forge other report lines.
        let mismatch = mismatch.replace('\n', "\\n");
        say(
            output,
            &format!("Database mismatch: {mismatch}, not the one above"),
        )?;
    }

    let probe = SecretRef::parse("keychain:kalari-doctor/PROBE")
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "invalid built-in doctor probe reference".to_string())?;
    match store.get(&probe) {
        Ok(_) => say(output, "Keychain: ok")?,
        Err(err) => {
            healthy = false;
            say(output, &format!("Keychain: unavailable: {err}"))?;
        }
    }

    let config_path = request.db_path.with_file_name("config.toml");
    match ConfigSource::open(&config_path).and_then(|source| source.current()) {
        Ok(_) => say(output, "config.toml: ok")?,
        Err(err) => {
            healthy = false;
            say(output, &format!("config.toml: invalid: {err}"))?;
        }
    }

    let mut found_bypass = false;
    let mut check_error = false;
    let mut seen_bypasses = std::collections::BTreeSet::new();
    let mut seen_errors = std::collections::BTreeSet::new();
    for (agent, audit) in audits {
        match audit {
            Ok(report) => {
                for bypass in report.bypasses {
                    found_bypass = true;
                    healthy = false;
                    if !seen_bypasses.insert((bypass.path.clone(), bypass.server_key.clone())) {
                        continue;
                    }
                    say(output, &format!("Bypass: {}", bypass.describe()))?;
                }
                for err in report.errors {
                    check_error = true;
                    healthy = false;
                    if !seen_errors.insert(err.clone()) {
                        continue;
                    }
                    say(output, &format!("{agent}: could not check configs: {err}"))?;
                }
            }
            Err(err) => {
                check_error = true;
                healthy = false;
                // Whole-audit failures (e.g. corrupt sidecar) repeat per
                // adapter; report each distinct message once.
                if !seen_errors.insert(err.clone()) {
                    continue;
                }
                say(output, &format!("{agent}: could not check configs: {err}"))?;
            }
        }
    }
    if !found_bypass && !check_error {
        say(output, "Bypass check: ok")?;
    }
    // Client gates Kalari cannot verify are reported, never implied healthy
    // (e.g. Muse workspace trust stays unknown until granted inside Muse).
    // Only projects the agent is actually connected to get its note, so a
    // doctor run with no such agent involved stays quiet.
    for agent in crate::adapters::agent_names() {
        if crate::adapters::agent_connected_for(agent, request.project_root, state_dir)
            && let Some(note) = crate::adapters::connect_note_for(agent)
        {
            say(output, &format!("Note: {note}"))?;
        }
    }
    Ok(DoctorReport { healthy })
}
