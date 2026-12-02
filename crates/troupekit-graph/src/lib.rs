//! Durable workflows for Troupekit: a TOML graph of agent, tool, human,
//! router, join and end nodes over a typed shared state, run by `GraphRun`,
//! a serializable state machine the host steps and checkpoints, with
//! parallel branches, human pauses, graph budgets and retries.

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
pub use run::{GRAPH_FORMAT, GraphOutcome, GraphRun, GraphStatus, HumanAsk, Stop};
pub use workflow::{Ask, Edge, Node, NodeKind, Workflow};
