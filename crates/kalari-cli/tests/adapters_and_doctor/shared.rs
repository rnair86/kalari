//! Shared MCP entry ownership tests (Issue #46: AC1, AC2, AC3).

use crate::support::*;
use serde_json::{Value, json};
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
    for kind in ["executable", "shape", "database"] {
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
    for kind in ["executable", "shape", "database"] {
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

    let (result, output) = run_disconnect_with(&project, &state, "muse-code", &store, "n\n");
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
