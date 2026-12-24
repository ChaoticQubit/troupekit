use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_graph::GraphError;

/// Why a host call failed: a graph error (bad checkpoint, resume that does
/// not fit), a store or queue failure, a run with no checkpoint, or a run
/// a worker is stepping, which a change between steps waits out.
/// A run that fails during a step is not an error: its job fails instead.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error(transparent)]
    Store(#[from] CoreError),
    #[error("run {0} has no checkpoint")]
    NoCheckpoint(RunId),
    #[error("run {0} is being stepped by a worker; try again after its step")]
    Busy(RunId),
}

impl HostError {
    /// Returns the fixed code of this error for trace records, which holds
    /// none of its text.
    #[doc(hidden)]
    pub fn code(&self) -> &'static str {
        match self {
            HostError::Graph(e) => e.code(),
            HostError::Store(e) => e.code(),
            HostError::NoCheckpoint(_) => "no_checkpoint",
            HostError::Busy(_) => "busy",
        }
    }

    /// Returns a fixed name for the variant, never the message.
    ///
    /// Safe to record in a trace whose content is off.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Graph(_) => "graph",
            Self::Store(_) => "store",
            Self::NoCheckpoint(_) => "no_checkpoint",
            Self::Busy(_) => "busy",
        }
    }
}
