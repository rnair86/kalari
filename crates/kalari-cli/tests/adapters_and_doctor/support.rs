//! Shared fixtures for the adapter/doctor integration test modules.

pub(crate) use kalari_cli::adapters::sidecar_path;
use kalari_cli::adapters::{ConnectRequest, RestoreRequest};
use kalari_cli::cmd_connect::{run_connect, run_disconnect};
use kalari_core::{InMemorySecretStore, SecretRef, SecretStore};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

pub(crate) const CANARY_ENV: &str = "canary-env-secret-9f2c1d";

pub(crate) const CANARY_ARG: &str = "canary-arg-secret-7a4b3e";

pub(crate) fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_kalari"))
}

pub(crate) fn state_dir(project: &TempDir) -> PathBuf {
    project.path().join("state")
}

pub(crate) fn run_connect_with(
    project: &TempDir,
    state: &Path,
    agent: &str,
    assume_yes: bool,
    input: &str,
) -> (Result<(), String>, String) {
    let store = InMemorySecretStore::default();
    run_connect_with_store(project, state, agent, assume_yes, input, &store)
}

pub(crate) fn run_connect_with_store(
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

pub(crate) fn write_claude_config(project: &TempDir) {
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

pub(crate) fn write_opencode_config(project: &TempDir) {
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

pub(crate) fn assert_no_canary(text: &str, what: &str) {
    assert!(
        !text.contains(CANARY_ENV),
        "canary env leaked in {what}: {text}"
    );
    assert!(
        !text.contains(CANARY_ARG),
        "canary arg leaked in {what}: {text}"
    );
}

pub(crate) fn assert_points_to_kalari_claude(entry: &Value, project_root: &Path) {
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

pub(crate) fn assert_points_to_kalari_opencode(entry: &Value, project_root: &Path) {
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

pub(crate) fn sidecar_sha(path: &Path) -> String {
    kalari_core::sha256_hex(&std::fs::read(path).unwrap())
}

pub(crate) fn run_disconnect_with(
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

pub(crate) fn store_with(pairs: &[(&str, &str)]) -> InMemorySecretStore {
    let store = InMemorySecretStore::default();
    for (account, value) in pairs {
        let reference = SecretRef::parse(&format!("keychain:{account}"))
            .unwrap()
            .unwrap();
        store.set(&reference, value).unwrap();
    }
    store
}

pub(crate) fn read_sidecar(state: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(sidecar_path(state)).unwrap()).unwrap()
}

pub(crate) fn stored(store: &InMemorySecretStore, account: &str) -> Option<String> {
    let reference = SecretRef::parse(&format!("keychain:{account}"))
        .unwrap()
        .unwrap();
    store.get(&reference).unwrap()
}

pub(crate) fn create_dir_symlink(original: &Path, link: &Path) -> bool {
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

pub(crate) fn create_file_symlink(original: &Path, link: &Path) -> bool {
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

pub(crate) fn remove_dir_symlink(link: &Path) {
    #[cfg(unix)]
    let _ = std::fs::remove_file(link);
    #[cfg(windows)]
    let _ = std::fs::remove_dir(link);
    #[cfg(not(any(unix, windows)))]
    let _ = link;
}

pub(crate) fn remove_file_symlink(link: &Path) {
    let _ = std::fs::remove_file(link);
}

pub(crate) fn relative_path_from(base: &Path, target: &Path) -> Option<PathBuf> {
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
