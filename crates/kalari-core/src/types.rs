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

    #[error("storage error: {0}")]
    Storage(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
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
    fn rejects_invalid_server_names() {
        for bad in ["", "GitHub", "my_server", "a__b", "foo.bar", "foo bar"] {
            assert!(
                ServerName::parse(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }
}
