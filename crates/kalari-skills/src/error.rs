use thiserror::Error;

#[derive(Debug, Error)]
pub enum SkillError {
    #[error("unsafe archive: {0}")]
    Unsafe(String),

    #[error("{0}")]
    Invalid(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
