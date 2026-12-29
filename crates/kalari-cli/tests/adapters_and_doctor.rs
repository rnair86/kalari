use kalari_cli::adapters::{
    BypassContext, BypassScope, ConnectRequest, RestoreRequest, adapter_for, sidecar_path,
};
use kalari_cli::cmd_connect::{run_connect, run_disconnect};
use kalari_cli::cmd_doctor::{DoctorRequest, run_doctor};
use kalari_core::{InMemorySecretStore, LockedSecretStore, SecretRef, SecretStore};
use serde_json::{Value, json};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    let db = state.join("kalari.db");
    let exe = exe();
    let request = ConnectRequest {
        project_root: project.path(),
        state_dir: state,
        db_path: &db,
        exe: &exe,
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
    assert!(adapter.detect_bypasses(&context).unwrap().is_empty());

    let path = project.path().join(".mcp.json");
    let mut config: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["mcpServers"]["apm-added"] =
        json!({ "type": "stdio", "command": "apm-server", "args": ["serve"] });
    let edited_text = serde_json::to_string_pretty(&config).unwrap();
    std::fs::write(&path, &edited_text).unwrap();

    let bypasses = adapter.detect_bypasses(&context).unwrap();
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
    write_claude_config(&project);
    let config_path = project.path().join(".mcp.json");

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

    let mut child = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("disconnect")
        .arg("claude-code")
        .arg("--restore")
        .arg("--project")
        .arg(project.path())
        .arg("--db")
        .arg(&db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"n\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "disconnect failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let restored = std::fs::read_to_string(&config_path).unwrap();
    assert_no_canary(&restored, "restored config");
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
