//! Persona TOML agents for Troupekit: a layered persona loader with strict
//! validation, and `AgentRun`, a serializable state machine the host steps
//! and checkpoints, with concurrent allowed tools, typed output, evals with
//! one repair round, layered budgets and core events.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub mod budget;
pub mod delegate;
pub mod dsl;
pub mod error;
pub mod eval;
pub mod io;
pub mod loader;
pub mod persona;
mod record;
pub mod run;
pub mod schema;

pub use io::{AgentIo, EventSink, ModelHandle, SimpleIo, VecSink};
pub use run::{
    AgentRun, PendingCall, RUN_FORMAT, RunState, StepOutcome, drive, shared_cache_warning,
};
pub use troupekit_context::embed::Embedder;

pub use budget::{InMemoryLedger, Limits, PeriodLimit, UsageLedger};
pub use delegate::{AgentTool, DelegateSettings, DelegationTools};
pub use dsl::{Call, parse_call};
pub use error::{AgentError, PersonaError};
pub use eval::{EvalFn, EvalRegistry};
pub use loader::{DirSource, MemorySource, PersonaLoader, PersonaSource, builtin};
pub use persona::{
    Budget, CacheMatch, CacheSettings, DEFAULT_MAX_TOKENS, DEFAULT_MAX_TURNS, Persona,
};
pub use schema::{compile_output, validate};
