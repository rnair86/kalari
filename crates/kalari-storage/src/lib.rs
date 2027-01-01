//! Local persistence adapters for Kalari: SQLite WAL catalog/audit store,
//! live-reloading `config.toml` store, and OS advisory file locking.

pub mod config;
pub mod db;
pub mod history;
pub mod inventory;
pub mod keychain;
pub mod lock;
pub mod migration;
pub mod onboard;
pub mod skills;

pub use config::ConfigSource;
pub use db::{Database, SqliteCatalogStore};
pub use history::SqliteHistoryStore;
pub use inventory::{CatalogInventory, inspect_catalog};
pub use keychain::OsKeychainStore;
pub use lock::{
    AdvisoryLock, LEASE_FILE, LOCK_FILE, Lease, MIGRATION_JOURNAL_FILE, MIGRATION_JOURNAL_VERSION,
    MigrationLease, check_migration_state, sync_parent_dir, write_atomic,
};
pub use migration::stage_catalog;
pub use onboard::{NewServer, add_server, server_exists};
pub use skills::SqliteSkillCatalog;
