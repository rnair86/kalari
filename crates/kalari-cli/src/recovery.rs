//! Durable migration journaling, fault-injectable switching, and crash recovery.
//!
//! Records only versioned operation metadata, validated roots, safe SHA-256
//! revisions, and exact `--db` argument edits — never original config settings
//! or credentials.

mod journal;
mod rollback;
mod switch;

pub use journal::{
    FileStep, FileStepKind, JournalRole, MigrationJournal, MigrationPhase, StepStatus, TargetEdit,
    TargetStep, load_journal, prepare_journal, remove_dir_beneath, verify_source_completed,
};
pub use rollback::rollback_migration;
pub use switch::{FaultPoint, execute_switch, resume_migration, verify_completed_migration};

/// Summary of a completed resume or rollback recovery operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOutcome {
    pub operation_id: String,
    pub phase: MigrationPhase,
    pub already_completed: bool,
    pub files_applied: usize,
    pub targets_applied: usize,
    pub targets_reverted: usize,
}
