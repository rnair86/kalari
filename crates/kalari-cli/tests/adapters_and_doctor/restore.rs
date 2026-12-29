//! Disconnect/restore, hand-edit, JSONC, and linked-path tests.

use crate::support::*;
use kalari_core::InMemorySecretStore;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tempfile::TempDir;

#[test]
fn disconnect_restore_untouched_restores_scrubbed_backup_and_clears_sidecar() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();

    let sidecar = read_sidecar(&state);
    let backup_path = PathBuf::from(sidecar["entries"][0]["backup_path"].as_str().unwrap());
    assert!(backup_path.is_file());

    let store = store_with(&[
        ("demo/API_KEY", CANARY_ENV),
        ("demo/TOKEN", &format!("--token={CANARY_ARG}")),
    ]);
    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    assert!(
        output.contains("PLAINTEXT") || output.contains("plaintext"),
        "{output}"
    );
    assert!(output.contains("keychain:demo/API_KEY"), "{output}");
    assert_no_canary(&output, "disconnect output");
    assert!(
        !backup_path.exists(),
        "backup should be removed after restore"
    );

    let restored: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    assert_eq!(restored["otherSetting"], true);
    assert!(restored["mcpServers"].get("kalari").is_none());
    assert_eq!(restored["mcpServers"]["demo"]["env"]["MODE"], "fast");
    assert_eq!(restored["mcpServers"]["demo"]["env"]["API_KEY"], "");
    assert_no_canary(&restored.to_string(), "restored config");
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn disconnect_restore_opt_in_refill_puts_keychain_secrets_back_as_plaintext() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();

    let store = store_with(&[
        ("demo/API_KEY", CANARY_ENV),
        ("demo/TOKEN", &format!("--token={CANARY_ARG}")),
    ]);
    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    assert_no_canary(&output, "disconnect output");

    let restored: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    assert_eq!(restored["mcpServers"]["demo"]["env"]["API_KEY"], CANARY_ENV);
    assert_eq!(
        restored["mcpServers"]["demo"]["args"],
        json!([format!("--token={CANARY_ARG}")])
    );
}

#[test]
fn disconnect_restore_after_hand_edit_preserves_user_changes_and_restores_originals() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let original = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "env": { "API_KEY": CANARY_ENV, "MODE": "fast" }
            },
            "other": { "command": "other-server", "args": ["--serve"] }
        }
    });
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string_pretty(&original).unwrap(),
    )
    .unwrap();
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();

    let mut edited: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    edited["mcpServers"]["manual"] = json!({ "type": "stdio", "command": "manual-server" });
    edited["userEdit"] = json!({ "keep": true });
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string_pretty(&edited).unwrap(),
    )
    .unwrap();

    let store = store_with(&[("demo/API_KEY", CANARY_ENV)]);
    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));

    let restored: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    assert_eq!(restored["userEdit"]["keep"], true);
    assert!(restored["mcpServers"].get("kalari").is_none());
    assert_eq!(restored["mcpServers"]["manual"]["command"], "manual-server");
    assert_eq!(restored["mcpServers"]["demo"]["env"]["API_KEY"], CANARY_ENV);
    assert_eq!(restored["mcpServers"]["demo"]["env"]["MODE"], "fast");
    assert_eq!(restored["mcpServers"]["other"]["args"], json!(["--serve"]));
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn hand_edited_restore_declined_refill_keeps_user_edits_without_plaintext_secrets() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();

    let mut edited: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    edited["mcpServers"]["manual"] = json!({ "command": "manual-server" });
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string_pretty(&edited).unwrap(),
    )
    .unwrap();

    let store = store_with(&[("demo/API_KEY", CANARY_ENV)]);
    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));

    let restored_text = std::fs::read_to_string(project.path().join(".mcp.json")).unwrap();
    assert_no_canary(&restored_text, "restored config");
    let restored: Value = serde_json::from_str(&restored_text).unwrap();
    assert_eq!(restored["mcpServers"]["manual"]["command"], "manual-server");
    assert!(restored["mcpServers"].get("kalari").is_none());
    assert_eq!(restored["mcpServers"]["demo"]["env"]["API_KEY"], "");
}

