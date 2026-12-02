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

pub use agent::{AgentBuilder, AgentHandle};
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

/// Returns the troupekit version this library was built from.
/// Input: none. Output: the workspace package version, for example `0.1.0`,
/// which every troupekit crate shares, so it matches `troupekit-core`.
pub fn version() -> String {
    let value = env!("CARGO_PKG_VERSION");
    assert!(!value.is_empty());
    assert!(value.split('.').count() == 3);
    value.to_owned()
}
