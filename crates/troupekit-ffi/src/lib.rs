//! The Swift and Kotlin bindings of Troupekit, generated with UniFFI.
//!
//! Every exported type wraps one from `troupekit-ffi-core` and converts
//! its records and errors, so Swift, Kotlin and Python (through
//! `troupekit-py`) behave the same. Apps use the generated `Troupekit`
//! Swift package or the `dev.troupekit` Kotlin library; Rust programs use
//! the `troupekit` crate instead.
//!
//! # Features
//!
//! - `sqlite`, `reqwest` and `knowledge` (all default): passed through to
//!   `troupekit-ffi-core`.
//! - `bindgen`: builds the `uniffi-bindgen` binary that generates the
//!   Swift and Kotlin sources.

uniffi::setup_scaffolding!();

mod agent;
mod cancel;
mod error;
mod graph;
mod host;
mod records;
mod store;
mod stream;

pub use agent::{AgentBuilder, AgentHandle, LogLevel};
pub use cancel::CancelToken;
pub use error::{ErrorCode, HostError, TroupekitError};
pub use graph::{GraphBuilder, GraphHandle};
#[cfg(feature = "knowledge")]
pub use host::HostEmbedder;
pub use host::{
    EventListener, HostModel, HostTool, HostTransport, HttpSink, TokenSink, TraceListener,
};
pub use records::{
    Event, EventKind, GraphResult, HostHeader, HostHttpRequest, HostMessage, HostModelCaps,
    HostReply, HostRequest, Pause, Progress, RunResult, RuntimeSettings, Usage,
};
#[cfg(feature = "knowledge")]
pub use records::{KnowledgeConfig, MemoryConfig};
pub use store::{SqliteOptions, StoreDurability, StoreKey};
pub use stream::RunStream;

/// Returns the troupekit version, exported to Swift and Kotlin: the value
/// of `troupekit_ffi_core::version`, passed through unchanged.
#[uniffi::export]
pub fn version() -> String {
    troupekit_ffi_core::version()
}

/// Sets the process-wide runtime once, before the first agent is built.
/// Exported as `initialize`.
///
/// # Errors
///
/// The errors of `troupekit_ffi_core::init`, as
/// `TroupekitError::Failure` with the code as a number.
#[uniffi::export(name = "initialize")]
pub fn init(settings: RuntimeSettings) -> Result<(), TroupekitError> {
    Ok(troupekit_ffi_core::init(settings.into())?)
}

/// Names the folder of the process log, exported to Swift and Kotlin.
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
/// The errors of `troupekit_ffi_core::set_log_dir`, as
/// `TroupekitError::Failure` with the code as a number: an empty path, a
/// path that cannot be made absolute, or another folder already in use.
/// The message never holds the path.
#[uniffi::export]
pub fn set_log_dir(path: String) -> Result<(), TroupekitError> {
    Ok(troupekit_ffi_core::set_log_dir(path)?)
}
