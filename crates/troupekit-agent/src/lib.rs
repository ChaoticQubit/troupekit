//! Persona TOML agents for Troupekit: a layered persona loader with strict
//! validation, and a run state machine with tools, typed output, evals and
//! budgets.
//!
//! [`PersonaLoader`] finds and validates a [`Persona`] across
//! [`PersonaSource`]s. [`AgentRun`] is a serializable state machine the
//! host steps and checkpoints, with concurrent allowed tools, typed output,
//! evals with one repair round, layered budgets ([`Limits`]) and core
//! events. An [`AgentIo`] such as [`SimpleIo`] supplies the models, tools,
//! evals, usage ledger, event sink and clock on every step, and [`drive`]
//! steps a run and saves its checkpoints.
//!
//! Most applications reach this crate as `troupekit::agent` through the
//! `troupekit` facade; depend on it directly to run personas from your own
//! host.
//!
//! # Feature flags
//!
//! - `reqwest` (default): enables the `reqwest` feature of
//!   `troupekit-tools`.
//!
//! # Examples
//!
//! ```
//! # use async_trait::async_trait;
//! # use troupekit_core::error::ProviderError;
//! # use troupekit_core::event::Usage;
//! # use troupekit_providers::{CompletionRequest, CompletionResponse, Delta, Model, StopReason};
//! use std::sync::Arc;
//! use troupekit_agent::{AgentRun, Limits, MemorySource, PersonaLoader, SimpleIo, StepOutcome, drive};
//! use troupekit_core::inmem::InMemCheckpoints;
//! use troupekit_core::message::{Message, Role};
//! use troupekit_providers::Price;
//! use troupekit_tools::ToolRegistry;
//! # struct Hello;
//! # #[async_trait]
//! # impl Model for Hello {
//! #     fn id(&self) -> &str {
//! #         "fake/m"
//! #     }
//! #     async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
//! #         let usage = Usage { input_tokens: 10, output_tokens: 5, cost_usd_micros: 0, ..Usage::default() };
//! #         Ok(CompletionResponse {
//! #             message: Message::text(Role::Assistant, "hello"),
//! #             usage,
//! #             stop: StopReason::EndTurn,
//! #         })
//! #     }
//! #     async fn stream(
//! #         &self,
//! #         req: &CompletionRequest,
//! #         _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
//! #     ) -> Result<CompletionResponse, ProviderError> {
//! #         self.complete(req).await
//! #     }
//! # }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), troupekit_agent::AgentError> {
//! let price = Price {
//!     input_usd_micros_per_mtok: 1_000_000,
//!     output_usd_micros_per_mtok: 2_000_000,
//!     verified: true,
//!     long_context: None,
//!     search_usd_micros: 0,
//!     cache_read_usd_micros_per_mtok: None,
//!     cache_write_usd_micros_per_mtok: None,
//! };
//! let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", Arc::new(Hello), price);
//! let persona = "name = 'helper'\ndisplay_name = 'Helper'\nrole = 'Greets.'\n\
//!                goal = 'Say hello.'\ninstructions = 'Be brief.'\nmodel = 'fake/m'\n";
//! let loader = PersonaLoader::new(vec![Arc::new(MemorySource::new(
//!     "app",
//!     [("helper.toml".to_string(), persona.to_string())],
//! ))]);
//! let persona = loader.load("helper").await?;
//!
//! let input = vec![Message::text(Role::User, "Hi")];
//! let mut run = AgentRun::new(&persona, input, Limits::default(), &io).await?;
//! let outcome = drive(&mut run, &io, &InMemCheckpoints::default()).await?;
//! assert_eq!(outcome, StepOutcome::Done("hello".into()));
//! assert_eq!(run.usage().cost_usd_micros, 20);
//! # Ok(())
//! # }
//! ```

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
