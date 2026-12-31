//! `kalari migrate-data` through the real binary, and the steps it will be
//! built from through the library.

use kalari_cli::adapters::{BypassContext, Rebind, TargetPatch, inspect_routes};
use kalari_cli::migration::{
    Companion, MigrationPlan, PreviewRequest, lock_plan, plan_migration, prepare_rebind,
    stage_companions,
};
use kalari_core::{HistoryQuery, sha256_hex};
use kalari_skills::archive::SkillPackage;
use kalari_skills::store::SkillStore;
use kalari_storage::{
    AdvisoryLock, Database, LEASE_FILE, LOCK_FILE, Lease, MigrationLease, inspect_catalog,
    stage_catalog,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const CANARY: &str = "canary-secret-51d0e7";

/// Isolated profile with one project folder and no Kalari state.
struct Profile {
    _dir: TempDir,
    root: PathBuf,
    env: BTreeMap<&'static str, PathBuf>,
}

impl Profile {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        // CI temp paths can be aliases, while the preview prints resolved roots.
        let root = dir.path().canonicalize().unwrap();
        let root = match root.to_str().unwrap().strip_prefix(r"\\?\") {
            Some(plain) => PathBuf::from(plain),
            None => root,
        };
        for name in ["home", "project"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let env = BTreeMap::from([
            ("HOME", root.join("home")),
            ("USERPROFILE", root.join("home")),
            ("LOCALAPPDATA", root.join("data")),
            ("XDG_DATA_HOME", root.join("data")),
            ("XDG_CONFIG_HOME", root.join("xdg-config")),
        ]);
        Self {
            _dir: dir,
            root,
            env,
        }
    }

    /// A legacy installation with a rule file, one skill and both agents connected.
    fn with_legacy() -> Self {
        let profile = Self::new();
        profile.install(&profile.legacy_db());
        profile
    }

    fn install(&self, db_path: &Path) {
        let root = db_path.parent().unwrap();
        let digest = "ab".repeat(32);
        std::fs::create_dir_all(root.join("skills").join(&digest)).unwrap();
        std::fs::write(root.join("config.toml"), "version = 1\n").unwrap();
        Database::open(db_path)
            .unwrap()
            .connection()
            .execute_batch(&format!(
                "INSERT INTO approved_servers VALUES ('demo', 'h', '{{}}', NULL, NULL, 'approved', 1);
                 INSERT INTO approved_tools (server_name, tool_name, status)
                   VALUES ('demo', 'a', 'approved'), ('demo', 'b', 'new_held');
                 INSERT INTO installed_skills VALUES ('s', 'r', 'p', 'c', '{digest}', 1);
                 INSERT INTO skill_versions VALUES ('s', 'c', '{digest}', 1);
                 INSERT INTO activity_events (ts, session_id, project_root, event_kind, outcome)
                   VALUES (1, 's', 'p', 'call', 'ok'), (2, 's', 'p', 'call', 'ok');"
            ))
            .unwrap();
        std::fs::write(
            self.claude_config(),
            r#"{"mcpServers":{"demo":{"command":"demo-server"}}}"#,
        )
        .unwrap();
        for agent in ["claude-code", "opencode"] {
            self.connect(agent, db_path);
        }
    }

    fn connect(&self, agent: &str, db_path: &Path) {
        let output = self.kalari(&[
            "connect",
            agent,
            "--project",
            self.root.join("project").to_str().unwrap(),
            "--db",
            db_path.to_str().unwrap(),
            "--yes",
        ]);
        assert!(output.status.success(), "{output:?}");
    }

    fn legacy_db(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.root
                .join("home/Library/Application Support/kalari/kalari.db")
        } else {
            self.root.join("data").join("kalari").join("kalari.db")
        }
    }

    fn new_root(&self) -> PathBuf {
        self.root.join("home").join(".kalari")
    }

    fn claude_config(&self) -> PathBuf {
        self.root.join("project").join(".mcp.json")
    }

    fn opencode_config(&self) -> PathBuf {
        self.root.join("project").join("opencode.json")
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&self.root)
            .env_remove("KALARI_DB_PATH")
            .env_remove("LOCALAPPDATA")
            .env_remove("XDG_DATA_HOME")
            .envs(&self.env);
        command
    }

    fn kalari(&self, args: &[&str]) -> Output {
        let mut child = self
            .command(env!("CARGO_BIN_EXE_kalari"), args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that waits for a lock must fail the test, not hang it.
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{args:?} did not finish");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        child.wait_with_output().unwrap()
    }

    /// Start a command that keeps running, returning once `ready` is printed.
    fn start(&self, args: &[&str], input: &str, ready: &str) -> Running {
        let mut running = Running(
            self.command(env!("CARGO_BIN_EXE_kalari"), args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdin = running.0.stdin.as_mut().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        let mut stdout = running.0.stdout.take().unwrap();
        let mut printed = String::new();
        let mut chunk = [0; 4096];
        while !printed.contains(ready) {
            let read = stdout.read(&mut chunk).unwrap();
            assert!(read > 0, "{args:?} ended early: {printed}");
            printed.push_str(&String::from_utf8_lossy(&chunk[..read]));
        }
        // Keep the pipe open, so the command can go on printing.
        running.0.stdout = Some(stdout);
        running
    }

    fn new_db(&self) -> PathBuf {
        self.new_root().join("kalari.db")
    }

    /// Ask to migrate and require a refusal that changes no data.
    fn refused_to_migrate(&self) -> String {
        let before = tree(self.legacy_db().parent().unwrap());
        let project = tree(&self.root.join("project"));
        let output = self.kalari(&["migrate-data"]);
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(tree(self.legacy_db().parent().unwrap()), before);
        assert_eq!(tree(&self.root.join("project")), project);
        assert!(!self.new_db().exists());
        String::from_utf8(output.stderr).unwrap()
    }

    /// Preview and check that not a single file or folder changed.
    fn preview(&self, extra: &[&str]) -> (bool, String, String) {
        let before = tree(&self.root);
        let output = self.kalari(&[&["migrate-data", "--dry-run"], extra].concat());
        assert_eq!(tree(&self.root), before, "the preview changed the disk");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!format!("{stdout}{stderr}").contains(CANARY));
        (output.status.success(), stdout, stderr)
    }

    fn rejected(&self, extra: &[&str], mentions: &[&str]) {
        let (success, stdout, stderr) = self.preview(extra);
        assert!(!success && stdout.is_empty(), "{stdout}{stderr}");
        for text in mentions {
            assert!(stderr.contains(text), "missing {text:?} in: {stderr}");
        }
    }

    /// Preview an installation that has a problem, returning the report.
    fn blocked(&self) -> String {
        let (success, stdout, stderr) = self.preview(&[]);
        assert!(!success, "{stdout}");
        assert!(stderr.contains("blocker"), "{stderr}");
        stdout
    }
}

struct Running(Child);

impl Running {
    /// Close its input, which ends every kind of command used here.
    fn finish(mut self) {
        drop(self.0.stdin.take());
        self.0.wait().unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Every path below `root`, with the contents of files. Lock files are left
/// out: they hold no data, and commands create them when they are missing.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.ends_with(LEASE_FILE) || path.ends_with(LOCK_FILE) {
            continue;
        }
        if path.is_dir() {
            found.extend(tree(&path));
            found.insert(path, None);
        } else {
            found.insert(path.clone(), Some(std::fs::read(path).unwrap()));
        }
    }
    found
}

fn edit_json(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    edit(&mut value);
    std::fs::write(path, value.to_string()).unwrap();
}

/// The report line that names `path`.
fn line_for<'a>(report: &'a str, path: &Path) -> &'a str {
    let path = path.to_str().unwrap();
    report
        .lines()
        .find(|line| line.contains(path))
        .unwrap_or_else(|| panic!("{path} is missing from:\n{report}"))
}

