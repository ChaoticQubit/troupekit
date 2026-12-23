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
