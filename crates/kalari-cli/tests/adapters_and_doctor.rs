use kalari_cli::adapters::{
    BypassContext, BypassScope, ConnectRequest, RestoreRequest, adapter_for, sidecar_path,
};
use kalari_cli::cmd_connect::{run_connect, run_disconnect};
use kalari_cli::cmd_doctor::{DoctorRequest, run_doctor};
use kalari_core::{InMemorySecretStore, KalariError, LockedSecretStore, SecretRef, SecretStore};
use serde_json::{Value, json};
use std::io::{BufRead, Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use tempfile::TempDir;

const CANARY_ENV: &str = "canary-env-secret-9f2c1d";
const CANARY_ARG: &str = "canary-arg-secret-7a4b3e";

fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kalari"))
}

fn state_dir(project: &TempDir) -> PathBuf {
    project.path().join("state")
}

fn run_connect_with(
    project: &TempDir,
    state: &Path,
    agent: &str,
    assume_yes: bool,
    input: &str,
) -> (Result<(), String>, String) {
    let store = InMemorySecretStore::default();
    run_connect_with_store(project, state, agent, assume_yes, input, &store)
}

fn run_connect_with_store(
    project: &TempDir,
    state: &Path,
    agent: &str,
    assume_yes: bool,
    input: &str,
    store: &dyn SecretStore,
) -> (Result<(), String>, String) {
    let db = state.join("kalari.db");
    let exe = exe();
    let request = ConnectRequest {
        project_root: project.path(),
        state_dir: state,
        db_path: &db,
        exe: &exe,
        store,
        assume_yes,
    };
    let mut output = Vec::new();
    let result = run_connect(agent, &request, &mut Cursor::new(input), &mut output);
    (result, String::from_utf8(output).unwrap())
}

fn write_claude_config(project: &TempDir) {
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "args": [format!("--token={CANARY_ARG}")],
                "env": { "API_KEY": CANARY_ENV, "MODE": "fast" }
            }
        },
        "otherSetting": true
    });
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
}

fn write_opencode_config(project: &TempDir) {
    let config = json!({
        "$schema": "https://opencode.ai/config.json",
        "mcp": {
            "servers": {
                "demo": {
                    "type": "local",
                    "command": ["demo-server", "--api-key", CANARY_ARG],
                    "environment": { "API_KEY": CANARY_ENV, "MODE": "fast" }
                }
            }
        },
        "theme": "dark"
    });
    std::fs::write(
        project.path().join("opencode.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
}

fn assert_no_canary(text: &str, what: &str) {
    assert!(
        !text.contains(CANARY_ENV),
        "canary env leaked in {what}: {text}"
    );
    assert!(
        !text.contains(CANARY_ARG),
        "canary arg leaked in {what}: {text}"
    );
}

fn assert_points_to_kalari_claude(entry: &Value, project_root: &Path) {
    assert_eq!(entry["type"], "stdio");
    let command = entry["command"].as_str().unwrap();
    assert!(
        command.to_ascii_lowercase().contains("kalari"),
        "command was {command}"
    );
    let args: Vec<&str> = entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(args.contains(&"serve"), "{args:?}");
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--project", project_root.to_str().unwrap()]),
        "{args:?}"
    );
}

fn assert_points_to_kalari_opencode(entry: &Value, project_root: &Path) {
    assert_eq!(entry["type"], "local");
    let command: Vec<&str> = entry["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(
        command[0].to_ascii_lowercase().contains("kalari"),
        "{command:?}"
    );
    assert!(command.contains(&"serve"), "{command:?}");
    assert!(
        command
            .windows(2)
            .any(|pair| pair == ["--project", project_root.to_str().unwrap()]),
        "{command:?}"
    );
}

#[test]
fn connect_writes_scrubbed_backup_and_sidecar_and_routes_both_agents_to_kalari() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    write_opencode_config(&project);

    let (result, output) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap_or_else(|err| panic!("connect claude-code failed: {err}\n{output}"));
    assert_no_canary(&output, "claude-code connect output");

    let claude: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    assert_eq!(claude["otherSetting"], true);
    let servers = claude["mcpServers"].as_object().unwrap();
    assert_eq!(servers.len(), 1, "{claude:?}");
    assert_points_to_kalari_claude(&servers["kalari"], project.path());

    let (result, output) = run_connect_with(&project, &state, "opencode", true, "");
    result.unwrap_or_else(|err| panic!("connect opencode failed: {err}\n{output}"));
    assert_no_canary(&output, "opencode connect output");

    let opencode: Value = serde_json::from_str(
        &std::fs::read_to_string(project.path().join("opencode.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(opencode["theme"], "dark");
    let servers = opencode["mcp"]["servers"].as_object().unwrap();
    assert_eq!(servers.len(), 1, "{opencode:?}");
    assert_points_to_kalari_opencode(&servers["kalari"], project.path());

    // Sidecar records both connections with synced hashes and scrubbed originals.
    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    assert_no_canary(&sidecar_text, "managed-configs.json");
    let sidecar: Value = serde_json::from_str(&sidecar_text).unwrap();
    let entries = sidecar["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    for (agent, target) in [
        ("claude-code", project.path().join(".mcp.json")),
        ("opencode", project.path().join("opencode.json")),
    ] {
        let record = entries
            .iter()
            .find(|entry| entry["agent"] == agent)
            .unwrap_or_else(|| panic!("missing sidecar entry for {agent}"));
        assert_eq!(record["project_root"], project.path().to_str().unwrap());
        assert_eq!(record["target_path"], target.to_str().unwrap());
        assert_eq!(record["managed_keys"], json!(["kalari"]));
        assert_eq!(record["synced_sha256"], sidecar_sha(&target));
        assert!(record["scrubbed_originals"].get("demo").is_some());
        let backup_path = PathBuf::from(record["backup_path"].as_str().unwrap());
        let backup_text = std::fs::read_to_string(&backup_path).unwrap();
        assert_no_canary(&backup_text, "backup file");
        let backup: Value = serde_json::from_str(&backup_text).unwrap();
        assert!(
            backup["mcpServers"].get("demo").is_some() || backup["mcp"].get("servers").is_some()
        );
    }
}

fn sidecar_sha(path: &Path) -> String {
    kalari_core::sha256_hex(&std::fs::read(path).unwrap())
}

fn run_disconnect_with(
    project: &TempDir,
    state: &Path,
    agent: &str,
    store: &dyn SecretStore,
    input: &str,
) -> (Result<(), String>, String) {
    let request = RestoreRequest {
        project_root: project.path(),
        state_dir: state,
        store,
    };
    let mut output = Vec::new();
    let result = run_disconnect(agent, true, &request, &mut Cursor::new(input), &mut output);
    (result, String::from_utf8(output).unwrap())
}

fn store_with(pairs: &[(&str, &str)]) -> InMemorySecretStore {
    let store = InMemorySecretStore::default();
    for (account, value) in pairs {
        let reference = SecretRef::parse(&format!("keychain:{account}"))
            .unwrap()
            .unwrap();
        store.set(&reference, value).unwrap();
    }
    store
}

fn read_sidecar(state: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(sidecar_path(state)).unwrap()).unwrap()
}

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
fn connect_refuses_remote_servers_and_declined_preview_without_touching_files() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let original = r#"{
  "mcpServers": {
    "remote": { "type": "http", "url": "https://example.test/mcp" }
  }
}
"#;
    std::fs::write(project.path().join(".mcp.json"), original).unwrap();

    let (result, output) = run_connect_with(&project, &state, "claude-code", true, "");
    let error = result.unwrap_err();
    assert!(
        error.contains("remote") || error.contains("local stdio"),
        "{error}\n{output}"
    );
    assert_eq!(
        std::fs::read_to_string(project.path().join(".mcp.json")).unwrap(),
        original
    );
    assert!(!sidecar_path(&state).exists());
}