#[test]
fn opencode_jsonc_comments_survive_connect_and_hand_edited_restore() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(project.path().join(".opencode")).unwrap();
    let original = r#"{
  // top level comment
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "demo": {
        "type": "local",
        "command": ["demo-server", "--api-key", "CANARY_OPENCODE"],
        "environment": { "API_KEY": "CANARY_OPENCODE" },
      },
    },
  },
}
"#;
    let path = project.path().join(".opencode").join("opencode.jsonc");
    std::fs::write(&path, original).unwrap();

    let (result, output) = run_connect_with(&project, &state, "opencode", true, "");
    result.unwrap_or_else(|err| panic!("connect opencode failed: {err}\n{output}"));
    let connected = std::fs::read_to_string(&path).unwrap();
    assert!(connected.contains("// top level comment"), "{connected}");
    assert!(!connected.contains("CANARY_OPENCODE"), "{connected}");
    assert!(connected.contains("\"kalari\""), "{connected}");

    // Hand-edit the JSONC config after connect.
    let edited = connected.replace(
        "\"servers\": {",
        "\"servers\": {\n      // added by user\n      \"manual\": { \"type\": \"local\", \"command\": [\"manual-server\"] },",
    );
    std::fs::write(&path, edited).unwrap();

    let store = InMemorySecretStore::default();
    let (result, output) = run_disconnect_with(&project, &state, "opencode", &store, "n\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored = std::fs::read_to_string(&path).unwrap();
    assert!(restored.contains("// added by user"), "{restored}");
    assert!(!restored.contains("CANARY_OPENCODE"), "{restored}");
    assert!(!restored.contains("\"kalari\""), "{restored}");
    assert!(restored.contains("\"manual\""), "{restored}");
    assert!(restored.contains("\"demo\""), "{restored}");
}

#[test]
fn cli_connect_and_disconnect_restore_round_trip() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    let db_path = state.join("kalari.db");
    std::fs::create_dir_all(&state).unwrap();
    let config_path = project.path().join(".mcp.json");
    // No plaintext secrets here: the CLI uses the OS keychain, which headless CI may lock.
    std::fs::write(
        &config_path,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "demo": {
                    "type": "stdio",
                    "command": "demo-server",
                    "env": { "MODE": "fast" }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("connect")
        .arg("claude-code")
        .arg("--yes")
        .arg("--project")
        .arg(project.path())
        .arg("--db")
        .arg(&db_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "connect failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_no_canary(&stdout, "CLI connect stdout");
    let connected = std::fs::read_to_string(&config_path).unwrap();
    assert_no_canary(&connected, "connected config");
    assert!(connected.contains("\"kalari\""), "{connected}");

    let output = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("disconnect")
        .arg("claude-code")
        .arg("--restore")
        .arg("--project")
        .arg(project.path())
        .arg("--db")
        .arg(&db_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "disconnect failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let restored = std::fs::read_to_string(&config_path).unwrap();
    assert!(!restored.contains("\"kalari\""), "{restored}");
    assert!(restored.contains("\"demo\""), "{restored}");
    let sidecar: Value =
        serde_json::from_str(&std::fs::read_to_string(sidecar_path(&state)).unwrap()).unwrap();
    assert!(sidecar["entries"].as_array().unwrap().is_empty());
}

#[test]
fn hand_edited_restore_recreates_removed_server_section_with_originals() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let store = InMemorySecretStore::default();
    let (result, _) = run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap();

    let path = project.path().join(".mcp.json");
    std::fs::write(&path, r#"{"userEdit": true}"#).unwrap();
    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored["userEdit"], true);
    assert_eq!(restored["mcpServers"]["demo"]["env"]["API_KEY"], CANARY_ENV);
    assert_eq!(restored["mcpServers"]["demo"]["env"]["MODE"], "fast");
}

#[test]
fn hand_edited_restore_preserves_a_user_replaced_original_named_server_without_duplicates() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let original = json!({
        "mcpServers": {
            "demo": { "type": "stdio", "command": "demo-server", "env": { "API_KEY": CANARY_ENV } },
            "other": { "type": "stdio", "command": "other-server" }
        }
    });
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string_pretty(&original).unwrap(),
    )
    .unwrap();
    let store = InMemorySecretStore::default();
    let (result, _) = run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap();

    let path = project.path().join(".mcp.json");
    let mut edited: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    edited["mcpServers"]["demo"] = json!({
        "type": "stdio",
        "command": "user-demo",
        "env": { "CUSTOM": "kept" }
    });
    std::fs::write(&path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored_text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        restored_text.matches("\"demo\"").count(),
        1,
        "{restored_text}"
    );
    let restored: Value = serde_json::from_str(&restored_text).unwrap();
    assert_eq!(restored["mcpServers"]["demo"]["command"], "user-demo");
    assert_eq!(restored["mcpServers"]["demo"]["env"]["CUSTOM"], "kept");
    assert_eq!(restored["mcpServers"]["other"]["command"], "other-server");
}

