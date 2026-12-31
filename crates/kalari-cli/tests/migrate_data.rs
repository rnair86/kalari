//! `kalari migrate-data --dry-run` through the real binary.

use kalari_storage::Database;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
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

    fn kalari(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_kalari"))
            .args(args)
            .current_dir(&self.root)
            .env_remove("KALARI_DB_PATH")
            .env_remove("LOCALAPPDATA")
            .env_remove("XDG_DATA_HOME")
            .envs(&self.env)
            .output()
            .unwrap()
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

/// Every path below `root`, with the contents of files.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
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
    std::fs::write(profile.new_root().join("kalari.lock"), "").unwrap();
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
fn applying_a_migration_is_refused_until_it_exists() {
    let profile = Profile::with_legacy();
    let before = tree(&profile.root);
    let output = profile.kalari(&["migrate-data"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--dry-run"));
    assert_eq!(tree(&profile.root), before);
}
