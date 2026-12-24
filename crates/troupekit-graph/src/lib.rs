//! Durable workflows for Troupekit: a TOML graph of agent, tool, human,
//! router, join and end nodes over a typed shared state.
//!
//! [`Workflow::parse`] validates a workflow file, and [`GraphRun`] runs it
//! as a serializable state machine the host steps and checkpoints, with
//! parallel branches, human pauses, graph budgets and retries. A
//! [`GraphIo`] supplies the models, tools, personas and conditions on every
//! step; [`testing`] holds a closure model and tool for tests.
//!
//! Most applications reach this crate as `troupekit::graph` through the
//! `troupekit` facade, whose runner drives graph runs over a troupe's queue
//! and checkpoints; depend on it directly to drive a graph run from your
//! own host.
//!
//! # Feature flags
//!
//! - `reqwest` (default): enables the `reqwest` feature of
//!   `troupekit-agent` and `troupekit-tools`.
//!
//! # Examples
//!
//! ```
//! use serde_json::Map;
//! use std::sync::Arc;
//! use troupekit_agent::{Limits, MemorySource, PersonaLoader, SimpleIo};
//! use troupekit_graph::testing::{FnModel, text_reply};
//! use troupekit_graph::{GraphOutcome, GraphRun, SimpleGraphIo, Workflow};
//! use troupekit_providers::Price;
//! use troupekit_tools::ToolRegistry;
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let model = Arc::new(FnModel::new("fake/m", |_| text_reply("hello", 10)));
//! let price = Price {
//!     input_usd_micros_per_mtok: 1_000_000,
//!     output_usd_micros_per_mtok: 2_000_000,
//!     verified: true,
//!     long_context: None,
//!     search_usd_micros: 0,
//!     cache_read_usd_micros_per_mtok: None,
//!     cache_write_usd_micros_per_mtok: None,
//! };
//! let agent = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, price);
//! let persona = "name = 'helper'\ndisplay_name = 'Helper'\nrole = 'Greets.'\n\
//!                goal = 'Say hello.'\ninstructions = 'Be brief.'\nmodel = 'fake/m'\n";
//! let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
//!     "app",
//!     [("helper.toml".to_string(), persona.to_string())],
//! ))]);
//! let io = SimpleGraphIo::new(Arc::new(agent), personas);
//!
//! let text = "name = 'greet'\nstart = 'hello'\n[state]\nreply = 'string'\n\
//!             [[nodes]]\nid = 'hello'\nkind = 'agent'\npersona = 'helper'\n\
//!             prompt = 'Say hello.'\nwrites = 'reply'\n\
//!             [[nodes]]\nid = 'done'\nkind = 'end'\n\
//!             [[edges]]\nfrom = 'hello'\nto = 'done'\n";
//! let workflow = Workflow::parse("greet.toml", text)?;
//! let mut run = GraphRun::new(workflow, Map::new(), Limits::default(), &io).await?;
//! loop {
//!     match run.step(&io).await {
//!         GraphOutcome::Continue => continue,
//!         GraphOutcome::Done(state) => {
//!             assert_eq!(state["reply"], "hello");
//!             break;
//!         }
//!         other => panic!("unexpected outcome {other:?}"),
//!     }
//! }
//! # Ok(())
//! # }
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub mod condition;
pub mod error;
pub mod flow;
mod flow_check;
pub mod io;
pub mod patterns;
pub mod run;
pub mod settle;
pub mod testing;
pub mod workflow;

pub use condition::{ConditionFn, Conditions};
pub use error::{GraphError, WorkflowError};
pub use flow::{BudgetSplit, Flow, FlowKind, GRAPH_FORMAT_FLOW, JoinMode, Reducer};
pub use io::{GraphIo, SimpleGraphIo};
pub use run::{ChildStep, GRAPH_FORMAT, GraphOutcome, GraphRun, GraphStatus, HumanAsk, Stop};
pub use workflow::{Ask, Edge, Node, NodeKind, Workflow};
