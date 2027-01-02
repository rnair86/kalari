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

/// The project-local adapters, exposed through one fixture so shared
/// contract tests run the same checks against each. Muse Code shares the
/// Claude Code `.mcp.json` shape, so its arms mirror `ClaudeCode` except
/// for the registered agent name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Variant names mirror the adapter structs (`ClaudeCodeAdapter`, ...).
#[allow(clippy::enum_variant_names)]
pub(crate) enum AdapterFixture {
    ClaudeCode,
    MuseCode,
    OpenCode,
}

pub(crate) const ADAPTER_FIXTURES: [AdapterFixture; 3] = [
    AdapterFixture::ClaudeCode,
    AdapterFixture::MuseCode,
    AdapterFixture::OpenCode,
];

impl AdapterFixture {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::MuseCode => "muse-code",
            Self::OpenCode => "opencode",
        }
    }

    pub(crate) fn target_path(self, project: &TempDir) -> PathBuf {
        let name = match self {
            Self::ClaudeCode | Self::MuseCode => ".mcp.json",
            Self::OpenCode => "opencode.json",
        };
        project.path().join(name)
    }

    pub(crate) fn servers_section(self) -> &'static str {
        match self {
            Self::ClaudeCode | Self::MuseCode => "mcpServers",
            Self::OpenCode => "mcp.servers",
        }
    }

    pub(crate) fn servers_pointer(self) -> &'static str {
        match self {
            Self::ClaudeCode | Self::MuseCode => "/mcpServers",
            Self::OpenCode => "/mcp/servers",
        }
    }

    fn base_config(self) -> Value {
        match self {
            Self::ClaudeCode | Self::MuseCode => json!({
                "mcpServers": {
                    "demo": {
                        "type": "stdio",
                        "command": "demo-server",
                        "args": [format!("--token={CANARY_ARG}")],
                        "env": { "API_KEY": CANARY_ENV, "MODE": "fast" }
                    }
                },
                "otherSetting": true
            }),
            Self::OpenCode => json!({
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
            }),
        }
    }

    fn write_config(self, project: &TempDir, config: &Value) {
        std::fs::write(
            self.target_path(project),
            serde_json::to_string_pretty(config).unwrap(),
        )
        .unwrap();
    }

    pub(crate) fn write_populated(self, project: &TempDir) {
        self.write_config(project, &self.base_config());
    }

    /// A populated config without synthetic credentials, for CLI round trips
    /// that use the host OS keychain. The server carries no arguments or
    /// environment, so there is nothing a future scrub rule could store.
    pub(crate) fn write_no_secret_config(self, project: &TempDir) {
        let config = match self {
            Self::ClaudeCode | Self::MuseCode => json!({
                "mcpServers": {
                    "demo": {
                        "type": "stdio",
                        "command": "demo-server"
                    }
                },
                "otherSetting": true
            }),
            Self::OpenCode => json!({
                "$schema": "https://opencode.ai/config.json",
                "mcp": {
                    "servers": {
                        "demo": {
                            "type": "local",
                            "command": ["demo-server"]
                        }
                    }
                },
                "theme": "dark"
            }),
        };
        self.write_config(project, &config);
    }

    pub(crate) fn read_config(self, project: &TempDir) -> Value {
        let path = self.target_path(project);
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|err| panic!("{} is not valid JSON: {err}", path.display()))
    }

    pub(crate) fn server_entry(self, project: &TempDir, key: &str) -> Option<Value> {
        let config = self.read_config(project);
        let pointer = format!("{}/{key}", self.servers_pointer());
        config.pointer(&pointer).cloned()
    }

    /// `keychain:<account>` entries `connect` creates from the populated
    /// fixture config.
    pub(crate) fn secret_pairs(self) -> Vec<(&'static str, String)> {
        match self {
            Self::ClaudeCode | Self::MuseCode => vec![
                ("demo/API_KEY", CANARY_ENV.to_string()),
                ("demo/TOKEN", format!("--token={CANARY_ARG}")),
            ],
            Self::OpenCode => vec![
                ("demo/API_KEY", CANARY_ENV.to_string()),
                ("demo/API_KEY_2", CANARY_ARG.to_string()),
            ],
        }
    }

    pub(crate) fn assert_store_seeded(self, store: &InMemorySecretStore) {
        for (account, value) in self.secret_pairs() {
            assert_eq!(
                stored(store, account).as_deref(),
                Some(value.as_str()),
                "{} keychain account {account}",
                self.name()
            );
        }
    }

    pub(crate) fn assert_store_untouched(self, store: &InMemorySecretStore) {
        for (account, _) in self.secret_pairs() {
            assert_eq!(
                stored(store, account),
                None,
                "{} wrote keychain account {account}",
                self.name()
            );
        }
    }

    fn decode_entry(self, entry: &Value) -> (String, Vec<String>) {
        let strings = |value: &Value, field: &str| -> Vec<String> {
            value
                .as_array()
                .unwrap_or_else(|| panic!("{} '{field}' must be an array", self.name()))
                .iter()
                .map(|item| {
                    item.as_str()
                        .unwrap_or_else(|| panic!("{} '{field}' must hold strings", self.name()))
                        .to_string()
                })
                .collect()
        };
        match self {
            Self::ClaudeCode | Self::MuseCode => {
                let command = entry["command"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{} 'command' must be a string", self.name()))
                    .to_string();
                (command, strings(&entry["args"], "args"))
            }
            Self::OpenCode => {
                let mut command = strings(&entry["command"], "command");
                let program = command.remove(0);
                (program, command)
            }
        }
    }

    /// Decode the managed entry and check its exact executable, arguments and
    /// format-specific shape.
    pub(crate) fn assert_points_to_kalari(
        self,
        entry: &Value,
        project_root: &Path,
        db_path: &Path,
    ) {
        let object = entry
            .as_object()
            .unwrap_or_else(|| panic!("{} entry must be an object", self.name()));
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        match self {
            Self::ClaudeCode | Self::MuseCode => {
                assert_eq!(entry["type"], "stdio", "{}", self.name());
                assert_eq!(keys, ["args", "command", "type"], "{}", self.name());
            }
            Self::OpenCode => {
                assert_eq!(entry["type"], "local", "{}", self.name());
                assert_eq!(keys, ["command", "type"], "{}", self.name());
            }
        }
        let (command, args) = self.decode_entry(entry);
        let expected_exe = exe();
        assert!(
            same_executable(Path::new(&command), &expected_exe),
            "{} command was {command}, expected {}",
            self.name(),
            expected_exe.display()
        );
        let project = std::path::absolute(project_root).unwrap();
        let db = std::path::absolute(db_path).unwrap();
        assert_eq!(
            args,
            vec![
                "serve".to_string(),
                "--project".to_string(),
                project.to_string_lossy().into_owned(),
                "--db".to_string(),
                db.to_string_lossy().into_owned(),
            ],
            "{} launch args",
            self.name()
        );
    }

    fn unrelated_pointer(self) -> &'static str {
        match self {
            Self::ClaudeCode | Self::MuseCode => "/otherSetting",
            Self::OpenCode => "/theme",
        }
    }

    fn unrelated_replacement(self) -> Value {
        match self {
            Self::ClaudeCode | Self::MuseCode => json!(false),
            Self::OpenCode => json!("light"),
        }
    }

    pub(crate) fn assert_unrelated_original(self, config: &Value) {
        match self {
            Self::ClaudeCode | Self::MuseCode => {
                assert_eq!(config["otherSetting"], true, "{} otherSetting", self.name())
            }
            Self::OpenCode => {
                assert_eq!(config["$schema"], "https://opencode.ai/config.json");
                assert_eq!(config["theme"], "dark");
            }
        }
    }

    fn manual_server(self) -> Value {
        match self {
            Self::ClaudeCode | Self::MuseCode => {
                json!({ "type": "stdio", "command": "manual-server", "args": ["--serve"] })
            }
            Self::OpenCode => json!({ "type": "local", "command": ["manual-server", "--serve"] }),
        }
    }

    /// Change an unrelated setting, add an unrelated top-level field and add a
    /// direct server after `connect`.
    pub(crate) fn apply_hand_edit(self, project: &TempDir) {
        let mut config = self.read_config(project);
        let pointer = self.unrelated_pointer();
        *config.pointer_mut(pointer).unwrap() = self.unrelated_replacement();
        config["userEdit"] = json!({ "keep": true });
        config
            .pointer_mut(self.servers_pointer())
            .and_then(Value::as_object_mut)
            .unwrap()
            .insert("manual".to_string(), self.manual_server());
        self.write_config(project, &config);
    }

    pub(crate) fn assert_hand_edit_survived(self, project: &TempDir) {
        let config = self.read_config(project);
        let unrelated = config.pointer(self.unrelated_pointer()).cloned();
        assert_eq!(
            unrelated,
            Some(self.unrelated_replacement()),
            "{} unrelated setting",
            self.name()
        );
        assert_eq!(config["userEdit"]["keep"], true, "{}", self.name());
        let manual = config
            .pointer(&format!("{}/manual", self.servers_pointer()))
            .cloned();
        assert_eq!(
            manual,
            Some(self.manual_server()),
            "{} manual server",
            self.name()
        );
        assert!(
            config
                .pointer(&format!("{}/kalari", self.servers_pointer()))
                .is_none(),
            "{} kept managed entry",
            self.name()
        );
    }

    pub(crate) fn set_managed_command(self, project: &TempDir, command: &str) {
        let mut config = self.read_config(project);
        let entry = config
            .pointer_mut(&format!("{}/kalari", self.servers_pointer()))
            .unwrap_or_else(|| panic!("{} has no managed entry", self.name()));
        match self {
            Self::ClaudeCode | Self::MuseCode => entry["command"] = json!(command),
            Self::OpenCode => entry["command"][0] = json!(command),
        }
        self.write_config(project, &config);
    }

    pub(crate) fn assert_demo_restored(self, project: &TempDir, refilled: bool) {
        let mut expected = self.base_config();
        let pointer = format!("{}/demo", self.servers_pointer());
        let expected_demo = expected.pointer_mut(&pointer).unwrap();
        if !refilled {
            match self {
                Self::ClaudeCode | Self::MuseCode => {
                    expected_demo["env"]["API_KEY"] = json!("");
                    expected_demo["args"] = json!([""]);
                }
                Self::OpenCode => {
                    expected_demo["environment"]["API_KEY"] = json!("");
                    expected_demo["command"][2] = json!("");
                }
            }
        }
        let config = self.read_config(project);
        assert_eq!(
            config.pointer(&pointer),
            Some(&*expected_demo),
            "{} restored demo server",
            self.name()
        );
        if !refilled {
            assert_no_canary(
                &serde_json::to_string(&config).unwrap(),
                &format!("{} restored config", self.name()),
            );
        }
    }

    /// Malformed, structurally invalid and semantically invalid files paired
    /// with the error text each adapter should report. Every case embeds
    /// synthetic secrets.
    pub(crate) fn invalid_configs(self) -> Vec<(&'static str, String)> {
        match self {
            Self::ClaudeCode | Self::MuseCode => vec![
                (
                    "invalid JSON",
                    format!(
                        "{{\"mcpServers\": {{\"demo\": {{\"command\": \"demo-server\", \"env\": {{\"API_KEY\": \"{CANARY_ENV}\"}}"
                    ),
                ),
                (
                    "must be an object",
                    format!("{{\"mcpServers\": [\"{CANARY_ENV}\", \"{CANARY_ARG}\"]}}"),
                ),
                (
                    "not a local",
                    serde_json::to_string(&json!({
                        "mcpServers": {
                            "remote": {
                                "type": "http",
                                "url": "https://example.test/mcp",
                                "headers": { "Authorization": format!("Bearer {CANARY_ENV}") }
                            }
                        }
                    }))
                    .unwrap(),
                ),
            ],
            Self::OpenCode => vec![
                (
                    "invalid JSON",
                    format!(
                        "{{\"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\", \"{CANARY_ARG}\"], \"environment\": {{\"API_KEY\": \"{CANARY_ENV}\"}}"
                    ),
                ),
                (
                    "must be an object",
                    format!("{{\"mcp\": {{\"servers\": [\"{CANARY_ENV}\", \"{CANARY_ARG}\"]}}}}"),
                ),
                (
                    "non-empty list of strings",
                    serde_json::to_string(&json!({
                        "mcp": {
                            "servers": {
                                "demo": {
                                    "type": "local",
                                    "command": [],
                                    "environment": { "API_KEY": CANARY_ENV }
                                }
                            }
                        }
                    }))
                    .unwrap(),
                ),
            ],
        }
    }
}

