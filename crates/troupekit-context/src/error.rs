//! The error type of this crate.

use troupekit_core::error::CoreError;

/// Errors from memory, ingest and retrieval.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ContextError {
    /// A store error, passed through unchanged.
    #[error(transparent)]
    Core(#[from] CoreError),
    /// Rejected input; holds the reason.
    #[error("invalid input: {0}")]
    Invalid(String),
    /// A failed or malformed embedding call; holds the reason.
    #[error("embedding failed: {0}")]
    Embed(String),
}

impl ContextError {
    /// Returns the fixed code of this error for trace records, which holds
    /// none of its text.
    #[doc(hidden)]
    pub fn code(&self) -> &'static str {
        match self {
            ContextError::Core(e) => e.code(),
            ContextError::Invalid(_) => "invalid_input",
            ContextError::Embed(_) => "embed",
        }
    }
}
