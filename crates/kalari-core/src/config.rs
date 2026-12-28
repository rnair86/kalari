//! Pure configuration domain types (`config.toml` schema).

use crate::history::DEFAULT_RETENTION_DAYS;
use crate::policy::PermissionsConfig;
use crate::types::ServerName;
use serde::Deserialize;
use std::collections::BTreeMap;

pub const CONFIG_VERSION: u32 = 1;

fn default_retention_days() -> u32 {
    DEFAULT_RETENTION_DAYS
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    #[serde(default)]
    pub servers: BTreeMap<ServerName, ServerConfig>,
    #[serde(default)]
    pub permissions: PermissionsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            retention_days: DEFAULT_RETENTION_DAYS,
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
    /// Optional per-server startup timeout override in seconds (defaults to 30s).
    #[serde(default)]
    pub startup_timeout_secs: Option<u64>,
}