fn same_executable(actual: &Path, expected: &Path) -> bool {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let actual = canonical(actual);
    let expected = canonical(expected);
    #[cfg(windows)]
    {
        actual
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        actual == expected
    }
}

pub(crate) fn write_claude_config(project: &TempDir) {
    AdapterFixture::ClaudeCode.write_populated(project);
}

pub(crate) fn write_opencode_config(project: &TempDir) {
    AdapterFixture::OpenCode.write_populated(project);
}

pub(crate) fn connect_fixture(
    fixture: AdapterFixture,
    project: &TempDir,
    state: &Path,
    assume_yes: bool,
    input: &str,
    store: &dyn SecretStore,
) -> (Result<(), String>, String) {
    run_connect_with_store(project, state, fixture.name(), assume_yes, input, store)
}

pub(crate) fn restore_fixture(
    fixture: AdapterFixture,
    project: &TempDir,
    state: &Path,
    store: &dyn SecretStore,
    input: &str,
) -> (Result<(), String>, String) {
    run_disconnect_with(project, state, fixture.name(), store, input)
}

/// Common read-only bypass runner for an isolated fixture.
pub(crate) fn detect_fixture(
    fixture: AdapterFixture,
    project: &TempDir,
    state: &Path,
    home: Option<&Path>,
) -> kalari_cli::adapters::BypassReport {
    let db = state.join("kalari.db");
    let exe = exe();
    let context = kalari_cli::adapters::BypassContext {
        project_root: project.path(),
        state_dir: state,
        home,
        opencode_config_dir: None,
        muse_config_dir: None,
        db_path: Some(&db),
        exe: Some(&exe),
    };
    kalari_cli::adapters::adapter_for(fixture.name())
        .unwrap_or_else(|err| panic!("{} fixture adapter missing: {err}", fixture.name()))
        .detect_bypasses(&context)
        .unwrap_or_else(|err| panic!("{} bypass detection failed: {err}", fixture.name()))
}

/// Connect a populated fixture with a fresh isolated state directory and store.
pub(crate) fn connect_populated_fixture(
    fixture: AdapterFixture,
    project: &TempDir,
) -> (PathBuf, InMemorySecretStore) {
    let state = state_dir(project);
    std::fs::create_dir_all(&state).unwrap();
    fixture.write_populated(project);
    let store = InMemorySecretStore::default();
    let (result, output) = connect_fixture(fixture, project, &state, true, "", &store);
    result.unwrap_or_else(|err| panic!("{} connect failed: {err}\n{output}", fixture.name()));
    assert_no_canary(&output, &format!("{} connect output", fixture.name()));
    (state, store)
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
