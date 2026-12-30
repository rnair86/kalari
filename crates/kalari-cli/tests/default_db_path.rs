//! Default database selection through the real binary, without `--db`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

fn legacy_root(dir: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        dir.join("home/Library/Application Support/kalari")
    } else {
        dir.join("data").join("kalari")
    }
}

fn kalari(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kalari"))
        .args(args)
        .current_dir(dir)
        .env_remove("KALARI_DB_PATH")
        .env("HOME", dir.join("home"))
        .env("USERPROFILE", dir.join("home"))
        .env("LOCALAPPDATA", dir.join("data"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CONFIG_HOME", dir.join("xdg-config"))
        .output()
        .unwrap()
}

fn fixture() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("home")).unwrap();
    std::fs::create_dir(dir.path().join("project")).unwrap();
    dir
}

#[test]
fn connecting_first_on_a_fresh_profile_leaves_a_usable_home_installation() {
    let dir = fixture();
    let connected = kalari(
        dir.path(),
        &["connect", "claude-code", "--project", "project", "--yes"],
    );
    assert!(connected.status.success(), "{connected:?}");
    assert!(dir.path().join("home/.kalari/kalari.db").is_file());
    assert!(!legacy_root(dir.path()).exists());

    let history = kalari(dir.path(), &["history"]);
    assert!(history.status.success(), "{history:?}");
}

#[test]
fn commands_refuse_an_ambiguous_default_before_creating_anything() {
    let dir = fixture();
    let legacy = legacy_root(dir.path());
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("config.toml"), "").unwrap();

    for args in [
        &["add", "{}", "--yes"][..],
        &["serve", "--project", "project"],
        &["review"],
        &["skill", "list"],
        &["history"],
        &["connect", "claude-code", "--project", "project", "--yes"],
        &[
            "disconnect",
            "claude-code",
            "--restore",
            "--project",
            "project",
        ],
        &["doctor", "--project", "project"],
    ] {
        let output = kalari(dir.path(), args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(stderr.contains("--db <path>"), "{args:?}: {stderr}");
        assert!(!dir.path().join("home/.kalari").exists(), "{args:?}");
        assert_eq!(
            std::fs::read_dir(&legacy).unwrap().count(),
            1,
            "{args:?} changed the legacy directory"
        );
    }
}
