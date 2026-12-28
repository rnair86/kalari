//! Local persistence adapters for Kalari: SQLite WAL catalog/audit store,
//! live-reloading `config.toml` store, and OS advisory file locking.

pub mod config;
pub mod db;
pub mod history;
pub mod keychain;
pub mod lock;
pub mod onboard;
pub mod skills;

pub use config::ConfigSource;
pub use db::{Database, SqliteCatalogStore};
pub use history::SqliteHistoryStore;
pub use keychain::OsKeychainStore;
pub use lock::{AdvisoryLock, write_atomic};
pub use onboard::{NewServer, add_server, server_exists};
pub use skills::SqliteSkillCatalog;
