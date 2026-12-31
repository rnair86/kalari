//! Connect, keychain migration, rollback, and confirmation tests.

use crate::support::*;
use kalari_cli::adapters::ConnectRequest;
use kalari_cli::cmd_connect::run_connect;
use kalari_core::{InMemorySecretStore, KalariError, LockedSecretStore, SecretRef, SecretStore};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::{BufRead, Cursor, Read};
use std::path::PathBuf;
use std::sync::Mutex;
use tempfile::TempDir;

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

struct SlowConfirm {
    inner: Cursor<Vec<u8>>,
    delay: std::time::Duration,
    slept: bool,
}

impl SlowConfirm {
    fn new(delay_ms: u64) -> Self {
        Self {
            inner: Cursor::new(b"y\n".to_vec()),
            delay: std::time::Duration::from_millis(delay_ms),
            slept: false,
        }
    }
}

impl Read for SlowConfirm {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl BufRead for SlowConfirm {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt);
    }

    fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
        if !self.slept {
            std::thread::sleep(self.delay);
            self.slept = true;
        }
        self.inner.read_line(buf)
    }
}

#[test]
fn concurrent_connects_preserve_all_four_sidecar_entries() {
    use std::sync::{Arc, Barrier};

    let state_temp = TempDir::new().unwrap();
    let state = state_temp.path().to_path_buf();
    let barrier = Arc::new(Barrier::new(4));

    let projects: Vec<TempDir> = (0..4)
        .map(|_| {
            let project = TempDir::new().unwrap();
            write_claude_config(&project);
            project
        })
        .collect();
    let expected_roots: Vec<String> = projects
        .iter()
        .map(|p| p.path().to_string_lossy().into_owned())
        .collect();

    let handles: Vec<_> = projects
        .iter()
        .map(|project| {
            let project_root = project.path().to_path_buf();
            let state = state.clone();
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || -> Result<(), String> {
                let db = state.join("kalari.db");
                let exe = exe();
                let store = InMemorySecretStore::default();
                let request = ConnectRequest {
                    project_root: &project_root,
                    state_dir: &state,
                    db_path: &db,
                    exe: &exe,
                    store: &store,
                    assume_yes: false,
                };
                let mut input = SlowConfirm::new(200);
                let mut output = Vec::new();
                barrier.wait();
                run_connect("claude-code", &request, &mut input, &mut output)
            })
        })
        .collect();

    for handle in handles {
        handle.join().expect("thread panicked").unwrap();
    }

    let sidecar = read_sidecar(&state);
    let entries = sidecar["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 4, "{sidecar}");
    for root in &expected_roots {
        assert!(
            entries.iter().any(|entry| entry["project_root"] == *root),
            "missing sidecar entry for {root}: {sidecar}"
        );
    }
}

fn invalid_unicode_name() -> OsString {
    #[cfg(windows)]
    return std::os::windows::ffi::OsStringExt::from_wide(&[0x6b, 0xd800]);
    #[cfg(unix)]
    return std::os::unix::ffi::OsStringExt::from_vec(vec![0x6b, 0xff]);
}

#[test]
fn connect_refuses_launch_paths_that_a_config_cannot_represent() {
    let name = invalid_unicode_name();
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let valid_db = state.join("kalari.db");
    let store = InMemorySecretStore::default();
    for (db, exe) in [(state.join(&name), exe()), (valid_db, state.join(&name))] {
        let request = ConnectRequest {
            project_root: project.path(),
            state_dir: &state,
            db_path: &db,
            exe: &exe,
            store: &store,
            assume_yes: true,
        };
        let result = run_connect(
            "claude-code",
            &request,
            &mut Cursor::new(""),
            &mut Vec::new(),
        );
        let error = result.unwrap_err();
        assert!(error.contains("not valid Unicode"), "{error}");
        assert!(!project.path().join(".mcp.json").exists());
        assert!(!sidecar_path(&state).exists());
    }
}

// macOS file systems reject these names, so the directory cannot exist there.
#[cfg(not(target_os = "macos"))]
#[test]
fn connect_refuses_a_directory_name_that_a_config_cannot_represent() {
    let dir = TempDir::new().unwrap();
    let invalid = dir.path().join(invalid_unicode_name());
    let valid = dir.path().join("project");
    std::fs::create_dir(&invalid).unwrap();
    std::fs::create_dir(&valid).unwrap();
    let absolute_db = dir.path().join("state").join("kalari.db");

    // A relative database path inherits the name from the working directory.
    for (project, db) in [
        (&valid, PathBuf::from("kalari.db")),
        (&invalid, absolute_db),
    ] {
        let output = std::process::Command::new(exe())
            .args(["connect", "claude-code", "--yes", "--project"])
            .arg(project)
            .arg("--db")
            .arg(db)
            .current_dir(&invalid)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{project:?}");
        assert!(
            stderr.contains("not valid Unicode"),
            "{project:?}: {stderr}"
        );
        assert!(!project.join(".mcp.json").exists(), "{project:?}");
    }
}
