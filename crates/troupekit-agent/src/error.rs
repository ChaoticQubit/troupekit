//! The error types of this crate.

use troupekit_core::error::CoreError;

/// A persona file that failed validation.
/// Names the file (its source label and path), the field (dotted, such as
/// `output.cases` or `evals[1]`) and what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{file}: {field}: {message}")]
pub struct PersonaError {
    /// The source label and path of the persona file.
    pub file: String,
    /// The dotted field path.
    pub field: String,
    /// What is wrong with the field.
    pub message: String,
}

impl PersonaError {
    /// Builds the error for `field` of `file` with `message`.
    /// Every persona check reports through it.
    pub fn new(file: &str, field: &str, message: impl Into<String>) -> Self {
        Self {
            file: file.to_string(),
            field: field.to_string(),
            message: message.into(),
        }
    }
}

/// Why loading a persona, building a run or resuming one failed.
///
/// Run failures during a step are not errors: they end the run in its
/// `Failed` state instead.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AgentError {
    /// A persona file failed validation.
    #[error(transparent)]
    Persona(#[from] PersonaError),
    /// No source holds the persona; holds its name.
    #[error("persona not found: {0}")]
    NotFound(String),
    /// A persona source failed to read, or refused an unsafe path; holds
    /// the reason.
    #[error("persona source: {0}")]
    Source(String),
    /// A run could not be built or changed; holds the reason.
    #[error("setup: {0}")]
    Setup(String),
    /// A checkpoint could not be restored; holds the reason.
    #[error("checkpoint: {0}")]
    Checkpoint(String),
    /// A store error, passed through.
    #[error(transparent)]
    Store(#[from] CoreError),
}
