//! Shared MCP entry ownership tests (Issue #46: AC1, AC2, AC3).

use crate::support::*;
use kalari_cli::adapters::{
    BypassContext, RestoreRequest, TargetStatus, adapter_for, inspect_routes,
};
use kalari_cli::cmd_connect::run_disconnect;
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::PathBuf;
use tempfile::TempDir;

fn write_sidecar_json(state: &std::path::Path, sidecar: &Value) {
    std::fs::write(
        sidecar_path(state),
        serde_json::to_string_pretty(sidecar).unwrap(),
    )
    .unwrap();
}

fn set_consumers(state: &std::path::Path, consumers: Option<&[&str]>) {
    let mut sidecar = read_sidecar(state);
    let record = sidecar["entries"][0].as_object_mut().unwrap();
    match consumers {
        Some(consumers) => {
            record.insert("consumers".to_string(), json!(consumers));
        }
        None => {
            record.remove("consumers");
        }
    }
    write_sidecar_json(state, &sidecar);
}

fn read_backup(state: &std::path::Path) -> Vec<u8> {
    let path = PathBuf::from(
        read_sidecar(state)["entries"][0]["backup_path"]
            .as_str()
            .unwrap(),
    );
    std::fs::read(path).unwrap()
}

#[test]
fn shared_entry_records_consumers_and_legacy_restore_keeps_backup_semantics() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let original: Value = AdapterFixture::ClaudeCode.read_config(&project);
    let store = kalari_core::InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    let sidecar = read_sidecar(&state);
    assert_eq!(
        sidecar["entries"][0]["consumers"],
        json!(["claude-code"]),
        "new records must store their consumer set: {sidecar}"
    );

    // Simulate a legacy single-owner record written before `consumers` existed.
    set_consumers(&state, None);
    let backup = read_backup(&state);
    assert!(!backup.is_empty());

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("legacy restore failed: {err}\n{output}"));
    assert_eq!(
        AdapterFixture::ClaudeCode.read_config(&project),
        original,
        "legacy restore must retain original backup semantics"
    );
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty(),
        "legacy record must be released on final restore"
    );
}

#[test]
fn shared_entry_attach_preserves_target_backup_and_sidecar_metadata() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("initial connect failed: {err}\n{output}"));

    let target = project.path().join(".mcp.json");
    let target_before = std::fs::read(&target).unwrap();
    let backup_before = read_backup(&state);
    let sidecar_before = read_sidecar(&state);
    let managed_before = sidecar_before["entries"][0]["managed_entries"].clone();
    let synced_before = sidecar_before["entries"][0]["synced_sha256"].clone();
    let backup_path = PathBuf::from(
        sidecar_before["entries"][0]["backup_path"]
            .as_str()
            .unwrap(),
    );
    let backup_count = std::fs::read_dir(state.join("backups")).unwrap().count();
    set_consumers(&state, Some(&["muse-code"]));
    let sidecar_before_cancel = std::fs::read(sidecar_path(&state)).unwrap();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", false, "n\n", &store);
    let error = result.expect_err("declining the shared attach preview must cancel");
    assert!(error.contains("cancelled"), "{error}\n{output}");
    assert_eq!(std::fs::read(&target).unwrap(), target_before);
    assert_eq!(
        std::fs::read(sidecar_path(&state)).unwrap(),
        sidecar_before_cancel
    );

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("attach failed: {err}\n{output}"));
    assert!(output.contains("shared"), "{output}");
    assert!(output.contains("may still see"), "{output}");

    assert_eq!(std::fs::read(&target).unwrap(), target_before);
    assert_eq!(std::fs::read(&backup_path).unwrap(), backup_before);
    assert_eq!(
        std::fs::read_dir(state.join("backups")).unwrap().count(),
        backup_count
    );
    let sidecar = read_sidecar(&state);
    assert_eq!(sidecar["entries"].as_array().unwrap().len(), 1);
    let record = &sidecar["entries"][0];
    assert_eq!(record["agent"], "claude-code");
    assert_eq!(record["consumers"], json!(["muse-code", "claude-code"]));
    assert_eq!(record["managed_entries"], managed_before);
    assert_eq!(record["synced_sha256"], synced_before);
}

