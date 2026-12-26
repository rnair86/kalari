//! Local persistence adapters for Kalari: SQLite WAL catalog/audit store,
//! live-reloading `config.toml` store, and OS advisory file locking.

pub mod config;
pub mod db;
pub mod lock;

pub use config::ConfigSource;
pub use db::{Database, SqliteCatalogStore};
pub use lock::{AdvisoryLock, write_atomic};
