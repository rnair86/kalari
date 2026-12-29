//! `kalari doctor`: audit keychain health, config validity, and bypassing
//! direct server entries in project and global agent configs.

use crate::adapters::{BypassContext, all_adapters, say, state_dir_for};
use kalari_core::{SecretRef, SecretStore};
use kalari_storage::ConfigSource;
use std::io::Write;
use std::path::Path;

pub struct DoctorRequest<'a> {
    pub project_root: &'a Path,
    pub db_path: &'a Path,
    pub home: Option<&'a Path>,
    pub opencode_config_dir: Option<&'a Path>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DoctorReport {
    pub healthy: bool,
}

pub fn run_doctor(
    request: &DoctorRequest<'_>,
    store: &dyn SecretStore,
    output: &mut dyn Write,
) -> Result<DoctorReport, String> {
    let mut healthy = true;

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

    let state_dir = state_dir_for(request.db_path);
    let trusted_exe = std::env::current_exe().ok();
    let context = BypassContext {
        project_root: request.project_root,
        state_dir,
        home: request.home,
        opencode_config_dir: request.opencode_config_dir,
        db_path: Some(request.db_path),
        exe: trusted_exe.as_deref(),
    };
    let mut found_bypass = false;
    let mut check_error = false;
    for adapter in all_adapters() {
        match adapter.detect_bypasses(&context) {
            Ok(report) => {
                for bypass in report.bypasses {
                    found_bypass = true;
                    healthy = false;
                    say(output, &format!("Bypass: {}", bypass.describe()))?;
                }
                for err in report.errors {
                    check_error = true;
                    healthy = false;
                    say(
                        output,
                        &format!("{}: could not check configs: {err}", adapter.name()),
                    )?;
                }
            }
            Err(err) => {
                check_error = true;
                healthy = false;
                say(
                    output,
                    &format!("{}: could not check configs: {err}", adapter.name()),
                )?;
            }
        }
    }
    if !found_bypass && !check_error {
        say(output, "Bypass check: ok")?;
    }
    Ok(DoctorReport { healthy })
}