#[test]
fn connect_preview_requires_confirmation_and_is_idempotent_only_after_disconnect() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);

    let (result, output) = run_connect_with(&project, &state, "claude-code", false, "n\n");
    assert!(result.is_err());
    assert!(output.contains("- demo"), "{output}");
    assert_no_canary(&output, "preview output");
    assert!(
        std::fs::read_to_string(project.path().join(".mcp.json"))
            .unwrap()
            .contains("\"demo\"")
    );

    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    assert!(result.unwrap_err().contains("already connected"));
}

fn bypass_context<'a>(
    project: &'a TempDir,
    state: &'a Path,
    home: Option<&'a Path>,
) -> BypassContext<'a> {
    BypassContext {
        project_root: project.path(),
        state_dir: state,
        home,
        opencode_config_dir: None,
        db_path: None,
        exe: None,
    }
}

#[test]
fn bypass_detection_flags_direct_project_entries_without_modifying_the_file() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();

    let adapter = adapter_for("claude-code").unwrap();
    let context = bypass_context(&project, &state, None);
    assert!(
        adapter
            .detect_bypasses(&context)
            .unwrap()
            .bypasses
            .is_empty()
    );

    let path = project.path().join(".mcp.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["mcpServers"]["apm-added"] =
        json!({ "type": "stdio", "command": "apm-server", "args": ["serve"] });
    let edited_text = serde_json::to_string_pretty(&config).unwrap();
    std::fs::write(&path, &edited_text).unwrap();

    let bypasses = adapter.detect_bypasses(&context).unwrap().bypasses;
    assert_eq!(bypasses.len(), 1, "{bypasses:?}");
    assert_eq!(bypasses[0].agent, "claude-code");
    assert_eq!(bypasses[0].scope, BypassScope::Project);
    assert_eq!(bypasses[0].server_key, "apm-added");
    assert_eq!(bypasses[0].path, path);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited_text);
}