#[test]
fn a_legacy_installation_is_listed_with_every_file_and_agent_route() {
    let profile = Profile::with_legacy();
    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "{stdout}{stderr}");

    let legacy_db = profile.legacy_db();
    let legacy = legacy_db.parent().unwrap();
    line_for(&stdout, &profile.new_root().join("kalari.db"));
    for name in ["config.toml", "managed-configs.json"] {
        line_for(&stdout, &legacy.join(name));
    }
    line_for(&stdout, &legacy.join("skills").join("ab".repeat(32)));
    let backups: Vec<_> = std::fs::read_dir(legacy.join("backups")).unwrap().collect();
    assert_eq!(backups.len(), 1);
    for backup in backups {
        line_for(&stdout, &backup.unwrap().path());
    }
    for count in [
        "1 server (0 held)",
        "2 tools (1 held)",
        "1 skill (1 version)",
        "2 history events",
    ] {
        assert!(stdout.contains(count), "missing {count:?} in:\n{stdout}");
    }

    for (path, route) in [
        (profile.claude_config(), "claude-code mcpServers.kalari"),
        (profile.opencode_config(), "opencode mcp.servers.kalari"),
    ] {
        let line = line_for(&stdout, &path);
        let revision = &kalari_core::sha256_hex(&std::fs::read(&path).unwrap())[..12];
        for text in ["ready", route, revision] {
            assert!(line.contains(text), "missing {text:?} in: {line}");
        }
    }
    assert!(stdout.contains("Blockers: none"), "{stdout}");
}

#[test]
fn an_explicit_source_works_without_a_legacy_location() {
    let mut profile = Profile::new();
    let db = profile.root.join("moved").join("kalari.db");
    profile.install(&db);
    profile.env.remove("LOCALAPPDATA");
    profile.env.remove("XDG_DATA_HOME");

    let (success, stdout, stderr) = profile.preview(&["--from", db.to_str().unwrap()]);
    assert!(success, "{stdout}{stderr}");
    line_for(&stdout, &db);
    assert!(line_for(&stdout, &profile.claude_config()).contains("ready"));
}

#[test]
fn a_running_session_does_not_hide_its_latest_changes() {
    let profile = Profile::with_legacy();
    let session = Database::open(profile.legacy_db()).unwrap();
    session
        .connection()
        .execute_batch("DELETE FROM activity_events WHERE ts = 1")
        .unwrap();

    // Another process holds the files, so only the list of paths is compared.
    let paths = || tree(&profile.root).into_keys().collect::<Vec<_>>();
    let before = paths();
    let output = profile.kalari(&["migrate-data", "--dry-run"]);
    assert_eq!(paths(), before);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("1 history event"), "{stdout}");
    assert!(!stdout.contains("2 history events"), "{stdout}");
}

#[test]
fn a_relative_source_is_rejected() {
    let profile = Profile::with_legacy();
    profile.rejected(&["--from", "data/kalari.db"], &["data/kalari.db"]);
}

#[test]
fn overlapping_roots_are_rejected() {
    let profile = Profile::with_legacy();
    let new_root = profile.new_root();
    let above = profile.root.join("home").join("kalari.db");
    std::fs::write(&above, "").unwrap();
    for source in [
        above,
        new_root.join("kalari.db"),
        new_root.join("old").join("kalari.db"),
    ] {
        profile.rejected(
            &["--from", source.to_str().unwrap()],
            &[
                source.parent().unwrap().to_str().unwrap(),
                new_root.to_str().unwrap(),
                "overlap",
            ],
        );
    }
}

#[test]
fn a_destination_that_is_in_use_is_rejected() {
    for name in ["kalari.db", "config.toml", "notes.txt"] {
        let profile = Profile::with_legacy();
        std::fs::create_dir(profile.new_root()).unwrap();
        let occupied = profile.new_root().join(name);
        std::fs::write(&occupied, "").unwrap();
        profile.rejected(&[], &[occupied.to_str().unwrap()]);
    }

    let profile = Profile::with_legacy();
    std::fs::create_dir(profile.new_root()).unwrap();
    for name in [LOCK_FILE, LEASE_FILE] {
        std::fs::write(profile.new_root().join(name), "").unwrap();
    }
    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "a leftover lock holds no data: {stdout}{stderr}");
}

#[test]
fn a_missing_or_partial_source_is_rejected() {
    let profile = Profile::new();
    let legacy = profile.legacy_db();
    profile.rejected(&[], &[legacy.to_str().unwrap(), "--from"]);
    let absent = profile.root.join("absent").join("kalari.db");
    let absent = absent.to_str().unwrap();
    profile.rejected(&["--from", absent], &[absent]);

    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(legacy.with_file_name("config.toml"), "").unwrap();
    profile.rejected(&[], &[legacy.parent().unwrap().to_str().unwrap()]);
}

#[test]
fn an_environment_override_makes_the_source_ambiguous() {
    let mut profile = Profile::with_legacy();
    let legacy = profile.legacy_db();
    let legacy = legacy.to_str().unwrap();
    let other = profile.root.join("other.db");
    profile.env.insert("KALARI_DB_PATH", other.clone());
    profile.rejected(&[], &["KALARI_DB_PATH", other.to_str().unwrap()]);
    profile.rejected(&["--from", legacy], &["KALARI_DB_PATH", legacy]);

    // Naming the same database twice is clear, but the variable outlives the move.
    profile.env.insert("KALARI_DB_PATH", legacy.into());
    let (success, stdout, stderr) = profile.preview(&["--from", legacy]);
    assert!(success, "{stdout}{stderr}");
    assert!(stdout.contains("KALARI_DB_PATH"), "{stdout}");
}

#[test]
fn entries_that_no_longer_match_their_record_block_the_move() {
    let profile = Profile::with_legacy();
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["kalari"]["env"] = json!({ "TOKEN": CANARY });
    });
    std::fs::remove_file(profile.opencode_config()).unwrap();
    let report = profile.blocked();
    for path in [profile.claude_config(), profile.opencode_config()] {
        let line = line_for(&report, &path);
        assert!(line.contains("blocked"), "{line}");
    }
}

#[test]
fn an_entry_edited_without_changing_its_database_blocks_the_move() {
    let profile = Profile::with_legacy();
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["kalari"]["args"][2] = json!(profile.root.join("home"));
    });
    let report = profile.blocked();
    let line = line_for(&report, &profile.claude_config());
    assert!(line.contains("blocked"), "{line}");
    assert!(line.contains("changed since"), "{line}");
}

#[test]
fn other_settings_in_an_agent_config_do_not_block_the_move() {
    let profile = Profile::with_legacy();
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["mine"] = json!({ "command": "x", "env": { "TOKEN": CANARY } });
    });
    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "{stdout}{stderr}");
    assert!(line_for(&stdout, &profile.claude_config()).contains("ready"));
}

#[test]
fn an_entry_that_starts_another_database_is_left_alone() {
    let profile = Profile::with_legacy();
    let other = profile.root.join("work").join("kalari.db");
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["kalari"]["args"][4] = json!(other);
    });
    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "{stdout}{stderr}");
    let line = line_for(&stdout, &profile.claude_config());
    assert!(line.contains("keep"), "{line}");
    assert!(line.contains(other.to_str().unwrap()), "{line}");
}

