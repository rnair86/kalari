use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, KalariError>;

#[derive(Debug, Error)]
pub enum KalariError {
    #[error("invalid server name '{0}': must match ^[a-z0-9-]+$ (no underscores or uppercase)")]
    InvalidServerName(String),

    #[error("invalid config '{}': {reason}", path.display())]
    InvalidConfig { path: PathBuf, reason: String },

    #[error("KeychainUnavailable: {0}")]
    KeychainUnavailable(String),

    #[error("no secret stored for '{0}' in the OS keychain")]
    SecretNotFound(String),

    #[error("invalid secret reference in {0}: expected keychain:<server>/<var>")]
    InvalidSecretRef(String),

    /// A skill request that cannot be carried out as asked.
    #[error("{0}")]
    Skill(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Namespace of built-in tools such as `kalari__load_skill`; no upstream server may use it.
pub const RESERVED_SERVER_NAME: &str = "kalari";

/// Approval status of an upstream MCP server launch command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerStatus {
    Approved,
    ChangedHeld,
}

impl ServerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangedHeld => "changed_held",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "approved" => Ok(Self::Approved),
            "changed_held" => Ok(Self::ChangedHeld),
            other => Err(KalariError::Storage(format!(
                "unknown server status '{other}'"
            ))),
        }
    }
}

/// Approval status of an upstream MCP tool definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Approved,
    NewHeld,
    ChangedHeld,
    Rejected,
}

impl ToolStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::NewHeld => "new_held",
            Self::ChangedHeld => "changed_held",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "approved" => Ok(Self::Approved),
            "new_held" => Ok(Self::NewHeld),
            "changed_held" => Ok(Self::ChangedHeld),
            "rejected" => Ok(Self::Rejected),
            other => Err(KalariError::Storage(format!(
                "unknown tool status '{other}'"
            ))),
        }
    }
}

/// Full server approval record stored in `approved_servers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedServerRecord {
    pub server_name: ServerName,
    pub launch_hash: String,
    pub approved_command_json: String,
    pub pending_hash: Option<String>,
    pub pending_command_json: Option<String>,
    pub status: ServerStatus,
    pub approved_at: i64,
}

/// Live or pending tool definition used for canonical drift tracking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDefinition {
    pub tool_name: String,
    pub canonical_hash: String,
    pub description: Option<String>,
    pub schema_json: Option<String>,
    pub annotations_json: Option<String>,
}

/// Full tool approval/review record stored in `approved_tools`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolReviewRecord {
    pub server_name: ServerName,
    pub tool_name: String,
    pub canonical_hash: Option<String>,
    pub description: Option<String>,
    pub schema_json: Option<String>,
    pub annotations_json: Option<String>,
    pub pending_hash: Option<String>,
    pub pending_description: Option<String>,
    pub pending_schema_json: Option<String>,
    pub pending_annotations_json: Option<String>,
    pub status: ToolStatus,
    pub approved_at: Option<i64>,
}

/// An approved upstream tool stored in the catalog for Passthrough `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedToolRecord {
    pub server_name: ServerName,
    pub tool_name: String,
    pub description: Option<String>,
    pub schema_json: Option<String>,
    pub annotations_json: Option<String>,
}

/// Deserialized launch specification stored for an approved MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerLaunchSpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl ServerLaunchSpec {
    /// The package an `npx` command would fetch without an exact version, if any.
    pub fn unpinned_npx_package(&self) -> Option<&str> {
        let program = self
            .command
            .rsplit(['/', '\\'])
            .next()?
            .to_ascii_lowercase();
        if !matches!(program.as_str(), "npx" | "npx.cmd" | "npx.exe") {
            return None;
        }
        let mut args = self.args.iter().map(String::as_str);
        let package = loop {
            match args.next()? {
                "-p" | "--package" => break args.next()?,
                // These take a value that is not the package.
                "--registry" | "--cache" | "--prefix" | "--userconfig" => {
                    args.next()?;
                }
                arg => match arg.strip_prefix("--package=") {
                    Some(package) => break package,
                    None if !arg.starts_with('-') => break arg,
                    None => {}
                },
            }
        };
        // The first character may be a scope's `@`, so the version starts later.
        let pinned = package
            .get(1..)
            .and_then(|rest| rest.split_once('@'))
            .is_some_and(|(_, version)| is_exact_version(version));
        (!pinned).then_some(package)
    }
}

fn is_exact_version(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    core.split('.').count() == 3
        && core
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// Validated MCP server identifier.
///
/// Restricted to `[a-z0-9-]+` (forbidding `__`) so exposed `<server>__<tool>`
/// names split unambiguously on the first `__`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ServerName(String);

impl ServerName {
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        if s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(KalariError::InvalidServerName(s));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ServerName {
    type Error = KalariError;

    fn try_from(value: String) -> Result<Self> {
        Self::parse(value)
    }
}

impl From<ServerName> for String {
    fn from(value: ServerName) -> Self {
        value.0
    }
}

impl fmt::Display for ServerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_server_names() {
        assert_eq!(ServerName::parse("github").unwrap().as_str(), "github");
        assert_eq!(
            ServerName::parse("my-server-2").unwrap().as_str(),
            "my-server-2"
        );
    }

    #[test]
    fn flags_npx_packages_without_an_exact_version() {
        for (command, args, expected) in [
            ("npx", &["-y", "example-mcp"][..], Some("example-mcp")),
            ("npx", &["-y", "@scope/pkg"], Some("@scope/pkg")),
            ("npx", &["-y", "pkg@latest"], Some("pkg@latest")),
            ("npx", &["-y", "pkg@^1.2.0"], Some("pkg@^1.2.0")),
            ("npx", &["pkg@1"], Some("pkg@1")),
            ("C:\\node\\NPX.cmd", &["--yes", "pkg"], Some("pkg")),
            ("npx", &["--package=tool", "run-it"], Some("tool")),
            ("npx", &["-y", "pkg@1.2.3", "extra"], None),
            ("npx", &["-y", "@scope/pkg@0.4.0-rc.1"], None),
            ("npx", &["-p", "tool@2.0.0", "run-it"], None),
            ("npx", &["-y"], None),
            ("npx", &["--registry", "https://r.test", "pkg@1.0.0"], None),
            ("node", &["server.js"], None),
        ] {
            let spec = ServerLaunchSpec {
                command: command.to_string(),
                args: args.iter().map(|a| (*a).to_string()).collect(),
                env: BTreeMap::new(),
            };
            assert_eq!(spec.unpinned_npx_package(), expected, "{command} {args:?}");
        }
    }

    #[test]
    fn rejects_invalid_server_names() {
        for bad in ["", "GitHub", "my_server", "a__b", "foo.bar", "foo bar"] {
            assert!(
                ServerName::parse(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }
}