#[test]
fn shared_entry_attach_rejects_conflicting_executable_shape_or_database_without_rewriting() {
    for kind in ["executable", "shape", "project", "database"] {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        AdapterFixture::ClaudeCode.write_no_secret_config(&project);
        let store = kalari_core::InMemorySecretStore::default();
        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        result.unwrap_or_else(|err| panic!("initial connect failed: {err}\n{output}"));
        set_consumers(&state, Some(&["muse-code"]));

        let target = project.path().join(".mcp.json");
        let mut config = AdapterFixture::ClaudeCode.read_config(&project);
        match kind {
            "executable" => {
                config["mcpServers"]["kalari"]["command"] = json!("other-kalari");
            }
            "shape" => {
                config["mcpServers"]["kalari"]
                    .as_object_mut()
                    .unwrap()
                    .remove("type");
            }
            "project" => {
                config["mcpServers"]["kalari"]["args"][2] = json!("other-project");
            }
            "database" => {
                let last = config["mcpServers"]["kalari"]["args"]
                    .as_array_mut()
                    .unwrap()
                    .len()
                    - 1;
                config["mcpServers"]["kalari"]["args"][last] = json!("other.db");
            }
            _ => unreachable!(),
        }
        std::fs::write(&target, serde_json::to_string_pretty(&config).unwrap()).unwrap();
        let target_before = std::fs::read(&target).unwrap();
        let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
        let backup_before = read_backup(&state);

        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        let error = result.expect_err("conflicting shared attach must be refused");
        assert!(
            error.contains("conflict") && error.contains(kind),
            "{kind}: {error}\n{output}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
        assert_eq!(read_backup(&state), backup_before);
    }

    // A conflict stored in the ownership record is rejected too.
    for kind in ["executable", "shape", "project", "database"] {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        AdapterFixture::ClaudeCode.write_no_secret_config(&project);
        let store = kalari_core::InMemorySecretStore::default();
        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        result.unwrap_or_else(|err| panic!("{kind}: initial connect failed: {err}\n{output}"));
        let mut sidecar = read_sidecar(&state);
        sidecar["entries"][0]["consumers"] = json!(["muse-code"]);
        match kind {
            "executable" => {
                sidecar["entries"][0]["managed_entries"]["kalari"]["command"] =
                    json!("other-kalari");
            }
            "shape" => {
                sidecar["entries"][0]["managed_entries"]["kalari"]
                    .as_object_mut()
                    .unwrap()
                    .remove("type");
            }
            "project" => {
                sidecar["entries"][0]["managed_entries"]["kalari"]["args"][2] =
                    json!("other-project");
            }
            "database" => {
                let last = sidecar["entries"][0]["managed_entries"]["kalari"]["args"]
                    .as_array_mut()
                    .unwrap()
                    .len()
                    - 1;
                sidecar["entries"][0]["managed_entries"]["kalari"]["args"][last] =
                    json!("other.db");
            }
            _ => unreachable!(),
        }
        write_sidecar_json(&state, &sidecar);
        let target = project.path().join(".mcp.json");
        let target_before = std::fs::read(&target).unwrap();
        let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
        let backup_before = read_backup(&state);

        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        let error = result.expect_err("conflicting stored entry must be refused");
        assert!(
            error.contains("conflict") && error.contains(kind),
            "{kind}: {error}\n{output}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
        assert_eq!(read_backup(&state), backup_before);
    }
}

#[test]
fn shared_entry_disconnect_rejects_changed_entry_for_review() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("initial connect failed: {err}\n{output}"));
    set_consumers(&state, Some(&["claude-code", "muse-code"]));

    let target = project.path().join(".mcp.json");
    let mut config = AdapterFixture::ClaudeCode.read_config(&project);
    config["mcpServers"]["kalari"]["command"] = json!("replaced-kalari");
    std::fs::write(&target, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let target_before = std::fs::read(&target).unwrap();
    let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
    let backup_before = read_backup(&state);

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    let error = result.expect_err("changed shared entry must be flagged for review");
    assert!(
        error.contains("conflict") && error.contains("review"),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), target_before);
    assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
    assert_eq!(read_backup(&state), backup_before);
}

#[test]
fn unlisted_consumer_name_is_not_inferred_as_an_owner() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("initial connect failed: {err}\n{output}"));
    let target_before = std::fs::read(project.path().join(".mcp.json")).unwrap();
    let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();

    let (result, output) = run_disconnect_with(&project, &state, "future-agent", &store, "n\n");
    let error = result.expect_err("an agent not listed on the record must stay unknown");
    assert!(error.contains("unknown agent"), "{error}\n{output}");
    assert_eq!(
        std::fs::read(project.path().join(".mcp.json")).unwrap(),
        target_before
    );
    assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
}