#[test]
fn damaged_companions_block_the_move() {
    let legacy = |profile: &Profile, name: &str| profile.legacy_db().with_file_name(name);

    let profile = Profile::with_legacy();
    let package = legacy(&profile, "skills").join("ab".repeat(32));
    std::fs::remove_dir(&package).unwrap();
    line_for(&profile.blocked(), &package);

    let profile = Profile::with_legacy();
    let config = legacy(&profile, "config.toml");
    std::fs::write(&config, format!("token = \"{CANARY}\" oops")).unwrap();
    line_for(&profile.blocked(), &config);

    let profile = Profile::with_legacy();
    let sidecar = legacy(&profile, "managed-configs.json");
    std::fs::write(&sidecar, format!("{{\"token\": \"{CANARY}\"")).unwrap();
    let report = profile.blocked();
    line_for(&report, &sidecar);
    assert_eq!(report.matches("  not checked").count(), 2, "{report}");
    assert!(!report.contains("none"), "{report}");

    let profile = Profile::with_legacy();
    Database::open(profile.legacy_db())
        .unwrap()
        .connection()
        .execute_batch("UPDATE skill_versions SET content_digest = '../../project'")
        .unwrap();
    let report = profile.blocked();
    assert!(
        report.contains("digest '../../project' is not valid"),
        "{report}"
    );

    let profile = Profile::with_legacy();
    std::fs::remove_dir_all(legacy(&profile, "backups")).unwrap();
    let report = profile.blocked();
    let line = line_for(&report, &profile.claude_config());
    assert!(
        line.contains("blocked") && line.contains("backup"),
        "{line}"
    );
}

#[test]
fn a_sidecar_cannot_point_the_preview_outside_its_folders() {
    let profile = Profile::with_legacy();
    let outside = profile.root.join("outside.json");
    std::fs::write(&outside, CANARY).unwrap();
    let forged = format!("{}\nBlockers: none", outside.display());
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            sidecar["entries"][0]["backup_path"] = json!(outside);
            sidecar["entries"][1]["target_path"] = json!(forged);
        },
    );
    let report = profile.blocked();
    let blocked = |line: &&str| line.contains("blocked") && line.contains("outside.json");
    assert_eq!(report.lines().filter(blocked).count(), 2, "{report}");
    assert!(!report.lines().any(|line| line == "Blockers: none"));
}

#[test]
fn unmanaged_entries_that_start_the_source_are_listed_for_manual_update() {
    let profile = Profile::with_legacy();
    let global = profile.root.join("home").join(".claude.json");
    let entry = json!({
        "command": "kalari",
        "args": ["serve", "--db", profile.legacy_db()],
        "env": { "TOKEN": CANARY }
    });
    let config = json!({ "mcpServers": { "by-hand": entry, "unrelated": { "command": "x" } } });
    std::fs::write(&global, config.to_string()).unwrap();
    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "{stdout}{stderr}");
    assert!(line_for(&stdout, &global).contains("mcpServers.by-hand"));
    assert!(!stdout.contains("unrelated"), "{stdout}");

    // A file that cannot be read may hide such an entry, so it is named too.
    std::fs::write(&global, format!("{{ \"token\": {CANARY}")).unwrap();
    let (_, stdout, _) = profile.preview(&[]);
    line_for(&stdout, &global);
}

/// `claude mcp add` writes here unless told otherwise.
#[test]
fn entries_added_for_one_project_in_the_global_claude_config_are_listed() {
    let profile = Profile::with_legacy();
    let global = profile.root.join("home").join(".claude.json");
    let entry = json!({ "command": "kalari", "args": ["serve", "--db", profile.legacy_db()] });
    let config = json!({ "projects": {
        "/work/app": { "mcpServers": { "by-hand": entry } },
        "/work/none": {}
    } });
    std::fs::write(&global, config.to_string()).unwrap();
    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "{stdout}{stderr}");
    let line = line_for(&stdout, &global);
    assert!(
        line.contains("projects['/work/app'].mcpServers.by-hand"),
        "{line}"
    );
}

#[test]
fn hand_written_entries_are_found_when_no_agent_was_ever_connected() {
    let profile = Profile::new();
    let db = profile.legacy_db();
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    drop(Database::open(&db).unwrap());
    let global = profile.root.join("home").join(".claude.json");
    let config = json!({ "mcpServers": { "by-hand": {
        "command": "kalari",
        "args": ["serve", format!("--db={}", db.display())]
    } } });
    std::fs::write(&global, config.to_string()).unwrap();

    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "{stdout}{stderr}");
    assert!(line_for(&stdout, &global).contains("mcpServers.by-hand"));
}

#[cfg(unix)]
#[test]
fn linked_companions_block_the_move() {
    for name in ["kalari.db", "config.toml", "managed-configs.json", "skills"] {
        let profile = Profile::with_legacy();
        let path = profile.legacy_db().with_file_name(name);
        let elsewhere = profile.root.join("elsewhere");
        std::fs::rename(&path, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let report = profile.blocked();
        let is_blocker = |line: &str| line.contains(name) && line.contains("is a link");
        assert!(report.lines().any(is_blocker), "{name}: {report}");
    }
}

#[cfg(unix)]
#[test]
fn errors_cannot_control_the_terminal() {
    let profile = Profile::with_legacy();
    std::fs::create_dir(profile.new_root()).unwrap();
    std::fs::write(profile.new_root().join("a\u{1b}[2J\nb"), "").unwrap();
    let (_, _, stderr) = profile.preview(&[]);
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
}

#[test]
fn migrating_an_idle_installation_stops_before_moving_anything() {
    let profile = Profile::with_legacy();
    let message = profile.refused_to_migrate();
    assert!(message.contains("--dry-run"), "{message}");
    assert!(!message.contains("in use"), "{message}");
    // What it leaves behind does not get in the way of a later attempt.
    let (success, stdout, stderr) = profile.preview(&[]);
    assert!(success, "{stdout}{stderr}");
}

#[test]
fn sessions_share_a_catalog_and_keep_a_migration_out() {
    let profile = Profile::with_legacy();
    let project = profile.root.join("project");
    let messages = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "test", "version": "1" }
        } }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    ];
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    let legacy_db = profile.legacy_db();
    let serve = |db: &[&str]| {
        let args = [&["serve", "--project", project.to_str().unwrap()], db].concat();
        // Listing the approved tool shows that the session can use the catalog.
        profile.start(&args, &input, "demo__a")
    };
    let by_default = serve(&[]);
    let explicit = serve(&["--db", legacy_db.to_str().unwrap()]);

    for session in [by_default, explicit] {
        let message = profile.refused_to_migrate();
        assert!(message.contains("in use"), "{message}");
        let (previewed, _, stderr) = profile.preview(&[]);
        assert!(previewed, "{stderr}");
        session.finish();
    }
    assert!(!profile.refused_to_migrate().contains("in use"));
}

#[test]
fn a_command_waiting_for_an_answer_keeps_a_migration_out() {
    let profile = Profile::with_legacy();
    let other = profile.root.join("other");
    std::fs::create_dir(&other).unwrap();
    for (args, prompt) in [
        (&["review"][..], "demo"),
        (
            &["connect", "opencode", "--project", other.to_str().unwrap()],
            "Apply this configuration change?",
        ),
    ] {
        let waiting = profile.start(args, "", prompt);
        let message = profile.refused_to_migrate();
        assert!(message.contains("in use"), "{args:?}: {message}");
        waiting.finish();
    }
    assert!(!profile.refused_to_migrate().contains("in use"));
}

