//! Parameterized contract tests run against every original adapter fixture.

use crate::support::*;
use kalari_cli::adapters::{BypassContext, TargetStatus, inspect_routes};
use kalari_cli::migration::{Companion, MigrationPlan, prepare_rebind};
use kalari_core::{InMemorySecretStore, sha256_hex};
use kalari_storage::{MigrationLease, inspect_catalog};
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tempfile::TempDir;

/// Variables a client may drop when it starts an MCP server.
const PROFILE_VARS: [&str; 11] = [
    "KALARI_DB_PATH",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "APPDATA",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];

fn without_profile(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for name in PROFILE_VARS {
        command.env_remove(name);
    }
    command
}

#[test]
fn contract_connect_writes_decoded_entry_backup_and_sidecar() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        fixture.write_populated(&project);
        let store = InMemorySecretStore::default();

        let (result, output) = connect_fixture(fixture, &project, &state, true, "", &store);
        result.unwrap_or_else(|err| panic!("{} connect failed: {err}\n{output}", fixture.name()));
        assert_no_canary(&output, &format!("{} connect output", fixture.name()));

        let connected = fixture.read_config(&project);
        fixture.assert_unrelated_original(&connected);
        let servers = connected
            .pointer(fixture.servers_pointer())
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("{} has no server object", fixture.name()));
        assert_eq!(servers.len(), 1, "{}: {connected:?}", fixture.name());
        let entry = fixture
            .server_entry(&project, "kalari")
            .unwrap_or_else(|| panic!("{} missing kalari entry", fixture.name()));
        let db_path = state.join("kalari.db");
        fixture.assert_points_to_kalari(&entry, project.path(), &db_path);

        let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
        assert_no_canary(&sidecar_text, &format!("{} sidecar", fixture.name()));
        let sidecar: Value = serde_json::from_str(&sidecar_text).unwrap();
        let entries = sidecar["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{}: {sidecar}", fixture.name());
        let record = &entries[0];
        let project_root = std::path::absolute(project.path()).unwrap();
        let target = fixture.target_path(&project);
        assert_eq!(record["agent"], fixture.name());
        assert_eq!(record["project_root"], project_root.to_str().unwrap());
        assert_eq!(record["target_path"], target.to_str().unwrap());
        assert_eq!(record["managed_keys"], serde_json::json!(["kalari"]));
        assert_eq!(record["synced_sha256"], sidecar_sha(&target));
        assert!(
            record["scrubbed_originals"].get("demo").is_some(),
            "{}: {record}",
            fixture.name()
        );
        let backup_path = PathBuf::from(record["backup_path"].as_str().unwrap());
        assert!(
            backup_path.starts_with(&state),
            "{} backup escaped state: {}",
            fixture.name(),
            backup_path.display()
        );
        let backup_text = std::fs::read_to_string(&backup_path).unwrap();
        assert_no_canary(&backup_text, &format!("{} backup", fixture.name()));
        let backup: Value = serde_json::from_str(&backup_text).unwrap();
        let demo_pointer = format!("{}/demo", fixture.servers_pointer());
        assert!(
            backup.pointer(&demo_pointer).is_some(),
            "{} backup lost demo server: {backup}",
            fixture.name()
        );

        fixture.assert_store_seeded(&store);
    }
}

#[test]
fn contract_preview_cancellation_leaves_fixture_untouched() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        fixture.write_populated(&project);
        let target = fixture.target_path(&project);
        let original = std::fs::read(&target).unwrap();
        let store = InMemorySecretStore::default();

        let (result, output) = connect_fixture(fixture, &project, &state, false, "n\n", &store);
        let error = result.expect_err("declining the preview should cancel");
        assert!(
            error.contains("cancelled"),
            "{}: {error}\n{output}",
            fixture.name()
        );
        assert!(
            output.contains("- demo"),
            "{} preview missing demo: {output}",
            fixture.name()
        );
        assert!(
            output.contains("keychain:demo/API_KEY"),
            "{} preview missing keychain: {output}",
            fixture.name()
        );
        assert_no_canary(&output, &format!("{} preview output", fixture.name()));
        assert_eq!(
            std::fs::read(&target).unwrap(),
            original,
            "{} target changed after cancellation",
            fixture.name()
        );
        assert!(
            !sidecar_path(&state).exists(),
            "{} wrote sidecar after cancellation",
            fixture.name()
        );
        let backups = state.join("backups");
        assert!(
            !backups.exists() || std::fs::read_dir(&backups).unwrap().next().is_none(),
            "{} wrote a backup after cancellation",
            fixture.name()
        );
        assert_eq!(
            stored(&store, "demo/API_KEY"),
            None,
            "{} wrote a keychain entry after cancellation",
            fixture.name()
        );
    }
}

