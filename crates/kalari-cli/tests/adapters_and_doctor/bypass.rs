//! Doctor/serve bypass audit tests.

use crate::support::*;
use kalari_cli::adapters::{
    BypassContext, BypassScope, adapter_for, bypass_warnings, inspect_routes,
};
use kalari_cli::cmd_doctor::{DoctorRequest, run_doctor};
use kalari_core::{InMemorySecretStore, LockedSecretStore};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::TempDir;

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
        muse_config_dir: None,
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
        muse_config_dir: None,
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
        muse_config_dir: None,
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
            muse_config_dir: None,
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
            muse_config_dir: None,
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
        muse_config_dir: None,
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
        muse_config_dir: None,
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
        muse_config_dir: None,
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
        muse_config_dir: None,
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
        muse_config_dir: None,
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
    // The default depends on the profile, so rerun this test in a child with an
    // isolated one instead of inspecting the developer's own installation.
    const ISOLATED: &str = "KALARI_TEST_ISOLATED_PROFILE";
    if std::env::var_os(ISOLATED).is_none() {
        let profile = TempDir::new().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bypass::bypass_audit_accepts_omitted_db_when_default_matches",
            ])
            .env(ISOLATED, "1")
            .env_remove("KALARI_DB_PATH")
            .env("HOME", profile.path())
            .env("USERPROFILE", profile.path())
            .env("LOCALAPPDATA", profile.path().join("data"))
            .env("XDG_DATA_HOME", profile.path().join("data"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{output:?}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    }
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
        muse_config_dir: None,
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
        muse_config_dir: None,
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

#[test]
fn bypass_audit_rejects_bare_and_relative_kalari_invocations() {
    let cwd = std::env::current_dir().unwrap();
    let project = TempDir::new_in(&cwd).unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let db_path = state.join("kalari.db");
    let db_text = db_path.to_string_lossy().into_owned();
    let exe = exe();
    let exe_text = exe.to_string_lossy().into_owned();
    let project_text = project.path().to_string_lossy().into_owned();
    let relative_project = relative_path_from(&cwd, project.path())
        .expect("project must be relative to the test cwd")
        .to_string_lossy()
        .into_owned();
    let relative_db = relative_path_from(&cwd, &db_path)
        .expect("database must be relative to the test cwd")
        .to_string_lossy()
        .into_owned();
    let relative_command = relative_path_from(&cwd, &exe)
        .expect("executable must be relative to the test cwd")
        .to_string_lossy()
        .into_owned();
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
            "args": ["serve", "--project", relative_project, "--db", &db_text]
        }),
    );
    servers.insert(
        "relative-db".to_string(),
        json!({
            "type": "stdio",
            "command": &exe_text,
            "args": ["serve", "--project", &project_text, "--db", relative_db]
        }),
    );
    servers.insert(
        "relative-command".to_string(),
        json!({
            "type": "stdio",
            "command": relative_command,
            "args": ["serve", "--project", &project_text, "--db", &db_text]
        }),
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
        muse_config_dir: None,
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
            "bare-command",
            "relative-command",
            "relative-db",
            "relative-project"
        ],
        "{report:?}"
    );
    assert!(!keys.contains(&"trusted"), "{report:?}");
}