#[test]
fn ordinary_commands_are_refused_during_a_migration() {
    let profile = Profile::with_legacy();
    let spec = profile.root.join("server.json");
    std::fs::write(&spec, r#"{"mcpServers":{"x":{"command":"x"}}}"#).unwrap();
    let legacy_db = profile.legacy_db();
    std::fs::create_dir(profile.new_root()).unwrap();
    let migration = MigrationLease::acquire(&legacy_db, &profile.new_db()).unwrap();

    let project = profile.root.join("project");
    let project = project.to_str().unwrap();
    let before = tree(&profile.root);
    for args in [
        &["add", spec.to_str().unwrap(), "--yes"][..],
        &["serve", "--project", project],
        &["review"],
        &["skill", "list"],
        &["history"],
        &["connect", "claude-code", "--project", project, "--yes"],
        &["disconnect", "opencode", "--restore", "--project", project],
    ] {
        for db in [&legacy_db, &profile.new_db()] {
            if args == ["history"] && !db.exists() {
                continue; // It reports that there is no history and opens nothing.
            }
            let output = profile.kalari(&[args, &["--db", db.to_str().unwrap()]].concat());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{args:?}: {output:?}");
            assert!(stderr.contains("being migrated"), "{args:?}: {stderr}");
        }
    }
    assert_eq!(tree(&profile.root), before);
    // A preview only reads, so it still works.
    assert!(profile.preview(&[]).0);

    drop(migration);
    assert!(profile.kalari(&["history"]).status.success());
}

#[test]
fn a_destination_in_use_leaves_the_source_free() {
    let profile = Profile::with_legacy();
    std::fs::create_dir(profile.new_root()).unwrap();
    for hold in [true, false] {
        let _session = hold.then(|| Lease::shared(&profile.new_db()).unwrap());
        let _writer =
            (!hold).then(|| AdvisoryLock::acquire(profile.new_root().join(LOCK_FILE)).unwrap());
        // Asked for in this process, so nothing but the error releases it.
        let refused = MigrationLease::acquire(&profile.legacy_db(), &profile.new_db());
        assert!(refused.unwrap_err().to_string().contains("in use"));
        assert!(profile.kalari(&["history"]).status.success());

        let message = profile.refused_to_migrate();
        let new_root = profile.new_root();
        let named = format!("'{}'", new_root.display());
        assert!(message.contains(&named), "{message}");
    }
}

/// Child half of the test below, which needs an isolated profile.
#[test]
fn change_the_source_before_locking_in_child() {
    let Some(config) = std::env::var_os("KALARI_TEST_CHANGE_CONFIG") else {
        return;
    };
    let request = PreviewRequest {
        from: None,
        home: None,
        opencode_config_dir: None,
    };
    let plan = plan_migration(&request).unwrap();
    std::fs::create_dir(plan.destination.parent().unwrap()).unwrap();
    drop(lock_plan(&request, &plan).unwrap());
    std::fs::write(config, "version = 1\n# edited\n").unwrap();
    let message = lock_plan(&request, &plan).unwrap_err();
    assert!(message.contains("changed"), "{message}");
}

#[test]
fn a_source_that_changed_since_the_preview_is_not_migrated() {
    let profile = Profile::with_legacy();
    let output = profile
        .command(
            std::env::current_exe().unwrap(),
            &["--exact", "change_the_source_before_locking_in_child"],
        )
        .env(
            "KALARI_TEST_CHANGE_CONFIG",
            profile.legacy_db().with_file_name("config.toml"),
        )
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    // The child really ran its half.
    let config = std::fs::read_to_string(profile.legacy_db().with_file_name("config.toml"));
    assert!(config.unwrap().contains("edited"));
}

/// Leave the legacy catalog as a killed session does: its last changes are
/// committed, but only in the write-ahead log.
fn interrupt_session(profile: &Profile) {
    let db_path = profile.legacy_db();
    let session = Database::open(&db_path).unwrap();
    session
        .connection()
        .execute_batch(
            "UPDATE approved_servers SET status = 'changed_held', pending_hash = 'p',
               pending_command_json = '{}';
             INSERT INTO approved_tools (server_name, tool_name, status, pending_description)
               VALUES ('demo', 'late', 'new_held', 'held while interrupted');
             INSERT INTO skill_versions VALUES ('s', 'c0', 'd0', 1);
             INSERT INTO activity_events (ts, session_id, project_root, event_kind, outcome)
               VALUES (3, 'late', 'p', 'call', 'started');",
        )
        .unwrap();
    let files = ["kalari.db", "kalari.db-wal", "kalari.db-shm"].map(|name| {
        let path = db_path.with_file_name(name);
        let bytes = std::fs::read(&path).unwrap();
        (path, bytes)
    });
    drop(session);
    for (path, bytes) in files {
        std::fs::write(path, bytes).unwrap();
    }
}

fn lock_both(profile: &Profile) -> MigrationLease {
    std::fs::create_dir_all(profile.new_root()).unwrap();
    MigrationLease::acquire(&profile.legacy_db(), &profile.new_db()).unwrap()
}

#[test]
fn staging_keeps_changes_that_are_only_in_the_write_ahead_log() {
    let profile = Profile::with_legacy();
    interrupt_session(&profile);
    let source = profile.legacy_db();
    // Copying the main file alone would lose them.
    let naive = profile.root.join("naive.db");
    std::fs::copy(&source, &naive).unwrap();
    assert_eq!(inspect_catalog(&naive).unwrap().history_events, 2);

    let lease = lock_both(&profile);
    let before = tree(source.parent().unwrap());
    let staged = stage_catalog(&lease, &source, &profile.new_db(), "op-1").unwrap();

    assert_eq!(tree(source.parent().unwrap()), before);
    assert_eq!(staged, profile.new_root().join(".staging-op-1/kalari.db"));
    let files = std::fs::read_dir(staged.parent().unwrap()).unwrap();
    assert_eq!(files.count(), 1, "a snapshot is one self-contained file");
    assert!(!profile.new_db().exists());

    let copy = Database::open(&staged).unwrap();
    let held = copy.list_pending_tools(None).unwrap();
    let held: Vec<_> = held.iter().map(|tool| tool.tool_name.as_str()).collect();
    assert_eq!(held, ["b", "late"]);
    assert_eq!(copy.list_pending_servers(None).unwrap().len(), 1);
    let events = copy
        .query_activity_events(&HistoryQuery::default())
        .unwrap();
    let mut sessions: Vec<_> = events.iter().map(|e| (e.ts, &*e.session_id)).collect();
    sessions.sort();
    assert_eq!(sessions, [(1, "s"), (2, "s"), (3, "late")]);
    drop(copy);
    assert_eq!(inspect_catalog(&staged).unwrap().skill_versions, 2);
}

/// Try to stage and require an error that changes neither folder.
fn refused_to_stage(profile: &Profile, operation_id: &str) -> String {
    let lease = lock_both(profile);
    let before = tree(&profile.root);
    let result = stage_catalog(
        &lease,
        &profile.legacy_db(),
        &profile.new_db(),
        operation_id,
    );
    let message = result.expect_err("staging succeeded").to_string();
    assert_eq!(tree(&profile.root), before, "{message}");
    message
}

#[test]
fn a_damaged_source_is_not_staged() {
    let constraint = Profile::with_legacy();
    // Readable and countable, so only an integrity check notices.
    Database::open(constraint.legacy_db())
        .unwrap()
        .connection()
        .execute_batch(
            "PRAGMA ignore_check_constraints = ON; UPDATE approved_tools SET status = 'bogus';",
        )
        .unwrap();
    let message = refused_to_stage(&constraint, "op1");
    assert!(message.contains("integrity"), "{message}");
    assert!(message.contains("kalari.db"), "{message}");

    let truncated = Profile::with_legacy();
    let bytes = std::fs::read(truncated.legacy_db()).unwrap();
    std::fs::write(truncated.legacy_db(), &bytes[..bytes.len() / 2]).unwrap();
    let message = refused_to_stage(&truncated, "op1");
    assert!(message.contains("kalari.db"), "{message}");
}

#[test]
fn a_missing_source_is_reported_and_not_created() {
    let profile = Profile::with_legacy();
    std::fs::remove_file(profile.legacy_db()).unwrap();
    let message = refused_to_stage(&profile, "op1");
    assert!(message.contains("no database at"), "{message}");
}

#[test]
fn only_databases_held_by_the_migration_are_staged() {
    let profile = Profile::with_legacy();
    let lease = lock_both(&profile);
    let (source, destination) = (profile.legacy_db(), profile.new_db());
    let other = profile.root.join("project").join("kalari.db");
    std::fs::copy(&source, &other).unwrap();
    let before = tree(&profile.root);
    for (from, to) in [(&other, &destination), (&source, &other)] {
        let message = stage_catalog(&lease, from, to, "op1").unwrap_err();
        let message = message.to_string();
        assert!(message.contains("not part of this migration"), "{message}");
        assert_eq!(tree(&profile.root), before);
    }
}

#[test]
fn an_operation_id_cannot_name_a_folder_elsewhere() {
    let profile = Profile::with_legacy();
    for id in ["", "x/../../escaped", r"x\..\..\escaped", "a.b", "a b"] {
        let message = refused_to_stage(&profile, id);
        assert!(message.contains("operation ID"), "{id}: {message}");
    }
}

#[test]
fn a_folder_left_by_another_operation_is_never_touched() {
    let profile = Profile::with_legacy();
    let folder = profile.new_root().join(".staging-op1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("kalari.db"), "someone else's").unwrap();
    let message = refused_to_stage(&profile, "op1");
    assert!(message.contains(".staging-op1"), "{message}");
}

#[cfg(unix)]
#[test]
fn a_staged_catalog_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let profile = Profile::with_legacy();
    let lease = lock_both(&profile);
    let staged = stage_catalog(&lease, &profile.legacy_db(), &profile.new_db(), "op1").unwrap();
    let folder = std::fs::metadata(staged.parent().unwrap()).unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o700);
}