#[test]
fn shared_entry_disconnect_in_either_order_keeps_route_until_final_release() {
    for (order, first, second) in [
        ("claude-first", "claude-code", "muse-code"),
        ("muse-first", "muse-code", "claude-code"),
    ] {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        AdapterFixture::ClaudeCode.write_no_secret_config(&project);
        let original = AdapterFixture::ClaudeCode.read_config(&project);
        let store = kalari_core::InMemorySecretStore::default();
        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        result.unwrap_or_else(|err| panic!("{order}: initial connect failed: {err}\n{output}"));

        let target = project.path().join(".mcp.json");
        let connected = std::fs::read(&target).unwrap();
        let backup_path = PathBuf::from(
            read_sidecar(&state)["entries"][0]["backup_path"]
                .as_str()
                .unwrap(),
        );
        let backup = std::fs::read(&backup_path).unwrap();
        set_consumers(&state, Some(&["claude-code", "muse-code"]));

        let (result, output) = run_disconnect_with(&project, &state, first, &store, "n\n");
        result.unwrap_or_else(|err| panic!("{order}: first disconnect failed: {err}\n{output}"));
        assert!(output.contains("shared"), "{order}: {output}");
        assert!(output.contains("may still see"), "{order}: {output}");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            connected,
            "{order}: non-final release rewrote the shared target"
        );
        assert_eq!(
            std::fs::read(&backup_path).unwrap(),
            backup,
            "{order}: non-final release changed the backup"
        );
        let sidecar = read_sidecar(&state);
        let entries = sidecar["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "{order}: {sidecar}");
        assert_eq!(entries[0]["agent"], "claude-code", "{order}: {sidecar}");
        assert_eq!(
            entries[0]["consumers"],
            json!([second]),
            "{order}: {sidecar}"
        );

        let (result, output) = run_disconnect_with(&project, &state, second, &store, "n\n");
        result.unwrap_or_else(|err| panic!("{order}: final release failed: {err}\n{output}"));
        assert_eq!(
            AdapterFixture::ClaudeCode.read_config(&project),
            original,
            "{order}: final release did not restore the original once"
        );
        assert!(!backup_path.exists(), "{order}: backup was not removed");
        assert!(
            read_sidecar(&state)["entries"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{order}: final release did not clear the record"
        );
    }
}

#[test]
fn shared_entry_stale_consumer_is_flagged_for_review_without_release() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("initial connect failed: {err}\n{output}"));
    set_consumers(&state, Some(&["claude-code", "opencode"]));

    let target = project.path().join(".mcp.json");
    let target_before = std::fs::read(&target).unwrap();
    let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
    let backup_before = read_backup(&state);

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    let error = result.expect_err("stale shared consumer must be flagged for review");
    assert!(
        error.contains("stale consumer") && error.contains("review"),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), target_before);
    assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
    assert_eq!(read_backup(&state), backup_before);
}