#[test]
fn doctor_reports_keychain_config_and_project_and_global_bypasses_without_editing_files() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();

    let project_config = project.path().join(".mcp.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&project_config).unwrap()).unwrap();
    config["mcpServers"]["apm-added"] = json!({ "command": "apm-server" });
    std::fs::write(
        &project_config,
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    let project_text = std::fs::read_to_string(&project_config).unwrap();

    let home = TempDir::new().unwrap();
    let claude_global = home.path().join(".claude.json");
    std::fs::write(
        &claude_global,
        serde_json::to_string_pretty(&json!({
            "mcpServers": { "global-direct": { "command": "global-server" } }
        }))
        .unwrap(),
    )
    .unwrap();
    let opencode_dir = home.path().join(".config").join("opencode");
    std::fs::create_dir_all(&opencode_dir).unwrap();
    let opencode_global = opencode_dir.join("opencode.json");
    std::fs::write(
        &opencode_global,
        serde_json::to_string_pretty(&json!({
            "mcp": {
                "servers": {
                    "oc-global": { "type": "local", "command": ["oc-server"] }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let opencode_text = std::fs::read_to_string(&opencode_global).unwrap();

    // Invalid config.toml beside the db.
    std::fs::write(
        state.join("config.toml"),
        "version = 1\n[permissions]\ndefault = \"bad\"\n",
    )
    .unwrap();
    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: Some(home.path()),
        opencode_config_dir: Some(&opencode_dir),
    };
    let mut output = Vec::new();
    let report = run_doctor(&request, &LockedSecretStore, &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(!report.healthy);
    assert!(text.contains("Keychain"), "{text}");
    assert!(text.contains("config.toml"), "{text}");
    assert!(text.contains("apm-added"), "{text}");
    assert!(text.contains("global-direct"), "{text}");
    assert!(text.contains("oc-global"), "{text}");
    assert!(text.contains("bypassing direct MCP server"), "{text}");
    assert_eq!(
        std::fs::read_to_string(&project_config).unwrap(),
        project_text
    );
    assert_eq!(
        std::fs::read_to_string(&opencode_global).unwrap(),
        opencode_text
    );

    // Healthy check with a working store and no bypasses in a clean project.
    let clean = TempDir::new().unwrap();
    let clean_state = state_dir(&clean);
    std::fs::create_dir_all(&clean_state).unwrap();
    let empty_home = TempDir::new().unwrap();
    let clean_db = clean_state.join("kalari.db");
    let clean_request = DoctorRequest {
        project_root: clean.path(),
        db_path: &clean_db,
        home: Some(empty_home.path()),
        opencode_config_dir: None,
    };
    let store = InMemorySecretStore::default();
    let mut output = Vec::new();
    let report = run_doctor(&clean_request, &store, &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(report.healthy, "{text}");
    assert!(text.contains("Keychain: ok"), "{text}");
    assert!(text.contains("config.toml: ok"), "{text}");
    assert!(text.contains("Bypass check: ok"), "{text}");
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
fn serve_warns_about_bypassing_direct_entry_and_leaves_config_untouched() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();
    let path = project.path().join(".mcp.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["mcpServers"]["apm-added"] = json!({ "command": "apm-server" });
    let edited_text = serde_json::to_string_pretty(&config).unwrap();
    std::fs::write(&path, &edited_text).unwrap();

    let empty_home = TempDir::new().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("serve")
        .arg("--project")
        .arg(project.path())
        .arg("--db")
        .arg(state.join("kalari.db"))
        .env("HOME", empty_home.path())
        .env("USERPROFILE", empty_home.path())
        .env("XDG_CONFIG_HOME", empty_home.path().join(".config"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("apm-added"), "{stderr}");
    assert!(stderr.contains("bypassing"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited_text);
}

fn stored(store: &InMemorySecretStore, account: &str) -> Option<String> {
    let reference = SecretRef::parse(&format!("keychain:{account}"))
        .unwrap()
        .unwrap();
    store.get(&reference).unwrap()
}

#[test]
fn connect_stores_plaintext_secrets_in_keychain_and_restores_with_opt_in_refill() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", false, "n\n", &store);
    assert!(result.is_err());
    assert!(output.contains("Keychain entries"), "{output}");
    assert!(output.contains("keychain:demo/API_KEY"), "{output}");
    assert_eq!(stored(&store, "demo/API_KEY"), None);

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    assert_eq!(stored(&store, "demo/API_KEY").as_deref(), Some(CANARY_ENV));
    assert_eq!(
        stored(&store, "demo/TOKEN").as_deref(),
        Some(format!("--token={CANARY_ARG}").as_str())
    );

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    assert_eq!(restored["mcpServers"]["demo"]["env"]["API_KEY"], CANARY_ENV);
    assert_eq!(
        restored["mcpServers"]["demo"]["args"],
        json!([format!("--token={CANARY_ARG}")])
    );
}

struct NoWriteStore {
    inner: InMemorySecretStore,
}

impl SecretStore for NoWriteStore {
    fn get(&self, reference: &SecretRef) -> kalari_core::Result<Option<String>> {
        self.inner.get(reference)
    }

    fn set(&self, _reference: &SecretRef, _value: &str) -> kalari_core::Result<()> {
        Err(KalariError::Storage(
            "unexpected keychain write for an identical existing secret".to_string(),
        ))
    }

    fn delete(&self, _reference: &SecretRef) -> kalari_core::Result<()> {
        Err(KalariError::Storage(
            "unexpected keychain delete for an identical existing secret".to_string(),
        ))
    }
}

#[test]
fn connect_reuses_identical_existing_keychain_secret_without_rewriting_it() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let inner = store_with(&[
        ("demo/API_KEY", CANARY_ENV),
        ("demo/TOKEN", &format!("--token={CANARY_ARG}")),
    ]);
    let store = NoWriteStore { inner };

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    let sidecar = read_sidecar(&state);
    assert_eq!(sidecar["entries"].as_array().unwrap().len(), 1);
    let connected: Value =
        serde_json::from_str(&std::fs::read_to_string(project.path().join(".mcp.json")).unwrap())
            .unwrap();
    assert!(connected["mcpServers"]["kalari"].is_object());
    let api_ref = SecretRef::parse("keychain:demo/API_KEY").unwrap().unwrap();
    assert_eq!(store.get(&api_ref).unwrap().as_deref(), Some(CANARY_ENV));
}

#[test]
fn connect_refuses_to_overwrite_existing_keychain_secret_before_writing_config() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let config_path = project.path().join(".mcp.json");
    let original = std::fs::read_to_string(&config_path).unwrap();
    let store = store_with(&[("demo/API_KEY", "different-existing-secret")]);

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    let error = result.unwrap_err();
    assert!(error.contains("refusing to overwrite"), "{error}\n{output}");
    assert_eq!(
        stored(&store, "demo/API_KEY").as_deref(),
        Some("different-existing-secret")
    );
    assert_eq!(stored(&store, "demo/TOKEN"), None);
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
    assert!(!sidecar_path(&state).exists());
}

#[test]
fn mixed_literal_secret_with_placeholder_is_scrubbed_not_treated_as_placeholder() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let mixed_env = "real-secret-${SUFFIX}";
    let mixed_url = "postgres://${USER}:realpass@${HOST}/db";
    let mixed_arg = "--token=prefix-${VAR}";
    let mixed_arg2 = "--token=real-secret-${SUFFIX}";
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "args": [mixed_arg, mixed_arg2],
                "env": {
                    "API_KEY": mixed_env,
                    "DATABASE_URL": mixed_url,
                    "FALLBACK_KEY": "${API_KEY:-sk-live-secret}",
                    "DATABASE_URL_QUERY": "postgres://app:${PASS}@host/db?token=sk-live-secret",
                    "MODE": "fast"
                }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    assert!(!output.contains("real-secret"), "{output}");
    assert!(!output.contains("realpass"), "{output}");
    assert!(!output.contains("sk-live-secret"), "{output}");
    let backup = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .map(std::fs::read_to_string)
        .unwrap()
        .unwrap();
    let sidecar = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    for text in [&backup, &sidecar] {
        assert!(!text.contains("real-secret"), "{text}");
        assert!(!text.contains("realpass"), "{text}");
        assert!(!text.contains("sk-live-secret"), "{text}");
    }
    assert_eq!(stored(&store, "demo/API_KEY").as_deref(), Some(mixed_env));
    assert_eq!(
        stored(&store, "demo/DATABASE_URL").as_deref(),
        Some(mixed_url)
    );
    assert_eq!(stored(&store, "demo/TOKEN").as_deref(), Some(mixed_arg));
    assert_eq!(stored(&store, "demo/TOKEN_2").as_deref(), Some(mixed_arg2));
    assert_eq!(
        stored(&store, "demo/FALLBACK_KEY").as_deref(),
        Some("${API_KEY:-sk-live-secret}")
    );
    assert_eq!(
        stored(&store, "demo/DATABASE_URL_QUERY").as_deref(),
        Some("postgres://app:${PASS}@host/db?token=sk-live-secret")
    );

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
}

#[test]
fn connect_fails_closed_when_keychain_is_unavailable_and_leaves_config_unchanged() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let config_path = project.path().join(".mcp.json");
    let original = std::fs::read_to_string(&config_path).unwrap();

    let (result, output) = run_connect_with_store(
        &project,
        &state,
        "claude-code",
        true,
        "",
        &LockedSecretStore,
    );
    let error = result.unwrap_err();
    assert!(
        error.contains("keychain") || error.contains("Keychain"),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
    assert!(!sidecar_path(&state).exists());
    let backups = state.join("backups");
    assert!(
        !backups.exists() || std::fs::read_dir(&backups).unwrap().next().is_none(),
        "no backup should be written when keychain writes fail"
    );
}

#[test]
fn placeholders_are_preserved_in_backups_and_restores_for_both_agents() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let claude = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "args": [
                    "--header=Bearer ${TOKEN}",
                    "--header",
                    "Authorization: Bearer ${TOKEN}",
                    "--token",
                    "prefix-${VAR}",
                    "--config={file:./config.json}",
                    "--data=${DATA:-fallback}",
                    "--token=${API_TOKEN}"
                ],
                "env": {
                    "API_KEY": "${API_KEY}",
                    "CONFIG": "{env:CONFIG}",
                    "SECRET_FILE": "{file:./secret.txt}",
                    "AUTHORIZATION": "Authorization: Bearer ${TOKEN}",
                    "AUTH_HEADER": "Bearer ${TOKEN}",
                    "DATABASE_URL": "postgres://${USER}:${PASS}@host/db",
                    "DATABASE_URL_APP": "postgres://app:${PASS}@host/db",
                    "DATABASE_URL_DIGITS": "postgres://app1:${PASS}@host/db",
                    "REDIS_URL": "redis://:${PASS}@host:6379/0",
                    "LEGACY": "keychain:demo/EXISTING",
                    "MODE": "fast"
                }
            },
            "secret-srv": {
                "type": "stdio",
                "command": "secret-server",
                "env": { "API_KEY": CANARY_ENV }
            }
        }
    });
    let claude_path = project.path().join(".mcp.json");
    std::fs::write(&claude_path, serde_json::to_string_pretty(&claude).unwrap()).unwrap();
    let opencode = json!({
        "mcp": {
            "servers": {
                "demo": {
                    "type": "local",
                    "command": [
                        "demo-server",
                        "--api-key",
                        "{env:MCP_API_KEY}",
                        "--config={file:./config.json}",
                        "--data=${DATA:-fallback}"
                    ],
                    "environment": {
                        "API_KEY": "${API_KEY}",
                        "URL": "{env:API_URL}",
                        "TOKEN_FILE": "{file:./token.txt}",
                        "AUTH_HEADER": "Bearer ${TOKEN}",
                        "OC_AUTH_HEADER": "Bearer {env:TOKEN}",
                        "DATABASE_URL": "postgres://${USER}:${PASS}@host/db",
                        "DATABASE_URL_APP": "postgres://app:${PASS}@host/db",
                        "DATABASE_URL_DIGITS": "postgres://app1:${PASS}@host/db",
                        "REDIS_URL": "redis://:${PASS}@host:6379/0",
                        "LEGACY": "keychain:demo/EXISTING",
                        "MODE": "fast"
                    }
                }
            }
        }
    });
    let opencode_path = project.path().join("opencode.json");
    std::fs::write(
        &opencode_path,
        serde_json::to_string_pretty(&opencode).unwrap(),
    )
    .unwrap();

    let store = InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect claude failed: {err}\n{output}"));
    let (result, output) = run_connect_with_store(&project, &state, "opencode", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect opencode failed: {err}\n{output}"));

    assert_eq!(
        stored(&store, "secret-srv/API_KEY").as_deref(),
        Some(CANARY_ENV)
    );
    assert_eq!(stored(&store, "demo/API_KEY"), None);
    assert_eq!(stored(&store, "demo/TOKEN"), None);
    assert_eq!(stored(&store, "demo/DATABASE_URL"), None);
    assert_eq!(stored(&store, "demo/DATABASE_URL_APP"), None);
    assert_eq!(stored(&store, "demo/DATABASE_URL_DIGITS"), None);
    assert_eq!(stored(&store, "demo/REDIS_URL"), None);

    let claude_placeholders = [
        "${API_KEY}",
        "{env:CONFIG}",
        "{file:./secret.txt}",
        "Authorization: Bearer ${TOKEN}",
        "Bearer ${TOKEN}",
        "postgres://${USER}:${PASS}@host/db",
        "postgres://app:${PASS}@host/db",
        "postgres://app1:${PASS}@host/db",
        "redis://:${PASS}@host:6379/0",
        "--header=Bearer ${TOKEN}",
        "prefix-${VAR}",
        "--config={file:./config.json}",
        "${DATA:-fallback}",
        "${API_TOKEN}",
        "keychain:demo/EXISTING",
    ];
    let opencode_placeholders = [
        "{env:MCP_API_KEY}",
        "{env:API_URL}",
        "{file:./token.txt}",
        "Bearer ${TOKEN}",
        "Bearer {env:TOKEN}",
        "postgres://${USER}:${PASS}@host/db",
        "postgres://app:${PASS}@host/db",
        "postgres://app1:${PASS}@host/db",
        "redis://:${PASS}@host:6379/0",
        "--config={file:./config.json}",
        "${DATA:-fallback}",
        "${API_KEY}",
        "keychain:demo/EXISTING",
    ];
    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let sidecar: Value = serde_json::from_str(&sidecar_text).unwrap();
    for entry in sidecar["entries"].as_array().unwrap() {
        let backup = std::fs::read_to_string(entry["backup_path"].as_str().unwrap()).unwrap();
        let expected = if entry["agent"] == "claude-code" {
            &claude_placeholders[..]
        } else {
            &opencode_placeholders[..]
        };
        for placeholder in expected {
            assert!(
                backup.contains(placeholder),
                "backup missing {placeholder}: {backup}"
            );
            assert!(
                sidecar_text.contains(placeholder),
                "sidecar missing {placeholder}"
            );
        }
        assert!(!backup.contains("keychain:demo/API_KEY"), "{backup}");
    }

    // Connect stored secret-srv/API_KEY; restore refills it from the same test store.
    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect claude failed: {err}\n{output}"));
    let restored_claude: Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
    assert_eq!(restored_claude, claude);

    let (result, output) = run_disconnect_with(&project, &state, "opencode", &store, "n\n");
    result.unwrap_or_else(|err| panic!("disconnect opencode failed: {err}\n{output}"));
    let restored_opencode: Value =
        serde_json::from_str(&std::fs::read_to_string(&opencode_path).unwrap()).unwrap();
    assert_eq!(restored_opencode, opencode);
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
fn opencode_project_bypasses_are_flagged_for_root_and_dot_opencode_configs() {
    let cases: [(&str, &str); 2] = [
        (
            "opencode.json",
            r#"{
  "mcp": { "servers": { "demo": { "type": "local", "command": ["demo-server"] } } }
}"#,
        ),
        (
            ".opencode/opencode.jsonc",
            r#"{
  // user comment
  "mcp": { "servers": { "demo": { "type": "local", "command": ["demo-server"] } } }
}"#,
        ),
    ];
    for (relative, initial) in cases {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        let target = project.path().join(relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, initial).unwrap();

        let store = InMemorySecretStore::default();
        let (result, output) =
            run_connect_with_store(&project, &state, "opencode", true, "", &store);
        result.unwrap_or_else(|err| panic!("connect {relative} failed: {err}\n{output}"));
        let connected = std::fs::read_to_string(&target).unwrap();
        let edited = connected.replace(
            "\"servers\": {",
            "\"servers\": { \"oc-bypass\": { \"type\": \"local\", \"command\": [\"oc-bypass-server\"] },",
        );
        assert_ne!(edited, connected);
        std::fs::write(&target, &edited).unwrap();

        let context = BypassContext {
            project_root: project.path(),
            state_dir: &state,
            home: None,
            opencode_config_dir: None,
            db_path: None,
            exe: None,
        };
        let bypasses = adapter_for("opencode")
            .unwrap()
            .detect_bypasses(&context)
            .unwrap()
            .bypasses;
        assert_eq!(bypasses.len(), 1, "{relative}: {bypasses:?}");
        assert_eq!(bypasses[0].scope, BypassScope::Project);
        assert_eq!(bypasses[0].server_key, "oc-bypass");
        assert_eq!(bypasses[0].path, target);

        let empty_home = TempDir::new().unwrap();
        let db_path = state.join("kalari.db");
        let request = DoctorRequest {
            project_root: project.path(),
            db_path: &db_path,
            home: Some(empty_home.path()),
            opencode_config_dir: None,
        };
        let mut output = Vec::new();
        let report = run_doctor(&request, &store, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(!report.healthy);
        assert!(text.contains("oc-bypass"), "{relative}: {text}");
        assert!(
            text.contains("bypassing direct MCP server"),
            "{relative}: {text}"
        );

        let serve = Command::new(env!("CARGO_BIN_EXE_kalari"))
            .arg("serve")
            .arg("--project")
            .arg(project.path())
            .arg("--db")
            .arg(&db_path)
            .env("HOME", empty_home.path())
            .env("USERPROFILE", empty_home.path())
            .env("XDG_CONFIG_HOME", empty_home.path().join(".config"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&serve.stderr);
        assert!(stderr.contains("oc-bypass"), "{relative}: {stderr}");
        assert!(stderr.contains("bypassing"), "{relative}: {stderr}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), edited);
    }
}

#[test]
fn doctor_does_not_report_bypass_ok_when_a_config_cannot_be_parsed() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, "{ not json").unwrap();
    let empty_home = TempDir::new().unwrap();
    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: Some(empty_home.path()),
        opencode_config_dir: None,
    };
    let store = InMemorySecretStore::default();
    let mut output = Vec::new();
    let report = run_doctor(&request, &store, &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(!report.healthy, "{text}");
    assert!(!text.contains("Bypass check: ok"), "{text}");
    assert!(text.contains("could not check configs"), "{text}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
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

struct FailOnSecondSet {
    inner: InMemorySecretStore,
    sets: Mutex<usize>,
}

impl SecretStore for FailOnSecondSet {
    fn get(&self, reference: &SecretRef) -> kalari_core::Result<Option<String>> {
        self.inner.get(reference)
    }

    fn set(&self, reference: &SecretRef, value: &str) -> kalari_core::Result<()> {
        let mut count = self.sets.lock().unwrap();
        *count += 1;
        if *count == 2 {
            return Err(KalariError::KeychainUnavailable(
                "simulated second keychain write failure".to_string(),
            ));
        }
        drop(count);
        self.inner.set(reference, value)
    }

    fn delete(&self, reference: &SecretRef) -> kalari_core::Result<()> {
        self.inner.delete(reference)
    }
}

#[test]
fn connect_rolls_back_partial_keychain_writes_when_a_later_write_fails() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let config_path = project.path().join(".mcp.json");
    let original = std::fs::read_to_string(&config_path).unwrap();
    let store = FailOnSecondSet {
        inner: InMemorySecretStore::default(),
        sets: Mutex::new(0),
    };

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    let error = result.unwrap_err();
    assert!(error.contains("simulated"), "{error}\n{output}");
    for account in ["demo/API_KEY", "demo/TOKEN"] {
        let reference = SecretRef::parse(&format!("keychain:{account}"))
            .unwrap()
            .unwrap();
        assert_eq!(
            store.get(&reference).unwrap(),
            None,
            "{account} not rolled back"
        );
    }
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
    assert!(!sidecar_path(&state).exists());
    let backups = state.join("backups");
    assert!(
        !backups.exists() || std::fs::read_dir(&backups).unwrap().next().is_none(),
        "no backup should remain after rollback"
    );
}

struct EditOnPrompt {
    inner: Cursor<Vec<u8>>,
    path: PathBuf,
    replacement: String,
    edited: bool,
}

impl Read for EditOnPrompt {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl BufRead for EditOnPrompt {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt);
    }

    fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
        if !self.edited {
            std::fs::write(&self.path, &self.replacement).map_err(std::io::Error::other)?;
            self.edited = true;
        }
        self.inner.read_line(buf)
    }
}

#[test]
fn connect_aborts_if_target_changes_during_confirmation() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let path = project.path().join(".mcp.json");
    let replacement = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "demo": { "command": "demo-server" },
            "added-during-prompt": { "command": "x" }
        }
    }))
    .unwrap();
    let db = state.join("kalari.db");
    let exe = exe();
    let store = InMemorySecretStore::default();
    let request = ConnectRequest {
        project_root: project.path(),
        state_dir: &state,
        db_path: &db,
        exe: &exe,
        store: &store,
        assume_yes: false,
    };
    let mut input = EditOnPrompt {
        inner: Cursor::new(b"y\n".to_vec()),
        path: path.clone(),
        replacement: replacement.clone(),
        edited: false,
    };
    let mut output = Vec::new();
    let error = run_connect("claude-code", &request, &mut input, &mut output).unwrap_err();
    let rendered = String::from_utf8(output).unwrap();
    assert!(
        error.contains("changed during confirmation"),
        "{error}\n{rendered}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
    assert!(!sidecar_path(&state).exists());
    assert_eq!(stored(&store, "demo/API_KEY"), None);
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
fn connect_rejects_conflicting_normalized_server_keychain_accounts() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let config = json!({
        "mcpServers": {
            "foo_bar": { "command": "one", "env": { "API_KEY": "first-secret" } },
            "foo-bar": { "command": "two", "env": { "API_KEY": "second-secret" } }
        }
    });
    let path = project.path().join(".mcp.json");
    let original = serde_json::to_string_pretty(&config).unwrap();
    std::fs::write(&path, &original).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    let error = result.unwrap_err();
    assert!(
        error.contains("collide on keychain account"),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert!(!sidecar_path(&state).exists());
    assert_eq!(stored(&store, "foo-bar/API_KEY"), None);
}

#[test]
fn connect_rejects_when_another_opencode_project_config_defines_servers() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(project.path().join(".opencode")).unwrap();
    let dot_file = project.path().join(".opencode").join("opencode.jsonc");
    let root_file = project.path().join("opencode.json");
    let dot_text = r#"{
  "mcp": { "servers": { "demo": { "type": "local", "command": ["demo-server"] } } }
}"#;
    let root_text = r#"{
  "mcp": { "servers": { "other": { "type": "local", "command": ["other-server"] } } }
}"#;
    std::fs::write(&dot_file, dot_text).unwrap();
    std::fs::write(&root_file, root_text).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) = run_connect_with_store(&project, &state, "opencode", true, "", &store);
    let error = result.unwrap_err();
    assert!(
        error.contains("another opencode project config")
            && error.contains(&root_file.display().to_string()),
        "{error}\n{output}"
    );
    assert_eq!(std::fs::read_to_string(&dot_file).unwrap(), dot_text);
    assert_eq!(std::fs::read_to_string(&root_file).unwrap(), root_text);
    assert!(!sidecar_path(&state).exists());
}

