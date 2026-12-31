//! `kalari doctor` storage location report, through the real binary.
//!
//! Exit status is asserted only for refusals: a CI host may have no usable
//! keychain, which makes an otherwise correct report unhealthy.

use crate::support::{CANARY_ARG, CANARY_ENV, assert_no_canary, exe};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

const PROFILE_VARS: [&str; 6] = [
    "KALARI_DB_PATH",
    "HOME",
    "USERPROFILE",
    "LOCALAPPDATA",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
];

struct Profile(TempDir);

impl Profile {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("home")).unwrap();
        std::fs::create_dir(dir.path().join("project")).unwrap();
        Self(dir)
    }

    fn home_db(&self) -> PathBuf {
        self.0.path().join("home").join(".kalari").join("kalari.db")
    }

    fn legacy_db(&self) -> PathBuf {
        let root = if cfg!(target_os = "macos") {
            let library = self.0.path().join("home").join("Library");
            library.join("Application Support")
        } else {
            self.0.path().join("data")
        };
        root.join("kalari").join("kalari.db")
    }

    /// Doctor in this profile, before any test-specific variables.
    fn doctor(&self) -> Command {
        let home = self.0.path().join("home");
        let data = self.0.path().join("data");
        let mut command = self.doctor_without_profile();
        command
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", &data)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CONFIG_HOME", self.0.path().join("xdg-config"));
        command
    }

    fn doctor_without_profile(&self) -> Command {
        let mut command = Command::new(exe());
        command
            .args(["doctor", "--project", "project"])
            .current_dir(self.0.path());
        for name in PROFILE_VARS {
            command.env_remove(name);
        }
        command
    }

    /// Connect Claude Code in this profile's project to `db`.
    fn connect(&self, db: &Path) {
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let output = Command::new(exe())
            .args(["connect", "claude-code", "--project", "project", "--yes"])
            .arg("--db")
            .arg(db)
            .current_dir(self.0.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    /// Run doctor and check that it wrote nothing.
    fn run(&self, command: &mut Command) -> Output {
        let before = tree(self.0.path());
        let output = command.output().unwrap();
        assert_eq!(tree(self.0.path()), before, "doctor changed the disk");
        output
    }
}

fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(tree(&path));
            found.push((path, Vec::new()));
        } else {
            let contents = std::fs::read(&path).unwrap();
            found.push((path, contents));
        }
    }
    found.sort();
    found
}

fn write(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"fixture").unwrap();
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn doctor_identifies_a_legacy_installation_before_other_checks() {
    let profile = Profile::new();
    write(&profile.legacy_db());

    let output = profile.run(&mut profile.doctor());

    let expected = format!(
        "Database: '{}' (legacy location from an earlier release)",
        profile.legacy_db().display()
    );
    assert_eq!(stdout(&output).lines().next(), Some(expected.as_str()));
}

#[test]
fn doctor_refuses_two_installations_with_a_path_selection_hint() {
    let profile = Profile::new();
    write(&profile.home_db());
    write(&profile.legacy_db());

    let output = profile.run(&mut profile.doctor());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "", "no check should run");
    for text in [
        &*profile.home_db().to_string_lossy(),
        &*profile.legacy_db().to_string_lossy(),
        "--db <path>",
    ] {
        assert!(stderr.contains(text), "missing {text:?} in: {stderr}");
    }
}

#[test]
fn doctor_identifies_a_custom_path_without_home_variables_or_secrets() {
    let profile = Profile::new();
    let custom = profile.0.path().join("custom").join("kalari.db");
    write(&custom);
    let config = format!("version = 1\n[servers.demo]\nenv = {{ KEY = \"{CANARY_ENV}\" \n");
    std::fs::write(custom.with_file_name("config.toml"), config).unwrap();

    let output = profile.run(
        profile
            .doctor_without_profile()
            .env("DEMO_API_KEY", CANARY_ARG)
            .arg("--db")
            .arg(&custom),
    );

    let text = stdout(&output);
    let expected = format!("Database: '{}' (from --db)\n", custom.display());
    assert!(text.starts_with(&expected), "{text}");
    assert!(text.contains("config.toml: invalid"), "{text}");
    assert_no_canary(&text, "stdout");
    assert_no_canary(&String::from_utf8_lossy(&output.stderr), "stderr");
}

#[test]
fn doctor_explains_when_an_override_hides_another_installation() {
    let profile = Profile::new();
    let custom = profile.0.path().join("custom.db");
    write(&custom);
    write(&profile.legacy_db());
    let hidden = format!(
        "Kalari would use '{}' (legacy location from an earlier release)",
        profile.legacy_db().display()
    );

    let flag = profile.run(profile.doctor().arg("--db").arg(&custom));
    let expected = format!(
        "Database: '{}' (from --db)\nNote: without --db, {hidden}\n",
        custom.display()
    );
    assert!(stdout(&flag).starts_with(&expected), "{}", stdout(&flag));

    let environment = profile.run(profile.doctor().env("KALARI_DB_PATH", &custom));
    let expected = format!(
        "Database: '{}' (from KALARI_DB_PATH)\nNote: without KALARI_DB_PATH, {hidden}\n",
        custom.display()
    );
    let text = stdout(&environment);
    assert!(text.starts_with(&expected), "{text}");
}

#[test]
fn doctor_explains_an_unclear_default_that_an_override_bypasses() {
    let profile = Profile::new();
    let custom = profile.0.path().join("custom.db");
    write(&custom);
    write(&profile.home_db());
    write(&profile.legacy_db());

    let flag = profile.run(profile.doctor().arg("--db").arg(&custom));
    let environment = profile.run(profile.doctor().env("KALARI_DB_PATH", &custom));

    for (name, output) in [("--db", flag), ("KALARI_DB_PATH", environment)] {
        let expected = format!(
            "Note: without {name}, Kalari could not choose a database: both '{}' and '{}' exist",
            profile.home_db().display(),
            profile.legacy_db().display()
        );
        let text = stdout(&output);
        assert_eq!(text.lines().nth(1), Some(expected.as_str()), "{text}");
    }
}