#[test]
fn contract_invalid_files_are_refused_without_changes_or_secret_leaks() {
    for fixture in ADAPTER_FIXTURES {
        for (expected_error, contents) in fixture.invalid_configs() {
            let project = TempDir::new().unwrap();
            let state = state_dir(&project);
            std::fs::create_dir_all(&state).unwrap();
            let target = fixture.target_path(&project);
            std::fs::write(&target, &contents).unwrap();
            let store = InMemorySecretStore::default();

            let (result, output) = connect_fixture(fixture, &project, &state, true, "", &store);
            let error = result.expect_err("an invalid config must be refused");
            assert!(
                error.contains(expected_error),
                "{}: expected {expected_error:?} in {error}\n{output}",
                fixture.name()
            );
            assert_no_canary(&error, &format!("{} invalid config error", fixture.name()));
            assert_no_canary(
                &output,
                &format!("{} invalid config output", fixture.name()),
            );
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                contents,
                "{} invalid config was modified",
                fixture.name()
            );
            assert!(
                !sidecar_path(&state).exists(),
                "{} wrote sidecar for an invalid config",
                fixture.name()
            );
            let backups = state.join("backups");
            assert!(
                !backups.exists() || std::fs::read_dir(&backups).unwrap().next().is_none(),
                "{} wrote a backup for an invalid config",
                fixture.name()
            );
            assert_eq!(
                stored(&store, "demo/API_KEY"),
                None,
                "{} stored a secret for an invalid config",
                fixture.name()
            );
        }
    }
}

#[test]
fn contract_wrong_paths_are_refused_before_touching_files() {
    for fixture in ADAPTER_FIXTURES {
        for tamper in ["target", "backup"] {
            let project = TempDir::new().unwrap();
            let (state, store) = connect_populated_fixture(fixture, &project);
            let target = fixture.target_path(&project);
            let victim = project.path().join("victim.txt");
            std::fs::write(&victim, "keep").unwrap();
            let mut sidecar = read_sidecar(&state);
            let field = if tamper == "target" {
                "target_path"
            } else {
                "backup_path"
            };
            sidecar["entries"][0][field] = json!(victim.to_str().unwrap());
            std::fs::write(
                sidecar_path(&state),
                serde_json::to_string_pretty(&sidecar).unwrap(),
            )
            .unwrap();
            let original_config = std::fs::read(&target).unwrap();

            let (result, output) = restore_fixture(fixture, &project, &state, &store, "n\n");
            let error = result.expect_err("tampered sidecar path must be refused");
            assert!(
                error.contains("refusing to restore"),
                "{} {tamper}: {error}\n{output}",
                fixture.name()
            );
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
            assert_eq!(
                std::fs::read(&target).unwrap(),
                original_config,
                "{} {tamper}: target changed",
                fixture.name()
            );
            assert_eq!(
                read_sidecar(&state)["entries"].as_array().unwrap().len(),
                1,
                "{} {tamper}: sidecar changed",
                fixture.name()
            );
        }

        let project = TempDir::new().unwrap();
        let (state, store) = connect_populated_fixture(fixture, &project);
        let other_project = TempDir::new().unwrap();
        let target = fixture.target_path(&project);
        let original_config = std::fs::read(&target).unwrap();
        let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();

        let (result, output) = restore_fixture(fixture, &other_project, &state, &store, "n\n");
        let error = result.expect_err("restore in another project must be refused");
        assert!(
            error.contains("nothing to disconnect"),
            "{} wrong project: {error}\n{output}",
            fixture.name()
        );
        assert_no_canary(&output, &format!("{} wrong project output", fixture.name()));
        assert_eq!(std::fs::read(&target).unwrap(), original_config);
        assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
    }
}

