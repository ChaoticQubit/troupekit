/// Stable numeric code of every failure the neutral API reports.
///
/// The numbers are fixed forever: a binding may match on them, store
/// them or send them over the wire. New codes only ever get new numbers.
#[non_exhaustive]
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// A setting is wrong or missing.
    Config = 1,
    /// A catalog model's vendor needs an API key and none was set.
    MissingKey = 2,
    /// The model selector or catalog TOML is not valid.
    Catalog = 3,
    /// The persona is invalid.
    Persona = 4,
    /// The agent engine refused to start or restore a run.
    Agent = 5,
    /// A tool could not be registered.
    Tool = 6,
    /// A graph's workflow is invalid.
    Workflow = 7,
    /// The graph engine refused to start or restore a run.
    Graph = 8,
    /// A store could not be opened, read or written.
    Store = 9,
    /// Memory or knowledge failed.
    Context = 10,
    /// The run ended failed; the error carries its run id.
    Failed = 11,
    /// The run paused and can be resumed; the error carries its run id.
    Paused = 12,
    /// Transient failures used up the retry budget of the run.
    Retries = 13,
    /// The run or task was cancelled.
    Cancelled = 14,
    /// A host model failed the run in its own callback.
    HostCallback = 15,
    /// A caller argument was refused, such as text over the
    /// `max_input_bytes` cap or a run id no handle returned.
    InvalidArgument = 16,
    /// The call needs something this build or release does not offer.
    Unsupported = 17,
    /// A task or a host callback panicked; the runtime keeps serving.
    Panic = 18,
    /// An internal failure, such as a runtime that did not start, or a
    /// kit error that has no code of its own yet.
    Internal = 99,
}

/// The one error type of the neutral API.
///
/// It holds a stable `code`, a `message` that never holds a key or secret,
/// and the `run_id` text when the failure belongs to a run that can be
/// resumed or inspected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct FfiError {
    pub code: ErrorCode,
    pub message: String,
    pub run_id: Option<String>,
}

impl FfiError {
    /// Builds an error with `code` and `message` and no run id. The
    /// message must be free of secrets.
    ///
    /// # Panics
    ///
    /// Panics when `message` is blank.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> FfiError {
        let message = message.into();
        assert!(!message.trim().is_empty());
        FfiError {
            code,
            message,
            run_id: None,
        }
    }
}

impl From<troupekit_kit::KitError> for FfiError {
    /// Maps every kit error to its stable code, with the kit's message
    /// (which never holds a key) and the run id for run outcomes. An
    /// `InRun` failure takes its inner error's code and its own run id.
    /// A run failed by a host model (`HostFailed`, set from the typed
    /// error kind, never the message text) is `HostCallback`. A kit variant
    /// added later maps to `Internal` until it gets its own code.
    fn from(err: troupekit_kit::KitError) -> FfiError {
        use troupekit_kit::KitError as K;
        let message = err.to_string();
        if let K::InRun { run_id, source } = err {
            let inner = FfiError::from(*source);
            return FfiError {
                code: inner.code,
                message,
                run_id: Some(run_id.to_string()),
            };
        }
        let (code, run_id) = match &err {
            K::Config { .. } => (ErrorCode::Config, None),
            K::MissingKey { .. } => (ErrorCode::MissingKey, None),
            K::Catalog { .. } => (ErrorCode::Catalog, None),
            K::Persona(_) => (ErrorCode::Persona, None),
            K::Agent(_) => (ErrorCode::Agent, None),
            K::Tool(_) => (ErrorCode::Tool, None),
            K::Workflow(_) => (ErrorCode::Workflow, None),
            K::Graph(_) => (ErrorCode::Graph, None),
            K::Store(_) => (ErrorCode::Store, None),
            #[cfg(feature = "knowledge")]
            K::Context(_) => (ErrorCode::Context, None),
            K::HostFailed { run_id, .. } => (ErrorCode::HostCallback, Some(run_id.to_string())),
            K::Failed { run_id, .. } => (ErrorCode::Failed, Some(run_id.to_string())),
            K::Paused { run_id, .. } => (ErrorCode::Paused, Some(run_id.to_string())),
            K::Retries { run_id, .. } => (ErrorCode::Retries, Some(run_id.to_string())),
            K::Cancelled { run_id } => (ErrorCode::Cancelled, Some(run_id.to_string())),
            K::LeaseLost { run_id, .. } => (ErrorCode::Store, Some(run_id.to_string())),
            #[allow(unreachable_patterns)]
            _ => (ErrorCode::Internal, None),
        };
        assert!(!message.is_empty());
        FfiError {
            code,
            message,
            run_id,
        }
    }
}