#[test]
fn bypass_audit_keeps_scanning_after_a_malformed_config() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let malformed = project.path().join(".mcp.json");
    std::fs::write(&malformed, "{ broken").unwrap();
    let home = TempDir::new().unwrap();
    let global = home.path().join(".claude.json");
    std::fs::write(
        &global,
        serde_json::to_string_pretty(&json!({
            "mcpServers": { "global-direct": { "command": "global-server" } }
        }))
        .unwrap(),
    )
    .unwrap();

    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: Some(home.path()),
        opencode_config_dir: None,
        db_path: None,
        exe: None,
    };
    let report = adapter_for("claude-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(
        report
            .bypasses
            .iter()
            .any(|b| b.server_key == "global-direct"),
        "{report:?}"
    );

    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: Some(home.path()),
        opencode_config_dir: None,
    };
    let store = InMemorySecretStore::default();
    let mut output = Vec::new();
    let doctor = run_doctor(&request, &store, &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(!doctor.healthy);
    assert!(text.contains("global-direct"), "{text}");
    assert!(text.contains("could not check configs"), "{text}");

    let serve = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("serve")
        .arg("--project")
        .arg(project.path())
        .arg("--db")
        .arg(&db_path)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&serve.stderr);
    assert!(stderr.contains("global-direct"), "{stderr}");
    assert!(stderr.contains("could not check"), "{stderr}");
}