#[test]
fn contract_repeated_connect_is_refused_without_changing_state() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let (state, store) = connect_populated_fixture(fixture, &project);
        let target = fixture.target_path(&project);
        let target_before = std::fs::read(&target).unwrap();
        let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
        let backups = state.join("backups");
        let backup_count = std::fs::read_dir(&backups).unwrap().count();

        let (result, output) = connect_fixture(fixture, &project, &state, true, "", &store);
        let error = result.expect_err("a repeated connect must be refused");
        assert!(
            error.contains("already connected"),
            "{}: {error}\n{output}",
            fixture.name()
        );
        assert_no_canary(&output, &format!("{} repeat output", fixture.name()));
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), backup_count);
        fixture.assert_store_seeded(&store);
    }
}

#[test]
fn contract_bypass_detection_flags_direct_and_tampered_entries() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let (state, _store) = connect_populated_fixture(fixture, &project);
        let home = TempDir::new().unwrap();
        let clean = detect_fixture(fixture, &project, &state, Some(home.path()));
        assert!(
            clean.bypasses.is_empty(),
            "{} clean bypasses: {clean:?}",
            fixture.name()
        );
        assert!(clean.errors.is_empty(), "{}: {clean:?}", fixture.name());
        assert!(
            clean.database_mismatches.is_empty(),
            "{}: {clean:?}",
            fixture.name()
        );

        fixture.apply_hand_edit(&project);
        let target = fixture.target_path(&project);
        let edited = std::fs::read(&target).unwrap();
        let report = detect_fixture(fixture, &project, &state, Some(home.path()));
        assert_eq!(
            report.bypasses.len(),
            1,
            "{} direct entry: {report:?}",
            fixture.name()
        );
        let bypass = &report.bypasses[0];
        assert_eq!(bypass.agent, fixture.name());
        assert_eq!(bypass.scope, kalari_cli::adapters::BypassScope::Project);
        assert_eq!(bypass.server_key, "manual");
        assert_eq!(bypass.path, target);
        assert_eq!(std::fs::read(&target).unwrap(), edited);
        assert!(
            report.errors.is_empty() && report.database_mismatches.is_empty(),
            "{}: {report:?}",
            fixture.name()
        );

        // The same project config is still audited when home is unknown.
        let no_home = detect_fixture(fixture, &project, &state, None);
        assert!(
            no_home.bypasses.iter().any(|b| b.server_key == "manual"),
            "{} without home: {no_home:?}",
            fixture.name()
        );

        let tampered = TempDir::new().unwrap();
        let (tampered_state, _store) = connect_populated_fixture(fixture, &tampered);
        fixture.set_managed_command(&tampered, "replaced-kalari");
        let tampered_target = fixture.target_path(&tampered);
        let tampered_bytes = std::fs::read(&tampered_target).unwrap();
        let report = detect_fixture(fixture, &tampered, &tampered_state, Some(home.path()));
        assert_eq!(
            report.bypasses.len(),
            1,
            "{} tampered managed entry: {report:?}",
            fixture.name()
        );
        assert_eq!(report.bypasses[0].server_key, "kalari");
        assert_eq!(report.bypasses[0].path, tampered_target);
        assert_eq!(std::fs::read(&tampered_target).unwrap(), tampered_bytes);
    }
}

