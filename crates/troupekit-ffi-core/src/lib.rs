//! The language-neutral API that the Swift, Kotlin and Python bindings
//! wrap. [`AgentBuilder`], [`GraphBuilder`] and their handles take and
//! return plain strings, numbers and records; every failure is one
//! [`FfiError`] with a stable [`ErrorCode`]; every async call runs on one
//! shared runtime, tuned once with [`init`].
//!
//! Rust programs use the `troupekit` crate instead. This crate exists so
//! the `troupekit-ffi` (UniFFI) and `troupekit-py` (PyO3) adapters stay
//! thin and behave the same.
//!
//! # Features
//!
//! - `sqlite` (default): [`AgentBuilder::sqlite`] and
//!   [`GraphBuilder::sqlite`] checkpoints; without it those setters make
//!   `build` fail with `Unsupported`.
//! - `reqwest` (default): the HTTP transport for cloud models.
//! - `knowledge` (default): the `knowledge` and `memory` setters,
//!   `HostEmbedder`, `KnowledgeConfig` and `MemoryConfig`.
//!
//! # Examples
//!
//! ```no_run
//! use troupekit_ffi_core::{AgentBuilder, FfiError};
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), FfiError> {
//! let agent = AgentBuilder::new("helper".into())
//!     .model("anthropic/claude-haiku-5-5".into())
//!     .instructions("Answer briefly.".into())
//!     .sqlite("runs.db".into())
//!     .build()
//!     .await?;
//! let run_id = agent.start("What is a checkpoint?".into()).await?;
//! println!("{}", agent.resume(run_id).await?);
//! # Ok(())
//! # }
//! ```

mod agent;
mod cancel;
mod error;
mod graph;
mod history;
mod host;
mod host_model;
#[cfg(test)]
mod host_model_tests;
#[cfg(test)]
mod host_tests;
mod host_transport;
#[cfg(test)]
mod host_transport_tests;
mod records;
mod runtime;
mod store;
mod stream;
#[cfg(test)]
mod stream_tests;
mod team;

pub use agent::{AgentBuilder, AgentHandle, LogLevel};
pub use cancel::{CancelToken, until_cancelled};
pub use error::{ErrorCode, FfiError};
pub use graph::{GraphBuilder, GraphHandle};
#[cfg(feature = "knowledge")]
pub use host::HostEmbedder;
pub use host::{
    EventListener, HostModel, HostTool, HostTransport, HttpSink, TokenSink, TraceListener,
};
pub use records::{
    FfiCheckpoint, FfiEvent, FfiEventKind, FfiForkLink, FfiPause, FfiQuestionRoute, FfiReducer,
    FfiTeamMode, FfiUsage, GraphResult, HostError, HostHeader, HostHttpRequest, HostMessage,
    HostModelCaps, HostReply, HostRequest, Progress, RunResult,
};
#[cfg(feature = "knowledge")]
pub use records::{KnowledgeConfig, MemoryConfig};
pub use runtime::{RuntimeSettings, init};
pub use store::{SqliteOptions, StoreDurability, StoreKey};
pub use stream::RunStream;

/// Names the folder of the process log.
///
/// Call this before the first agent or graph is built. A non-empty
/// `TROUPEKIT_LOG_DIR` wins: the call then succeeds and changes nothing.
/// The folder is set once for the process, and nothing is created until the
/// first record. It does not turn the log on.
///
/// On iOS and Android nothing is written without a folder. On iOS, the app
/// first creates a folder inside its Application Support folder, then
/// excludes it from backup, then passes it here. On Android, pass a folder
/// inside `context.noBackupFilesDir`.
/// Keep the folder private to the app, because the log names tools, agents
/// and models.
///
/// # Errors
///
/// [`ErrorCode::InvalidArgument`] for an empty path, for a relative path
/// that cannot be made absolute, and when the process already has another
/// folder, or wrote its first record on a phone without one. The message
/// never holds the path.
///
/// # Examples
///
/// ```no_run
/// troupekit_ffi_core::set_log_dir("/data/app/no_backup/troupekit".into())?;
/// # Ok::<(), troupekit_ffi_core::FfiError>(())
/// ```
pub fn set_log_dir(path: String) -> Result<(), FfiError> {
    troupekit_trace::set_log_dir(path)
        .map_err(|error| FfiError::new(ErrorCode::InvalidArgument, error.to_string()))
}

/// Returns the troupekit version this library was built from.
///
/// This is the workspace package version, for example `0.1.0`, which
/// every troupekit crate shares, so it matches `troupekit-core`.
pub fn version() -> String {
    let value = env!("CARGO_PKG_VERSION");
    assert!(!value.is_empty());
    assert!(value.split('.').count() == 3);
    value.to_owned()
}
