//! Skill source parsing, commit pinning, path validation, and rollback store.

pub mod archive;
pub mod diff;
mod error;
pub mod github;
pub mod lifecycle;
pub mod parser;
pub mod store;

pub use error::SkillError;