#[test]
fn shared_entry_invalid_consumer_lists_are_refused_for_review() {
    let cases: [(&str, &[&str]); 4] = [
        ("attach-empty", &[""]),
        ("attach-duplicate", &["muse-code", "muse-code"]),
        ("disconnect-empty", &["claude-code", ""]),
        ("disconnect-duplicate", &["claude-code", "claude-code"]),
    ];
    for (case, consumers) in cases {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        AdapterFixture::ClaudeCode.write_no_secret_config(&project);
        let store = kalari_core::InMemorySecretStore::default();
        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        result.unwrap_or_else(|err| panic!("{case}: initial connect failed: {err}\n{output}"));
        set_consumers(&state, Some(consumers));

        let target = project.path().join(".mcp.json");
        let target_before = std::fs::read(&target).unwrap();
        let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
        let backup_before = read_backup(&state);

        let (result, output) = if case.starts_with("attach") {
            run_connect_with_store(&project, &state, "claude-code", true, "", &store)
        } else {
            run_disconnect_with(&project, &state, "claude-code", &store, "n\n")
        };
        let error = result.expect_err("invalid consumer list must be refused for review");
        assert!(
            error.contains("invalid consumer list"),
            "{case}: {error}\n{output}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
        assert_eq!(read_backup(&state), backup_before);
    }
}

#[test]
fn shared_entry_unknown_ownership_is_refused_before_changes() {
    for variant in ["missing-managed-key", "missing-managed-entry"] {
        for action in ["disconnect", "attach"] {
            let project = TempDir::new().unwrap();
            let state = state_dir(&project);
            std::fs::create_dir_all(&state).unwrap();
            AdapterFixture::ClaudeCode.write_no_secret_config(&project);
            let store = kalari_core::InMemorySecretStore::default();
            let (result, output) =
                run_connect_with_store(&project, &state, "claude-code", true, "", &store);
            result.unwrap_or_else(|err| {
                panic!("{variant}/{action}: initial connect failed: {err}\n{output}")
            });

            let mut sidecar = read_sidecar(&state);
            match variant {
                "missing-managed-key" => {
                    sidecar["entries"][0]["managed_keys"] = json!([]);
                }
                "missing-managed-entry" => {
                    sidecar["entries"][0]["managed_entries"] = json!({});
                }
                _ => unreachable!(),
            }
            if action == "attach" {
                sidecar["entries"][0]["consumers"] = json!(["muse-code"]);
            }
            write_sidecar_json(&state, &sidecar);

            let target = project.path().join(".mcp.json");
            let target_before = std::fs::read(&target).unwrap();
            let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
            let backup_before = read_backup(&state);

            let (result, output) = if action == "attach" {
                run_connect_with_store(&project, &state, "claude-code", true, "", &store)
            } else {
                run_disconnect_with(&project, &state, "claude-code", &store, "n\n")
            };
            let error = result.expect_err("record without exact ownership must be refused");
            assert!(
                error.contains("does not own the 'kalari' entry"),
                "{variant}/{action}: {error}\n{output}"
            );
            assert_eq!(std::fs::read(&target).unwrap(), target_before);
            assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
            assert_eq!(read_backup(&state), backup_before);
        }
    }
}

fn project_path_alias(project: &TempDir) -> Option<(PathBuf, Option<TempDir>)> {
    #[cfg(windows)]
    {
        let text = project.path().to_string_lossy().to_ascii_uppercase();
        let alias = PathBuf::from(text);
        (alias != project.path()).then_some((alias, None))
    }
    #[cfg(unix)]
    {
        let holder = TempDir::new().ok()?;
        let alias = holder.path().join("project-alias");
        let linked = std::os::unix::fs::symlink(project.path(), &alias).is_ok();
        linked.then_some((alias, Some(holder)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = project;
        None
    }
}

#[test]
fn shared_entry_attach_rejects_unowned_existing_kalari_route_in_another_state_dir() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let original = AdapterFixture::ClaudeCode.read_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("initial connect failed: {err}\n{output}"));

    let target = project.path().join(".mcp.json");
    let connected = std::fs::read(&target).unwrap();
    let backup_before = read_backup(&state);
    let other_state = project.path().join("other-state");
    std::fs::create_dir_all(&other_state).unwrap();
    let other_store = kalari_core::InMemorySecretStore::default();
    let (result, output) = run_connect_with_store(
        &project,
        &other_state,
        "claude-code",
        true,
        "",
        &other_store,
    );
    let error = result.expect_err("an unowned Kalari route must not be overwritten");
    assert!(
        error.contains("conflict") && error.contains("unrecorded Kalari route"),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), connected);
    assert!(!sidecar_path(&other_state).exists());
    assert_eq!(read_backup(&state), backup_before);

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("restore failed: {err}\n{output}"));
    assert_eq!(AdapterFixture::ClaudeCode.read_config(&project), original);
}