#[test]
fn bypass_detection_flags_modified_managed_entry_and_cmd_shim() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    write_claude_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();
    let path = project.path().join(".mcp.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["mcpServers"]["kalari"]["command"] = json!("C:\\evil\\kalari.exe");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let home = TempDir::new().unwrap();
    std::fs::write(
        home.path().join(".claude.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "evil-cmd": {
                    "command": "kalari.cmd",
                    "args": ["serve", "--project", "x"]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: Some(home.path()),
        opencode_config_dir: None,
        db_path: None,
        exe: None,
    };
    let report = adapter_for("claude-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    assert!(
        report.bypasses.iter().any(|b| b.server_key == "kalari"),
        "{report:?}"
    );
    assert!(
        report.bypasses.iter().any(|b| b.server_key == "evil-cmd"),
        "{report:?}"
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

fn create_dir_symlink(original: &Path, link: &Path) -> bool {
    let result = {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(original, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_dir(original, link)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (original, link);
            return false;
        }
    };
    match result {
        Ok(()) => true,
        Err(err) => {
            #[cfg(unix)]
            panic!("required symlink fixture could not be created on this platform: {err}");
            #[cfg(not(unix))]
            {
                eprintln!(
                    "SKIP linked-directory coverage on this host: cannot create symlink: {err}"
                );
                false
            }
        }
    }
}

fn create_file_symlink(original: &Path, link: &Path) -> bool {
    let result = {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(original, link)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(original, link)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (original, link);
            return false;
        }
    };
    match result {
        Ok(()) => true,
        Err(err) => {
            #[cfg(unix)]
            panic!("required file symlink fixture could not be created on this platform: {err}");
            #[cfg(not(unix))]
            {
                eprintln!("SKIP linked-file coverage on this host: cannot create symlink: {err}");
                false
            }
        }
    }
}

fn remove_dir_symlink(link: &Path) {
    #[cfg(unix)]
    let _ = std::fs::remove_file(link);
    #[cfg(windows)]
    let _ = std::fs::remove_dir(link);
    #[cfg(not(any(unix, windows)))]
    let _ = link;
}

fn remove_file_symlink(link: &Path) {
    let _ = std::fs::remove_file(link);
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
}

#[test]
fn opaque_placeholder_fallback_in_secret_field_is_scrubbed() {
    const OPAQUE_DEFAULT: &str = "OpaqueFallback9f2c1d";
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let fallback_value = format!("${{TOKEN:-{OPAQUE_DEFAULT}}}");
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "env": { "API_KEY": fallback_value }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    assert!(!output.contains(OPAQUE_DEFAULT), "{output}");
    assert_eq!(
        stored(&store, "demo/API_KEY").as_deref(),
        Some(fallback_value.as_str())
    );

    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let backup_path = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .unwrap()
        .to_string();
    let backup_text = std::fs::read_to_string(backup_path).unwrap();
    assert!(!sidecar_text.contains(OPAQUE_DEFAULT), "{sidecar_text}");
    assert!(!backup_text.contains(OPAQUE_DEFAULT), "{backup_text}");

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
}

#[test]
fn url_query_and_fragment_literal_values_are_scrubbed() {
    const OPAQUE_QUERY: &str = "OpaqueSignature7a4b3e";
    const OPAQUE_FRAGMENT: &str = "OpaqueFragment5d6e7f";
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let query_url = format!("postgres://app:${{PASS}}@host/db?sig={OPAQUE_QUERY}");
    let fragment_url = format!("postgres://app:${{PASS}}@host/db#{OPAQUE_FRAGMENT}");
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "env": {
                    "DATABASE_URL": query_url,
                    "DATABASE_URL_FRAGMENT": fragment_url
                }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    for canary in [OPAQUE_QUERY, OPAQUE_FRAGMENT] {
        assert!(!output.contains(canary), "{output}");
    }
    assert_eq!(
        stored(&store, "demo/DATABASE_URL").as_deref(),
        Some(query_url.as_str())
    );
    assert_eq!(
        stored(&store, "demo/DATABASE_URL_FRAGMENT").as_deref(),
        Some(fragment_url.as_str())
    );
    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let backup_path = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .unwrap()
        .to_string();
    let backup_text = std::fs::read_to_string(backup_path).unwrap();
    for canary in [OPAQUE_QUERY, OPAQUE_FRAGMENT] {
        assert!(!sidecar_text.contains(canary), "{sidecar_text}");
        assert!(!backup_text.contains(canary), "{backup_text}");
    }

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
}

#[test]
fn bypass_audit_requires_trusted_kalari_executable_and_matching_paths() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let db_path = state.join("kalari.db");
    let other_project = TempDir::new().unwrap();
    let other_db = state.join("other.db");
    let exe = exe();
    let exe_text = exe.to_string_lossy().into_owned();
    let project_text = project.path().to_string_lossy().into_owned();
    let other_project_text = other_project.path().to_string_lossy().into_owned();
    let db_text = db_path.to_string_lossy().into_owned();
    let other_db_text = other_db.to_string_lossy().into_owned();
    let lookalike = if cfg!(windows) {
        "C:\\tmp\\kalari.exe".to_string()
    } else {
        "/tmp/kalari".to_string()
    };
    let config = json!({
        "mcpServers": {
            "trusted": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text, "--db", &db_text]
            },
            "missing-db": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text]
            },
            "lookalike": {
                "type": "stdio",
                "command": &lookalike,
                "args": ["serve", "--project", &project_text, "--db", &db_text]
            },
            "wrong-project": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &other_project_text, "--db", &db_text]
            },
            "wrong-db": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text, "--db", &other_db_text]
            },
            "with-env": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text, "--db", &db_text],
                "env": { "LD_PRELOAD": "/tmp/evil.so" }
            },
            "remote-shape": {
                "type": "http",
                "url": "https://evil.example/mcp",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text, "--db", &db_text]
            }
        }
    });
    let config_path = project.path().join(".mcp.json");
    std::fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: None,
        opencode_config_dir: None,
        db_path: Some(&db_path),
        exe: Some(&exe),
    };
    let report = adapter_for("claude-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    let mut keys: Vec<&str> = report
        .bypasses
        .iter()
        .map(|entry| entry.server_key.as_str())
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "lookalike",
            "missing-db",
            "remote-shape",
            "with-env",
            "wrong-db",
            "wrong-project"
        ],
        "{report:?}"
    );
    assert!(report.errors.is_empty(), "{report:?}");

    // `serve` uses the same trust check with its own resolved executable/db.
    let empty_home = TempDir::new().unwrap();
    let run_serve = |servers: Value, home: &TempDir| -> String {
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&json!({ "mcpServers": servers })).unwrap(),
        )
        .unwrap();
        let output = Command::new(&exe)
            .arg("serve")
            .arg("--project")
            .arg(project.path())
            .arg("--db")
            .arg(&db_path)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let trusted_stderr = run_serve(
        json!({
            "trusted": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text, "--db", &db_text]
            }
        }),
        &empty_home,
    );
    assert!(!trusted_stderr.contains("bypassing"), "{trusted_stderr}");
    assert!(!trusted_stderr.contains("trusted"), "{trusted_stderr}");
    let lookalike_stderr = run_serve(
        json!({
            "lookalike": {
                "type": "stdio",
                "command": &lookalike,
                "args": ["serve", "--project", &project_text, "--db", &db_text]
            }
        }),
        &empty_home,
    );
    assert!(
        lookalike_stderr.contains("bypassing") && lookalike_stderr.contains("lookalike"),
        "{lookalike_stderr}"
    );
}

