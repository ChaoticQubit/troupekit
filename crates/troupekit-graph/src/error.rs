//! The error types of this crate.

use troupekit_agent::AgentError;
use troupekit_core::error::CoreError;

/// A workflow file that failed validation.
/// Names the file, the field (dotted, such as `nodes.plan.persona` or
/// `edges[2].when`) and what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{file}: {field}: {message}")]
pub struct WorkflowError {
    /// The workflow file name.
    pub file: String,
    /// The dotted field path.
    pub field: String,
    /// What is wrong with the field.
    pub message: String,
}

impl WorkflowError {
    /// Builds the error for `field` of `file` with `message`.
    /// Every workflow check reports through it.
    pub fn new(file: &str, field: &str, message: impl Into<String>) -> Self {
        Self {
            file: file.to_string(),
            field: field.to_string(),
            message: message.into(),
        }
    }
}

/// Why parsing a workflow, building a graph run, restoring one or applying
/// a human answer or new budget failed.
///
/// Failures during a step are not errors: they end the run in its `failed`
/// status instead.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum GraphError {
    /// A workflow file failed validation.
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    /// A graph run or a condition could not be set up; holds the reason.
    #[error("setup: {0}")]
    Setup(String),
    /// A checkpoint could not be restored; holds the reason.
    #[error("checkpoint: {0}")]
    Checkpoint(String),
    /// The run cannot take an answer, budget raise, stop or retry in its
    /// current state; holds the reason.
    #[error("resume: {0}")]
    Resume(String),
    /// An agent error, passed through.
    #[error(transparent)]
    Agent(#[from] AgentError),
    /// A store error, passed through.
    #[error(transparent)]
    Store(#[from] CoreError),
}

impl GraphError {
    /// Returns the fixed code of this error for trace records, which holds
    /// none of its text.
    #[doc(hidden)]
    pub fn code(&self) -> &'static str {
        match self {
            GraphError::Workflow(_) => "workflow",
            GraphError::Setup(_) => "setup",
            GraphError::Checkpoint(_) => "checkpoint",
            GraphError::Resume(_) => "resume",
            GraphError::Agent(e) => match e {
                AgentError::Persona(_) => "persona",
                AgentError::NotFound(_) => "persona_not_found",
                AgentError::Source(_) => "persona_source",
                AgentError::Setup(_) => "setup",
                AgentError::Checkpoint(_) => "checkpoint",
                AgentError::Store(e) => e.code(),
            },
            GraphError::Store(e) => e.code(),
        }
    }
}