#[test]
fn doctor_flags_a_database_that_does_not_exist() {
    let profile = Profile::new();

    let output = profile.run(&mut profile.doctor());

    let expected = format!(
        "Database: '{}' (default home location, not created yet)",
        profile.home_db().display()
    );
    assert_eq!(stdout(&output).lines().next(), Some(expected.as_str()));
}

#[test]
fn doctor_stays_quiet_when_an_override_matches_the_default() {
    let profile = Profile::new();
    write(&profile.home_db());

    let relative = Path::new("home").join(".kalari").join("kalari.db");
    let output = profile.run(profile.doctor().arg("--db").arg(&relative));

    let text = stdout(&output);
    let reported = Path::new(text.split('\'').nth(1).unwrap());
    assert!(reported.is_absolute(), "{text}");
    assert!(reported.ends_with(&relative), "{text}");
    assert!(!text.contains("Note:"), "{text}");
}

#[test]
fn doctor_notes_an_environment_path_that_the_flag_overrides() {
    let profile = Profile::new();
    let from_flag = profile.0.path().join("flag.db");
    let from_env = profile.0.path().join("env.db");
    write(&from_flag);
    write(&from_env);

    let output = profile.run(
        profile
            .doctor()
            .env("KALARI_DB_PATH", &from_env)
            .arg("--db")
            .arg(&from_flag),
    );

    let expected = format!(
        "Note: without --db, Kalari would use '{}' (from KALARI_DB_PATH)",
        from_env.display()
    );
    let text = stdout(&output);
    assert_eq!(text.lines().nth(1), Some(expected.as_str()), "{text}");
}

fn assert_agent_mismatch(output: &Output, agent_db: &Path) {
    let text = stdout(output);
    let mismatch = text.lines().nth(1).unwrap();
    assert!(mismatch.starts_with("Database mismatch: "), "{text}");
    assert!(mismatch.contains(".mcp.json"), "{text}");
    let started = format!("with database '{}'", agent_db.display());
    assert!(mismatch.contains(&started), "{text}");
    assert!(!output.status.success(), "{text}");
}

#[test]
fn doctor_names_the_other_database_a_connected_agent_starts() {
    let profile = Profile::new();
    let agent_db = profile.0.path().join("agent").join("kalari.db");
    profile.connect(&agent_db);
    write(&profile.home_db());

    let output = profile.run(&mut profile.doctor());
    assert_agent_mismatch(&output, &agent_db);

    let matching = profile.run(profile.doctor().env("KALARI_DB_PATH", &agent_db));
    let text = stdout(&matching);
    assert!(!text.contains("Database mismatch"), "{text}");
}

#[test]
fn doctor_flags_a_managed_agent_left_behind_by_a_moved_directory() {
    let profile = Profile::new();
    let old_db = profile.0.path().join("old").join("kalari.db");
    profile.connect(&old_db);
    let new_dir = profile.0.path().join("new");
    std::fs::rename(old_db.parent().unwrap(), &new_dir).unwrap();

    let new_db = new_dir.join("kalari.db");
    let output = profile.run(profile.doctor().env("KALARI_DB_PATH", &new_db));

    let text = stdout(&output);
    let started = format!("with database '{}'", old_db.display());
    assert!(text.contains("Database mismatch: "), "{text}");
    assert!(text.contains(&started), "{text}");
    assert!(!output.status.success(), "{text}");
}

#[test]
fn doctor_ignores_the_database_of_an_agent_entry_for_another_project() {
    let profile = Profile::new();
    let other_project = profile.0.path().join("other-project");
    let other_db = profile.0.path().join("other.db");
    let config = json!({ "mcpServers": { "kalari": {
        "command": exe(),
        "args": ["serve", "--project", other_project, "--db", other_db],
    } } });
    let path = profile.0.path().join("home").join(".claude.json");
    std::fs::write(path, config.to_string()).unwrap();

    let output = profile.run(&mut profile.doctor());

    let text = stdout(&output);
    assert!(
        text.contains("Bypass: "),
        "the entry should be read: {text}"
    );
    assert!(!text.contains("Database mismatch"), "{text}");
}

#[test]
fn doctor_keeps_a_mismatch_from_a_project_config_on_one_line() {
    let profile = Profile::new();
    let project = profile.0.path().join("project");
    let db = format!("{}\nForged: ok", profile.0.path().join("x.db").display());
    let config = json!({ "mcpServers": { "a\nForged: ok": {
        "command": exe(),
        "args": ["serve", "--project", project, "--db", db],
    } } });
    std::fs::write(project.join(".mcp.json"), config.to_string()).unwrap();

    let output = profile.run(&mut profile.doctor());

    let text = stdout(&output);
    let mismatch = text.lines().nth(1).unwrap();
    assert!(mismatch.starts_with("Database mismatch: "), "{text}");
    assert!(mismatch.ends_with("not the one above"), "{text}");
}

#[cfg(unix)]
#[test]
fn doctor_does_not_call_a_dangling_link_uncreated() {
    let profile = Profile::new();
    let link = profile.0.path().join("linked.db");
    std::os::unix::fs::symlink("unmounted-target", &link).unwrap();

    // `tree` cannot read a dangling link, so skip the read-only check here.
    let output = profile.doctor().arg("--db").arg(&link).output().unwrap();

    let expected = format!("Database: '{}' (from --db)", link.display());
    assert_eq!(stdout(&output).lines().next(), Some(expected.as_str()));
}