/// Child half of the test below, which limits what this process can write.
#[cfg(unix)]
#[test]
fn stage_without_space_in_child() {
    let paths = ["KALARI_TEST_SOURCE", "KALARI_TEST_DESTINATION"].map(std::env::var_os);
    let [Some(source), Some(destination)] = paths.map(|path| path.map(PathBuf::from)) else {
        return;
    };
    let lease = MigrationLease::acquire(&source, &destination).unwrap();
    let message = stage_catalog(&lease, &source, &destination, "op1").unwrap_err();
    println!("refused: {message}");
}

#[cfg(unix)]
#[test]
fn a_destination_that_cannot_hold_the_copy_leaves_the_source_in_charge() {
    let profile = Profile::with_legacy();
    interrupt_session(&profile);
    std::fs::create_dir(profile.new_root()).unwrap();
    // Taking the leases creates their files, which is not under test.
    drop(lock_both(&profile));
    let before = tree(&profile.root);
    let test = std::env::current_exe().unwrap();
    let output = profile
        .command(
            "sh",
            &[
                "-c",
                // Ignoring the signal turns the limit into a write error.
                "trap '' XFSZ; ulimit -f 8; exec \"$@\"",
                "sh",
                test.to_str().unwrap(),
                "--exact",
                "stage_without_space_in_child",
                "--nocapture",
            ],
        )
        .env("KALARI_TEST_SOURCE", profile.legacy_db())
        .env("KALARI_TEST_DESTINATION", profile.new_db())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout.contains("refused: ") && stdout.contains("cannot write"),
        "{stdout}"
    );
    assert_eq!(tree(&profile.root), before);
    assert!(profile.kalari(&["history"]).status.success());
}

/// A companion file with the revision its bytes have now.
fn file_companion(path: &Path) -> Companion {
    Companion {
        path: path.to_path_buf(),
        expected_revision: Some(sha256_hex(&std::fs::read(path).unwrap())),
    }
}

fn collect_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, found);
        } else {
            found.push(path);
        }
    }
}

/// Store a real skill package in the legacy profile and point its catalog at
/// it, returning the content digest. The default fixture package is an empty
/// folder, which has no matching digest to verify.
fn install_skill(profile: &Profile) -> String {
    let root = profile.legacy_db();
    let root = root.parent().unwrap();
    let digest = SkillStore::new(root.join("skills"))
        .put(&SkillPackage {
            path: "demo".to_string(),
            name: "demo".to_string(),
            description: "demo".to_string(),
            files: BTreeMap::from([
                ("SKILL.md".to_string(), b"# demo".to_vec()),
                ("refs/a.md".to_string(), b"a".to_vec()),
            ]),
        })
        .unwrap();
    Database::open(profile.legacy_db())
        .unwrap()
        .connection()
        .execute_batch(&format!(
            "UPDATE installed_skills SET active_digest = '{digest}';
             UPDATE skill_versions SET content_digest = '{digest}';"
        ))
        .unwrap();
    digest
}

/// The companions `plan_migration` finds in a legacy profile, built explicitly
/// because the plan reads the process environment.
fn planned_companions(profile: &Profile) -> MigrationPlan {
    let source = profile.legacy_db();
    let root = source.parent().unwrap();
    install_skill(profile);
    let catalog = inspect_catalog(&source).unwrap();
    assert!(!catalog.skill_digests.is_empty());
    let mut companions = vec![
        file_companion(&root.join("config.toml")),
        file_companion(&root.join("managed-configs.json")),
    ];
    let mut backups: Vec<_> = std::fs::read_dir(root.join("backups"))
        .unwrap()
        .map(|entry| file_companion(&entry.unwrap().path()))
        .collect();
    companions.append(&mut backups);
    for digest in &catalog.skill_digests {
        companions.push(Companion {
            path: root.join("skills").join(digest),
            expected_revision: None,
        });
    }
    MigrationPlan {
        source: source.clone(),
        destination: profile.new_db(),
        catalog,
        companions,
        routes_checked: true,
        targets: vec![],
        manual_references: vec![],
        blockers: vec![],
    }
}

/// Child half of the test below: print the real plan's companions.
#[test]
fn dump_companions_in_child() {
    if std::env::var_os("KALARI_TEST_DUMP_COMPANIONS").is_none() {
        return;
    }
    let plan = plan_migration(&PreviewRequest {
        from: None,
        home: None,
        opencode_config_dir: None,
    })
    .unwrap();
    for companion in &plan.companions {
        println!(
            "{}|{}",
            companion.path.display(),
            companion.expected_revision.as_deref().unwrap_or("dir")
        );
    }
}

#[test]
fn the_real_plan_emits_the_companions_staging_consumes() {
    let profile = Profile::with_legacy();
    install_skill(&profile);
    let output = profile
        .command(
            std::env::current_exe().unwrap(),
            &["--exact", "dump_companions_in_child", "--nocapture"],
        )
        .env("KALARI_TEST_DUMP_COMPANIONS", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    // The hand-built plan mirrors the producer: the same companions with the
    // same paths and revisions, in both directions, so drift either way fails.
    let mut actual: Vec<_> = stdout.lines().filter(|line| line.contains('|')).collect();
    actual.sort_unstable();
    let mut expected: Vec<_> = planned_companions(&profile)
        .companions
        .iter()
        .map(|companion| {
            format!(
                "{}|{}",
                companion.path.display(),
                companion.expected_revision.as_deref().unwrap_or("dir")
            )
        })
        .collect();
    expected.sort_unstable();
    assert_eq!(actual, expected, "{stdout}");
    // The empty fixture package is not installed, so it stays out of the plan.
    assert!(!stdout.contains(&"ab".repeat(32)), "{stdout}");
}

/// The skill package the plan stages.
fn planned_digest(plan: &MigrationPlan) -> String {
    plan.companions
        .iter()
        .find(|companion| companion.expected_revision.is_none())
        .unwrap()
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// Stage the catalog, then its companions, returning the staged folder.
fn staged(profile: &Profile, plan: &MigrationPlan) -> PathBuf {
    let lease = lock_both(profile);
    let staged_db = stage_catalog(&lease, &profile.legacy_db(), &profile.new_db(), "op-1").unwrap();
    let staged_root = staged_db.parent().unwrap().to_path_buf();
    stage_companions(&lease, plan, &staged_root).unwrap();
    staged_root
}

/// Stage after the catalog, snapshotting the source just before: staging only
/// reads the active installation, so a failure must leave it unchanged.
fn refused_companions(profile: &Profile, plan: &MigrationPlan) -> (PathBuf, String) {
    let lease = lock_both(profile);
    let staged_db = stage_catalog(&lease, &profile.legacy_db(), &profile.new_db(), "op-1").unwrap();
    let staged_root = staged_db.parent().unwrap().to_path_buf();
    let source_root = profile.legacy_db().parent().unwrap().to_path_buf();
    let before = tree(&source_root);
    let message = stage_companions(&lease, plan, &staged_root).expect_err("staging succeeded");
    assert_eq!(tree(&source_root), before, "{message}");
    (staged_root, message)
}

#[test]
fn staged_companions_verify_under_the_staged_root() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let digest = planned_digest(&plan);
    let staged_root = staged(&profile, &plan);
    let legacy_db = profile.legacy_db();
    let source_root = legacy_db.parent().unwrap();

    let mut expected = vec![PathBuf::from("kalari.db")];
    for companion in &plan.companions {
        let relative = companion
            .path
            .strip_prefix(source_root)
            .unwrap()
            .to_path_buf();
        let staged = staged_root.join(&relative);
        if companion.expected_revision.is_some() {
            assert_eq!(
                std::fs::read(&staged).unwrap(),
                std::fs::read(&companion.path).unwrap(),
                "{staged:?}"
            );
            expected.push(relative);
        }
    }
    for name in [
        PathBuf::from("SKILL.md"),
        PathBuf::from("refs").join("a.md"),
    ] {
        expected.push(PathBuf::from("skills").join(&digest).join(name));
    }
    // Skill packages verify under the staged root by content digest.
    SkillStore::new(staged_root.join("skills"))
        .verify(&digest)
        .unwrap();
    // Locks, live WAL files and unrelated paths are never staged.
    let mut staged_files: Vec<PathBuf> = vec![];
    collect_files(&staged_root, &mut staged_files);
    let mut staged_relative: Vec<_> = staged_files
        .iter()
        .map(|path| path.strip_prefix(&staged_root).unwrap().to_path_buf())
        .collect();
    staged_relative.sort();
    expected.sort();
    assert_eq!(staged_relative, expected, "{staged_relative:?}");
}

#[test]
fn a_catalog_without_installed_skills_needs_no_skills_directory() {
    let profile = Profile::with_legacy();
    let mut plan = planned_companions(&profile);
    plan.companions
        .retain(|companion| companion.expected_revision.is_some());
    assert!(!plan.companions.is_empty());
    let staged_root = staged(&profile, &plan);
    assert!(!staged_root.join("skills").exists());
}

#[test]
fn companions_are_not_staged_without_a_staged_catalog() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let lease = lock_both(&profile);
    let message = stage_companions(&lease, &plan, &profile.new_root().join(".staging-op-1"))
        .expect_err("staging succeeded");
    assert!(message.contains("stage the catalog first"), "{message}");
}