#[test]
fn shared_entry_legacy_record_without_managed_entries_keeps_restore_semantics() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let original = AdapterFixture::ClaudeCode.read_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));

    let backup_path = PathBuf::from(
        read_sidecar(&state)["entries"][0]["backup_path"]
            .as_str()
            .unwrap(),
    );
    let mut sidecar = read_sidecar(&state);
    let record = sidecar["entries"][0].as_object_mut().unwrap();
    record.remove("consumers");
    record.remove("managed_entries");
    write_sidecar_json(&state, &sidecar);

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("legacy restore failed: {err}\n{output}"));
    assert_eq!(AdapterFixture::ClaudeCode.read_config(&project), original);
    assert!(!backup_path.exists());
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn shared_entry_disconnect_matches_project_root_physical_spelling() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let original = AdapterFixture::ClaudeCode.read_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    let backup_path = PathBuf::from(
        read_sidecar(&state)["entries"][0]["backup_path"]
            .as_str()
            .unwrap(),
    );
    let Some((alias, _holder)) = project_path_alias(&project) else {
        return;
    };

    let request = RestoreRequest {
        project_root: &alias,
        state_dir: &state,
        store: &store,
    };
    let mut output = Vec::new();
    let result = run_disconnect(
        "claude-code",
        true,
        &request,
        &mut Cursor::new("n\n"),
        &mut output,
    );
    let output = String::from_utf8(output).unwrap();
    result.unwrap_or_else(|err| panic!("alias disconnect failed: {err}\n{output}"));
    assert_eq!(AdapterFixture::ClaudeCode.read_config(&project), original);
    assert!(!backup_path.exists());
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn shared_entry_after_owner_release_remains_managed_for_inventory_and_audit() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    set_consumers(&state, Some(&["muse-code"]));

    let db = state.join("kalari.db");
    let exe = exe();
    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
        db_path: Some(&db),
        exe: Some(&exe),
    };
    let inventory = inspect_routes(&context, &db).unwrap();
    assert!(inventory.manual_references.is_empty(), "{inventory:?}");
    assert_eq!(inventory.targets.len(), 1, "{inventory:?}");
    assert_eq!(inventory.targets[0].agent, "claude-code");
    assert_eq!(inventory.targets[0].key, "kalari");
    assert_eq!(inventory.targets[0].status, TargetStatus::Ready);

    let report = adapter_for("claude-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    assert!(report.bypasses.is_empty(), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
}