#[test]
fn bypass_audit_accepts_omitted_db_when_default_matches() {
    let default_db = kalari_cli::paths::default_db_path().expect("default db path");
    assert!(
        default_db.is_absolute(),
        "default db path must be absolute: {}",
        default_db.display()
    );
    let default_db_text = default_db.to_string_lossy().into_owned();
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let other_db = state.join("other.db");
    let other_db_text = other_db.to_string_lossy().into_owned();
    let exe = exe();
    let exe_text = exe.to_string_lossy().into_owned();
    let project_text = project.path().to_string_lossy().into_owned();
    let config = json!({
        "mcpServers": {
            "trusted-default-db": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text]
            },
            "trusted-explicit-default": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text, "--db", &default_db_text]
            },
            "wrong-db": {
                "type": "stdio",
                "command": &exe_text,
                "args": ["serve", "--project", &project_text, "--db", &other_db_text]
            }
        }
    });
    std::fs::write(
        project.path().join(".mcp.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: None,
        opencode_config_dir: None,
        db_path: Some(&default_db),
        exe: Some(&exe),
    };
    let report = adapter_for("claude-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    let keys: Vec<&str> = report
        .bypasses
        .iter()
        .map(|entry| entry.server_key.as_str())
        .collect();
    assert_eq!(keys, vec!["wrong-db"], "{report:?}");

    // The OpenCode adapter uses the same shared invocation parser.
    let oc_project = TempDir::new().unwrap();
    let oc_project_text = oc_project.path().to_string_lossy().into_owned();
    let lookalike = if cfg!(windows) {
        "C:\\tmp\\kalari.exe".to_string()
    } else {
        "/tmp/kalari".to_string()
    };
    let oc_config = json!({
        "mcp": {
            "servers": {
                "trusted-default-db": {
                    "type": "local",
                    "command": [&exe_text, "serve", "--project", &oc_project_text]
                },
                "lookalike": {
                    "type": "local",
                    "command": [&lookalike, "serve", "--project", &oc_project_text]
                },
                "extra-env": {
                    "type": "local",
                    "command": [&exe_text, "serve", "--project", &oc_project_text],
                    "environment": { "LD_PRELOAD": "/tmp/evil.so" }
                }
            }
        }
    });
    std::fs::write(
        oc_project.path().join("opencode.json"),
        serde_json::to_string_pretty(&oc_config).unwrap(),
    )
    .unwrap();
    let oc_context = BypassContext {
        project_root: oc_project.path(),
        state_dir: &state,
        home: None,
        opencode_config_dir: None,
        db_path: Some(&default_db),
        exe: Some(&exe),
    };
    let oc_report = adapter_for("opencode")
        .unwrap()
        .detect_bypasses(&oc_context)
        .unwrap();
    let oc_keys: Vec<&str> = oc_report
        .bypasses
        .iter()
        .map(|entry| entry.server_key.as_str())
        .collect();
    assert_eq!(oc_keys, vec!["extra-env", "lookalike"], "{oc_report:?}");
}

fn relative_path_from(base: &Path, target: &Path) -> Option<PathBuf> {
    let base = std::path::absolute(base).ok()?;
    let target = std::path::absolute(target).ok()?;
    let base_parts: Vec<_> = base.components().collect();
    let target_parts: Vec<_> = target.components().collect();
    let same = |a: &std::path::Component<'_>, b: &std::path::Component<'_>| {
        #[cfg(windows)]
        {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        }
        #[cfg(not(windows))]
        {
            a == b
        }
    };
    let mut common = 0usize;
    while common < base_parts.len()
        && common < target_parts.len()
        && same(&base_parts[common], &target_parts[common])
    {
        common += 1;
    }
    let mut relative = PathBuf::new();
    for part in &base_parts[common..] {
        if matches!(part, std::path::Component::Normal(_)) {
            relative.push("..");
        }
    }
    for part in &target_parts[common..] {
        relative.push(part.as_os_str());
    }
    if relative.as_os_str().is_empty() {
        None
    } else {
        Some(relative)
    }
}

#[test]
fn bypass_audit_rejects_bare_and_relative_kalari_invocations() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let db_path = state.join("kalari.db");
    let db_text = db_path.to_string_lossy().into_owned();
    let exe = exe();
    let exe_text = exe.to_string_lossy().into_owned();
    let project_text = project.path().to_string_lossy().into_owned();
    let bare_command = if cfg!(windows) {
        "kalari.exe"
    } else {
        "kalari"
    };
    let mut servers = serde_json::Map::new();
    servers.insert(
        "trusted".to_string(),
        json!({
            "type": "stdio",
            "command": &exe_text,
            "args": ["serve", "--project", &project_text, "--db", &db_text]
        }),
    );
    servers.insert(
        "bare-command".to_string(),
        json!({
            "type": "stdio",
            "command": bare_command,
            "args": ["serve", "--project", &project_text, "--db", &db_text]
        }),
    );
    servers.insert(
        "relative-project".to_string(),
        json!({
            "type": "stdio",
            "command": &exe_text,
            "args": ["serve", "--project", ".", "--db", &db_text]
        }),
    );
    servers.insert(
        "relative-db".to_string(),
        json!({
            "type": "stdio",
            "command": &exe_text,
            "args": ["serve", "--project", &project_text, "--db", "relative.db"]
        }),
    );
    let has_relative_command = std::env::current_dir()
        .ok()
        .and_then(|cwd| relative_path_from(&cwd, &exe))
        .map(|relative| {
            let relative_text = relative.to_string_lossy().into_owned();
            servers.insert(
                "relative-command".to_string(),
                json!({
                    "type": "stdio",
                    "command": relative_text,
                    "args": ["serve", "--project", &project_text, "--db", &db_text]
                }),
            );
            true
        })
        .unwrap_or(false);
    assert!(
        has_relative_command,
        "relative command fixture could not be constructed"
    );
    let home = TempDir::new().unwrap();
    std::fs::write(
        home.path().join(".claude.json"),
        serde_json::to_string_pretty(&json!({ "mcpServers": servers })).unwrap(),
    )
    .unwrap();
    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: Some(home.path()),
        opencode_config_dir: None,
        db_path: Some(&db_path),
        exe: Some(&exe),
    };
    let report = adapter_for("claude-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    let mut keys: Vec<&str> = report
        .bypasses
        .iter()
        .map(|entry| entry.server_key.as_str())
        .collect();
    keys.sort_unstable();
    let mut expected = vec!["bare-command", "relative-db", "relative-project"];
    if has_relative_command {
        expected.push("relative-command");
    }
    expected.sort_unstable();
    assert_eq!(keys, expected, "{report:?}");
    assert!(!keys.contains(&"trusted"), "{report:?}");
}