/// Issue #47: nonempty `XDG_CONFIG_HOME` overrides resolve against the
/// actual home when relative (never the process working directory), and
/// empty or absent values fall back to `<home>/.config/muse`.
#[test]
fn muse_config_dir_resolves_xdg_overrides_against_home() {
    use kalari_cli::adapters::muse_config_dir;
    use std::ffi::OsString;
    use std::path::PathBuf;

    let home = TempDir::new().unwrap();
    let xdg_abs = TempDir::new().unwrap();

    assert_eq!(
        muse_config_dir(Some(xdg_abs.path().as_os_str()), Some(home.path())),
        Some(xdg_abs.path().join("muse")),
        "absolute XDG_CONFIG_HOME wins over home"
    );
    assert_eq!(
        muse_config_dir(Some(xdg_abs.path().as_os_str()), None),
        Some(xdg_abs.path().join("muse")),
        "absolute XDG_CONFIG_HOME needs no home"
    );
    assert_eq!(
        muse_config_dir(
            Some(OsString::from("../escape").as_os_str()),
            Some(home.path())
        ),
        Some(home.path().join(".config").join("muse")),
        "relative XDG_CONFIG_HOME with `..` cannot escape home and falls back"
    );
    assert_eq!(
        muse_config_dir(Some(OsString::from("../escape").as_os_str()), None),
        None,
        "escaping relative XDG_CONFIG_HOME without a home cannot be anchored"
    );
    assert_eq!(
        muse_config_dir(
            Some(OsString::from("relative-xdg").as_os_str()),
            Some(home.path())
        ),
        Some(home.path().join("relative-xdg").join("muse")),
        "relative XDG_CONFIG_HOME resolves against the actual home"
    );
    assert_eq!(
        muse_config_dir(Some(OsString::new().as_os_str()), Some(home.path())),
        Some(home.path().join(".config").join("muse")),
        "empty XDG_CONFIG_HOME falls back to ~/.config/muse"
    );
    assert_eq!(
        muse_config_dir(None, Some(home.path())),
        Some(home.path().join(".config").join("muse")),
        "absent XDG_CONFIG_HOME falls back to ~/.config/muse"
    );
    assert_eq!(
        muse_config_dir(Some(OsString::from("relative-xdg").as_os_str()), None),
        None,
        "relative XDG_CONFIG_HOME without a home cannot be anchored"
    );
    assert_eq!(muse_config_dir(None, None), None);
    assert_eq!(
        muse_config_dir(Some(PathBuf::from("x").as_os_str()), Some(home.path())),
        Some(home.path().join("x").join("muse"))
    );
}

/// Issue #47: a direct entry in Muse user settings is reported as a global
/// bypass for `muse-code`, and auditing/connecting never modifies the
/// settings file (discovery is read-only; there is no global write path).
#[test]
fn muse_user_settings_direct_entries_are_reported_and_never_modified() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::MuseCode.write_no_secret_config(&project);

    let muse_home = TempDir::new().unwrap();
    let muse_dir = muse_home.path().join(".config").join("muse");
    std::fs::create_dir_all(&muse_dir).unwrap();
    let settings_path = muse_dir.join("settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "direct": { "type": "stdio", "command": "direct-server", "args": ["--serve"] }
            },
            "schema_version": 1
        }))
        .unwrap(),
    )
    .unwrap();
    let settings_before = std::fs::read(&settings_path).unwrap();

    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: Some(muse_home.path()),
        opencode_config_dir: None,
        muse_config_dir: None,
        db_path: None,
        exe: None,
    };
    let report = adapter_for("muse-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    assert!(
        report.bypasses.iter().any(|bypass| {
            bypass.agent == "muse-code"
                && bypass.scope == BypassScope::Global
                && bypass.server_key == "direct"
                && bypass.path == settings_path
        }),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read(&settings_path).unwrap(),
        settings_before,
        "bypass audit modified muse user settings"
    );

    // Connecting the project must not touch user settings either, and the
    // preview must surface the unverifiable Muse trust state (issue #47).
    let (result, output) = run_connect_with(&project, &state, "muse-code", true, "");
    result.unwrap();
    assert!(
        output.contains("Muse trust: unknown"),
        "connect preview missing trust note: {output}"
    );
    assert_eq!(
        std::fs::read(&settings_path).unwrap(),
        settings_before,
        "project connect modified muse user settings"
    );
}