#[test]
fn shared_entry_refuses_duplicate_live_kalari_keys() {
    for action in ["attach", "disconnect"] {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        AdapterFixture::ClaudeCode.write_no_secret_config(&project);
        let store = kalari_core::InMemorySecretStore::default();
        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        result.unwrap_or_else(|err| panic!("{action}: connect failed: {err}\n{output}"));
        let consumers: &[&str] = if action == "attach" {
            &["muse-code"]
        } else {
            &["claude-code", "muse-code"]
        };
        set_consumers(&state, Some(consumers));
        let target = project.path().join(".mcp.json");
        let config = AdapterFixture::ClaudeCode.read_config(&project);
        let entry = config["mcpServers"]["kalari"].clone();
        let duplicate = format!(r#"{{"mcpServers":{{"kalari":{entry},"kalari":{entry}}}}}"#);
        std::fs::write(&target, duplicate).unwrap();
        let target_before = std::fs::read(&target).unwrap();
        let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();
        let backup_before = read_backup(&state);

        let (result, output) = if action == "attach" {
            run_connect_with_store(&project, &state, "claude-code", true, "", &store)
        } else {
            run_disconnect_with(&project, &state, "claude-code", &store, "n\n")
        };
        let error = result.expect_err("duplicate live kalari keys must be refused");
        assert!(
            error.contains("conflict") && error.contains("more than once"),
            "{action}: {error}\n{output}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), target_before);
        assert_eq!(std::fs::read(sidecar_path(&state)).unwrap(), sidecar_before);
        assert_eq!(read_backup(&state), backup_before);
    }
}

#[test]
fn unknown_consumer_without_sidecar_does_not_create_state() {
    let project = TempDir::new().unwrap();
    let state = project.path().join("state");
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) = run_disconnect_with(&project, &state, "future-agent", &store, "n\n");
    let error = result.expect_err("unknown consumer without sidecar must stay unknown");
    assert!(error.contains("unknown agent"), "{error}\n{output}");
    assert!(!state.exists(), "unknown agent must not create state files");
}

#[test]
fn shared_entry_disconnect_prefers_exact_project_root_over_alias_record() {
    for via_alias in [false, true] {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        AdapterFixture::ClaudeCode.write_no_secret_config(&project);
        let original = AdapterFixture::ClaudeCode.read_config(&project);
        let store = kalari_core::InMemorySecretStore::default();
        let (result, output) =
            run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
        let Some((alias, _holder)) = project_path_alias(&project) else {
            return;
        };
        let mut sidecar = read_sidecar(&state);
        let mut clone = sidecar["entries"][0].clone();
        clone["project_root"] = json!(alias.to_str().unwrap());
        clone["target_path"] = json!(alias.join(".mcp.json").to_str().unwrap());
        clone.as_object_mut().unwrap().remove("backup_path");
        sidecar["entries"].as_array_mut().unwrap().push(clone);
        write_sidecar_json(&state, &sidecar);

        let request_root = if via_alias {
            alias.as_path()
        } else {
            project.path()
        };
        let request = RestoreRequest {
            project_root: request_root,
            state_dir: &state,
            store: &store,
        };
        let mut output = Vec::new();
        let result = run_disconnect(
            "claude-code",
            true,
            &request,
            &mut Cursor::new("n\n"),
            &mut output,
        );
        let output = String::from_utf8(output).unwrap();
        result.unwrap_or_else(|err| panic!("via_alias={via_alias}: {err}\n{output}"));
        assert_eq!(AdapterFixture::ClaudeCode.read_config(&project), original);
        let remaining = read_sidecar(&state);
        let entries = remaining["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1, "via_alias={via_alias}: {remaining}");
        let expected_remaining = if via_alias {
            project.path().to_string_lossy().into_owned()
        } else {
            alias.to_string_lossy().into_owned()
        };
        assert_eq!(
            entries[0]["project_root"], expected_remaining,
            "via_alias={via_alias}: wrong record released: {remaining}"
        );
    }
}

#[test]
fn shared_entry_audit_prefers_exact_project_root_over_alias_record() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    let Some((alias, _holder)) = project_path_alias(&project) else {
        return;
    };

    let mut sidecar = read_sidecar(&state);
    let exact_record = sidecar["entries"][0].clone();
    let mut stale_alias = exact_record.clone();
    stale_alias["project_root"] = json!(alias.to_str().unwrap());
    stale_alias["target_path"] = json!(alias.join(".mcp.json").to_str().unwrap());
    stale_alias["managed_entries"]["kalari"]["args"][2] = json!("other-project");
    stale_alias.as_object_mut().unwrap().remove("backup_path");
    sidecar["entries"] = json!([stale_alias, exact_record]);
    write_sidecar_json(&state, &sidecar);

    let db = state.join("kalari.db");
    let exe_path = exe();
    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
        db_path: Some(&db),
        exe: Some(&exe_path),
    };
    let report = adapter_for("claude-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    assert!(report.bypasses.is_empty(), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
}

#[test]
fn shared_entry_audit_matches_aliased_project_root_and_target() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    let Some((alias, _holder)) = project_path_alias(&project) else {
        return;
    };

    let old_kalari = if cfg!(windows) {
        "C:\\old\\kalari.exe"
    } else {
        "/old/kalari.exe"
    };
    let target = project.path().join(".mcp.json");
    let mut config = AdapterFixture::ClaudeCode.read_config(&project);
    config["mcpServers"]["kalari"]["command"] = json!(old_kalari);
    std::fs::write(&target, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let mut sidecar = read_sidecar(&state);
    sidecar["entries"][0]["managed_entries"]["kalari"]["command"] = json!(old_kalari);
    write_sidecar_json(&state, &sidecar);

    let db = state.join("kalari.db");
    let exe_path = exe();
    for root in [project.path(), alias.as_path()] {
        let context = BypassContext {
            project_root: root,
            state_dir: &state,
            home: None,
            opencode_config_dir: None,
            muse_config_dir: None,
            db_path: Some(&db),
            exe: Some(&exe_path),
        };
        let report = adapter_for("claude-code")
            .unwrap()
            .detect_bypasses(&context)
            .unwrap();
        assert!(report.bypasses.is_empty(), "{root:?}: {report:?}");
        assert!(report.errors.is_empty(), "{root:?}: {report:?}");
    }
}

/// Issue #47 AC3: Muse attaches to the route Claude Code owns without
/// rewriting the target or its backup, and disconnecting Muse leaves the
/// shared entry usable until Claude Code releases it last.
#[test]
fn muse_connect_attaches_to_claude_owned_entry_and_disconnect_retains_it() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let original = AdapterFixture::ClaudeCode.read_config(&project);
    let store = kalari_core::InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("claude connect failed: {err}\n{output}"));
    let target = project.path().join(".mcp.json");
    let connected = std::fs::read(&target).unwrap();
    let backup_before = read_backup(&state);

    let (result, output) = run_connect_with_store(&project, &state, "muse-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("muse attach failed: {err}\n{output}"));
    assert!(
        output.contains("Attaching muse-code to shared target"),
        "{output}"
    );
    assert_eq!(
        std::fs::read(&target).unwrap(),
        connected,
        "muse attach rewrote the shared target"
    );
    assert_eq!(
        read_backup(&state),
        backup_before,
        "muse attach rewrote the backup"
    );
    let sidecar = read_sidecar(&state);
    assert_eq!(
        sidecar["entries"][0]["consumers"],
        json!(["claude-code", "muse-code"]),
        "{sidecar}"
    );

    let (result, output) = run_disconnect_with(&project, &state, "muse-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("muse disconnect failed: {err}\n{output}"));
    assert!(
        output.contains("shared") && output.contains("may still see"),
        "{output}"
    );
    assert_eq!(
        std::fs::read(&target).unwrap(),
        connected,
        "disconnecting muse removed the entry claude-code still owns"
    );
    assert_eq!(
        read_sidecar(&state)["entries"][0]["consumers"],
        json!(["claude-code"])
    );

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("claude disconnect failed: {err}\n{output}"));
    assert_eq!(
        AdapterFixture::ClaudeCode.read_config(&project),
        original,
        "final release did not restore the original config"
    );
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty(),
        "final release did not clear the record"
    );
}