#[test]
fn contract_restore_untouched_and_opt_in_refill() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let (state, store) = connect_populated_fixture(fixture, &project);
        let backup_path = PathBuf::from(
            read_sidecar(&state)["entries"][0]["backup_path"]
                .as_str()
                .unwrap(),
        );

        let (result, output) = restore_fixture(fixture, &project, &state, &store, "n\n");
        result.unwrap_or_else(|err| panic!("{} restore failed: {err}\n{output}", fixture.name()));
        assert!(
            output.contains("PLAINTEXT") || output.contains("plaintext"),
            "{}: {output}",
            fixture.name()
        );
        assert!(
            output.contains("keychain:demo/API_KEY"),
            "{}: {output}",
            fixture.name()
        );
        assert_no_canary(&output, &format!("{} restore output", fixture.name()));
        assert!(
            !backup_path.exists(),
            "{} backup not removed",
            fixture.name()
        );
        let restored = fixture.read_config(&project);
        fixture.assert_unrelated_original(&restored);
        fixture.assert_demo_restored(&project, false);
        assert!(
            fixture.server_entry(&project, "kalari").is_none(),
            "{} kept kalari entry",
            fixture.name()
        );
        assert!(
            read_sidecar(&state)["entries"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{} sidecar not cleared",
            fixture.name()
        );

        let project = TempDir::new().unwrap();
        let (state, store) = connect_populated_fixture(fixture, &project);
        let (result, output) = restore_fixture(fixture, &project, &state, &store, "y\n");
        result.unwrap_or_else(|err| panic!("{} refill failed: {err}\n{output}", fixture.name()));
        assert_no_canary(&output, &format!("{} refill output", fixture.name()));
        let restored = fixture.read_config(&project);
        fixture.assert_unrelated_original(&restored);
        fixture.assert_demo_restored(&project, true);
        assert!(fixture.server_entry(&project, "kalari").is_none());
        assert!(
            read_sidecar(&state)["entries"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn contract_hand_edited_restore_preserves_unrelated_edit() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let (state, store) = connect_populated_fixture(fixture, &project);
        fixture.apply_hand_edit(&project);

        let (result, output) = restore_fixture(fixture, &project, &state, &store, "y\n");
        result.unwrap_or_else(|err| panic!("{} restore failed: {err}\n{output}", fixture.name()));
        assert_no_canary(&output, &format!("{} restore output", fixture.name()));
        fixture.assert_hand_edit_survived(&project);
        fixture.assert_demo_restored(&project, true);
        assert!(
            read_sidecar(&state)["entries"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{} sidecar not cleared",
            fixture.name()
        );
    }
}

#[test]
fn contract_cli_connect_and_restore_survive_missing_home_variables() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        fixture.write_no_secret_config(&project);
        let db = state.join("kalari.db");
        let original = fixture.read_config(&project);

        let connect = without_profile(exe())
            .arg("connect")
            .arg(fixture.name())
            .arg("--yes")
            .arg("--project")
            .arg(project.path())
            .arg("--db")
            .arg(&db)
            .current_dir(project.path())
            .output()
            .unwrap();
        assert!(
            connect.status.success(),
            "{} connect without home: {}",
            fixture.name(),
            String::from_utf8_lossy(&connect.stderr)
        );
        let connect_stdout = String::from_utf8_lossy(&connect.stdout);
        assert_no_canary(
            &connect_stdout,
            &format!("{} CLI connect stdout", fixture.name()),
        );
        let connected = fixture.read_config(&project);
        fixture.assert_unrelated_original(&connected);
        let entry = fixture
            .server_entry(&project, "kalari")
            .unwrap_or_else(|| panic!("{} missing kalari entry", fixture.name()));
        fixture.assert_points_to_kalari(&entry, project.path(), &db);

        let disconnect = without_profile(exe())
            .args(["disconnect", fixture.name(), "--restore", "--project"])
            .arg(project.path())
            .arg("--db")
            .arg(&db)
            .stdin(Stdio::null())
            .current_dir(project.path())
            .output()
            .unwrap();
        assert!(
            disconnect.status.success(),
            "{} disconnect without home: {}",
            fixture.name(),
            String::from_utf8_lossy(&disconnect.stderr)
        );
        let disconnect_stdout = String::from_utf8_lossy(&disconnect.stdout);
        assert_no_canary(
            &disconnect_stdout,
            &format!("{} CLI disconnect stdout", fixture.name()),
        );
        let restored = fixture.read_config(&project);
        assert_eq!(
            restored,
            original,
            "{} restored config without home",
            fixture.name()
        );
        assert!(
            read_sidecar(&state)["entries"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{} sidecar not cleared without home",
            fixture.name()
        );
    }
}

#[test]
fn contract_migration_path_reports_ready_and_rebinds_only_database() {
    for fixture in ADAPTER_FIXTURES {
        if !fixture.supports_migration_rebind() {
            continue;
        }
        let project = TempDir::new().unwrap();
        let (state, _store) = connect_populated_fixture(fixture, &project);
        let source_db = state.join("kalari.db");
        let target = fixture.target_path(&project);
        let context = BypassContext {
            project_root: project.path(),
            state_dir: &state,
            home: None,
            opencode_config_dir: None,
            db_path: Some(&source_db),
            exe: Some(&exe()),
        };
        let inventory = inspect_routes(&context, &source_db)
            .unwrap_or_else(|err| panic!("{} inspect routes failed: {err}", fixture.name()));
        assert!(
            inventory.manual_references.is_empty(),
            "{}: {inventory:?}",
            fixture.name()
        );
        let targets: Vec<_> = inventory
            .targets
            .iter()
            .filter(|entry| entry.agent == fixture.name())
            .collect();
        assert_eq!(targets.len(), 1, "{} routes: {inventory:?}", fixture.name());
        let target_info = targets[0];
        let target_revision = sidecar_sha(&target);
        assert_eq!(target_info.path, target);
        assert_eq!(target_info.section, Some(fixture.servers_section()));
        assert_eq!(target_info.key, "kalari");
        assert_eq!(target_info.status, TargetStatus::Ready);
        assert_eq!(
            target_info.expected_revision.as_deref(),
            Some(target_revision.as_str())
        );
        assert_eq!(
            inventory.backups.len(),
            1,
            "{}: {inventory:?}",
            fixture.name()
        );

        let destination_dir = project.path().join("migrated");
        std::fs::create_dir_all(&destination_dir).unwrap();
        let destination_db = destination_dir.join("kalari.db");
        let sidecar_file = sidecar_path(&state);
        let sidecar_revision = sha256_hex(&std::fs::read(&sidecar_file).unwrap());
        let plan = MigrationPlan {
            source: source_db.clone(),
            destination: destination_db.clone(),
            catalog: inspect_catalog(&source_db).unwrap(),
            companions: vec![Companion {
                path: sidecar_file,
                expected_revision: Some(sidecar_revision),
            }],
            routes_checked: true,
            targets: inventory.targets.clone(),
            manual_references: inventory.manual_references.clone(),
            blockers: vec![],
        };
        let lease = MigrationLease::acquire(&source_db, &destination_db).unwrap();
        let rebind = prepare_rebind(&lease, &plan)
            .unwrap_or_else(|err| panic!("{} prepare rebind failed: {err}", fixture.name()));
        assert_eq!(
            rebind.patches.len(),
            1,
            "{} patches: {:?}",
            fixture.name(),
            rebind.patches
        );
        let patch = &rebind.patches[0];
        assert_eq!(patch.path, target);
        assert_eq!(patch.edits.len(), 1, "{}: {patch:?}", fixture.name());
        let edit = &patch.edits[0];
        assert_eq!(edit.agent, fixture.name());
        assert_eq!(edit.section, fixture.servers_section());
        assert_eq!(edit.key, "kalari");
        assert_eq!(edit.before, json!(source_db).to_string());
        assert_eq!(
            edit.after,
            json!(destination_db.to_str().unwrap()).to_string()
        );

        let before_text = std::fs::read_to_string(&target).unwrap();
        let after_text = patch
            .apply(&before_text)
            .unwrap_or_else(|err| panic!("{} patch apply failed: {err}", fixture.name()));
        let before_value: Value = serde_json::from_str(&before_text).unwrap();
        let after_value: Value = serde_json::from_str(&after_text).unwrap();
        let entry_pointer = format!("{}/kalari", fixture.servers_pointer());
        fixture.assert_points_to_kalari(
            before_value.pointer(&entry_pointer).unwrap(),
            project.path(),
            &source_db,
        );
        fixture.assert_points_to_kalari(
            after_value.pointer(&entry_pointer).unwrap(),
            project.path(),
            &destination_db,
        );
        fixture.assert_unrelated_original(&after_value);
        assert_eq!(patch.revert(&after_text).unwrap(), before_text);

        let sidecar_text = rebind
            .sidecar
            .as_deref()
            .expect("migration must rebind the sidecar");
        let rebound_sidecar: Value = serde_json::from_str(sidecar_text).unwrap();
        let record = &rebound_sidecar["entries"][0];
        assert_eq!(record["agent"], fixture.name());
        let managed = record
            .pointer("/managed_entries/kalari")
            .unwrap_or_else(|| panic!("{} sidecar missing managed entry", fixture.name()));
        fixture.assert_points_to_kalari(managed, project.path(), &destination_db);
        let backup = PathBuf::from(record["backup_path"].as_str().unwrap());
        assert!(
            backup.starts_with(&destination_dir),
            "{} backup not rebased: {}",
            fixture.name(),
            backup.display()
        );
        assert!(
            !sidecar_text.contains(&json!(source_db).to_string()),
            "{} rebound sidecar still names source",
            fixture.name()
        );
        drop(lease);
    }
}
