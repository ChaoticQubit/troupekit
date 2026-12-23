use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_graph::GraphError;

/// Why a host call failed.
///
/// `Graph` is a graph error (bad checkpoint, resume that does not fit),
/// `Store` a store or queue failure and `NoCheckpoint` a run with no
/// checkpoint. A run that fails during a step is not an error: its job
/// fails instead.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error(transparent)]
    Store(#[from] CoreError),
    #[error("run {0} has no checkpoint")]
    NoCheckpoint(RunId),
}

impl HostError {
    /// Returns a fixed name for the variant, never the message.
    ///
    /// Safe to record in a trace whose content is off.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Graph(_) => "graph",
            Self::Store(_) => "store",
            Self::NoCheckpoint(_) => "no_checkpoint",
        }
    }
}