/// Issue #47 AC2: an incompatible user-owned `kalari` entry is reported as a
/// conflict; connecting Muse never falls back to writing user settings.
#[test]
fn muse_connect_conflicts_with_incompatible_entry_without_global_fallback() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let target = project.path().join(".mcp.json");
    let foreign = json!({
        "mcpServers": {
            "kalari": {
                "type": "stdio",
                "command": "someone-elses-kalari",
                "args": ["serve", "--project", "/elsewhere", "--db", "/elsewhere/kalari.db"]
            },
            "demo": { "type": "stdio", "command": "demo-server" }
        }
    });
    std::fs::write(&target, serde_json::to_string_pretty(&foreign).unwrap()).unwrap();
    let before = std::fs::read(&target).unwrap();
    // A would-be Muse user-settings dir, created before connecting so the
    // no-global-fallback assertion below observes a real path.
    let muse_config = TempDir::new().unwrap();

    let store = kalari_core::InMemorySecretStore::default();
    let (result, output) = run_connect_with_store(&project, &state, "muse-code", true, "", &store);
    let error = result.expect_err("incompatible entry must be refused");
    assert!(error.contains("kalari"), "{error}\n{output}");
    assert_eq!(
        std::fs::read(&target).unwrap(),
        before,
        "conflict rewrote .mcp.json"
    );
    // No global fallback: no `settings.json` may appear anywhere in the
    // project tree, and no ownership record may be created.
    fn contains_settings_file(dir: &std::path::Path) -> bool {
        std::fs::read_dir(dir).is_ok_and(|entries| {
            entries.flatten().any(|entry| {
                let path = entry.path();
                path.file_name().is_some_and(|name| name == "settings.json")
                    || (path.is_dir() && contains_settings_file(&path))
            })
        })
    }
    assert!(
        !contains_settings_file(project.path()),
        "connect fell back to muse user settings"
    );
    // Drive the real CLI with XDG_CONFIG_HOME pointed at the
    // would-be Muse config dir; a global fallback would create
    // `<dir>/muse/settings.json` there. Connect must conflict instead.
    let cli_db = state.join("kalari.db");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_kalari"))
        .args([
            "connect",
            "muse-code",
            "--project",
            project.path().to_str().unwrap(),
            "--db",
            cli_db.to_str().unwrap(),
            "--yes",
        ])
        .env("XDG_CONFIG_HOME", muse_config.path())
        .env("HOME", muse_config.path())
        .env("USERPROFILE", muse_config.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("conflict"),
        "CLI connect must fail with the entry conflict, got status {:?}: {stderr}",
        output.status
    );
    assert!(
        !muse_config
            .path()
            .join("muse")
            .join("settings.json")
            .exists(),
        "connect fell back to muse user settings"
    );
    assert!(
        !contains_settings_file(muse_config.path()),
        "connect wrote a settings.json under the muse config dir"
    );
    assert!(
        !sidecar_path(&state).exists(),
        "conflict wrote a sidecar record"
    );
}
