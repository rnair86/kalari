//! `config.toml` parsing and live reload.

use crate::policy::PermissionsConfig;
use crate::types::{KalariError, Result, ServerName};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

pub const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    #[serde(default)]
    pub servers: BTreeMap<ServerName, ServerConfig>,
    #[serde(default)]
    pub permissions: PermissionsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            servers: BTreeMap::new(),
            permissions: PermissionsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// `config.toml` on disk plus the last successfully parsed version of it.
#[derive(Debug)]
pub struct ConfigSource {
    path: PathBuf,
    loaded: Mutex<Loaded>,
}

#[derive(Debug, Default)]
struct Loaded {
    /// `None` when the file does not exist.
    contents: Option<String>,
    config: Arc<Config>,
}

impl ConfigSource {
    /// Load `path`. A missing file means defaults, where every tool is `ask`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let source = Self {
            path: path.into(),
            loaded: Mutex::default(),
        };
        source.current()?;
        Ok(source)
    }

    /// Return the config as it is on disk now, or an error if it is unusable.
    ///
    /// Compares the full contents on every call: an mtime check can miss an edit
    /// made within the filesystem's timestamp resolution. While the file is
    /// unusable every call fails, so an earlier, looser rule set is never reused.
    pub fn current(&self) -> Result<Arc<Config>> {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(contents) => Some(contents),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(invalid(&self.path, format!("cannot read file: {err}"))),
        };
        if contents != loaded.contents {
            let config = match contents.as_deref() {
                Some(contents) => parse(&self.path, contents)?,
                None => Config::default(),
            };
            *loaded = Loaded {
                contents,
                config: Arc::new(config),
            };
        }
        Ok(Arc::clone(&loaded.config))
    }
}

fn parse(path: &Path, contents: &str) -> Result<Config> {
    let config: Config =
        toml::from_str(contents).map_err(|err| invalid(path, describe(&err, contents)))?;
    if config.version != CONFIG_VERSION {
        return Err(invalid(
            path,
            format!(
                "unsupported version {} (expected {CONFIG_VERSION})",
                config.version
            ),
        ));
    }
    Ok(config)
}

/// Describe a parse error without echoing config values, which may be secrets.
/// `toml`'s own `Display` quotes the source line, and serde type errors quote
/// the unexpected value.
fn describe(err: &toml::de::Error, contents: &str) -> String {
    let mut message = err.message();
    if message.starts_with("invalid type: ")
        && let Some(at) = message.rfind(", expected ")
    {
        message = &message[at + 2..];
    }
    match err.span().and_then(|span| contents.get(..span.start)) {
        Some(before) => format!("line {}: {message}", before.matches('\n').count() + 1),
        None => message.to_string(),
    }
}

fn invalid(path: &Path, reason: String) -> KalariError {
    KalariError::InvalidConfig {
        path: path.to_path_buf(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{Effect, evaluate_rule};
    use std::fs;
    use tempfile::TempDir;

    fn open_str(contents: &str) -> Result<Arc<Config>> {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, contents).unwrap();
        ConfigSource::open(path)?.current()
    }

    fn error_for(contents: &str) -> String {
        let err = open_str(contents).unwrap_err();
        assert!(matches!(err, KalariError::InvalidConfig { .. }), "{err:?}");
        err.to_string()
    }

    #[test]
    fn parses_servers_and_permission_rules() {
        let config = open_str(
            r#"
            version = 1

            [servers.github]
            command = "npx"
            args = ["-y", "server-github"]
            env = { TOKEN = "keychain:github/TOKEN" }

            [permissions]
            default = "ask"
            rules = [
              { match = "github__get_*", effect = "allow" },
              { match = "*__get_secret", effect = "deny" },
            ]
            "#,
        )
        .unwrap();

        let github = &config.servers[&ServerName::parse("github").unwrap()];
        assert_eq!(github.command, "npx");
        assert_eq!(github.args, ["-y", "server-github"]);
        assert_eq!(github.env["TOKEN"], "keychain:github/TOKEN");
        let effect = |name| evaluate_rule(name, &config.permissions);
        assert_eq!(effect("github__get_issue"), Effect::Allow);
        assert_eq!(effect("github__get_secret"), Effect::Deny);
        assert_eq!(effect("github__create_issue"), Effect::Ask);
    }

    #[test]
    fn missing_file_defaults_to_ask() {
        let dir = TempDir::new().unwrap();
        let source = ConfigSource::open(dir.path().join("config.toml")).unwrap();
        assert_eq!(
            evaluate_rule("a__b", &source.current().unwrap().permissions),
            Effect::Ask
        );
    }

    #[test]
    fn rejects_invalid_configs_naming_the_problem_and_line() {
        for (contents, expected) in [
            (
                "version = 1\n[permissions]\nrules = [{ match = \"a__*\", effect = \"block\" }]",
                &["line 3", "block"][..],
            ),
            (
                "version = 1\n[permissions]\ndefault = \"maybe\"",
                &["line 3", "maybe"],
            ),
            (
                "version = 1\n[servers.a__b]\ncommand = \"x\"",
                &["line 2", "invalid server name 'a__b'"],
            ),
            ("version = 2", &["unsupported version 2"]),
            ("", &["version"]),
            // A misspelled key must not silently drop deny rules.
            (
                "version = 1\n[permission]\nrules = []",
                &["line 2", "permission"],
            ),
            ("version = 1\n[permissions", &["line 2"]),
        ] {
            let message = error_for(contents);
            for part in expected {
                assert!(message.contains(part), "{contents:?} gave: {message}");
            }
        }
    }

    #[test]
    fn errors_never_echo_values_that_may_be_secrets() {
        for contents in [
            "version = 1\n[servers.a]\ncommand = \"x\"\nenv = \"canary-1, expected z\"",
            "version = 1\n[servers.a]\ncommand = \"x\"\nargs = \"canary-1\"",
            "version = 1\n[servers.a]\ncommand = \"x\"\nenv = { T = \"canary-1\" ",
            "version = 1\n[servers.a]\ncommand = \"x\"\nenv = { T = canary-1 }",
        ] {
            let message = error_for(contents);
            assert!(!message.contains("canary"), "leaked: {message}");
        }
    }

    #[test]
    fn reloads_every_change_and_fails_closed_until_a_broken_file_is_fixed() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let write = |effect: &str| {
            fs::write(
                &path,
                format!("version = 1\n[permissions]\ndefault = \"{effect}\""),
            )
            .unwrap();
        };
        write("allow");
        let source = ConfigSource::open(&path).unwrap();
        let default = || source.current().map(|c| c.permissions.default);
        assert_eq!(default().unwrap(), Effect::Allow);

        // Same mtime: change detection must not depend on timestamp resolution.
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        write("deny");
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(default().unwrap(), Effect::Deny);

        write("allow");
        assert_eq!(default().unwrap(), Effect::Allow);
        write("broken");
        assert!(default().is_err());
        assert!(default().is_err(), "must keep failing, not reuse old rules");
        write("allow");
        assert_eq!(default().unwrap(), Effect::Allow);

        fs::remove_file(&path).unwrap();
        assert_eq!(default().unwrap(), Effect::Ask);
    }

    #[test]
    fn unreadable_config_is_an_error_not_a_default() {
        let dir = TempDir::new().unwrap();
        let err = ConfigSource::open(dir.path()).unwrap_err();
        assert!(matches!(err, KalariError::InvalidConfig { .. }));
    }

    #[test]
    fn accepts_utf8_bom_written_by_windows_editors() {
        assert!(open_str("\u{feff}version = 1").is_ok());
    }
}
