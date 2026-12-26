//! Local persistence adapters for Kalari: SQLite WAL catalog/audit store and
//! OS advisory file locking with atomic file replacement.

pub mod db;
pub mod lock;

pub use db::{Database, SqliteCatalogStore};
pub use lock::{AdvisoryLock, write_atomic};