#[test]
fn companions_are_not_staged_without_the_migration_lease() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let lease = lock_both(&profile);
    let staged_db = stage_catalog(&lease, &profile.legacy_db(), &profile.new_db(), "op-1").unwrap();
    let staged_root = staged_db.parent().unwrap().to_path_buf();
    drop(lease);
    let elsewhere = profile.root.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("new")).unwrap();
    let foreign = MigrationLease::acquire(
        &elsewhere.join("kalari.db"),
        &elsewhere.join("new").join("kalari.db"),
    )
    .unwrap();
    let message = stage_companions(&foreign, &plan, &staged_root).expect_err("staging succeeded");
    assert!(message.contains("not part of this migration"), "{message}");
}

#[test]
fn a_blocked_plan_is_not_staged() {
    let profile = Profile::with_legacy();
    let mut plan = planned_companions(&profile);
    plan.blockers.push("demo blocker".to_string());
    let (_, message) = refused_companions(&profile, &plan);
    assert!(
        message.contains("must be resolved before moving"),
        "{message}"
    );
}

#[test]
fn a_changed_companion_aborts_staging() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    std::fs::write(
        profile.legacy_db().with_file_name("config.toml"),
        "version = 1\n# edited\n",
    )
    .unwrap();
    // Nothing else was staged yet, so the failure stages nothing.
    let (staged_root, message) = refused_companions(&profile, &plan);
    assert!(message.contains("changed since the preview"), "{message}");
    assert!(!staged_root.join("config.toml").exists());
}

/// Staging a changed file must not leak its contents, even a test secret.
#[test]
fn a_changed_companion_error_holds_no_secrets() {
    let profile = Profile::with_legacy();
    std::fs::write(
        profile.legacy_db().with_file_name("config.toml"),
        format!("token = \"{CANARY}\"\n"),
    )
    .unwrap();
    let plan = planned_companions(&profile);
    std::fs::write(
        profile.legacy_db().with_file_name("config.toml"),
        format!("token = \"{CANARY} edited\"\n"),
    )
    .unwrap();
    let (_, message) = refused_companions(&profile, &plan);
    assert!(message.contains("changed since the preview"), "{message}");
    assert!(!message.contains(CANARY), "{message}");
}

#[test]
fn a_missing_backup_aborts_staging() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let backup = plan
        .companions
        .iter()
        .find(|companion| companion.path.parent().unwrap().ends_with("backups"))
        .unwrap()
        .path
        .clone();
    std::fs::remove_file(&backup).unwrap();
    let lease = lock_both(&profile);
    let staged_db = stage_catalog(&lease, &profile.legacy_db(), &profile.new_db(), "op-1").unwrap();
    let staged_root = staged_db.parent().unwrap();
    let message = stage_companions(&lease, &plan, staged_root).expect_err("staging succeeded");
    assert!(
        message.contains("is missing") && message.contains(backup.to_str().unwrap()),
        "{message}"
    );
    // Nothing was staged for the missing backup, so there is nothing to clean up.
    assert!(!message.contains("by hand"), "{message}");
    let staged_backup = staged_root.join(
        backup
            .strip_prefix(profile.legacy_db().parent().unwrap())
            .unwrap(),
    );
    assert!(!staged_backup.exists());
}

#[test]
fn a_changed_skill_package_aborts_staging() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let digest = planned_digest(&plan);
    std::fs::write(
        profile
            .legacy_db()
            .with_file_name("skills")
            .join(&digest)
            .join("SKILL.md"),
        "changed",
    )
    .unwrap();
    let (_, message) = refused_companions(&profile, &plan);
    assert!(message.contains(&digest), "{message}");
}

#[test]
fn a_companion_outside_the_source_is_refused() {
    let profile = Profile::with_legacy();
    let mut plan = planned_companions(&profile);
    let outside = profile.root.join("outside.json");
    std::fs::write(&outside, "{}").unwrap();
    plan.companions.push(file_companion(&outside));
    let (staged_root, message) = refused_companions(&profile, &plan);
    assert!(
        message.contains("outside") && message.contains("outside.json"),
        "{message}"
    );
    assert!(!staged_root.join("outside.json").exists());
}

#[cfg(unix)]
#[test]
fn a_linked_skill_package_aborts_staging() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let digest = planned_digest(&plan);
    let package = profile.legacy_db().with_file_name("skills").join(&digest);
    let elsewhere = profile.root.join("elsewhere");
    std::fs::rename(&package, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &package).unwrap();
    let (staged_root, message) = refused_companions(&profile, &plan);
    assert!(
        message.contains("is a link") && message.contains(&digest),
        "{message}"
    );
    assert!(!staged_root.join("skills").join(&digest).exists());
}

#[cfg(unix)]
#[test]
fn a_link_inside_a_skill_package_aborts_staging() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let digest = planned_digest(&plan);
    let package = profile.legacy_db().with_file_name("skills").join(&digest);
    // Same bytes through a link, so the digest still matches and only the
    // staging walk can refuse it.
    let elsewhere = profile.root.join("elsewhere.md");
    std::fs::rename(package.join("SKILL.md"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, package.join("SKILL.md")).unwrap();
    let (staged_root, message) = refused_companions(&profile, &plan);
    assert!(
        message.contains("is a link") && message.contains("SKILL.md"),
        "{message}"
    );
    assert!(!staged_root.join("skills").join(&digest).exists());
}

