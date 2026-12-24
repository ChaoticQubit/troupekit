//! The Python bindings of Troupekit, built with PyO3 as the
//! `troupekit` wheel: a thin adapter over `troupekit-ffi-core`, so Python
//! behaves as the Swift and Kotlin bindings do.
//!
//! Python programs `import troupekit` (or `troupekit.aio` for asyncio);
//! Rust programs use the `troupekit` crate instead.
//!
//! # Features
//!
//! - `sqlite`, `reqwest` and `knowledge` (all default): passed through to
//!   `troupekit-ffi-core`. Without `knowledge` the module has no
//!   `HostEmbedder`, `KnowledgeConfig` or `MemoryConfig`.

use pyo3::prelude::*;
use std::path::PathBuf;

mod agent;
mod block;
mod error;
mod graph;
mod host;
mod records;
mod stream;

/// Returns the troupekit version, exported to Python: the value of
/// `troupekit_ffi_core::version`, passed through unchanged.
#[pyfunction]
fn version() -> String {
    troupekit_ffi_core::version()
}

/// Sets the process-wide runtime once, before the first agent is built.
/// Raises `TroupekitError` from the neutral layer, for example for
/// settings out of bounds or a second call with other settings.
#[pyfunction]
fn init(py: Python<'_>, settings: records::RuntimeSettings) -> PyResult<()> {
    troupekit_ffi_core::init(settings.into()).map_err(|e| error::raise(py, e))
}

/// Names the folder of the process log, a `str` or `os.PathLike`.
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
/// Raises `TroupekitError` with `ErrorCode.InvalidArgument` for an empty
/// path, a path that is not UTF-8 or cannot be made absolute, or another
/// folder already in use. The message never holds the path.
#[pyfunction]
fn set_log_dir(py: Python<'_>, path: PathBuf) -> PyResult<()> {
    let path = path.into_os_string().into_string().map_err(|_| {
        let error = troupekit_ffi_core::FfiError::new(
            troupekit_ffi_core::ErrorCode::InvalidArgument,
            "the log folder path is not UTF-8",
        );
        error::raise(py, error)
    })?;
    troupekit_ffi_core::set_log_dir(path).map_err(|e| error::raise(py, e))
}

/// The native module `troupekit._troupekit` that the Python package
/// re-exports, with every exported function, class and exception added.
#[pymodule]
fn _troupekit(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.add_function(wrap_pyfunction!(version, module)?)?;
    module.add_function(wrap_pyfunction!(init, module)?)?;
    module.add_function(wrap_pyfunction!(set_log_dir, module)?)?;
    module.add("TroupekitError", py.get_type::<error::TroupekitError>())?;
    module.add("HostError", py.get_type::<error::HostError>())?;
    module.add_class::<error::ErrorCode>()?;
    module.add_class::<agent::AgentBuilder>()?;
    module.add_class::<agent::AgentHandle>()?;
    module.add_class::<graph::GraphBuilder>()?;
    module.add_class::<graph::GraphHandle>()?;
    module.add_class::<stream::RunStream>()?;
    module.add_class::<block::Cancel>()?;
    module.add_class::<host::EventListener>()?;
    module.add_class::<host::TraceListener>()?;
    module.add_class::<host::HostTool>()?;
    module.add_class::<host::HostModel>()?;
    module.add_class::<host::HostTransport>()?;
    module.add_class::<host::TokenSink>()?;
    module.add_class::<host::HttpSink>()?;
    module.add_class::<records::RuntimeSettings>()?;
    module.add_class::<records::Usage>()?;
    module.add_class::<records::RunResult>()?;
    module.add_class::<records::TeamMode>()?;
    module.add_class::<records::Reducer>()?;
    module.add_class::<records::LogLevel>()?;
    module.add_class::<records::Checkpoint>()?;
    module.add_class::<records::ForkLink>()?;
    module.add_class::<records::QuestionRoute>()?;
    module.add_class::<records::GraphResult>()?;
    module.add_class::<records::Progress>()?;
    module.add_class::<records::Pause>()?;
    module.add_class::<records::EventKind>()?;
    module.add_class::<records::Event>()?;
    module.add_class::<records::HostModelCaps>()?;
    module.add_class::<records::HostMessage>()?;
    module.add_class::<records::HostRequest>()?;
    module.add_class::<records::HostReply>()?;
    module.add_class::<records::HostHeader>()?;
    module.add_class::<records::HostHttpRequest>()?;
    module.add_class::<records::StoreDurability>()?;
    module.add_class::<records::SqliteOptions>()?;
    module.add_class::<records::StoreKey>()?;
    add_knowledge(module)
}

/// Adds `HostEmbedder`, `KnowledgeConfig` and `MemoryConfig` to the module
/// when the `knowledge` feature is on.
#[cfg(feature = "knowledge")]
fn add_knowledge(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<host::HostEmbedder>()?;
    module.add_class::<records::KnowledgeConfig>()?;
    module.add_class::<records::MemoryConfig>()?;
    Ok(())
}

/// Adds nothing: this build has no `knowledge` feature. The import still
/// succeeds; the knowledge names are then missing from the module.
#[cfg(not(feature = "knowledge"))]
fn add_knowledge(_module: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