/// Issue #47: with `muse_config_dir` set (the production wiring from
/// `XDG_CONFIG_HOME`), only that directory is inventoried; the home
/// fallback file is not scanned.
#[test]
fn muse_global_inventory_uses_configured_dir_over_home_fallback() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();

    let home = TempDir::new().unwrap();
    let home_dir = home.path().join(".config").join("muse");
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::write(
        home_dir.join("settings.json"),
        json!({ "mcpServers": { "home-only": { "type": "stdio", "command": "home-server" } } })
            .to_string(),
    )
    .unwrap();

    let custom = TempDir::new().unwrap();
    let custom_dir = custom.path().join("muse");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let custom_settings = custom_dir.join("settings.json");
    std::fs::write(
        &custom_settings,
        json!({ "mcpServers": { "custom-only": { "type": "stdio", "command": "custom-server" } } })
            .to_string(),
    )
    .unwrap();

    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: Some(home.path()),
        opencode_config_dir: None,
        muse_config_dir: Some(&custom_dir),
        db_path: None,
        exe: None,
    };
    let report = adapter_for("muse-code")
        .unwrap()
        .detect_bypasses(&context)
        .unwrap();
    assert!(
        report.bypasses.iter().any(|bypass| {
            bypass.agent == "muse-code"
                && bypass.scope == BypassScope::Global
                && bypass.server_key == "custom-only"
                && bypass.path == custom_settings
        }),
        "configured muse dir not inventoried: {report:?}"
    );
    assert!(
        !report
            .bypasses
            .iter()
            .any(|bypass| bypass.server_key == "home-only"),
        "home fallback settings scanned despite configured dir: {report:?}"
    );
}