#[cfg(unix)]
#[test]
fn a_linked_backup_aborts_staging() {
    let profile = Profile::with_legacy();
    let plan = planned_companions(&profile);
    let backup = plan
        .companions
        .iter()
        .find(|companion| companion.path.parent().unwrap().ends_with("backups"))
        .unwrap()
        .path
        .clone();
    let elsewhere = profile.root.join("elsewhere.json");
    std::fs::rename(&backup, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &backup).unwrap();
    let lease = lock_both(&profile);
    let staged_db = stage_catalog(&lease, &profile.legacy_db(), &profile.new_db(), "op-1").unwrap();
    let staged_root = staged_db.parent().unwrap();
    let source = std::fs::read(&elsewhere).unwrap();
    let message = stage_companions(&lease, &plan, staged_root).expect_err("staging succeeded");
    assert!(
        message.contains("is a link") && message.contains(backup.to_str().unwrap()),
        "{message}"
    );
    assert_eq!(std::fs::read(&elsewhere).unwrap(), source);
    let staged_backup = staged_root.join(
        backup
            .strip_prefix(profile.legacy_db().parent().unwrap())
            .unwrap(),
    );
    assert!(!staged_backup.exists());
}

/// The plan for a legacy profile, including its agent entries.
fn planned_routes(profile: &Profile) -> MigrationPlan {
    let mut plan = planned_companions(profile);
    let source_root = plan.source.parent().unwrap().to_path_buf();
    let context = BypassContext {
        project_root: &source_root,
        state_dir: &source_root,
        home: None,
        opencode_config_dir: None,
        db_path: None,
        exe: None,
    };
    plan.targets = inspect_routes(&context, &plan.source).unwrap().targets;
    plan
}

/// Prepare the agent edits, which must not change anything on disk.
fn prepare(profile: &Profile, plan: &MigrationPlan) -> Result<Rebind, String> {
    let lease = lock_both(profile);
    let before = tree(&profile.root);
    let rebind = prepare_rebind(&lease, plan);
    assert_eq!(tree(&profile.root), before, "preparing changed the disk");
    rebind
}

fn patch_for<'a>(rebind: &'a Rebind, path: &Path) -> &'a TargetPatch {
    let found: Vec<_> = rebind.patches.iter().filter(|p| p.path == path).collect();
    assert_eq!(found.len(), 1, "expected one patch for {path:?}");
    found[0]
}

#[test]
fn only_the_database_argument_of_a_managed_entry_changes() {
    let profile = Profile::with_legacy();
    // Comments, a byte order mark and Windows line endings must all survive.
    let claude = profile.claude_config();
    let text = std::fs::read_to_string(&claude)
        .unwrap()
        .replace("\r\n", "\n");
    let text = text.replacen(
        '{',
        &format!("{{\n  // mine\n  \"token\": \"{CANARY}\","),
        1,
    );
    std::fs::write(&claude, format!("\u{feff}{}", text.replace('\n', "\r\n"))).unwrap();

    let rebind = prepare(&profile, &planned_routes(&profile)).unwrap();
    assert_eq!(rebind.patches.len(), 2);
    for path in [claude, profile.opencode_config()] {
        let before = std::fs::read_to_string(&path).unwrap();
        let old = json!(profile.legacy_db()).to_string();
        assert_eq!(before.matches(&old).count(), 1);
        let expected = before.replace(&old, &json!(profile.new_db()).to_string());

        let patch = patch_for(&rebind, &path);
        let after = patch.apply(&before).unwrap();
        assert_eq!(after, expected);
        assert_eq!(patch.before_revision, sha256_hex(before.as_bytes()));
        assert_eq!(patch.after_revision, sha256_hex(after.as_bytes()));
        assert_eq!(patch.revert(&after).unwrap(), before);
        // A file that anyone changed since is never edited, in either direction.
        assert!(patch.apply(&after).is_err());
        assert!(patch.apply(&format!("{before} ")).is_err());
        assert!(patch.revert(&format!("{after} ")).is_err());
        // What a journal would keep holds nothing else from the file.
        assert!(!format!("{patch:?}").contains(CANARY));
    }
}

/// Another spelling of the project folder that leads to the same files.
fn project_alias(profile: &Profile) -> PathBuf {
    #[cfg(windows)]
    let alias = profile.root.join("PROJECT");
    #[cfg(unix)]
    let alias = {
        let alias = profile.root.join("alias");
        std::os::unix::fs::symlink(profile.root.join("project"), &alias).unwrap();
        alias
    };
    alias
}

/// Record a second owner of the Claude Code entry through `project`.
fn add_owner(profile: &Profile, project: &Path) {
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            let entries = sidecar["entries"].as_array_mut().unwrap();
            let mut owner = entries[0].clone();
            assert_eq!(owner["agent"], "claude-code");
            owner["project_root"] = json!(project);
            owner["target_path"] = json!(project.join(".mcp.json"));
            owner["backup_path"] = Value::Null;
            entries.push(owner);
        },
    );
}

#[test]
fn two_owners_of_an_identical_route_share_one_patch() {
    let profile = Profile::with_legacy();
    let alias = project_alias(&profile);
    add_owner(&profile, &profile.root.join("project"));
    add_owner(&profile, &alias);

    let plan = planned_routes(&profile);
    assert_eq!(plan.targets.len(), 4);
    let rebind = prepare(&profile, &plan).unwrap();
    assert_eq!(rebind.patches.len(), 2, "one per file");
    let patch = patch_for(&rebind, &profile.claude_config());
    assert_eq!(patch.edits.len(), 1);
}

/// Do by hand what applying a migration will do, for tests of its result.
fn publish(profile: &Profile) {
    let plan = planned_routes(profile);
    let rebind = prepare(profile, &plan).unwrap();
    let staged_root = staged(profile, &plan);
    std::fs::write(
        staged_root.join("managed-configs.json"),
        rebind.sidecar.unwrap(),
    )
    .unwrap();
    for entry in std::fs::read_dir(&staged_root).unwrap() {
        let entry = entry.unwrap();
        std::fs::rename(entry.path(), profile.new_root().join(entry.file_name())).unwrap();
    }
    std::fs::remove_dir(&staged_root).unwrap();
    for patch in &rebind.patches {
        let text = std::fs::read_to_string(&patch.path).unwrap();
        std::fs::write(&patch.path, patch.apply(&text).unwrap()).unwrap();
    }
    std::fs::rename(
        profile.legacy_db().parent().unwrap(),
        profile.root.join("retired"),
    )
    .unwrap();
}

fn restore_claude(profile: &Profile) -> Value {
    let project = profile.root.join("project");
    let args = ["disconnect", "claude-code", "--restore", "--project"];
    let output = profile.kalari(&[&args[..], &[project.to_str().unwrap()]].concat());
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&std::fs::read(profile.claude_config()).unwrap()).unwrap()
}

#[test]
fn a_rebound_entry_is_still_in_sync_and_can_be_restored() {
    let profile = Profile::with_legacy();
    publish(&profile);

    let sidecar: Value = serde_json::from_slice(
        &std::fs::read(profile.new_root().join("managed-configs.json")).unwrap(),
    )
    .unwrap();
    for (record, path) in [(0, profile.claude_config()), (1, profile.opencode_config())] {
        let record = &sidecar["entries"][record];
        let text = std::fs::read(&path).unwrap();
        assert_eq!(record["synced_sha256"], sha256_hex(&text));
        let config: Value = serde_json::from_slice(&text).unwrap();
        let entry = config
            .pointer("/mcpServers/kalari")
            .or(config.pointer("/mcp/servers/kalari"))
            .unwrap();
        assert_eq!(&record["managed_entries"]["kalari"], entry);
    }
    let backup = sidecar["entries"][0]["backup_path"].as_str().unwrap();
    assert!(Path::new(backup).starts_with(profile.new_root()));
    let legacy = json!(profile.legacy_db()).to_string();
    assert!(!sidecar.to_string().contains(&legacy));

    let restored = restore_claude(&profile);
    assert_eq!(
        restored,
        json!({ "mcpServers": { "demo": { "command": "demo-server" } } })
    );
}

