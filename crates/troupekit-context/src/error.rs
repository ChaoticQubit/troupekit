use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;

/// Errors from memory, ingest and retrieval.
/// `Core` passes a store error through unchanged, `Invalid` is rejected input
/// and `Embed` is a failed or malformed embedding call. `Billed` is a failed
/// `embed_metered` call the vendor still charged for, with what it cost.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ContextError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("embedding failed: {0}")]
    Embed(String),
    #[error("{error}")]
    Billed { error: Box<ContextError>, usage: Usage },
}

impl ContextError {
    /// Attaches `usage` spent before the failure, adding to any already
    /// attached; a zero usage leaves the error as it is.
    /// Input: the usage. Output: the error carrying it.
    pub fn billed(self, usage: Usage) -> ContextError {
        if usage == Usage::default() {
            return self;
        }
        let (error, before) = self.split();
        ContextError::Billed { error: Box::new(error), usage: before + usage }
    }

    /// Separates the error from the usage it carries.
    /// Output: the plain error and what was spent, zero when nothing was.
    pub fn split(self) -> (ContextError, Usage) {
        match self {
            ContextError::Billed { error, usage } => {
                let (inner, more) = error.split();
                (inner, usage + more)
            }
            other => (other, Usage::default()),
        }
    }
}
