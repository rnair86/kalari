//! Skill source parsing, commit pinning, path validation, update diffs, and the
//! content store. Version history and rollback are recorded by `kalari-storage`.

pub mod archive;
pub mod diff;
mod error;
pub mod github;
pub mod lifecycle;
pub mod parser;
pub mod store;

pub use error::SkillError;