#[test]
fn edits_made_before_the_move_survive_a_later_restore() {
    let profile = Profile::with_legacy();
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["mine"] = json!({ "command": "x" });
    });
    publish(&profile);
    let restored = restore_claude(&profile);
    assert_eq!(
        restored,
        json!({ "mcpServers": {
            "demo": { "command": "demo-server" },
            "mine": { "command": "x" }
        } })
    );
}

/// Records name the resolved destination, while the default follows `HOME`.
#[cfg(unix)]
#[test]
fn a_restore_finds_its_backup_when_home_is_a_link() {
    let mut profile = Profile::with_legacy();
    publish(&profile);
    let link = profile.root.join("home-link");
    std::os::unix::fs::symlink(profile.root.join("home"), &link).unwrap();
    profile.env.insert("HOME", link);
    let restored = restore_claude(&profile);
    assert_eq!(restored["mcpServers"]["demo"]["command"], "demo-server");
}

/// Require a refusal that names what is wrong and leaks nothing.
fn refused_to_prepare(profile: &Profile, plan: &MigrationPlan, mentions: &[&str]) {
    let Err(message) = prepare(profile, plan) else {
        panic!("prepared edits despite {mentions:?}");
    };
    for text in mentions {
        assert!(message.contains(text), "missing {text:?} in: {message}");
    }
    assert!(!message.contains(CANARY), "{message}");
}

#[test]
fn an_altered_managed_entry_is_reported_as_drift() {
    type Edit = fn(&mut Value);
    let altered: [(Edit, &str); 4] = [
        (
            |entry| entry["env"] = json!({ "TOKEN": CANARY }),
            "not a plain",
        ),
        (
            |entry| entry["command"] = json!("/other/kalari"),
            "changed since",
        ),
        (|entry| entry["args"][4] = json!("kalari.db"), "absolute"),
        (
            |entry| {
                let database = entry["args"][4].clone();
                let args = entry["args"].as_array_mut().unwrap();
                args.extend([json!("--db"), database]);
            },
            "not a plain",
        ),
    ];
    for (alter, reason) in altered {
        let profile = Profile::with_legacy();
        let earlier = planned_routes(&profile);
        edit_json(&profile.claude_config(), |config| {
            alter(&mut config["mcpServers"]["kalari"]);
        });
        let claude = profile.claude_config();
        let mentions = [claude.to_str().unwrap(), "mcpServers.kalari", reason];
        // Whether it happened before or after the preview.
        refused_to_prepare(&profile, &planned_routes(&profile), &mentions);
        refused_to_prepare(&profile, &earlier, &mentions);
    }
}

#[test]
fn owners_that_disagree_about_an_entry_are_refused() {
    let profile = Profile::with_legacy();
    add_owner(&profile, &project_alias(&profile));
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            sidecar["entries"][2]["managed_entries"]["kalari"]["command"] = json!("/other/kalari");
        },
    );
    let plan = planned_routes(&profile);
    refused_to_prepare(&profile, &plan, &["mcpServers.kalari", "changed since"]);
}

#[test]
fn a_config_that_cannot_be_reached_is_refused() {
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    std::fs::remove_file(profile.opencode_config()).unwrap();
    let opencode = profile.opencode_config();
    let mentions = [opencode.to_str().unwrap(), "no longer exists"];
    refused_to_prepare(&profile, &plan, &mentions);
}

/// Agents may read either copy, so changing one could leave the other in use.
#[test]
fn an_entry_defined_twice_is_refused() {
    let profile = Profile::with_legacy();
    let claude = profile.claude_config();
    let config: Value = serde_json::from_slice(&std::fs::read(&claude).unwrap()).unwrap();
    let servers = &config["mcpServers"];
    let entry = &servers["kalari"];
    let (command, args) = (&entry["command"], &entry["args"]);
    for twice in [
        format!(r#"{{"mcpServers":{servers},"mcpServers":{servers}}}"#),
        format!(r#"{{"mcpServers":{{"kalari":{entry},"kalari":{entry}}}}}"#),
        format!(
            r#"{{"mcpServers":{{"kalari":{{"type":"stdio","command":{command},"args":{args},"args":{args}}}}}}}"#
        ),
    ] {
        std::fs::write(&claude, twice).unwrap();
        let plan = planned_routes(&profile);
        refused_to_prepare(&profile, &plan, &["mcpServers.kalari", "more than once"]);
        assert!(line_for(&profile.blocked(), &claude).contains("more than once"));
    }
}

#[test]
fn edits_are_not_prepared_from_an_outdated_plan() {
    // Another setting in an agent config.
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    edit_json(&profile.claude_config(), |config| {
        config["mine"] = json!(CANARY);
    });
    refused_to_prepare(&profile, &plan, &["changed since the preview"]);

    // The records, in a way that leaves every entry as it was.
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| sidecar["entries"][0]["synced_sha256"] = json!(CANARY),
    );
    refused_to_prepare(&profile, &plan, &["changed since the preview"]);

    // Records that disappeared altogether.
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    std::fs::remove_file(profile.legacy_db().with_file_name("managed-configs.json")).unwrap();
    refused_to_prepare(&profile, &plan, &["changed since the preview"]);
}

#[test]
fn a_backup_outside_the_source_is_never_rebased() {
    let profile = Profile::with_legacy();
    let outside = profile.root.join("outside.json");
    std::fs::write(&outside, CANARY).unwrap();
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            sidecar["entries"][0]["backup_path"] = json!(outside);
            // Without a key there is no agent entry to report it on.
            sidecar["entries"][0]["managed_keys"] = json!([]);
        },
    );
    refused_to_prepare(&profile, &planned_routes(&profile), &["backup"]);
}

#[test]
fn edits_are_not_prepared_without_the_migration_lease() {
    let profile = Profile::with_legacy();
    let elsewhere = profile.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let plan = planned_routes(&profile);
    let elsewhere = elsewhere.join("kalari.db");
    std::fs::create_dir_all(profile.new_root()).unwrap();
    // Both the folder that is read and the one the edits lead to.
    for (source, destination) in [
        (&elsewhere, &profile.new_db()),
        (&profile.legacy_db(), &elsewhere),
    ] {
        let lease = MigrationLease::acquire(source, destination).unwrap();
        assert!(prepare_rebind(&lease, &plan).is_err());
    }
}

#[test]
fn an_installation_without_connected_agents_needs_no_edits() {
    let profile = Profile::with_legacy();
    let mut plan = planned_companions(&profile);
    let records = profile.legacy_db().with_file_name("managed-configs.json");
    std::fs::remove_file(&records).unwrap();
    plan.companions
        .retain(|companion| companion.path != records);
    let rebind = prepare(&profile, &plan).unwrap();
    assert!(rebind.patches.is_empty() && rebind.sidecar.is_none());
}

#[test]
fn an_entry_that_starts_another_database_is_not_edited() {
    let profile = Profile::with_legacy();
    let other = profile.root.join("work").join("kalari.db");
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["kalari"]["args"][4] = json!(other);
    });
    let before = std::fs::read(profile.claude_config()).unwrap();
    let records = profile.legacy_db().with_file_name("managed-configs.json");
    let recorded: Value = serde_json::from_slice(&std::fs::read(records).unwrap()).unwrap();

    let rebind = prepare(&profile, &planned_routes(&profile)).unwrap();
    assert_eq!(rebind.patches.len(), 1);
    patch_for(&rebind, &profile.opencode_config());
    // Its record moves along, but keeps saying what Kalari installed.
    let sidecar: Value = serde_json::from_str(&rebind.sidecar.unwrap()).unwrap();
    for field in ["managed_entries", "synced_sha256", "scrubbed_originals"] {
        assert_eq!(sidecar["entries"][0][field], recorded["entries"][0][field]);
    }
    let backup = sidecar["entries"][0]["backup_path"].as_str().unwrap();
    assert!(Path::new(backup).starts_with(profile.new_root()));

    publish(&profile);
    assert_eq!(std::fs::read(profile.claude_config()).unwrap(), before);
}