/// Issue #47: `doctor` reports Muse trust as unknown (a note, not a health
/// failure) for projects Muse is connected to, because Kalari cannot verify
/// Muse's interactive trust gate. Projects without Muse stay quiet.
#[test]
fn doctor_reports_muse_trust_unknown_without_failing_health() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::MuseCode.write_no_secret_config(&project);
    let (result, _) = run_connect_with(&project, &state, "muse-code", true, "");
    result.unwrap();
    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
    };
    let mut output = Vec::new();
    let report = run_doctor(&request, &InMemorySecretStore::default(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(
        text.contains("Muse trust: unknown"),
        "doctor missing muse trust note: {text}"
    );
    assert!(
        report.healthy,
        "trust note must not fail doctor health: {text}"
    );
}

/// After Muse (original owner) disconnects and Claude
/// Code remains the consumer, doctor must no longer print the Muse trust
/// note — recorded ownership (`agent`) alone is not a live connection.
#[test]
fn doctor_drops_muse_trust_note_after_muse_releases_shared_entry() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::MuseCode.write_no_secret_config(&project);
    let store = InMemorySecretStore::default();
    let (result, _) = run_connect_with_store(&project, &state, "muse-code", true, "", &store);
    result.unwrap();
    let (result, _) = run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap();
    let (result, _) = run_disconnect_with(&project, &state, "muse-code", &store, "n\n");
    result.unwrap();

    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
    };
    let mut output = Vec::new();
    run_doctor(&request, &InMemorySecretStore::default(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    assert!(
        !text.contains("Muse trust: unknown"),
        "doctor kept muse trust note after muse released: {text}"
    );
}

/// One direct entry in the shared `.mcp.json` is reported
/// once by doctor, not once per client that shares the file.
#[test]
fn doctor_reports_shared_direct_entry_once() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();
    // Hand-add a second direct entry naming the same database.
    let target = project.path().join(".mcp.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
    let db_path = state.join("kalari.db");
    config["mcpServers"]["hand"] = json!({
        "type": "stdio",
        "command": "direct-server",
        "args": ["--db", db_path.to_string_lossy()]
    });
    std::fs::write(&target, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
    };
    let mut output = Vec::new();
    run_doctor(&request, &InMemorySecretStore::default(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    let hand_lines = text.lines().filter(|line| line.contains("'hand'")).count();
    assert_eq!(
        hand_lines, 1,
        "shared direct entry reported {hand_lines} times: {text}"
    );
}

/// Migration inventory lists a hand-written entry in the
/// shared `.mcp.json` once, not once per sharing client.
#[test]
fn inventory_reports_shared_manual_reference_once() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();
    let target = project.path().join(".mcp.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
    let db_path = state.join("kalari.db");
    config["mcpServers"]["hand"] = json!({
        "type": "stdio",
        "command": "direct-server",
        "args": ["--db", db_path.to_string_lossy()]
    });
    std::fs::write(&target, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let exe = exe();
    let context = BypassContext {
        project_root: project.path(),
        state_dir: &state,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
        db_path: Some(&db_path),
        exe: Some(&exe),
    };
    let inventory = inspect_routes(&context, &db_path).unwrap();
    let hand = inventory
        .manual_references
        .iter()
        .filter(|reference| reference.contains("hand"))
        .count();
    assert_eq!(
        hand, 1,
        "manual reference reported {hand} times: {:?}",
        inventory.manual_references
    );
}

/// Serve-startup warnings report a shared `.mcp.json` direct entry (and a
/// malformed shared file) once, not once per sharing client.
#[test]
fn serve_bypass_warnings_report_shared_findings_once() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let context = bypass_context(&project, &state, None);
    let warnings = bypass_warnings(&context);
    let demo = warnings
        .iter()
        .filter(|warning| warning.contains("'demo'"))
        .count();
    assert_eq!(demo, 1, "direct entry warned {demo} times: {warnings:?}");

    std::fs::write(project.path().join(".mcp.json"), "{ malformed").unwrap();
    let warnings = bypass_warnings(&context);
    let errors = warnings
        .iter()
        .filter(|warning| warning.contains("could not check"))
        .count();
    assert_eq!(
        errors, 1,
        "malformed shared config reported {errors} times: {warnings:?}"
    );
    // Doctor dedupes the same per-report errors on its side too.
    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
    };
    let mut output = Vec::new();
    run_doctor(&request, &InMemorySecretStore::default(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    let lines = text
        .lines()
        .filter(|line| line.contains("could not check configs:"))
        .count();
    assert_eq!(lines, 1, "doctor repeated the parse failure: {text}");
}

/// A managed entry repointed at another database in the shared
/// `.mcp.json` produces exactly one doctor mismatch line.
#[test]
fn doctor_reports_shared_database_mismatch_once() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_no_secret_config(&project);
    let (result, _) = run_connect_with(&project, &state, "claude-code", true, "");
    result.unwrap();
    let target = project.path().join(".mcp.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
    let other_db = state.join("other.db");
    let args = config["mcpServers"]["kalari"]["args"]
        .as_array_mut()
        .unwrap();
    let last = args.len() - 1;
    args[last] = json!(other_db.to_string_lossy());
    std::fs::write(&target, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
    };
    let mut output = Vec::new();
    run_doctor(&request, &InMemorySecretStore::default(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    let mismatches = text
        .lines()
        .filter(|line| line.contains("Database mismatch:"))
        .count();
    assert_eq!(
        mismatches, 1,
        "mismatch reported {mismatches} times: {text}"
    );
}

/// A corrupt sidecar fails every adapter audit identically; doctor and
/// serve-startup warnings still report the failure only once.
#[test]
fn corrupt_sidecar_is_reported_once_by_doctor_and_serve_warnings() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("managed-configs.json"), "{ corrupt").unwrap();

    let context = bypass_context(&project, &state, None);
    let warnings = bypass_warnings(&context);
    let lines = warnings
        .iter()
        .filter(|warning| warning.contains("could not check"))
        .count();
    assert_eq!(
        lines, 1,
        "serve warnings repeated the failure: {warnings:?}"
    );

    let db_path = state.join("kalari.db");
    let request = DoctorRequest {
        project_root: project.path(),
        db_path: &db_path,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
    };
    let mut output = Vec::new();
    run_doctor(&request, &InMemorySecretStore::default(), &mut output).unwrap();
    let text = String::from_utf8(output).unwrap();
    let lines = text
        .lines()
        .filter(|line| line.contains("could not check configs:"))
        .count();
    assert_eq!(lines, 1, "doctor repeated the failure: {text}");
}
