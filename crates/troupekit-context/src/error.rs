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
