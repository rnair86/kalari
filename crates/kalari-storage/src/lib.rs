//! Local persistence adapters for Kalari: SQLite WAL catalog/audit store,
//! live-reloading `config.toml` store, and OS advisory file locking.

pub mod config;
pub mod db;
pub mod keychain;
pub mod lock;

pub use config::ConfigSource;
pub use db::{Database, SqliteCatalogStore, SqliteHistoryStore};
pub use keychain::OsKeychainStore;
pub use lock::{AdvisoryLock, write_atomic};
