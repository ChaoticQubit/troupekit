#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

mod agent;
mod agent_history;
mod built;
mod error;
mod flow;
mod graph;
mod history;
#[cfg(feature = "knowledge")]
pub mod knowledge;
mod laws;
#[cfg(feature = "knowledge")]
mod memory;
mod model;
mod output;
mod patterns;
mod route;
mod storage;
mod team_agent;
mod tool;
mod trace;

#[doc(hidden)]
pub mod __private;

pub use agent::{Agent, MAX_PERSONA_BYTES};
pub use built::{
    BuiltAgent, Input, MAX_STEPS_PER_WINDOW, Progress, RunOutcome, RunStream, StreamSettings,
};
pub use error::KitError;
pub use flow::Trigger;
pub use graph::{BuiltGraph, Graph, GraphReport};
#[cfg(feature = "knowledge")]
pub use knowledge::Knowledge;
pub use laws::Laws;
#[cfg(feature = "knowledge")]
pub use memory::AgentMemory;
pub use output::{IntoToolOutput, Json};
pub use patterns::{Crew, Handoff, Task, Team};
pub use storage::Storage;
pub use team_agent::TeamMode;
pub use tool::{AsTool, tool};
pub use troupekit_core::store::MIN_LEASE_MS;
pub use troupekit_graph::Reducer;
pub use troupekit_macros::{agent, tool};
#[doc(hidden)]
pub use troupekit_tools as tools;
pub use troupekit_tools::JsonSchema;
pub use troupekit_tools::{Tool, ToolContext, ToolOutput};

/// The names most programs need, for `use troupekit::prelude::*;`.
/// Builder, built agent, outcome, storage, laws, errors, tools and the
/// team, crew and handoff builders.
/// `AsTool`, `IntoToolOutput` and `Input` stay at the crate root.
pub mod prelude {
    pub use crate::{
        Agent, BuiltAgent, BuiltGraph, Crew, Graph, Handoff, Json, KitError, Laws, RunOutcome,
        Storage, Task, Team, agent, tool,
    };
    #[cfg(feature = "knowledge")]
    pub use crate::{AgentMemory, Knowledge};
    pub use troupekit_trace::Trace;
}

#[cfg(feature = "local")]
mod local;
#[cfg(feature = "local")]
pub use local::LocalChoice;
