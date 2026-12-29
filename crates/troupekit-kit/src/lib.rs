//! The builders, macros and prelude behind the `troupekit` crate: [`Agent`]
//! and [`Graph`] turn a name, a model and instructions into a checked,
//! runnable agent or pipeline, with tools, limits, checkpoints and laws.
//!
//! Most programs depend on `troupekit` and use `troupekit::prelude::*`,
//! which re-exports this crate; the `#[agent]` and `#[tool]` macros expand
//! to paths under `troupekit`. Depend on `troupekit-kit` directly only to
//! use the builders without the facade.
//!
//! # Features
//!
//! - `sqlite` (default): `Storage::sqlite` checkpoints that runs resume
//!   from, also in a later process.
//! - `reqwest` (default): the HTTP transport for cloud models.
//! - `knowledge`: `AgentMemory`, `Knowledge` and folder search.
//! - `local`: on-device models through `LocalChoice`; `llama` adds the
//!   llama.cpp backend.
//!
//! # Examples
//!
//! ```no_run
//! use troupekit_kit::{Agent, KitError, Storage};
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), KitError> {
//! let agent = Agent::new("support")
//!     .model("anthropic/claude-haiku-5-5")
//!     .instructions("Answer questions about the user's order.")
//!     .checkpoints(Storage::sqlite("runs.db"))
//!     .build()
//!     .await?;
//! let outcome = agent.run_with("Where is order A-1001?").await?;
//! println!("{}", outcome.text());
//! let again = agent.resume(outcome.run_id()).await?;
//! assert_eq!(again, outcome.text());
//! # Ok(())
//! # }
//! ```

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
pub use memory::{AgentMemory, IngestRecovery, IngestSettlement};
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
    pub use troupekit_trace::{LogLevel, Trace};
}

#[cfg(feature = "local")]
mod local;
#[cfg(feature = "local")]
pub use local::LocalChoice;