#[test]
fn restore_rejects_tampered_sidecar_paths_before_touching_files() {
    for tamper in ["target", "backup"] {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        write_claude_config(&project);
        let store = InMemorySecretStore::default();
        let (result, _) = run_connect_with_store(&project, &state, "claude-code", true, "", &store);
        result.unwrap();

        let victim = project.path().join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        let mut sidecar: Value = read_sidecar(&state);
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
        let original_config = std::fs::read_to_string(project.path().join(".mcp.json")).unwrap();

        let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "n\n");
        let error = result.unwrap_err();
        assert!(error.contains("refusing to restore"), "{error}\n{output}");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(
            std::fs::read_to_string(project.path().join(".mcp.json")).unwrap(),
            original_config
        );
        assert_eq!(read_sidecar(&state)["entries"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn restore_preserves_a_user_replaced_managed_kalari_entry_and_reports_conflict() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();

    let path = project.path().join(".mcp.json");
    let mut edited: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    edited["mcpServers"]["kalari"] = json!({
        "type": "stdio",
        "command": "replaced-kalari",
        "args": ["--custom"]
    });
    std::fs::write(&path, serde_json::to_string_pretty(&edited).unwrap()).unwrap();

    let (result, output) = run_disconnect_with(
        &project,
        &state,
        "claude-code",
        &InMemorySecretStore::default(),
        "n\n",
    );
    let output = match result {
        Ok(()) => output,
        Err(err) => panic!("disconnect failed: {err}\n{output}"),
    };
    assert!(
        output.contains("preserved modified managed entry 'kalari'"),
        "{output}"
    );
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        restored["mcpServers"]["kalari"]["command"],
        "replaced-kalari"
    );
    assert_eq!(restored["mcpServers"]["demo"]["command"], "demo-server");
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn restore_uses_recorded_opencode_target_when_higher_priority_config_appears() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_opencode_config(&project);
    let original: Value = serde_json::from_str(
        &std::fs::read_to_string(project.path().join("opencode.json")).unwrap(),
    )
    .unwrap();
    let store = InMemorySecretStore::default();
    let (result, output) = run_connect_with_store(&project, &state, "opencode", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect opencode failed: {err}\n{output}"));

    std::fs::create_dir_all(project.path().join(".opencode")).unwrap();
    let higher_priority = project.path().join(".opencode").join("opencode.jsonc");
    let higher_priority_text =
        "{\n  // unrelated setting added after connect\n  \"theme\": \"light\"\n}\n";
    std::fs::write(&higher_priority, higher_priority_text).unwrap();

    let (result, output) = run_disconnect_with(&project, &state, "opencode", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect opencode failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(
        &std::fs::read_to_string(project.path().join("opencode.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(restored, original);
    assert!(restored["mcp"]["servers"].get("kalari").is_none());
    assert_eq!(
        std::fs::read_to_string(&higher_priority).unwrap(),
        higher_priority_text
    );
    assert!(
        read_sidecar(&state)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn restore_and_connect_refuse_linked_opencode_directories() {
    // Restore must not follow a linked parent directory.
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(project.path().join(".opencode")).unwrap();
    let config = json!({
        "mcp": {
            "servers": {
                "demo": { "type": "local", "command": ["demo-server"] }
            }
        }
    });
    std::fs::write(
        project.path().join(".opencode").join("opencode.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    let store = InMemorySecretStore::default();
    let (result, output) = run_connect_with_store(&project, &state, "opencode", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));

    let outside = TempDir::new().unwrap();
    let outside_config = outside.path().join("opencode.json");
    let outside_text = serde_json::to_string_pretty(&json!({
        "mcp": { "servers": { "outside-sentinel": { "type": "local", "command": ["victim"] } } }
    }))
    .unwrap();
    std::fs::write(&outside_config, &outside_text).unwrap();

    let link = project.path().join(".opencode");
    std::fs::remove_dir_all(&link).unwrap();
    if !create_dir_symlink(outside.path(), &link) {
        return;
    }

    let (result, output) = run_disconnect_with(&project, &state, "opencode", &store, "n\n");
    let error = result.unwrap_err();
    assert!(
        error.contains("symlink") || error.contains("refusing"),
        "{error}\n{output}"
    );
    assert_eq!(
        std::fs::read_to_string(&outside_config).unwrap(),
        outside_text
    );
    assert_eq!(read_sidecar(&state)["entries"].as_array().unwrap().len(), 1);
    remove_dir_symlink(&link);
    eprintln!(
        "VERIFIED: linked .opencode directory refused by restore before target or sidecar changed"
    );

    // Connect must not follow a linked parent directory either.
    let linked_project = TempDir::new().unwrap();
    let linked_state = state_dir(&linked_project);
    std::fs::create_dir_all(&linked_state).unwrap();
    let linked_outside = TempDir::new().unwrap();
    let linked_outside_config = linked_outside.path().join("opencode.json");
    let linked_outside_text = serde_json::to_string_pretty(&json!({
        "mcp": { "servers": { "outside-sentinel": { "type": "local", "command": ["victim"] } } }
    }))
    .unwrap();
    std::fs::write(&linked_outside_config, &linked_outside_text).unwrap();
    let linked_dir = linked_project.path().join(".opencode");
    if !create_dir_symlink(linked_outside.path(), &linked_dir) {
        return;
    }
    let (result, output) =
        run_connect_with_store(&linked_project, &linked_state, "opencode", true, "", &store);
    let error = result.unwrap_err();
    assert!(
        error.contains("symlink") || error.contains("refusing"),
        "{error}\n{output}"
    );
    assert_eq!(
        std::fs::read_to_string(&linked_outside_config).unwrap(),
        linked_outside_text
    );
    assert!(!sidecar_path(&linked_state).exists());
    remove_dir_symlink(&linked_dir);
    eprintln!("VERIFIED: linked .opencode directory refused by connect before target changed");
}

#[test]
fn restore_refuses_linked_backup_parents_and_files() {
    // Linked `backups` directory must not redirect restore reads.
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let config = json!({
        "mcpServers": {
            "demo": { "type": "stdio", "command": "demo-server" }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let (result, output) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    let mut hand_edited: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    hand_edited["userEdit"] = json!({ "keep": true });
    let hand_edited_text = serde_json::to_string_pretty(&hand_edited).unwrap();
    std::fs::write(&path, &hand_edited_text).unwrap();
    let backup_path = PathBuf::from(
        read_sidecar(&state)["entries"][0]["backup_path"]
            .as_str()
            .unwrap(),
    );
    let backup_name = backup_path.file_name().unwrap().to_os_string();
    let backups_dir = state.join("backups");
    let outside = TempDir::new().unwrap();
    let outside_backup = outside.path().join(&backup_name);
    let sentinel = serde_json::to_string_pretty(&json!({ "outsideSentinel": true })).unwrap();
    std::fs::write(&outside_backup, &sentinel).unwrap();
    std::fs::remove_dir_all(&backups_dir).unwrap();
    if !create_dir_symlink(outside.path(), &backups_dir) {
        return;
    }
    let (result, output) = run_disconnect_with(
        &project,
        &state,
        "claude-code",
        &InMemorySecretStore::default(),
        "n\n",
    );
    let error = result.unwrap_err();
    assert!(
        error.contains("symlink") || error.contains("refusing"),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read_to_string(&outside_backup).unwrap(), sentinel);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), hand_edited_text);
    assert_eq!(read_sidecar(&state)["entries"].as_array().unwrap().len(), 1);
    remove_dir_symlink(&backups_dir);
    eprintln!(
        "VERIFIED: linked backups directory refused before hand-edited target or sidecar changed"
    );

    // A linked backup file itself must also be refused before touching the target.
    let project2 = TempDir::new().unwrap();
    let state2 = state_dir(&project2);
    std::fs::create_dir_all(&state2).unwrap();
    let config_path2 = project2.path().join(".mcp.json");
    std::fs::write(
        &config_path2,
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    let (result, output) = run_connect_with(&project2, &state2, "claude-code", true, "");
    result.unwrap_or_else(|err| panic!("connect2 failed: {err}\n{output}"));
    let mut hand_edited2: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path2).unwrap()).unwrap();
    hand_edited2["userEdit"] = json!({ "keep": true });
    let hand_edited_text2 = serde_json::to_string_pretty(&hand_edited2).unwrap();
    std::fs::write(&config_path2, &hand_edited_text2).unwrap();
    let backup_path2 = PathBuf::from(
        read_sidecar(&state2)["entries"][0]["backup_path"]
            .as_str()
            .unwrap(),
    );
    let outside_file = TempDir::new().unwrap();
    let sentinel_file = outside_file.path().join("sentinel.json");
    std::fs::write(&sentinel_file, &sentinel).unwrap();
    std::fs::remove_file(&backup_path2).unwrap();
    if !create_file_symlink(&sentinel_file, &backup_path2) {
        return;
    }
    let (result, output) = run_disconnect_with(
        &project2,
        &state2,
        "claude-code",
        &InMemorySecretStore::default(),
        "n\n",
    );
    let error = result.unwrap_err();
    assert!(
        error.contains("symlink") || error.contains("refusing"),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read_to_string(&sentinel_file).unwrap(), sentinel);
    assert_eq!(
        std::fs::read_to_string(&config_path2).unwrap(),
        hand_edited_text2
    );
    assert_eq!(
        read_sidecar(&state2)["entries"].as_array().unwrap().len(),
        1
    );
    remove_file_symlink(&backup_path2);
    eprintln!("VERIFIED: linked backup file refused before hand-edited target or sidecar changed");
}