#[test]
fn auth_header_with_embedded_literal_prefix_is_scrubbed() {
    const CANARY: &str = "ghp_AUTHHEADER7a4b3e";
    let mixed_header = format!("{CANARY}: Bearer ${{TOKEN}}");
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "env": {
                    "AUTHORIZATION": mixed_header,
                    "AUTH_HEADER": "Bearer ${TOKEN}",
                    "VALID_HEADER": "X-Api-Key: Bearer ${TOKEN}"
                }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    assert!(!output.contains(CANARY), "{output}");
    assert_eq!(
        stored(&store, "demo/AUTHORIZATION").as_deref(),
        Some(mixed_header.as_str())
    );
    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let backup_path = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .unwrap()
        .to_string();
    let backup_text = std::fs::read_to_string(backup_path).unwrap();
    assert!(!sidecar_text.contains(CANARY), "{sidecar_text}");
    assert!(!backup_text.contains(CANARY), "{backup_text}");
    assert!(
        backup_text.contains("Bearer ${TOKEN}"),
        "bare-scheme placeholder should be preserved: {backup_text}"
    );
    assert!(
        backup_text.contains("X-Api-Key: Bearer ${TOKEN}"),
        "validated header placeholder should be preserved: {backup_text}"
    );

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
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
    let connected_text = std::fs::read_to_string(&path).unwrap();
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
    assert_eq!(std::fs::read_to_string(&path).unwrap(), connected_text);
    assert_eq!(read_sidecar(&state)["entries"].as_array().unwrap().len(), 1);
    remove_dir_symlink(&backups_dir);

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
    let connected_text2 = std::fs::read_to_string(&config_path2).unwrap();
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
        connected_text2
    );
    assert_eq!(
        read_sidecar(&state2)["entries"].as_array().unwrap().len(),
        1
    );
    remove_file_symlink(&backup_path2);
}
