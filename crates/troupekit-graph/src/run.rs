//! The graph run state machine: status, outcomes, steps and checkpoints.

use crate::error::GraphError;
use crate::flow::{BudgetSplit, Flow, FlowKind, GRAPH_FORMAT_FLOW, JoinMode};
use crate::io::{Emitter, GraphIo, NodeIo, ToolsIo};
use crate::settle::record_owed;
use crate::workflow::{Ask, Node, NodeKind, Workflow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use troupekit_agent::budget::PeriodHold;
use troupekit_agent::dsl::is_ident;
use troupekit_agent::io::AgentIo;
use troupekit_agent::persona::{RunLog, SavedTrace, open_trace, valid_name};
use troupekit_agent::{
    AgentRun, AgentTool, Budget, DelegateSettings, DelegationTools, Limits, Persona, RunState,
    StepOutcome, compile_output,
};
use troupekit_core::error::CoreError;
use troupekit_core::event::{EventBody, PauseReason, Usage};
use troupekit_core::ids::RunId;
use troupekit_core::join::join_all;
use troupekit_core::message::{Message, Role};
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore, LedgerId, check_record_op};
use troupekit_tools::{
    HeldRoom, OwedEntry, StopFlag, ToolContext, ToolError, ToolOutput, ToolRegistry,
    fence_untrusted, valid_tool_name,
};
use troupekit_trace::{
    Ctx, Instrumented, Level, Span, Trace, TraceSpec, content, trace, trace_span,
};

/// Version of the serialized graph run of a 0.1 workflow.
/// A run of a flow that uses a 0.5 feature writes `GRAPH_FORMAT_FLOW` (2).
/// `from_checkpoint` refuses any other, so a deploy never resumes a run it
/// cannot read.
pub const GRAPH_FORMAT: u32 = 1;

const MAX_RETRY_DELAY_MS: u64 = 300_000;
const BASE_RETRY_DELAY_MS: u64 = 1_000;

/// Where a graph run stands, as in the run lifecycle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum GraphStatus {
    /// Before its first step or after a resume.
    Queued,
    /// Only inside [`GraphRun::step`].
    Running,
    /// Between steps.
    Checkpointed,
    /// Waiting for a human answer; `reason` says why.
    WaitingHuman { reason: PauseReason },
    /// Waiting for a budget raise; `reason` says why.
    WaitingBudget { reason: PauseReason },
    /// Finished.
    Done,
    /// Failed or stopped; `error` says what went wrong.
    Failed { error: String },
}

/// Why a run was stopped from outside a step: it used up its active-work
/// time limit, or its owner cancelled it. A stopped run is `failed` and
/// takes no step until [`GraphRun::retry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Stop {
    /// The run used up its active-work time limit of `limit_ms`
    /// milliseconds.
    TimeLimit { limit_ms: u64 },
    /// The owner cancelled the run.
    Cancelled,
}

impl Stop {
    fn error(&self) -> String {
        match self {
            Stop::TimeLimit { limit_ms } => {
                format!("time limit of {limit_ms} ms of active work reached")
            }
            Stop::Cancelled => "cancelled".into(),
        }
    }

    /// Returns the fixed code of this stop for trace records.
    fn code(&self) -> &'static str {
        match self {
            Stop::TimeLimit { .. } => "time_limit",
            Stop::Cancelled => "cancelled",
        }
    }
}

/// Why a run failed inside a step. `Tool`: a tool node's call failed on a
/// store or network error; `Transient`: transient retries ran out, or the
/// usage ledger failed a step without a store; `Child`:
/// a subflow child failed retryably. These can be retried. `Host`: an agent
/// node's host model failed in its own callback. `Final`: anything else.
/// `Host` and `Final` are not retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Failure {
    Final,
    Tool,
    Transient,
    Child,
    Host,
}

impl Failure {
    /// Returns the fixed code of this kind of failure for trace records.
    fn code(self) -> &'static str {
        match self {
            Failure::Final => "failed",
            Failure::Tool => "tool_failed",
            Failure::Transient => "retries_exhausted",
            Failure::Child => "subflow_failed",
            Failure::Host => "host",
        }
    }

    fn of_error(error: &str) -> Failure {
        let subflow = error
            .strip_prefix("node `")
            .and_then(|rest| rest.split_once("`: "))
            .is_some_and(|(_, rest)| rest.starts_with("subflow: "));
        if subflow {
            return Failure::Child;
        }
        let after_node = error
            .strip_prefix("node `")
            .and_then(|rest| rest.split_once("`: tool `"))
            .and_then(|(_, rest)| rest.split_once("`: "))
            .map(|(_, rest)| rest);
        let retries = error
            .strip_prefix("error after ")
            .is_some_and(|rest| rest.contains(" retries: "));
        match after_node {
            Some(rest) if rest.starts_with("failed: ") || rest.starts_with("http: ") => {
                Failure::Tool
            }
            _ if retries => Failure::Transient,
            _ => Failure::Final,
        }
    }
}

/// An edit before an interrupted step repeats. Absence is distinct from
/// a stored null, including for routers that test whether a key exists.
/// Untracked keys cannot be edited.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PreviousInput {
    Missing,
    Present(Value),
}

#[derive(Clone, Copy)]
struct StepInputs<'a> {
    state: &'a Map<String, Value>,
    before: &'a BTreeMap<String, PreviousInput>,
    scratch: Option<&'a Map<String, Value>>,
}

impl StepInputs<'_> {
    fn get(&self, key: &str) -> Option<&Value> {
        match self.before.get(key) {
            Some(PreviousInput::Missing) => None,
            Some(PreviousInput::Present(value)) => Some(value),
            None => self
                .scratch
                .and_then(|s| s.get(key))
                .or_else(|| self.state.get(key)),
        }
    }
}

/// The step and branch index a failed tool call first ran with and the
/// arguments it was called with, so a retry repeats that call. Arguments
/// that hold an untracked value are held in memory only, and `unsaved` says
/// that the checkpoint does not have them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallKey {
    step: u64,
    index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    args: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unsaved: bool,
    #[serde(skip)]
    held: Held,
}

/// Arguments that are never saved or printed and take no part in comparing
/// runs.
#[derive(Clone, Default)]
struct Held(Option<Map<String, Value>>);

impl std::fmt::Debug for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "held" } else { "none" })
    }
}

impl PartialEq for Held {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// What a tool node's call is made with: its reads now, the arguments it
/// was first called with, or none, as they were not saved and are no longer
/// held.
#[derive(Clone, Copy)]
enum CallArgs<'a> {
    Read,
    Pinned(&'a Map<String, Value>),
    Lost,
}

impl<'a> CallArgs<'a> {
    /// Returns what the call of a branch pinned as `call` is made with.
    fn of(call: Option<&'a CallKey>) -> CallArgs<'a> {
        let Some(call) = call else {
            return CallArgs::Read;
        };
        match call.args.as_ref().or(call.held.0.as_ref()) {
            Some(args) => CallArgs::Pinned(args),
            None if call.unsaved => CallArgs::Lost,
            None => CallArgs::Read,
        }
    }
}

/// A tool node call that failed: the message, and whether the error kind
/// is one a later call may not repeat (`failed`, `http`).
struct ToolFailure {
    message: String,
    transient: bool,
    reason: &'static str,
    args: Option<Map<String, Value>>,
}

/// What a tool node's call returns: the output or failure, the spend, the
/// refused entries and the room handed over.
type ToolRun = (
    Result<Value, ToolFailure>,
    Usage,
    Vec<Owed>,
    Option<HeldRoom>,
);

/// The code of the node failure that failed the run, for trace records. It
/// is never saved and takes no part in comparing runs.
#[derive(Debug, Clone, Default)]
struct Why(Option<&'static str>);

impl PartialEq for Why {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// How a branch's work ended, in the order a step applies it, so a failure
/// for good ends the step before one a retry continues.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    Finished,
    Final,
    Retryable,
}

fn end_of(work: &Work, branch: &Branch) -> End {
    let retryable = match work {
        Work::Tool(Err(f), _) => f.transient,
        Work::Agent(StepOutcome::Failed(_)) => false,
        Work::Flow(GraphOutcome::Failed(_)) => {
            matches!(&branch.at, At::Flow { run } if !run.host_failed() && run.retryable())
        }
        _ => return End::Finished,
    };
    match retryable {
        true => End::Retryable,
        false => End::Final,
    }
}

/// Returns the results with their branch indexes, finished ones first, then
/// those failed for good, then those failed retryably, each group in branch
/// order, so a step applies every finished branch before a failure ends it.
fn failures_last(results: Vec<Work>, branches: &[Branch]) -> Vec<(usize, Work)> {
    let mut out: Vec<(usize, Work)> = results.into_iter().enumerate().collect();
    out.sort_by_key(|(i, work)| end_of(work, &branches[*i]));
    out
}

/// Returns why the branch whose failure ends the step failed, in the order
/// of `failures_last`, `None` when no branch failed.
fn first_failure(works: &[Work], branches: &[Branch]) -> Option<&'static str> {
    let mut order: Vec<(&Work, &Branch)> = works.iter().zip(branches).collect();
    order.sort_by_key(|(work, b)| end_of(work, b));
    order.into_iter().find_map(|(work, b)| {
        let child = match &b.at {
            At::Agent { run, .. } => Some(run.failure_code()),
            At::Flow { run } => Some(run.failure_code()),
            At::Enter | At::Human { .. } | At::Answered | At::Joined | At::Left => None,
        };
        match work {
            Work::Idle => None,
            Work::Tool(result, _) => result.as_ref().err().map(|f| f.reason),
            Work::Agent(outcome) => child.filter(|_| matches!(outcome, StepOutcome::Failed(_))),
            Work::Flow(outcome) => child.filter(|_| matches!(outcome, GraphOutcome::Failed(_))),
        }
    })
}

/// Marks a `graph.step` span failed for `reason`.
fn fail_step(span: &mut Span, reason: &'static str) {
    span.fail("step failed");
    span.record("reason", reason);
}

/// Steps a branch's agent run under its `graph.step` span.
async fn step_agent(run: &mut AgentRun, io: &dyn AgentIo, mut span: Span) -> StepOutcome {
    let outcome = span.instrument(run.step(io)).await;
    if matches!(outcome, StepOutcome::Failed(_)) {
        fail_step(&mut span, run.failure_code());
    }
    outcome
}

/// Makes a tool node's call under its `graph.step` span.
async fn step_tool(mut span: Span, call: impl Future<Output = ToolRun>) -> ToolRun {
    let done = span.instrument(call).await;
    if let Err(failure) = &done.0 {
        fail_step(&mut span, failure.reason);
    }
    done
}

/// Records on a tool node's `tool.call` span how its call ended, failed
/// with a fixed reason when it did not succeed, and ends the span.
fn end_tool_span(mut span: Span, result: &Result<ToolOutput, ToolError>) {
    match result {
        Ok(out) if span.is_enabled() => {
            if out.is_error {
                span.fail("tool returned an error");
                span.record("reason", "tool_error");
            }
            span.record("is_error", out.is_error);
            span.record("output", content(out.content.as_str()));
        }
        Ok(_) => {}
        Err(e) => {
            span.fail("tool call failed");
            span.record("reason", e.code());
            span.record("error", content(e.to_string()));
        }
    }
}

/// What one `step` did. `Continue`: step again now. `RetryAt`: a transient
/// failure; step again at `at_ms`. `Waiting`, `Done` and `Failed` repeat on
/// every further step until a resume or budget raise. Any of them may still
/// owe, and an agent node's debt always waits for the next step: keep
/// stepping until `owes()` is false.
#[derive(Debug, Clone, PartialEq)]
pub enum GraphOutcome {
    /// Step again now.
    Continue,
    /// A transient `error`; step again at `at_ms`, in Unix milliseconds.
    RetryAt { at_ms: i64, error: String },
    /// Waiting for a human answer or a budget raise.
    Waiting(PauseReason),
    /// Finished; holds the final state.
    Done(Map<String, Value>),
    /// Failed; holds the error.
    Failed(String),
}

/// One hop from a run into a child run: the subflow node that runs the
/// child and, when that node is a map body, the item index of the branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildStep {
    /// The subflow node id in the run that holds the child.
    pub node: String,
    /// The map item index when the child runs as a map body.
    pub item: Option<usize>,
}

/// A human node waiting for its answer: the node, the child-run path to
/// it, what it asks, its prompt and the state keys it reads, as the host
/// shows them. Answer it with [`GraphRun::resume_at`], passing `path` and
/// `node` as listed.
#[derive(Debug, Clone, PartialEq)]
pub struct HumanAsk {
    /// The human node id.
    pub node: String,
    /// The hops from the top-level run to the child run holding the node,
    /// outermost first. Empty for a node of the top-level run.
    pub path: Vec<ChildStep>,
    /// What the node asks for.
    pub ask: Ask,
    /// The node's prompt, if any.
    pub prompt: Option<String>,
    /// The state keys the node reads, with their values.
    pub data: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "at", rename_all = "snake_case", deny_unknown_fields)]
enum At {
    Enter,
    Agent {
        run: Box<AgentRun>,
        call_cap: Option<u64>,
        run_cap: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share: Option<u64>,
        /// The key the agent run id was derived with. A branch without one
        /// comes from a checkpoint written before 0.5 when its run id is random.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    Human {
        data: Map<String, Value>,
    },
    Answered,
    Flow {
        run: Box<GraphRun>,
    },
    Joined,
    Left,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Branch {
    node: String,
    at: At,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call: Option<CallKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item: Option<Box<Item>>,
}

/// The branch-local part of one map item branch: its map node, item index,
/// the item key and value the body reads, and the body's result once it
/// left the body. Never written to shared state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    map: String,
    index: usize,
    key: String,
    value: Value,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    result: Option<Value>,
}

/// Reads a saved field as present, so a saved `null` stays a value and only a
/// missing field is `None`.
fn present<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(from).map(Some)
}

impl Branch {
    fn enter(node: &str) -> Branch {
        Branch {
            node: node.to_string(),
            at: At::Enter,
            call: None,
            item: None,
        }
    }

    fn step(&self) -> ChildStep {
        ChildStep {
            node: self.node.clone(),
            item: self.item.as_ref().map(|it| it.index),
        }
    }

    fn of_map(&self, map: &str) -> bool {
        self.item.as_ref().is_some_and(|it| it.map == map)
    }

    fn budget_paused(&self) -> Option<&PauseReason> {
        match &self.at {
            At::Agent { run, .. } => match run.state() {
                RunState::Paused { reason, .. } => Some(reason),
                _ => None,
            },
            At::Flow { run } => match &run.status {
                GraphStatus::WaitingBudget { reason } => Some(reason),
                _ => None,
            },
            _ => None,
        }
    }
}

enum Work {
    Idle,
    Flow(GraphOutcome),
    Agent(StepOutcome),
    Tool(Result<Value, ToolFailure>, Usage),
}

/// The durable result of one finished branch unit, kept as a branch write:
/// a tool's output and the spend it reported, or an agent's stepped run and
/// its outcome. Only successes are kept; a failed or retried unit runs
/// again, as in 0.1.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Finished {
    Tool {
        output: Value,
        #[serde(default)]
        usage: Usage,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        owed: Vec<Owed>,
    },
    Agent {
        run: Box<AgentRun>,
        outcome: AgentDone,
    },
    Flow {
        run: Box<GraphRun>,
        outcome: FlowDone,
    },
}

impl Finished {
    /// The cost of every entry this kept result still owes.
    fn costs(&self) -> Vec<u64> {
        match self {
            Finished::Tool { owed, .. } => owed.iter().map(|o| o.usage.cost_usd_micros).collect(),
            Finished::Agent { run, .. } => run
                .owed()
                .into_iter()
                .map(|o| o.1.cost_usd_micros)
                .collect(),
            Finished::Flow { run, .. } => run.debts().into_iter().map(|d| d.1).collect(),
        }
    }
}

/// The event `seq` range one restored attempt of a step emits from, kept
/// as a branch write of node `SEQ_NODE` before the attempt emits anything.
/// Each attempt owns `[from, from + SEQ_STRIDE)`, so a later restore starts
/// past every number an earlier attempt may have sent. `by` is new for
/// each restore, so two hosts that restore one step at once write
/// different bytes and the store refuses the second with a conflict; a
/// write from before `by` reads as `None`. Only `from` sets the ranges.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SeqRange {
    from: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    by: Option<RunId>,
}

const SEQ_NODE: &str = "#seq";
const UNSAVED_NODE: &str = "#unsaved";
const UNSAVED_BRANCH: u32 = u32::MAX - MAX_SEQ_RANGES as u32;

/// The node name of the write a durable step keeps for each child run it
/// makes at its start, so dropping that attempt also finds the child's
/// writes: one per child, from branch `CHILD_BRANCH` up.
const CHILD_NODE: &str = "#child";

/// The first branch index of the `CHILD_NODE` writes, above every real
/// branch and below the seq writes, which count down from `u32::MAX`.
const CHILD_BRANCH: u32 = 1 << 31;

/// The value of a `CHILD_NODE` write: the subflow node and the child
/// count the child was made with, from which `restore` derives its id,
/// so a write can only name a child this run would make; `restore` skips
/// one that names any other.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MadeChild {
    node: String,
    nth: u64,
}

/// Returns the run id of the child that run `parent` makes at subflow
/// node `node` with child count `nth`.
fn child_id(parent: RunId, node: &str, nth: u64) -> RunId {
    RunId::derived(parent, &child_key(node, nth))
}

/// Returns the key `child`, a flow child of a run, was derived with: the
/// key it kept. A child made or forked here has one; a checkpoint a store
/// returns may not.
///
/// # Errors
///
/// Returns `GraphError::Checkpoint` naming the child run when it has none.
fn child_key_of(child: &GraphRun) -> Result<&str, GraphError> {
    child.key.as_deref().ok_or_else(|| {
        GraphError::Checkpoint(format!("child run {} has no derivation key", child.run_id))
    })
}

/// Returns whether `id` is a version 8 id, the shape `RunId::derived` makes
/// and `RunId::new` (version 7) never does.
fn is_derived(id: RunId) -> bool {
    id.to_bytes()[6] >> 4 == 8
}

/// Returns the key `child_id` derives the child id with.
fn child_key(node: &str, nth: u64) -> String {
    format!("{node}:child:{nth}")
}

/// Returns the run id of the agent run that run `parent` makes at agent
/// node `node` with agent count `nth`. The id does not depend on the step,
/// so a restore makes the same id again even after an edit, a budget
/// raise or a stop moved the step on, and a kept write of that agent still
/// matches it; `restore_dropping_kept` skips the count ahead, so the re-run
/// makes a new one.
fn agent_id(parent: RunId, node: &str, nth: u64) -> RunId {
    RunId::derived(parent, &agent_key(node, nth))
}

/// Returns the key `agent_id` derives the agent run id with.
fn agent_key(node: &str, nth: u64) -> String {
    format!("{node}:agent:{nth}")
}
const SEQ_STRIDE: u64 = 1 << 32;
const MAX_SEQ_RANGES: usize = 1 << 16;

/// A seq range `restore` chose for the next attempt of `step`, written by
/// `step_durable` at branch index `branch` before the step emits. `base`
/// is the checkpoint's seq, used again when the store does not keep it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Reserve {
    step: u64,
    branch: u32,
    range: SeqRange,
    base: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum AgentDone {
    Continue,
    Paused { reason: PauseReason },
    Done { output: Value },
}

impl AgentDone {
    fn of(outcome: &StepOutcome) -> Option<AgentDone> {
        match outcome {
            StepOutcome::Continue => Some(AgentDone::Continue),
            StepOutcome::Paused(reason) => Some(AgentDone::Paused {
                reason: reason.clone(),
            }),
            StepOutcome::Done(output) => Some(AgentDone::Done {
                output: output.clone(),
            }),
            StepOutcome::Retry { .. } | StepOutcome::Failed(_) => None,
        }
    }

    fn outcome(self) -> StepOutcome {
        match self {
            AgentDone::Continue => StepOutcome::Continue,
            AgentDone::Paused { reason } => StepOutcome::Paused(reason),
            AgentDone::Done { output } => StepOutcome::Done(output),
        }
    }
}

/// What a child flow's step ended in, kept with the child run in a branch
/// write: the outcomes a restore can apply again. A failed or retried
/// child step is not kept; it runs again, as an agent's does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum FlowDone {
    Continue,
    Waiting { reason: PauseReason },
    Done { state: Map<String, Value> },
}

impl FlowDone {
    fn of(outcome: &GraphOutcome) -> Option<FlowDone> {
        match outcome {
            GraphOutcome::Continue => Some(FlowDone::Continue),
            GraphOutcome::Waiting(reason) => Some(FlowDone::Waiting {
                reason: reason.clone(),
            }),
            GraphOutcome::Done(state) => Some(FlowDone::Done {
                state: state.clone(),
            }),
            GraphOutcome::RetryAt { .. } | GraphOutcome::Failed(_) => None,
        }
    }

    fn outcome(self) -> GraphOutcome {
        match self {
            FlowDone::Continue => GraphOutcome::Continue,
            FlowDone::Waiting { reason } => GraphOutcome::Waiting(reason),
            FlowDone::Done { state } => GraphOutcome::Done(state),
        }
    }
}

/// Branch writes loaded by `GraphRun::restore`: the step they belong to
/// and, per branch index, the node and the finished unit. Applied only by
/// the `step_durable` call that runs that same step.
#[derive(Debug, Clone, PartialEq)]
struct Marks {
    step: u64,
    origins: Vec<u64>,
    done: BTreeMap<Slot, Finished>,
}

/// The boxed future of `GraphRun::check_kept`, which calls itself.
type CheckedKept<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = (Result<BTreeMap<usize, Finished>, GraphError>, Vec<u64>)>
            + Send
            + 'a,
    >,
>;

/// Which branch a kept write belongs to, stable across settle, restore and
/// step bumps: its node, its map item when it is one, and how many earlier
/// branches share both. Branch indices move when a settled branch fans out.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Slot {
    node: String,
    item: Option<(String, usize)>,
    nth: usize,
}

fn slots(branches: &[Branch]) -> Vec<Slot> {
    let mut out: Vec<Slot> = Vec::with_capacity(branches.len());
    for b in branches {
        let item = b.item.as_ref().map(|it| (it.map.clone(), it.index));
        let nth = out
            .iter()
            .filter(|s| s.node == b.node && s.item == item)
            .count();
        out.push(Slot {
            node: b.node.clone(),
            item,
            nth,
        });
    }
    out
}

/// A branch write as stored: the finished unit and the branch's slot
/// beside the node id the store keeps; a first-step write also carries
/// the fingerprint of the flow that wrote it. A plain `Finished` reads as the
/// first branch at its node, outside any map (a 0.5 pre-slot write).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum KeptWrite {
    Slotted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<(String, usize)>,
        nth: usize,
        finished: Finished,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<String>,
    },
    Plain(Finished),
}

/// One graph run as plain serializable data: the workflow snapshot, the
/// limits, the typed state, the active branches, status, usage, retry
/// count, event `seq` and step number.
///
/// The host calls [`GraphRun::step`] and saves [`GraphRun::checkpoint`]
/// after every step whose number moved.
///
/// # Examples
///
/// A run restored from its checkpoint goes on where it was saved; the
/// crate root shows how the io in this example is built.
///
/// ```
/// # use serde_json::Map;
/// # use std::sync::Arc;
/// # use troupekit_agent::{MemorySource, PersonaLoader, SimpleIo};
/// # use troupekit_graph::testing::{FnModel, text_reply};
/// # use troupekit_graph::SimpleGraphIo;
/// # use troupekit_providers::Price;
/// # use troupekit_tools::ToolRegistry;
/// use troupekit_agent::Limits;
/// use troupekit_graph::{GraphOutcome, GraphRun, GraphStatus, Workflow};
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let model = Arc::new(FnModel::new("fake/m", |_| text_reply("hello", 10)));
/// # let price = Price {
/// #     input_usd_micros_per_mtok: 1_000_000,
/// #     output_usd_micros_per_mtok: 2_000_000,
/// #     verified: true,
/// #     long_context: None,
/// #     search_usd_micros: 0,
/// #     cache_read_usd_micros_per_mtok: None,
/// #     cache_write_usd_micros_per_mtok: None,
/// # };
/// # let agent = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, price);
/// # let persona = "name = 'helper'\ndisplay_name = 'Helper'\nrole = 'Greets.'\n\
/// #                goal = 'Say hello.'\ninstructions = 'Be brief.'\nmodel = 'fake/m'\n";
/// # let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
/// #     "app",
/// #     [("helper.toml".to_string(), persona.to_string())],
/// # ))]);
/// # let io = SimpleGraphIo::new(Arc::new(agent), personas);
/// # let text = "name = 'greet'\nstart = 'hello'\n[state]\nreply = 'string'\n\
/// #             [[nodes]]\nid = 'hello'\nkind = 'agent'\npersona = 'helper'\n\
/// #             prompt = 'Say hello.'\nwrites = 'reply'\n\
/// #             [[nodes]]\nid = 'done'\nkind = 'end'\n\
/// #             [[edges]]\nfrom = 'hello'\nto = 'done'\n";
/// let workflow = Workflow::parse("greet.toml", text)?;
/// let run = GraphRun::new(workflow, Map::new(), Limits::default(), &io).await?;
/// let saved = run.checkpoint();
/// assert_eq!(saved.step, 0);
///
/// let mut run = GraphRun::from_checkpoint(&saved)?;
/// while run.step(&io).await == GraphOutcome::Continue {}
/// assert_eq!(run.status(), &GraphStatus::Done);
/// assert_eq!(run.state()["reply"], "hello");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphRun {
    format: u32,
    run_id: RunId,
    workflow: Workflow,
    limits: Limits,
    state: Map<String, Value>,
    branches: Vec<Branch>,
    status: GraphStatus,
    usage: Usage,
    retries: u32,
    seq: u64,
    steps: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    time_limit_ms: Option<u64>,
    #[serde(default)]
    active_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stopped: Option<Stop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stopped_step: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    stopped_inputs: BTreeMap<String, PreviousInput>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    lost_calls: BTreeSet<Slot>,
    #[serde(skip)]
    why: Why,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace: Option<SavedTrace>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flow: Option<Box<Flow>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    split: Option<BudgetSplit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<(RunId, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recovered: Vec<u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    children: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    agents: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(skip)]
    marks: Option<Marks>,
    #[serde(skip)]
    merged: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(skip)]
    reserve: Option<Reserve>,
    #[serde(skip)]
    unread_kept: bool,
    #[serde(skip)]
    registries: NodeTools,
    #[serde(skip)]
    scratch: Map<String, Value>,
    #[serde(skip)]
    gone: Vec<RunId>,
    #[serde(skip)]
    made: Vec<MadeChild>,
    #[serde(skip)]
    worked: bool,
    /// The `CHILD_NODE` rows of the next step, as `mark_child` read them,
    /// and that step. Not saved: a restored run reads them again.
    #[serde(skip)]
    cut: Option<(u64, BTreeMap<u32, Value>)>,
    #[serde(skip)]
    caps_read: bool,
    #[serde(default, skip_serializing_if = "no_tries")]
    owed_tries: u32,
    #[serde(default, skip_serializing_if = "no_tries")]
    gotos: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owed: Vec<Owed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owed_taken: Vec<Slot>,
    #[serde(skip)]
    rooms: Rooms,
    #[serde(skip)]
    owed_guards: OwedGuards,
    #[serde(skip)]
    stop: GraphStop,
    #[serde(skip)]
    log: RunLog,
}

/// The stop flag a host gives a graph run, handed to its agent nodes, tool
/// nodes and subflows. Kept in this process only, never saved; two runs
/// compare equal whatever it holds.
#[derive(Debug, Clone, Default)]
struct GraphStop(StopFlag);

impl PartialEq for GraphStop {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// In-process budget room a tool handed over with debt this run's ledger
/// refused, held until this run's own `owed` is recorded so a parallel
/// call cannot be admitted into it. Not saved: a restored run has none.
/// Clones share the handles; two runs compare equal whatever they hold.
#[derive(Debug, Clone, Default)]
struct Rooms(Vec<HeldRoom>);

impl PartialEq for Rooms {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// The in-process holds of agent runs whose debt moved into `owed`, kept
/// until `owed` is recorded. Process memory only: a checkpoint leaves
/// them out, a clone starts empty, and runs compare equal whatever they
/// hold.
#[derive(Debug, Default)]
struct OwedGuards(Vec<troupekit_agent::run::OwedHolds>);

impl Clone for OwedGuards {
    fn clone(&self) -> Self {
        OwedGuards::default()
    }
}

impl PartialEq for OwedGuards {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// One debt the ledger has not taken: the ledger key, the usage, the id
/// of the hold that covers it and the record-once op that names it. A
/// checkpoint keeps it as `[key, usage, hold]`, the 0.5 shape, or with the
/// op as a fourth element. `taken`, never saved, marks an agent debt taken
/// during the current step, which is recorded only from the next step on.
#[derive(Debug, Clone)]
struct Owed {
    key: String,
    usage: Usage,
    hold: Option<u64>,
    op: Option<String>,
    taken: bool,
}

impl PartialEq for Owed {
    fn eq(&self, other: &Self) -> bool {
        (&self.key, &self.usage, &self.hold, &self.op)
            == (&other.key, &other.usage, &other.hold, &other.op)
    }
}

impl From<OwedEntry> for Owed {
    fn from(e: OwedEntry) -> Owed {
        assert!(
            e.op.as_deref().is_none_or(|op| check_record_op(op).is_ok()),
            "an agent's record-once op fits the saved bound"
        );
        Owed {
            key: e.key,
            usage: e.usage,
            hold: e.hold,
            op: e.op,
            taken: false,
        }
    }
}

impl Serialize for Owed {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match &self.op {
            None => (&self.key, &self.usage, &self.hold).serialize(s),
            Some(op) => (&self.key, &self.usage, &self.hold, op).serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for Owed {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Owed, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Shape {
            WithOp(String, Usage, Option<u64>, String),
            Plain(String, Usage, Option<u64>),
        }
        Ok(match Shape::deserialize(d)? {
            Shape::WithOp(key, usage, hold, op) => {
                check_record_op(&op).map_err(|e| {
                    let CoreError::InvalidMessage(message) = e else {
                        unreachable!("the op check fails only with InvalidMessage");
                    };
                    serde::de::Error::custom(message)
                })?;
                Owed {
                    key,
                    usage,
                    hold,
                    op: Some(op),
                    taken: false,
                }
            }
            Shape::Plain(key, usage, hold) => Owed {
                key,
                usage,
                hold,
                op: None,
                taken: false,
            },
        })
    }
}

/// The most owed entries `GraphRun::debt_text` lists by name.
const DEBTS_LISTED_MAX: usize = 16;

/// Whether a count is zero, such as owed settle tries or goto moves, so
/// a checkpoint without them keeps the 0.4.0 shape. Input: the count.
fn no_tries(n: &u32) -> bool {
    *n == 0
}

/// Per-node tool registries of agent nodes with delegates, by node id.
/// A cache rebuilt from the flow and io after restore, never state, so it
/// compares equal and shows only node ids.
#[derive(Clone, Default)]
struct NodeTools(BTreeMap<String, Arc<ToolRegistry>>);

impl PartialEq for NodeTools {
    fn eq(&self, _: &NodeTools) -> bool {
        true
    }
}

impl std::fmt::Debug for NodeTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

struct Reduced {
    key: String,
    branch: usize,
    node: String,
    value: Value,
}

impl GraphRun {
    /// Starts a run of `workflow` on `input` under `limits`. Checks before
    /// any step that every persona loads and can run, every tool and
    /// condition is registered and every input key is declared and typed.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError::Setup`] when a persona does not load or cannot
    /// start an agent run, a tool or condition is not registered, or an
    /// input key is undeclared or does not match its type.
    pub async fn new(
        workflow: Workflow,
        input: Map<String, Value>,
        limits: Limits,
        io: &dyn GraphIo,
    ) -> Result<GraphRun, GraphError> {
        GraphRun::setup(workflow, None, input, limits, io).await
    }

    async fn setup(
        workflow: Workflow,
        flow: Option<&Flow>,
        input: Map<String, Value>,
        limits: Limits,
        io: &dyn GraphIo,
    ) -> Result<GraphRun, GraphError> {
        check_nodes(&workflow, flow, io)
            .await
            .map_err(|(id, m)| GraphError::Setup(format!("node `{id}`: {m}")))?;
        for (k, v) in &input {
            if !workflow.state.contains_key(k) {
                return Err(GraphError::Setup(format!(
                    "input `{k}` is not declared in [state]"
                )));
            }
            let errs = workflow.check_value(k, v);
            if !errs.is_empty() {
                return Err(GraphError::Setup(format!(
                    "input `{k}`: {}",
                    errs.join("; ")
                )));
            }
        }
        let start = Branch::enter(&workflow.start);
        Ok(GraphRun {
            format: GRAPH_FORMAT,
            run_id: RunId::new(),
            workflow,
            limits,
            state: input,
            branches: vec![start],
            status: GraphStatus::Queued,
            usage: Usage::default(),
            retries: 0,
            owed_tries: 0,
            gotos: 0,
            owed: Vec::new(),
            owed_taken: Vec::new(),
            rooms: Rooms::default(),
            owed_guards: OwedGuards::default(),
            stop: GraphStop::default(),
            log: RunLog::default(),
            caps_read: false,
            seq: 0,
            steps: 0,
            time_limit_ms: None,
            active_ms: 0,
            stopped: None,
            stopped_step: None,
            stopped_inputs: BTreeMap::new(),
            lost_calls: BTreeSet::new(),
            failure: None,
            why: Why::default(),
            trace: None,
            flow: None,
            marks: None,
            merged: BTreeMap::new(),
            reserve: None,
            unread_kept: false,
            registries: NodeTools::default(),
            scratch: Map::new(),
            gone: Vec::new(),
            made: Vec::new(),
            worked: false,
            cut: None,
            split: None,
            parent: None,
            recovered: Vec::new(),
            children: 0,
            agents: 0,
            key: None,
        })
    }

    /// Traces this run with `spec` from its next step on; the spec is kept
    /// in the checkpoint, so a resumed run keeps it.
    ///
    /// The checkpoint keeps the trace file only when it is a relative `.jsonl`
    /// path of `[A-Za-z0-9_./-]`, at most 200 bytes and without `..`; any
    /// other file is used in this process and left out of the checkpoint.
    pub fn set_trace(&mut self, spec: TraceSpec) {
        self.trace = Some(SavedTrace::from_spec(&spec));
        assert_eq!(self.trace(), Some(spec));
    }

    /// Returns the trace spec set with [`GraphRun::set_trace`], if any.
    pub fn trace(&self) -> Option<TraceSpec> {
        self.trace
            .as_ref()
            .map(|saved| saved.spec().expect("trace spec checked when set or loaded"))
    }

    /// Starts a run of `flow` on `input` under `limits`, with the checks of
    /// `new`. A flow with no 0.5 feature runs exactly as `new` would; any
    /// other writes `GRAPH_FORMAT_FLOW`. Returns `Setup` for a flow feature
    /// this engine does not run yet.
    pub async fn start(
        flow: Flow,
        input: Map<String, Value>,
        limits: Limits,
        io: &dyn GraphIo,
    ) -> Result<GraphRun, GraphError> {
        if let Some(feature) = unsupported(&flow) {
            return Err(GraphError::Setup(format!(
                "flow `{}`: {feature} is not run by this engine yet",
                flow.name()
            )));
        }
        if let Some(m) = untracked_misuse(&flow) {
            return Err(GraphError::Setup(format!("flow `{}`: {m}", flow.name())));
        }
        let mut path = vec![flow.name().to_string()];
        check_children(&flow, io, &mut path).await?;
        GraphRun::start_child(flow, input, limits, io).await
    }

    async fn start_child(
        flow: Flow,
        input: Map<String, Value>,
        limits: Limits,
        io: &dyn GraphIo,
    ) -> Result<GraphRun, GraphError> {
        let mut run =
            GraphRun::setup(flow.workflow().clone(), Some(&flow), input, limits, io).await?;
        for key in flow.untracked() {
            if let Some(v) = run.state.remove(key) {
                run.scratch.insert(key.clone(), v);
            }
        }
        if flow.budget_split() != BudgetSplit::default() {
            run.split = Some(flow.budget_split());
        }
        if !flow.is_v1() || flow.budget_split() != BudgetSplit::default() {
            run.format = GRAPH_FORMAT_FLOW;
            run.flow = Some(Box::new(flow));
        }
        Ok(run)
    }

    /// Returns the flow the run started with: the stored flow of a run
    /// started from a flow with 0.5 features or a budget split other than
    /// the default, else its workflow as a flow.
    /// It never changes.
    pub fn flow(&self) -> Flow {
        match &self.flow {
            Some(flow) => (**flow).clone(),
            None => Flow::from(self.workflow.clone()),
        }
    }

    /// Sets the active-work time limit: the run stops once its steps have
    /// taken `limit_ms` in total; time spent waiting never counts. Call it
    /// before the first step.
    ///
    /// # Panics
    ///
    /// Panics when `limit_ms` is 0.
    pub fn with_time_limit(mut self, limit_ms: u64) -> GraphRun {
        assert!(limit_ms > 0, "a time limit allows some work");
        self.time_limit_ms = Some(limit_ms);
        self
    }

    /// Adds `ms` of active work, as the host measured one step.
    /// The host saves it with that step's checkpoint.
    /// Saturates instead of overflowing.
    pub fn add_active_ms(&mut self, ms: u64) {
        self.active_ms = self.active_ms.saturating_add(ms);
    }

    /// Returns the active work so far, in milliseconds.
    /// Only time spent inside steps counts.
    /// Zero for runs saved before time was tracked.
    pub fn active_ms(&self) -> u64 {
        self.active_ms
    }

    /// Returns the active-work time limit, if the run has one.
    /// Set at start or on retry.
    /// None means no limit.
    pub fn time_limit_ms(&self) -> Option<u64> {
        self.time_limit_ms
    }

    /// Returns whether the run has used up its active-work time limit.
    /// Always false without a limit.
    /// The host checks it before every step.
    pub fn over_time(&self) -> bool {
        self.time_limit_ms
            .is_some_and(|limit| self.active_ms >= limit)
    }

    /// Returns why the run was stopped, while it is stopped.
    /// None for runs that run, wait, finished or failed on their own.
    /// Cleared by [`GraphRun::retry`].
    pub fn stopped(&self) -> Option<&Stop> {
        self.stopped.as_ref()
    }

    /// Returns the fixed code of why the run failed, for trace records.
    #[doc(hidden)]
    pub fn failure_code(&self) -> &'static str {
        if let Some(stop) = &self.stopped {
            stop.code()
        } else if self.failed_its_step_check() {
            "max_steps"
        } else if self.retries > self.workflow.max_retries {
            "retries_exhausted"
        } else {
            let kind = || self.failure.map_or("failed", Failure::code);
            self.why.0.unwrap_or_else(kind)
        }
    }

    /// Returns the error the step check fails a run past `max_steps` with.
    /// Its one number is the workflow's own, so it is never scrubbed.
    fn step_check_error(&self) -> String {
        format!("max_steps {} reached", self.workflow.max_steps)
    }

    /// Reports whether the step check failed the run. Steps taken after that,
    /// to record owed costs, do not count.
    fn failed_its_step_check(&self) -> bool {
        let check = self.step_check_error();
        matches!(&self.status, GraphStatus::Failed { error } if *error == check)
    }

    /// Stops the run for `why`: it becomes `failed` and takes no step until
    /// `retry`, so it calls no model; recovered branch results stay pending
    /// for the retried step. A durable change for the next save.
    /// Returns `Resume` when the run is already finished.
    pub fn stop(&mut self, why: Stop) -> Result<(), GraphError> {
        if matches!(self.status, GraphStatus::Done | GraphStatus::Failed { .. }) {
            return Err(GraphError::Resume("the run is finished".into()));
        }
        if matches!(self.status, GraphStatus::Queued | GraphStatus::Checkpointed) {
            self.stopped_step.get_or_insert(self.steps + 1);
        }
        self.status = GraphStatus::Failed { error: why.error() };
        self.stopped = Some(why);
        self.carry_recovered();
        self.steps += 1;
        Ok(())
    }

    /// Returns whether [`GraphRun::retry`] would continue the run: it was
    /// stopped, or it failed
    /// on a tool's store or network error, ran out of transient retries, or
    /// failed on the usage ledger in a step without a store.
    /// False for runs that run, wait, finished, or failed for good. A branch
    /// that failed for good fails the whole run for good, whatever failed
    /// beside it: a tool error a later call would repeat, or an agent node or
    /// a child flow, at any depth.
    pub fn retryable(&self) -> bool {
        !self.failed_for_good()
            && (self.stopped.is_some()
                || matches!(self.failure, Some(Failure::Tool | Failure::Transient))
                || (self.failure == Some(Failure::Child)
                    && self
                        .branches
                        .iter()
                        .any(|b| matches!(&b.at, At::Flow { run } if run.retryable()))))
    }

    /// Reports whether a branch holds an agent run that failed, or a child
    /// flow that failed and takes no retry, at any depth.
    fn failed_for_good(&self) -> bool {
        self.branches.iter().any(|b| match &b.at {
            At::Agent { run, .. } => matches!(run.state(), RunState::Failed { .. }),
            At::Flow { run } => {
                let failed = matches!(run.status, GraphStatus::Failed { .. });
                (failed && !run.retryable()) || run.failed_for_good()
            }
            At::Enter | At::Human { .. } | At::Answered | At::Joined | At::Left => false,
        })
    }

    /// Returns how a step fails a run that starts it with a failed branch, as
    /// a `retry` of an earlier version left one: the failure and its error.
    /// No step of this version leaves a run that runs with such a branch.
    fn failed_branch(&self) -> Option<(Failure, String)> {
        let (failure, error) = self.branches.iter().find_map(|b| match &b.at {
            At::Agent { run, .. } => match run.state() {
                RunState::Failed { error } => {
                    let host = run.host_failed().then_some(Failure::Host);
                    Some((host, format!("node `{}`: {error}", b.node)))
                }
                _ => None,
            },
            At::Flow { run } => {
                let (host, error) = match &run.status {
                    GraphStatus::Failed { error } => {
                        let host = run.host_failed().then_some(Failure::Host);
                        (host, error.clone())
                    }
                    _ if run.failed_for_good() => {
                        let (inner, error) = run.failed_branch()?;
                        ((inner == Failure::Host).then_some(inner), error)
                    }
                    _ => return None,
                };
                Some((host, format!("node `{}`: subflow: {error}", b.node)))
            }
            At::Enter | At::Human { .. } | At::Answered | At::Joined | At::Left => None,
        })?;
        let rest = match self.failed_for_good() {
            true => Failure::Final,
            false => Failure::Child,
        };
        Some((failure.unwrap_or(rest), error))
    }

    /// Pins the tool branches without a pin in a failed run that an older
    /// version saved, and keeps the pins it has. This version pins a call
    /// where it fails, with its arguments or the mark that they were not
    /// saved, and a fork, still at step 0, makes its calls anew: both are left
    /// as they are.
    fn pin_older(&mut self) {
        let step = self.steps;
        let tools: Vec<bool> = self.branches.iter().map(|b| self.at_tool(b)).collect();
        assert!(
            tools.iter().any(|t| *t),
            "a tool failure leaves its branch at the tool"
        );
        let with_args = |c: &CallKey| c.args.is_some() || c.held.0.is_some() || c.unsaved;
        let pinned_here = |b: &Branch| b.call.as_ref().is_some_and(with_args);
        if step == 0 || self.branches.iter().any(pinned_here) {
            return;
        }
        for (index, (b, tool)) in self.branches.iter_mut().zip(tools).enumerate() {
            if tool {
                b.call.get_or_insert(CallKey {
                    step,
                    index,
                    args: None,
                    unsaved: false,
                    held: Held::default(),
                });
            }
        }
    }

    /// Reports whether `b` is at a tool node and has not left it, as the
    /// branch of a failed tool call stays.
    fn at_tool(&self, b: &Branch) -> bool {
        b.at == At::Enter && matches!(self.node(&b.node).kind, NodeKind::Tool { .. })
    }

    /// Keeps the key and arguments of the failed call of branch `index`, the
    /// first ones it has, so a retry repeats that call. The item of a map body
    /// is saved with its branch, so it may be saved here under an untracked key
    /// too.
    fn pin(&mut self, index: usize, args: Map<String, Value>) {
        let item = self.branches[index].item.as_ref().map(|it| &it.key);
        let secret = args
            .iter()
            .any(|(k, v)| self.untracked(k) && Some(k) != item && !v.is_null());
        let step = self.stopped_step.unwrap_or(self.steps);
        let call = self.branches[index].call.get_or_insert(CallKey {
            step,
            index,
            args: None,
            unsaved: false,
            held: Held::default(),
        });
        if call.args.is_none() && call.held.0.is_none() && !call.unsaved {
            match secret {
                true => {
                    call.unsaved = true;
                    call.held.0 = Some(args);
                }
                false => call.args = Some(args),
            }
        }
        assert!(
            call.args.is_some() || call.unsaved,
            "a failed call saves its arguments or that it did not"
        );
    }

    /// Continues a stopped or retryably failed run where it stopped, with
    /// active time back at zero and `time_limit_ms` as its new limit, and
    /// queues it. A failed tool call re-runs with its first idempotency key
    /// and the arguments it was first called with, even when a key it reads
    /// has changed since, and every failed child flow is retried with its
    /// parent. A branch that finished in the failed step is not run again.
    /// Its writes are reduced before those of the retried branches, so an
    /// `append` or `last` key can see another order than without a failure.
    /// An untracked value written in the failed step is lost when the run is
    /// loaded from its store, and a tool call that was made with an untracked
    /// value other than `null` then fails for good.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError::Resume`] when the run is not
    /// [`retryable`](GraphRun::retryable).
    pub fn retry(&mut self, time_limit_ms: Option<u64>) -> Result<(), GraphError> {
        if !self.retryable() {
            return Err(GraphError::Resume(
                "only a stopped run or one failed on a transient error can be retried".into(),
            ));
        }
        assert!(
            matches!(self.status, GraphStatus::Failed { .. }),
            "a retryable run is failed"
        );
        for b in &mut self.branches {
            if let At::Flow { run } = &mut b.at
                && run.retryable()
            {
                run.retry(time_limit_ms)?;
            }
        }
        if self.stopped.is_none() && self.failure == Some(Failure::Tool) {
            self.pin_older();
        }
        self.stopped = None;
        self.failure = None;
        self.why = Why::default();
        self.retries = 0;
        self.active_ms = 0;
        self.time_limit_ms = time_limit_ms;
        self.queue();
        Ok(())
    }

    /// Restores a run from `cp`.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError::Checkpoint`] when the state does not parse, has
    /// another [`GRAPH_FORMAT`], holds a trace or an agent run that does not
    /// load, in the run or in a child run, is `running`, or does not match
    /// the checkpoint header. A refusal of a parsed run that owes spend
    /// names once how many entries the run and its child runs owe and their
    /// sum, which no ledger has recorded.
    pub fn from_checkpoint(cp: &Checkpoint) -> Result<GraphRun, GraphError> {
        let bad = |m: String| GraphError::Checkpoint(m);
        let mut run: GraphRun =
            serde_json::from_value(cp.state.clone()).map_err(|e| bad(e.to_string()))?;
        if let (GraphStatus::Failed { error }, None, None) =
            (&run.status, &run.stopped, run.failure)
        {
            run.failure = Some(Failure::of_error(error));
        }
        check_restored(&run, cp)
            .map_err(|why| bad(with_debt(why, run.debts().into_iter().map(|d| d.1))))?;
        run.unread_kept = true;
        Ok(run)
    }

    /// Snapshots the run for a checkpoint store: step 0 before the first
    /// step, then one more after every durable change.
    pub fn checkpoint(&self) -> Checkpoint {
        assert_ne!(
            self.status,
            GraphStatus::Running,
            "checkpoints are taken between steps"
        );
        Checkpoint {
            run_id: self.run_id,
            step: self.steps,
            state: serde_json::to_value(self).expect("graph run serializes"),
        }
    }

    /// Returns whether the run failed because an agent node's host model failed in
    /// its own callback. Taken from the node's typed failure, never from the
    /// error text, and saved in every checkpoint.
    pub fn host_failed(&self) -> bool {
        self.failure == Some(Failure::Host)
    }

    /// Returns the run's id.
    /// Every event and checkpoint of the run carries it.
    /// It never changes.
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Returns the current status.
    /// It changes only in [`GraphRun::step`], [`GraphRun::resume`] and
    /// [`GraphRun::raise_budget`].
    /// It is never `running` outside `step`.
    pub fn status(&self) -> &GraphStatus {
        &self.status
    }

    /// Returns the shared state: input, agent outputs, tool outputs and
    /// human answers by key.
    /// Every value matches its key's declared type.
    pub fn state(&self) -> &Map<String, Value> {
        &self.state
    }

    /// Returns tokens and cost of every agent model call so far, in
    /// finished and in-flight nodes.
    /// This is the spend the graph run budget caps.
    pub fn usage(&self) -> Usage {
        self.branches.iter().fold(self.usage, |acc, b| match &b.at {
            At::Agent { run, .. } => acc + run.usage(),
            At::Flow { run } => acc + run.usage(),
            _ => acc,
        })
    }

    /// Returns how many steps in a row the finished run has owed a cost:
    /// the step that ends it counts, though it leaves agent debt to the
    /// next; 0 once nothing is owed. A host backs off on it. Saved in the
    /// checkpoint.
    pub fn owed_tries(&self) -> u32 {
        self.owed_tries
    }

    /// Whether the last step attempt started branch work (a model, tool or
    /// child call) before it ended, even with an error, so a host can tell
    /// a failed save that cost a paid try from one before any work ran.
    /// Not saved: a restored run starts with false.
    pub fn ran_work(&self) -> bool {
        self.worked
    }

    /// True while an agent node at any depth, or kept tool node spend, holds
    /// a cost the ledger has not taken; the next `step` records it first,
    /// even on a done, failed or waiting run, so a host keeps the job queued.
    /// The ending step tries only tool node spend. A call's debt is durable
    /// once its step is saved: a lost save loses it; the rerun records its own.
    pub fn owes(&self) -> bool {
        let settled = self.kept_settled();
        !self.owed.is_empty()
            || self.pending_kept_owed().next().is_some()
            || self
                .branches
                .iter()
                .zip(settled)
                .any(|(b, settled)| match &b.at {
                    At::Agent { run, .. } => run.owes() && !settled,
                    At::Flow { run } => run.owes(),
                    _ => false,
                })
    }

    /// Returns the key and cost in micro-dollars of every entry `owes`
    /// counts, in its order: this run's own debt, the debt of kept tool
    /// results the next step will apply, each unsettled branch agent run's
    /// and each branch child flow's, at any depth. Read only, for a host
    /// that names the debt of a run it stops retrying.
    pub fn debts(&self) -> Vec<(String, u64)> {
        let settled = self.kept_settled();
        let mut out: Vec<(String, u64)> = self
            .owed
            .iter()
            .cloned()
            .chain(self.pending_kept_owed().flat_map(|(_, owed)| owed))
            .map(|o| (o.key, o.usage.cost_usd_micros))
            .collect();
        for (b, settled) in self.branches.iter().zip(settled) {
            match &b.at {
                At::Agent { run, .. } if !settled => out.extend(
                    run.owed()
                        .into_iter()
                        .map(|(key, usage, _)| (key, usage.cost_usd_micros)),
                ),
                At::Flow { run } => out.extend(run.debts()),
                _ => {}
            }
        }
        out
    }

    /// Returns every entry `owes` counts, in the order `debts` lists them,
    /// with the hold or op each records under, for a caller that settles
    /// the debt of a run another holder took before its step was saved.
    /// Read only: the run is unchanged.
    pub fn owed_entries(&self) -> Vec<OwedEntry> {
        let settled = self.kept_settled();
        let mut out: Vec<OwedEntry> = self
            .owed
            .iter()
            .cloned()
            .chain(self.pending_kept_owed().flat_map(|(_, owed)| owed))
            .map(|o| {
                let mut entry = OwedEntry::new(o.key, o.usage, o.hold, None);
                entry.op = o.op;
                entry
            })
            .collect();
        for (b, settled) in self.branches.iter().zip(settled) {
            match &b.at {
                At::Agent { run, .. } if !settled => out.extend(run.owed_entries()),
                At::Flow { run } => out.extend(run.owed_entries()),
                _ => {}
            }
        }
        assert_eq!(out.len(), self.debts().len(), "every debt is one entry");
        out
    }

    /// Names what this owing run still owes after `tries` owing steps in a
    /// row: the run id, each key and amount from `debts`, at most
    /// `DEBTS_LISTED_MAX` of them, and the total, for a caller that stops
    /// retrying. Output: the text.
    pub fn debt_text(&self, tries: u32) -> String {
        let debts = self.debts();
        assert!(!debts.is_empty(), "only an owing run names its debt");
        let total = debts
            .iter()
            .fold(0u64, |sum, (_, micros)| sum.saturating_add(*micros));
        let mut listed: Vec<String> = debts
            .iter()
            .take(DEBTS_LISTED_MAX)
            .map(|(key, micros)| format!("{key} {micros} micro-USD"))
            .collect();
        if debts.len() > DEBTS_LISTED_MAX {
            listed.push(format!("and {} more", debts.len() - DEBTS_LISTED_MAX));
        }
        format!(
            "run {} still owes after {tries} owing steps: {}; total {total} micro-USD",
            self.run_id,
            listed.join(", ")
        )
    }

    /// Returns, per branch, whether the next step's kept writes hold a
    /// finished agent run for it. Only a step whose leading settle recorded
    /// what the restored run owed is kept, so that run's debt is settled,
    /// and settling it again would charge the cost twice; the kept run's
    /// own new debt is read by `pending_kept_owed`. Read only.
    fn kept_settled(&self) -> Vec<bool> {
        let next = self.marks.as_ref().filter(|m| m.step == self.steps + 1);
        let out: Vec<bool> = slots(&self.branches)
            .iter()
            .map(|slot| {
                next.and_then(|m| m.done.get(slot))
                    .is_some_and(|f| matches!(f, Finished::Agent { .. }))
            })
            .collect();
        assert_eq!(out.len(), self.branches.len());
        out
    }

    /// Returns the kept tool results and agent runs of the next step, as
    /// loaded by `restore`, that carry spend their ledger refused and have
    /// not given it to `owed` yet: a stopped run never applies them, so
    /// `owes` and `settle_owed` read them here. Read only.
    fn pending_kept_owed(&self) -> impl Iterator<Item = (&Slot, Vec<Owed>)> {
        self.marks
            .iter()
            .filter(|m| m.step == self.steps + 1)
            .flat_map(|m| m.done.iter())
            .filter_map(|(slot, f)| match f {
                Finished::Tool { owed, .. } if !owed.is_empty() => Some((slot, owed.clone())),
                Finished::Agent { run, .. } if run.owes() => Some((
                    slot,
                    run.owed_entries().into_iter().map(Owed::from).collect(),
                )),
                _ => None,
            })
            .filter(|(slot, _)| !self.owed_taken.contains(slot))
    }

    /// Returns the step number: how many durable changes the run has had.
    /// It is the step of the next checkpoint.
    /// Starts at 0.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Starts a new run from checkpoint `cp`: a new run id, steps and seq
    /// at 0, call keys cleared, agent and subflow runs re-keyed, the parent link set
    /// to `cp`. It waits for the same human if `cp` did, keeps a finished
    /// status and is queued otherwise. The parent is never written.
    /// Returns the fork, or `Checkpoint` for a bad checkpoint.
    pub fn fork(cp: &Checkpoint) -> Result<GraphRun, GraphError> {
        let mut run = GraphRun::from_checkpoint(cp)?;
        run.rekey(RunId::new())?;
        run.parent = Some((cp.run_id, cp.step));
        Ok(run)
    }

    fn rekey(&mut self, run_id: RunId) -> Result<(), GraphError> {
        self.run_id = run_id;
        self.key = None;
        self.steps = 0;
        self.clear_interrupted_step();
        self.seq = 0;
        self.parent = None;
        self.recovered.clear();
        self.marks = None;
        self.cut = None;
        self.owed_taken.clear();
        self.reserve = None;
        self.unread_kept = false;
        self.gone.clear();
        self.made.clear();
        self.owed_tries = 0;
        self.owed.clear();
        self.rooms.0.clear();
        self.owed_guards.0.clear();
        for (i, b) in self.branches.iter_mut().enumerate() {
            b.call = None;
            match &mut b.at {
                At::Agent { run, key, .. } => {
                    let id = agent_id(run_id, &b.node, self.agents);
                    *key = Some(agent_key(&b.node, self.agents));
                    self.agents = self.agents.checked_add(1).ok_or_else(|| {
                        GraphError::Checkpoint(format!("run {run_id} made too many agent runs"))
                    })?;
                    **run = run.fork().with_run_id(id);
                }
                At::Flow { run } => {
                    run.rekey(RunId::derived(run_id, &format!("fork:{i}")))?;
                    run.key = Some(format!("fork:{i}"));
                }
                _ => {}
            }
        }
        if !matches!(
            self.status,
            GraphStatus::WaitingHuman { .. } | GraphStatus::Done | GraphStatus::Failed { .. }
        ) {
            self.status = GraphStatus::Queued;
        }
        Ok(())
    }

    /// Returns the run and step this run was forked from.
    /// It is `None` for a run that was started, not forked.
    /// It never changes.
    pub fn parent(&self) -> Option<(RunId, u64)> {
        self.parent
    }

    /// Returns the lowest step whose kept branch writes this run still reads
    /// on its next `restore`: the first carried step, else the next step.
    /// After saving this run's checkpoint, pass it to `drop_branch_writes`,
    /// and each pair of `child_writes` for its child runs; every write
    /// below it is settled in the saved state.
    pub fn kept_writes_from(&self) -> u64 {
        let next = self.steps + 1;
        let from = self.recovered.first().copied().unwrap_or(next);
        assert!(from <= next, "carried steps precede the next step");
        from
    }

    /// Returns the fingerprint of this run's workflow and flow, which a
    /// first-step kept write carries so a child made again from a changed
    /// flow never applies it.
    fn flow_print(&self) -> String {
        let bytes = serde_json::to_vec(&(&self.workflow, &self.flow))
            .expect("a workflow and flow serialize");
        format!("{:016x}", fnv1a64(&bytes))
    }

    /// Returns the child runs whose kept branch writes this run's saved
    /// checkpoint settles, as `(run id, below)` pairs for
    /// `drop_branch_writes`: every child run it holds, at any depth, below
    /// that child's `kept_writes_from`, and every child run that left the
    /// run during its last step, below `i64::MAX`, the highest step every
    /// store accepts. After saving this run's checkpoint, drop each pair
    /// beside this run's own writes.
    pub fn child_writes(&self) -> Vec<(RunId, u64)> {
        let mut out: Vec<(RunId, u64)> = self.gone.iter().map(|id| (*id, ALL_STEPS)).collect();
        self.live_child_writes(&mut out);
        out
    }

    /// Pushes `(run id, kept_writes_from)` for every child run this run
    /// holds, and for their children, onto `out`.
    fn live_child_writes(&self, out: &mut Vec<(RunId, u64)>) {
        for b in &self.branches {
            if let At::Flow { run } = &b.at {
                out.push((run.run_id, run.kept_writes_from()));
                run.live_child_writes(out);
            }
        }
    }

    /// Adds the run id of every child run this run holds, and of their
    /// children, to `out`; with `departed`, also the child runs each of
    /// them saw leave during its last step.
    fn child_ids(&self, departed: bool, out: &mut BTreeSet<RunId>) {
        for b in &self.branches {
            if let At::Flow { run } = &b.at {
                out.insert(run.run_id);
                if departed {
                    out.extend(run.gone.iter().copied());
                }
                run.child_ids(departed, out);
            }
        }
    }

    /// Walks the parent links of run `run_id` through the latest checkpoint
    /// of each run in `store`, nearest parent first, at most 64 hops. A
    /// parent whose checkpoints are gone ends the walk. Returns the links,
    /// or `Checkpoint` for an unknown run or a deeper chain.
    pub async fn lineage(
        store: &dyn CheckpointStore,
        run_id: RunId,
    ) -> Result<Vec<(RunId, u64)>, GraphError> {
        let mut out: Vec<(RunId, u64)> = Vec::new();
        let mut at = run_id;
        for _ in 0..=MAX_LINEAGE {
            let Some(cp) = store.latest(at).await? else {
                if at == run_id {
                    return Err(GraphError::Checkpoint(format!(
                        "no checkpoint for run {run_id}"
                    )));
                }
                return Ok(out);
            };
            let Some(link) = GraphRun::from_checkpoint(&cp)?.parent else {
                return Ok(out);
            };
            if out.len() == MAX_LINEAGE {
                return Err(GraphError::Checkpoint(format!(
                    "the lineage of run {run_id} is deeper than {MAX_LINEAGE}"
                )));
            }
            out.push(link);
            at = link.0;
        }
        unreachable!("the loop returns within MAX_LINEAGE + 1 hops")
    }

    /// Writes `value` to `key` between steps as node `as_node` would (its
    /// reducer applies): steps + 1, status queued; recovered branch results
    /// stay pending and are applied as kept, even when they read the old
    /// value. Interrupted calls keep their original inputs. Human nodes
    /// and subsequent steps see the edit.
    /// Refuses a finished run, a bad key or node, a key an answered
    /// approval saw or depends on, and a key a pending kept result writes.
    /// Load the run with `GraphRun::restore` so kept results are known.
    /// Returns `Resume` on a refusal.
    pub fn update_state(
        &mut self,
        key: &str,
        value: Value,
        as_node: Option<&str>,
    ) -> Result<(), GraphError> {
        let bad = |m: String| Err(GraphError::Resume(m));
        assert_ne!(
            self.status,
            GraphStatus::Running,
            "state is edited between steps"
        );
        if matches!(self.status, GraphStatus::Done | GraphStatus::Failed { .. }) {
            return bad("the run is finished".into());
        }
        if !self.workflow.state.contains_key(key) {
            return bad(format!("`{key}` is not declared in [state]"));
        }
        if let Some(n) = self.workflow.nodes.iter().find(|n| {
            matches!(
                n.kind,
                NodeKind::Human {
                    ask: Ask::Approval,
                    ..
                }
            ) && n.writes.as_deref() == Some(key)
        }) {
            return bad(format!(
                "`{key}` is written by approval node `{}`; only its human sets it",
                n.id
            ));
        }
        if self.untracked(key) {
            return bad(format!(
                "`{key}` is untracked; an edit would not be durable"
            ));
        }
        if let Some(writer) = self.kept_writer_of(key) {
            return bad(format!(
                "`{key}` is written by node `{writer}`, whose kept result is still pending and would replace the edit; edit after the next step"
            ));
        }
        if let Some(n) = self.workflow.nodes.iter().find(|n| {
            matches!(
                n.kind,
                NodeKind::Human {
                    ask: Ask::Approval,
                    ..
                }
            ) && n.reads.iter().any(|r| r == key)
                && n.writes
                    .as_ref()
                    .is_some_and(|w| self.state.get(w).is_some_and(|v| !v.is_null()))
        }) {
            return bad(format!(
                "`{key}` was shown to approval node `{}`, which has answered; fork from a checkpoint before the approval to change it",
                n.id
            ));
        }
        if let Some((reader, approval)) = self.read_after_approval(key) {
            return bad(format!(
                "`{key}` was written before approval node `{approval}` answered and node `{reader}` reads it after; fork from a checkpoint before the approval to change it"
            ));
        }
        let mut value = value;
        if let Some(id) = as_node {
            let Some(node) = self.workflow.node(id) else {
                return bad(format!("there is no node `{id}`"));
            };
            let sets = node_sets(self.flow.as_deref(), id)
                .values()
                .any(|k| k == key);
            if node.writes.as_deref() != Some(key) && !sets {
                return bad(format!("node `{id}` does not write `{key}`"));
            }
            if let Some(reducer) = self.reducer(key) {
                value = reducer
                    .reduce(self.state.get(key), &[(0, value)])
                    .map_err(|e| GraphError::Resume(format!("reducing `{key}`: {e}")))?;
            }
        }
        let errs = self.workflow.check_value(key, &value);
        if !errs.is_empty() {
            return bad(format!("value does not match `{key}`: {}", errs.join("; ")));
        }
        for branch in &mut self.branches {
            if let At::Human { data } = &mut branch.at
                && let Some(shown) = data.get_mut(key)
            {
                shown.clone_from(&value);
            }
        }
        self.write_external(key.to_string(), value);
        self.queue();
        Ok(())
    }

    /// External edits and answers are visible immediately. Preserve the
    /// first value for branches replaying an interrupted step, even when
    /// the host edits or answers the same key more than once.
    fn write_external(&mut self, key: String, value: Value) {
        let previous = self.state.insert(key.clone(), value);
        if self.stopped_step.is_some() {
            self.stopped_inputs
                .entry(key)
                .or_insert_with(|| previous.map_or(PreviousInput::Missing, PreviousInput::Present));
        }
    }

    /// Returns the node of a kept result the next step applies that writes
    /// `key`, through `writes` or `sets`. `None` when no kept result is
    /// pending or none writes it.
    fn kept_writer_of(&self, key: &str) -> Option<String> {
        let marks = self.marks.as_ref().filter(|m| m.step == self.steps + 1)?;
        marks
            .done
            .keys()
            .map(|slot| slot.node.as_str())
            .find(|id| {
                let writes = self
                    .workflow
                    .node(id)
                    .is_some_and(|n| n.writes.as_deref() == Some(key));
                writes
                    || node_sets(self.flow.as_deref(), id)
                        .values()
                        .any(|k| k == key)
            })
            .map(str::to_string)
    }

    fn read_after_approval(&self, key: &str) -> Option<(String, String)> {
        let answered = self.workflow.nodes.iter().filter(|n| {
            matches!(
                n.kind,
                NodeKind::Human {
                    ask: Ask::Approval,
                    ..
                }
            ) && n
                .writes
                .as_ref()
                .is_some_and(|w| self.state.get(w).is_some_and(|v| !v.is_null()))
        });
        for a in answered {
            let after = self.with_bodies(self.reachable(&a.id, true));
            let before = self.reachable(&a.id, false);
            let writers: Vec<&Node> = self
                .workflow
                .nodes
                .iter()
                .filter(|n| {
                    n.writes.as_deref() == Some(key)
                        || node_sets(self.flow.as_deref(), &n.id)
                            .values()
                            .any(|k| k == key)
                })
                .collect();
            let written_before =
                writers.is_empty() || writers.iter().any(|n| before.contains(&n.id));
            if !written_before {
                continue;
            }
            if let Some(r) = self
                .workflow
                .nodes
                .iter()
                .find(|n| after.contains(&n.id) && self.reads_key(n, key))
            {
                return Some((r.id.clone(), a.id.clone()));
            }
        }
        None
    }

    fn with_bodies(&self, mut nodes: BTreeSet<String>) -> BTreeSet<String> {
        let mut todo: Vec<String> = nodes.iter().cloned().collect();
        while let Some(id) = todo.pop() {
            if let Some(FlowKind::Map { body, .. }) = self.flow_kind(&id)
                && nodes.insert(body.clone())
            {
                todo.push(body.clone());
            }
        }
        nodes
    }

    fn reads_key(&self, n: &Node, key: &str) -> bool {
        n.reads.iter().any(|k| k == key)
            || match self.flow_kind(&n.id) {
                Some(FlowKind::Map { over, .. }) => over == key,
                Some(FlowKind::Switch { on, .. }) => on == key,
                _ => false,
            }
    }

    fn reachable(&self, from: &str, forward: bool) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut todo = vec![from.to_string()];
        while let Some(id) = todo.pop() {
            for e in &self.workflow.edges {
                let (at, to) = if forward {
                    (&e.from, &e.to)
                } else {
                    (&e.to, &e.from)
                };
                if *at == id && seen.insert(to.clone()) {
                    todo.push(to.clone());
                }
            }
        }
        seen
    }

    /// Returns the last checkpoint of `history` (ascending steps of one
    /// run) before the first one in which a branch sits at `node`, so a
    /// fork of it runs `node` again. Returns `None` when no checkpoint has
    /// a branch there or the first one does.
    pub fn checkpoint_before<'a>(history: &'a [Checkpoint], node: &str) -> Option<&'a Checkpoint> {
        let at = |cp: &Checkpoint| {
            cp.state["branches"]
                .as_array()
                .is_some_and(|bs| bs.iter().any(|b| b["node"].as_str() == Some(node)))
        };
        let entered = history.iter().position(at)?;
        entered.checked_sub(1).map(|i| &history[i])
    }

    /// Returns the workflow snapshot the run started with.
    /// Edits to the workflow file never reach a running run.
    /// It never changes.
    pub fn workflow(&self) -> &Workflow {
        &self.workflow
    }

    /// Lists every human node waiting for an answer, first branch first,
    /// with its ask, prompt and the state keys it reads. A human node in a
    /// subflow's child flow, at any depth, is listed at its branch's place
    /// with the child-run `path` to it. Empty when no branch waits for a human.
    pub fn pending_human(&self) -> Vec<HumanAsk> {
        let mut out = Vec::new();
        self.collect_human(&mut Vec::new(), &mut out);
        out
    }

    fn collect_human(&self, path: &mut Vec<ChildStep>, out: &mut Vec<HumanAsk>) {
        for b in &self.branches {
            match &b.at {
                At::Human { data } => {
                    let NodeKind::Human { ask, prompt } = &self.node(&b.node).kind else {
                        unreachable!("human branches sit at human nodes");
                    };
                    out.push(HumanAsk {
                        node: b.node.clone(),
                        path: path.clone(),
                        ask: *ask,
                        prompt: prompt.clone(),
                        data: data.clone(),
                    });
                }
                At::Flow { run } => {
                    path.push(b.step());
                    run.collect_human(path, out);
                    path.pop();
                }
                _ => {}
            }
        }
    }

    /// Answers human node `node` with `answer` when exactly one waiting
    /// node has that id, in a subflow's child flow too. Use
    /// [`GraphRun::resume_at`] when two children wait at the same id.
    ///
    /// # Errors
    ///
    /// Returns [`GraphError::Resume`] when the run is done or failed, no
    /// branch waits at `node`, more than one branch waits at `node`, or
    /// `answer` does not match the node's type.
    pub fn resume(&mut self, node: &str, answer: Value) -> Result<(), GraphError> {
        let mut asks = self.pending_human();
        asks.retain(|a| a.node == node);
        match asks.len() {
            0 => self.resume_at(&[], node, answer),
            1 => self.resume_at(&asks[0].path, node, answer),
            n => Err(GraphError::Resume(format!(
                "{n} branches wait at human node `{node}`, more than one; answer with its path"
            ))),
        }
    }

    /// Answers human node `node` of the child run reached by `path` from
    /// this run with `answer`, checked against the node's `writes` type,
    /// and queues the run. The branch advances after any interrupted step
    /// replays. An empty `path` addresses this run's own human nodes.
    /// Take `path` and `node` from [`HumanAsk`].
    ///
    /// # Errors
    ///
    /// Returns [`GraphError::Resume`] when the run is done or failed, no
    /// branch waits at `node` under `path`, or `answer` does not match the
    /// node's type. An answer is never routed to another path.
    pub fn resume_at(
        &mut self,
        path: &[ChildStep],
        node: &str,
        answer: Value,
    ) -> Result<(), GraphError> {
        let bad = |m: String| GraphError::Resume(m);
        if matches!(self.status, GraphStatus::Done | GraphStatus::Failed { .. }) {
            return Err(bad("the run is finished".into()));
        }
        let missing = || {
            bad(format!(
                "no branch waits at human node `{node}` on that path"
            ))
        };
        if let Some((first, rest)) = path.split_first() {
            let i = self
                .branches
                .iter()
                .position(|b| matches!(b.at, At::Flow { .. }) && b.step() == *first)
                .ok_or_else(missing)?;
            let At::Flow { run } = &mut self.branches[i].at else {
                unreachable!("position matched a flow branch");
            };
            run.resume_at(rest, node, answer)?;
            self.queue();
            return Ok(());
        }
        let i = self
            .branches
            .iter()
            .position(|b| matches!(b.at, At::Human { .. }) && b.node == node)
            .ok_or_else(missing)?;
        let key = self
            .node(node)
            .writes
            .clone()
            .expect("human nodes write their answer");
        let errs = self.workflow.check_value(&key, &answer);
        if !errs.is_empty() {
            return Err(bad(format!(
                "answer does not match `{key}`: {}",
                errs.join("; ")
            )));
        }
        self.write_external(key, answer);
        self.branches[i].at = if self.stopped_step.is_some() {
            At::Answered
        } else {
            At::Left
        };
        self.queue();
        Ok(())
    }

    /// Gives the run the host's stop flag. Each agent node, tool node and
    /// subflow carries it, so a member run an agent node delegates to stops
    /// between its steps once the host sets it. The run never reads the flag
    /// itself and never saves it.
    pub fn set_stop(&mut self, stop: StopFlag) {
        self.stop = GraphStop(stop);
    }

    /// Tightens the graph limits with `limits`, each layer the stricter of
    /// the two (`Limits::stricter`), and every agent branch's and subflow
    /// child's limits with its share of them, so a host that lowered limits
    /// binds older runs; delegate members get the new limits from the next
    /// step. Input: the limits. Output: none.
    pub fn tighten(&mut self, limits: &Limits) {
        self.limits = self.limits.clone().stricter(limits);
        self.registries.0.clear();
        let spent = self.usage().cost_usd_micros;
        let base = self.limits.clone();
        for b in &mut self.branches {
            match &mut b.at {
                At::Agent {
                    run,
                    call_cap,
                    run_cap,
                    ..
                } => {
                    let own = run.usage().cost_usd_micros;
                    run.tighten(&node_limits(
                        &base,
                        spent.saturating_sub(own),
                        *call_cap,
                        *run_cap,
                    ));
                }
                At::Flow { run } => {
                    let own = run.usage().cost_usd_micros;
                    run.tighten(&node_limits(&base, spent.saturating_sub(own), None, None));
                }
                _ => {}
            }
        }
    }

    /// Replaces the graph limits with `limits` and resumes every branch
    /// paused on its budget with the new remaining run budget, then queues
    /// the run. A running agent or subflow branch takes the new period
    /// keys, so its later spend is not split across the old and new keys;
    /// delegate members get the new limits from the next step.
    /// Returns `Resume` when the run is finished.
    pub fn raise_budget(&mut self, limits: Limits) -> Result<(), GraphError> {
        if matches!(self.status, GraphStatus::Done | GraphStatus::Failed { .. }) {
            return Err(GraphError::Resume("the run is finished".into()));
        }
        self.limits = limits;
        self.registries.0.clear();
        let periods = Limits {
            scope: self.limits.scope.clone(),
            user: self.limits.user.clone(),
            ..Limits::default()
        };
        for b in self
            .branches
            .iter_mut()
            .filter(|b| b.budget_paused().is_none())
        {
            match &mut b.at {
                At::Agent { run, .. } => run.tighten(&periods),
                At::Flow { run } => run.tighten(&periods),
                _ => {}
            }
        }
        if self.even() {
            self.top_up(true).map_err(GraphError::Resume)?;
            self.queue();
            return Ok(());
        }
        let spent = self.usage().cost_usd_micros;
        let base = self.limits.clone();
        for b in &mut self.branches {
            if b.budget_paused().is_none() {
                continue;
            }
            if let At::Flow { run } = &mut b.at {
                let own = run.usage().cost_usd_micros;
                run.raise_budget(node_limits(&base, spent - own, None, None))?;
                continue;
            }
            let At::Agent {
                run,
                call_cap,
                run_cap,
                ..
            } = &mut b.at
            else {
                unreachable!("budget pauses happen in agent and subflow branches");
            };
            let own = run.usage().cost_usd_micros;
            run.resume(node_limits(&base, spent - own, *call_cap, *run_cap))?;
        }
        self.queue();
        Ok(())
    }

    /// Sets how concurrent agent branches share the remaining run budget,
    /// over the flow's `[budget] split`. `BudgetSplit::Shared` restores the
    /// 0.1 split, also on a v1 workflow run. Returns the run.
    pub fn with_budget_split(mut self, split: BudgetSplit) -> GraphRun {
        self.split = Some(split);
        self
    }

    fn even(&self) -> bool {
        let split = self.split.or(self.flow.as_ref().map(|f| f.budget_split()));
        self.limits.run.is_some() && split.unwrap_or_default() == BudgetSplit::Even
    }

    /// Returns what the live spending branches may still spend: an even
    /// share's rest, or for a branch that entered without a share (a run
    /// from before even splits, or one switched from `Shared`) the rest of
    /// its own run cap, all of the budget when it has none. Paused
    /// branches are left out when `skip_paused` is set.
    fn unspent(&self, skip_paused: bool) -> u64 {
        self.branches
            .iter()
            .map(|b| match &b.at {
                _ if skip_paused && b.budget_paused().is_some() => 0,
                At::Agent { run, share, .. } => {
                    let spent = run.usage().cost_usd_micros;
                    share
                        .or(run.limits().run)
                        .map_or(u64::MAX, |cap| cap.saturating_sub(spent))
                }
                At::Flow { run } => run
                    .limits
                    .run
                    .map_or(0, |s| s.saturating_sub(run.usage().cost_usd_micros)),
                _ => 0,
            })
            .fold(0u64, u64::saturating_add)
    }

    fn free(&self, skip_paused: bool) -> u64 {
        let cap = self.limits.run.expect("an even split has a run cap");
        cap.saturating_sub(self.usage().cost_usd_micros)
            .saturating_sub(self.unspent(skip_paused))
    }

    fn share(&self, entering: &mut usize) -> Option<u64> {
        if !self.even() {
            return None;
        }
        assert!(
            *entering > 0,
            "every spending branch that enters was counted"
        );
        let n = u64::try_from(*entering).expect("branch count fits in u64");
        *entering -= 1;
        Some(self.free(false) / n)
    }

    fn spends(&self, node: &str) -> bool {
        matches!(self.node(node).kind, NodeKind::Agent { .. })
            || matches!(self.flow_kind(node), Some(FlowKind::Flow { .. }))
    }

    fn top_up(&mut self, raised: bool) -> Result<(), String> {
        let paused: Vec<usize> = (0..self.branches.len())
            .filter(|&i| match self.branches[i].budget_paused() {
                Some(PauseReason::Budget { limit }) => raised || limit == "run",
                _ => false,
            })
            .collect();
        if paused.is_empty() {
            return Ok(());
        }
        let free = self.free(true);
        let each = free / u64::try_from(paused.len()).expect("branch count fits in u64");
        let base = self.limits.clone();
        let mut granted = 0u64;
        for i in paused {
            if let At::Flow { run } = &mut self.branches[i].at {
                let used = run.usage().cost_usd_micros;
                let grant = used.saturating_add(each);
                let old = run.limits.run.unwrap_or(0);
                granted = granted.saturating_add(each);
                if raised || grant > old {
                    let limits = Limits {
                        run: Some(grant),
                        ..base.clone()
                    };
                    run.raise_budget(limits).map_err(|e| e.to_string())?;
                }
                continue;
            }
            let At::Agent {
                run,
                call_cap,
                run_cap,
                share,
                ..
            } = &mut self.branches[i].at
            else {
                unreachable!("budget pauses happen in agent and subflow branches");
            };
            let grant = run.usage().cost_usd_micros.saturating_add(each);
            let grant = run_cap.map_or(grant, |c| c.min(grant));
            let old = share.unwrap_or(0);
            granted = granted.saturating_add(grant.saturating_sub(run.usage().cost_usd_micros));
            *share = Some(grant);
            if raised || grant > old {
                let mut limits = node_limits(&base, 0, *call_cap, *run_cap);
                limits.run = Some(grant);
                run.resume(limits).map_err(|e| e.to_string())?;
            }
        }
        check_grants(granted, free);
        Ok(())
    }

    /// Runs one step: one unit of work (one agent step or one tool call)
    /// for every branch that can work, concurrently, with control nodes
    /// resolved before and after. Waiting and final runs change nothing.
    /// With a trace spec the step nests in the active scope, keeping content
    /// only when both the scope and the spec keep it, or writes its file.
    /// Without a store of its own, the step binds agent and flow runs to
    /// their parent through the store `io.checkpoints()` returns, and a
    /// refusal there ends the step as `GraphOutcome::Failed`. So does an error
    /// of the usage ledger while the step reads the room under a period cap or
    /// holds it for a tool: it comes before that run's branches work, the run
    /// keeps what it owes, its error names the usage ledger, and
    /// [`retry`](GraphRun::retry) continues the run once the ledger answers.
    ///
    /// A step outside every scope also feeds the process log at
    /// [`LogLevel::for_process`](troupekit_trace::LogLevel::for_process),
    /// under one trace per run and process.
    pub async fn step(&mut self, io: &dyn GraphIo) -> GraphOutcome {
        self.marks = None;
        self.step_with(io, None)
            .await
            .expect("a step without a store or branch writes never errors")
    }

    /// Runs one step as `step` does, keeping each finished branch's result
    /// in `store` before its siblings finish; a run from `restore` applies
    /// kept results instead. After each save the caller calls
    /// `store.drop_branch_writes(run_id, kept_writes_from())`. On `Err` it
    /// drops this run and reloads with `restore`, never checkpointing it.
    pub async fn step_durable(
        &mut self,
        io: &dyn GraphIo,
        store: &dyn CheckpointStore,
    ) -> Result<GraphOutcome, GraphError> {
        self.step_with(io, Some(store)).await
    }

    /// Restores run `run_id` from the latest checkpoint and the branch writes
    /// of the step after it and of the earlier steps it still carries, which
    /// the next `step_durable` applies. Event `seq` jumps past every earlier
    /// attempt's range; with a store that keeps whole steps only, or with
    /// plain `step`, numbering is 0.1's and a re-run step may repeat.
    ///
    /// # Errors
    ///
    /// [`GraphError::Checkpoint`] for a checkpoint or a branch write that does
    /// not decode or fit. Once the checkpoint decodes, it names what that and
    /// the runs in it owe, and what their kept results owe if it got to read
    /// them. The kept results of a child run that the cut step made are named
    /// when `step_durable` refuses them.
    pub async fn restore(
        store: &dyn CheckpointStore,
        run_id: RunId,
    ) -> Result<GraphRun, GraphError> {
        let cp = store
            .latest(run_id)
            .await?
            .ok_or_else(|| GraphError::Resume(format!("run {run_id} has no checkpoint")))?;
        let mut run = GraphRun::from_checkpoint(&cp)?;
        run.unread_kept = false;
        let step = cp.step + 1;
        let mut sources = std::mem::take(&mut run.recovered);
        if sources.len() >= MAX_SEQ_RANGES
            || sources.windows(2).any(|w| w[0] >= w[1])
            || sources.last().is_some_and(|s| *s >= step)
        {
            let why = format!("recovered steps {sources:?} do not precede step {step}");
            let owed: Vec<u64> = run.debts().into_iter().map(|(_, cost)| cost).collect();
            return Err(owing(GraphError::Checkpoint(why), &owed));
        }
        sources.push(step);
        let mut done = BTreeMap::new();
        let mut origins = Vec::new();
        let mut ranges: Vec<u64> = Vec::new();
        let mut made = BTreeSet::new();
        let mut refused = Ok(());
        for source in sources {
            let mut kept = BTreeMap::new();
            for w in store.branch_writes(run_id, source).await? {
                if let Err(m) = run.read_row(&w, &mut kept, &mut ranges, &mut made) {
                    let at = format!("branch write {} of step {source}", w.branch());
                    refused = refused.and(Err(GraphError::Checkpoint(format!("{at}: {m}"))));
                }
            }
            if !kept.is_empty() {
                origins.push(source);
            }
            done.extend(kept.into_values());
        }
        let reserved = run.reserve_seq(step, &ranges);
        refused = refused.and(reserved.map_err(GraphError::Checkpoint));
        if !done.is_empty() {
            run.marks = Some(Marks {
                step,
                origins,
                done,
            });
        }
        run.made = made
            .into_iter()
            .map(|(nth, node)| MadeChild { node, nth })
            .collect();
        note(&mut refused, run.mark_children(store).await)?;
        if let Err(e) = refused {
            let none = BTreeMap::new();
            let done = run.next_marks().map_or(&none, |m| &m.done);
            return Err(owing(e, &run.step_debt(done, &BTreeMap::new())));
        }
        Ok(run)
    }

    /// Moves `seq` past `ranges`, those of the earlier attempts of `step`,
    /// and reserves the next one. Returns why none is left.
    fn reserve_seq(&mut self, step: u64, ranges: &[u64]) -> Result<(), String> {
        let taken = ranges.len();
        if taken >= MAX_SEQ_RANGES {
            return Err(format!("step {step} was restored {taken} times"));
        }
        let base = self.seq;
        let floor = ranges.iter().copied().fold(base, u64::max);
        let from = floor
            .checked_add(SEQ_STRIDE)
            .ok_or_else(|| format!("event seq {floor} of step {step} is exhausted"))?;
        self.seq = from;
        self.reserve = Some(Reserve {
            step,
            branch: u32::MAX - u32::try_from(taken).expect("bounded by MAX_SEQ_RANGES"),
            range: SeqRange {
                from,
                by: Some(RunId::new()),
            },
            base,
        });
        Ok(())
    }

    /// Reads kept row `w` of this run into `kept` by branch index, into
    /// `ranges` or, for a child run a step can have made, into `made`.
    /// Returns why the row does not decode, or that its branch has two.
    fn read_row(
        &mut self,
        w: &BranchWrite,
        kept: &mut BTreeMap<usize, (Slot, Finished)>,
        ranges: &mut Vec<u64>,
        made: &mut BTreeSet<(u64, String)>,
    ) -> Result<(), String> {
        let index = usize::try_from(w.branch()).map_err(|e| e.to_string())?;
        if w.node() == SEQ_NODE {
            let range = SeqRange::deserialize(w.write()).map_err(|e| e.to_string())?;
            ranges.push(range.from);
        } else if w.node() == UNSAVED_NODE {
            self.read_unsaved(w)?;
        } else if w.node() == CHILD_NODE {
            let child = MadeChild::deserialize(w.write()).map_err(|e| e.to_string())?;
            if self.can_have_made(&child) {
                made.insert((child.nth, child.node));
            }
        } else {
            let (slot, finished, _) = decode_kept(w)?;
            if kept.insert(index, (slot, finished)).is_some() {
                return Err("the branch has two writes".into());
            }
        }
        Ok(())
    }

    fn read_unsaved(&mut self, row: &BranchWrite) -> Result<(), String> {
        if row.branch() != UNSAVED_BRANCH {
            return Err("an unsaved call marker has the wrong branch".into());
        }
        let lost = BTreeSet::<Slot>::deserialize(row.write()).map_err(|e| e.to_string())?;
        self.lost_calls.extend(lost);
        Ok(())
    }

    /// Whether `child` is a child run the step after this run's checkpoint
    /// can have made: at a subflow node, counted from its child count on.
    fn can_have_made(&self, child: &MadeChild) -> bool {
        let past = child.nth.checked_sub(self.children);
        matches!(self.flow_kind(&child.node), Some(FlowKind::Flow { .. }))
            && past.is_some_and(|d| d < CHILD_STRIDE)
    }

    /// Binds each child run and agent run this run holds, and the same of
    /// their children, to the owner of its parent in `store` before its
    /// first read or write, so a derived id never lands on a shard its
    /// parent does not live on. Each is bound from the key its branch kept.
    /// An agent branch without a key comes from a checkpoint written before
    /// 0.5; the store binds its run id with no key, since the id's bytes are
    /// the tenant's data and only the store knows who owns a run. Returns
    /// the store error, or `GraphError::Checkpoint` for a flow child that
    /// kept no key and for an agent run with a derived id that kept none.
    fn adopt_children<'a>(
        &'a self,
        store: &'a dyn CheckpointStore,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GraphError>> + Send + 'a>>
    {
        Box::pin(async move {
            for b in &self.branches {
                match &b.at {
                    At::Flow { run: child } => {
                        store
                            .adopt_child(self.run_id, Some(child_key_of(child)?), child.run_id)
                            .await
                            .map_err(GraphError::Store)?;
                        child.adopt_children(store).await?;
                    }
                    At::Agent {
                        run,
                        key: Some(key),
                        ..
                    } => {
                        store
                            .adopt_child(self.run_id, Some(key), run.run_id())
                            .await
                            .map_err(GraphError::Store)?;
                    }
                    At::Agent { run, key: None, .. } if is_derived(run.run_id()) => {
                        return Err(GraphError::Checkpoint(format!(
                            "agent run {} of run {} is derived but has no derivation key",
                            run.run_id(),
                            self.run_id
                        )));
                    }
                    At::Agent { run, key: None, .. } => {
                        store
                            .adopt_child(self.run_id, None, run.run_id())
                            .await
                            .map_err(GraphError::Store)?;
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    }

    /// Loads the kept branch writes of each child run this run holds, for
    /// the child step it runs next, and the same for their children, so a
    /// crash inside a durable child step never runs that child's finished
    /// branches again. Returns the store or checkpoint error.
    fn mark_children<'a>(
        &'a mut self,
        store: &'a dyn CheckpointStore,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GraphError>> + Send + 'a>>
    {
        Box::pin(async move {
            let mut first = Ok(());
            for b in &mut self.branches {
                let At::Flow { run: child } = &mut b.at else {
                    continue;
                };
                store
                    .adopt_child(self.run_id, Some(child_key_of(child)?), child.run_id)
                    .await
                    .map_err(GraphError::Store)?;
                note(&mut first, mark_child(child, &b.node, store, false).await)?;
                note(&mut first, child.mark_children(store).await)?;
            }
            first
        })
    }

    /// Restores run `run_id` as `restore` does, then drops every kept
    /// branch result it would apply, for a run whose next `step_durable`
    /// refuses a kept write with `GraphError::Checkpoint` on every attempt.
    /// The dropped branches run again, with new idempotency keys, so their
    /// side effects can repeat: the operator's choice over a stuck run.
    /// The step moves on by one, so the dropped writes are never read
    /// again; save the run, then `drop_branch_writes`. A queued run with
    /// subflow nodes also moves on, and its child count skips ahead, so a
    /// child its next step makes gets a new id and never reads a kept write
    /// of a child the dropped attempt made, such as one from a changed
    /// flow: that child runs again. Kept results of the child runs this run
    /// holds are dropped the same way, at any depth, and each child whose
    /// cut step kept a result or made a child run moves on by one step, so a
    /// refused kept write inside a child step also has this escape. A child
    /// run the dropped attempt made, at any depth, joins `child_writes`, so
    /// the save drops its writes. The usage and debts of every dropped
    /// result stay with the run, those of a made child run too; a kept write
    /// of a made child run that does not decode is named and dropped with
    /// nothing to count. Returns the run and the node of each dropped
    /// result, as `node` for this run and `node/child node` for a child's,
    /// and the node of each child run that kept a child row that does not
    /// decode; the step stays put when both are empty.
    pub async fn restore_dropping_kept(
        store: &dyn CheckpointStore,
        run_id: RunId,
    ) -> Result<(GraphRun, Vec<String>), GraphError> {
        let mut run = GraphRun::restore(store, run_id).await?;
        if matches!(run.status, GraphStatus::Done | GraphStatus::Failed { .. }) {
            return Ok((run, Vec::new()));
        }
        let queued = matches!(run.status, GraphStatus::Queued | GraphStatus::Checkpointed);
        let makes_children = queued
            && run
                .workflow
                .nodes
                .iter()
                .any(|n| matches!(run.flow_kind(&n.id), Some(FlowKind::Flow { .. })));
        let made = std::mem::take(&mut run.made);
        let mut gone = Vec::new();
        let skipped = run.drop_made(store, made, &mut gone).await?;
        let marks = run.marks.take();
        let mut child_dropped = run.drop_child_marks()?;
        child_dropped.extend(skipped);
        run.gone = gone;
        if marks.is_none() && child_dropped.is_empty() && !makes_children {
            return Ok((run, Vec::new()));
        }
        let next = run.steps + 1;
        if makes_children {
            run.children = run.children.checked_add(CHILD_STRIDE).ok_or_else(|| {
                GraphError::Checkpoint(format!("run {run_id} made too many child runs"))
            })?;
        }
        run.agents = run.agents.checked_add(CHILD_STRIDE).ok_or_else(|| {
            GraphError::Checkpoint(format!("run {run_id} made too many agent runs"))
        })?;
        let mut dropped: Vec<String> = match marks {
            Some(m) => {
                assert_eq!(m.step, next, "restore marks the step after the checkpoint");
                run.keep_dropped_usage(&m.done)?;
                m.done.into_keys().map(|slot| slot.node).collect()
            }
            None => Vec::new(),
        };
        dropped.extend(child_dropped);
        if let Some(r) = run.reserve.as_mut().filter(|r| r.step == next) {
            r.step += 1;
            r.branch = u32::MAX;
        }
        run.recovered.clear();
        run.steps = next;
        run.clear_interrupted_step();
        run.status = GraphStatus::Queued;
        assert!(
            run.kept_writes_from() > next,
            "no dropped write is read again"
        );
        Ok((run, dropped))
    }

    /// Adds to the run total what each kept result in `done` spent before
    /// `restore_dropping_kept` drops it, past what a live branch's own run
    /// carries, and keeps owed what each result owes. A live agent run whose
    /// kept twin is dropped re-runs as a fork under the next agent id, so it
    /// never reuses a step its twin saved. Fails past the agent run bound.
    fn keep_dropped_usage(&mut self, done: &BTreeMap<Slot, Finished>) -> Result<(), GraphError> {
        let before = self.usage();
        let live = slots(&self.branches);
        let (run_id, mut agents) = (self.run_id, self.agents);
        for (slot, finished) in done {
            let i = live.iter().position(|s| s == slot);
            let taken = self.owed_taken.contains(slot);
            let spent = match finished {
                Finished::Tool { usage, owed, .. } => {
                    if !taken {
                        self.owed.extend(owed.iter().cloned());
                    }
                    *usage
                }
                Finished::Agent { run: kept, .. } => {
                    if !taken {
                        self.owed
                            .extend(kept.owed_entries().into_iter().map(Owed::from));
                    }
                    match i.map(|i| &mut self.branches[i].at) {
                        Some(At::Agent {
                            run: current, key, ..
                        }) if kept.run_id() == current.run_id() => {
                            let _settled = current.take_owed();
                            let past = usage_past(kept.usage(), current.usage());
                            let id = agent_id(run_id, &slot.node, agents);
                            *key = Some(agent_key(&slot.node, agents));
                            agents = agents.checked_add(1).ok_or_else(|| {
                                GraphError::Checkpoint(format!(
                                    "run {run_id} made too many agent runs"
                                ))
                            })?;
                            **current = current.fork().with_run_id(id);
                            assert_ne!(
                                current.run_id(),
                                kept.run_id(),
                                "a re-run never reuses its dropped twin's id"
                            );
                            past
                        }
                        _ => kept.usage(),
                    }
                }
                Finished::Flow { run: kept, .. } => {
                    let mut kept = kept.clone();
                    self.owed
                        .extend(kept.take_owed(&mut OwedGuards::default(), &mut Vec::new()));
                    match i.map(|i| &mut self.branches[i].at) {
                        Some(At::Flow { run: current }) if kept.run_id == current.run_id => {
                            let _settled =
                                current.take_owed(&mut OwedGuards::default(), &mut Vec::new());
                            usage_past(kept.usage(), current.usage())
                        }
                        _ => kept.usage(),
                    }
                }
            };
            self.usage += spent;
        }
        assert!(agents >= self.agents, "the agent count only grows");
        self.agents = agents;
        self.owed_taken.clear();
        check_kept_usage(&before, &self.usage());
        Ok(())
    }

    /// The child runs the cut next step of this run made, from the rows
    /// `mark_child` read, and whether a row does not decode.
    fn cut_made(&self) -> (Vec<MadeChild>, bool) {
        let next = self.steps + 1;
        let Some((_, rows)) = self.cut.as_ref().filter(|c| c.0 == next) else {
            return (Vec::new(), false);
        };
        let read = rows.values().map(|row| MadeChild::deserialize(row).ok());
        let read: Vec<_> = read.collect();
        let unread = read.iter().any(Option::is_none);
        let made = read.into_iter().flatten();
        (made.filter(|m| self.can_have_made(m)).collect(), unread)
    }

    /// Keeps the usage and debts of every kept result of the child runs in
    /// `made`, which the cut step of this run made and no checkpoint holds,
    /// and of the runs they made, after doing the same for each child run
    /// this run holds. A run whose kept result this run or a made run also
    /// holds is counted there. Adds the id of every such run to `gone` and
    /// returns the node path of each counted result, or the store error.
    fn drop_made<'a>(
        &'a mut self,
        store: &'a dyn CheckpointStore,
        made: Vec<MadeChild>,
        gone: &'a mut Vec<RunId>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<String>, GraphError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let mut out = Vec::new();
            for b in &mut self.branches {
                let At::Flow { run: child } = &mut b.at else {
                    continue;
                };
                let (inner, unread) = child.cut_made();
                if unread {
                    out.push(b.node.clone());
                }
                let below = child.drop_made(store, inner, gone).await?;
                out.extend(below.into_iter().map(|n| format!("{}/{n}", b.node)));
            }
            let copied = self.next_marks().map(|m| flow_ids(m.done.values()));
            let copied = copied.unwrap_or_default();
            let parent = self.run_id;
            let mut queue: Vec<_> = made
                .into_iter()
                .map(|m| (parent, m, String::new(), true))
                .collect();
            queue.reverse();
            let mut seen = BTreeSet::new();
            while let Some((parent, made, above, counted)) = queue.pop() {
                let id = child_id(parent, &made.node, made.nth);
                if !seen.insert(id) {
                    continue;
                }
                let counted = counted && !copied.contains(&id);
                store
                    .adopt_child(parent, Some(&child_key(&made.node, made.nth)), id)
                    .await
                    .map_err(GraphError::Store)?;
                gone.push(id);
                let path = format!("{above}{}/", made.node);
                let rows = store.branch_writes(id, 1).await?;
                let kept: Vec<_> = rows
                    .iter()
                    .filter(|w| !matches!(w.node(), SEQ_NODE | CHILD_NODE | UNSAVED_NODE))
                    .map(|w| (w.node(), decode_kept(w).ok().map(|k| k.1)))
                    .collect();
                let copies = flow_ids(kept.iter().filter_map(|k| k.1.as_ref()));
                let mut unread = false;
                for row in rows.iter().filter(|w| w.node() == CHILD_NODE) {
                    let Ok(next) = MadeChild::deserialize(row.write()) else {
                        unread = true;
                        continue;
                    };
                    let inside = copies.contains(&child_id(id, &next.node, next.nth));
                    queue.push((id, next, path.clone(), counted && !inside));
                }
                if unread {
                    out.push(path.trim_end_matches('/').to_string());
                }
                for (node, finished) in kept.into_iter().filter(|_| counted) {
                    if let Some(finished) = finished {
                        self.keep_unheld(&finished);
                    }
                    out.push(format!("{path}{node}"));
                }
            }
            Ok(out)
        })
    }

    /// Adds to the run total what `finished`, a kept result of a run no
    /// checkpoint holds, spent, and keeps owed what it owes.
    fn keep_unheld(&mut self, finished: &Finished) {
        let before = self.usage();
        let spent = match finished {
            Finished::Tool { usage, owed, .. } => {
                self.owed.extend(owed.iter().cloned());
                *usage
            }
            Finished::Agent { run, .. } => {
                self.owed
                    .extend(run.owed_entries().into_iter().map(Owed::from));
                run.usage()
            }
            Finished::Flow { run, .. } => {
                let mut run = run.clone();
                self.owed
                    .extend(run.take_owed(&mut OwedGuards::default(), &mut Vec::new()));
                run.usage()
            }
        };
        self.usage += spent;
        check_kept_usage(&before, &self.usage());
    }

    /// Takes the kept results the next step of each child run this run
    /// holds would apply, at any depth, and moves each child whose results
    /// it took, or whose cut step made a child run, on by one step, so
    /// `child_writes` drops them after the save and no restore reads them
    /// again. Such a child that can make child runs also skips its child
    /// ids ahead, as the parent does, so the re-run never reads rows of a
    /// grandchild the cut step began. A child's
    /// own children are dropped first, so the child's kept copy of a
    /// grandchild counts only the usage that grandchild does not hold yet.
    /// Returns the dropped nodes as `parent node/child node` paths, or the
    /// error when a child has made too many child runs.
    fn drop_child_marks(&mut self) -> Result<Vec<String>, GraphError> {
        let mut out = Vec::new();
        for b in &mut self.branches {
            let At::Flow { run: child } = &mut b.at else {
                continue;
            };
            let nested = child.drop_child_marks()?;
            let mut dropped = Vec::new();
            let marks = child.marks.take();
            let noted = child.cut.as_ref().is_some_and(|c| c.0 == child.steps + 1);
            let skips = (marks.is_some() || noted) && child.makes_children_next();
            if marks.is_some() || noted {
                let next = child.steps + 1;
                let id = child.run_id;
                if let Some(m) = marks {
                    assert_eq!(m.step, next, "a child's marks are for its next step");
                    child.agents = child.agents.checked_add(CHILD_STRIDE).ok_or_else(|| {
                        GraphError::Checkpoint(format!("run {id} made too many agent runs"))
                    })?;
                    child.keep_dropped_usage(&m.done)?;
                    dropped.extend(m.done.into_keys().map(|slot| slot.node));
                }
                if skips {
                    child.children = child.children.checked_add(CHILD_STRIDE).ok_or_else(|| {
                        GraphError::Checkpoint(format!("run {id} made too many child runs"))
                    })?;
                }
                if let Some(r) = child.reserve.as_mut().filter(|r| r.step == next) {
                    r.step += 1;
                }
                child.recovered.clear();
                child.steps = next;
                child.clear_interrupted_step();
                assert!(
                    child.kept_writes_from() > next,
                    "no dropped child write is read again"
                );
            }
            dropped.extend(nested);
            out.extend(dropped.into_iter().map(|n| format!("{}/{n}", b.node)));
        }
        Ok(out)
    }

    /// Whether this run still has a step to run and can make child runs.
    fn makes_children_next(&self) -> bool {
        matches!(self.status, GraphStatus::Queued | GraphStatus::Checkpointed)
            && self
                .workflow
                .nodes
                .iter()
                .any(|n| matches!(self.flow_kind(&n.id), Some(FlowKind::Flow { .. })))
    }

    /// Runs `step_with_once` under the scope `step_scope` picks, and returns
    /// what it returns.
    async fn step_with(
        &mut self,
        io: &dyn GraphIo,
        store: Option<&dyn CheckpointStore>,
    ) -> Result<GraphOutcome, GraphError> {
        match self.step_scope() {
            Some(scope) => self.step_in(&scope, io, store).await,
            None => self.step_with_once(io, store).await,
        }
    }

    /// Returns `step_with_once` wrapped in `scope`. Built outside
    /// `step_with`, so that it holds no copy of the future on the stack.
    fn step_in<'a>(
        &'a mut self,
        scope: &Ctx,
        io: &'a dyn GraphIo,
        store: Option<&'a dyn CheckpointStore>,
    ) -> Instrumented<impl Future<Output = Result<GraphOutcome, GraphError>> + 'a> {
        scope.in_scope(self.step_with_once(io, store))
    }

    /// Returns the scope a step runs under when it is not the current one.
    /// With no scope current the run's log is entered first.
    fn step_scope(&mut self) -> Option<Ctx> {
        let name = Some(self.workflow.name.as_str()).filter(|n| valid_name(n));
        match self.log.tracer(name.unwrap_or_default()) {
            Some(log) => log.enter(|| self.spec_scope().or_else(troupekit_trace::current)),
            None => self.spec_scope(),
        }
    }

    /// Returns the scope of the run's trace spec, when it has one and the run
    /// can work: nested in a current scope that has a sink, keeping content
    /// only when both the scope and the spec keep it, or writing its own file.
    fn spec_scope(&self) -> Option<Ctx> {
        let working = matches!(self.status, GraphStatus::Queued | GraphStatus::Checkpointed);
        let spec = self.trace().filter(|_| working)?;
        if let Some(scope) = troupekit_trace::current().filter(|s| s.has_sink()) {
            let content = scope.content() && spec.content();
            let nested = scope.nest(spec.categories(), Some(content));
            assert!(!nested.content() || scope.content());
            return Some(nested);
        }
        let tracer = open_trace(&spec, &self.workflow.name, self.run_id).ok()?;
        tracer.enter(troupekit_trace::current)
    }

    async fn step_with_once(
        &mut self,
        io: &dyn GraphIo,
        store: Option<&dyn CheckpointStore>,
    ) -> Result<GraphOutcome, GraphError> {
        let finished = !matches!(self.status, GraphStatus::Queued | GraphStatus::Checkpointed);
        self.clear_taken();
        if finished && self.settle_owed(io, true).await {
            self.carry_recovered();
            self.steps += 1;
        }
        match &self.status {
            GraphStatus::Done => return Ok(GraphOutcome::Done(self.state.clone())),
            GraphStatus::Failed { error } => return Ok(GraphOutcome::Failed(error.clone())),
            GraphStatus::WaitingHuman { reason } | GraphStatus::WaitingBudget { reason } => {
                return Ok(GraphOutcome::Waiting(reason.clone()));
            }
            GraphStatus::Running => unreachable!("a step never starts inside another"),
            GraphStatus::Queued | GraphStatus::Checkpointed => {}
        }
        self.unread_kept = false;
        self.worked = false;
        self.gone.clear();
        self.made.clear();
        let mut marks = self.marks.take();
        let taken = std::mem::take(&mut self.owed_taken);
        if let Some(m) = marks.as_mut().filter(|m| m.step == self.steps + 1)
            && let Err(e) = clear_taken_owed(self.run_id, &taken, &mut m.done)
        {
            return Err(owing(e, &self.step_debt(&m.done, &BTreeMap::new())));
        }
        let reserve = self.reserve.take();
        self.recovered.clear();
        match (reserve, store) {
            (Some(r), Some(store)) if r.step == self.steps + 1 => {
                assert_eq!(
                    self.seq, r.range.from,
                    "a reserved attempt emits from its range"
                );
                let value = serde_json::to_value(r.range).expect("a seq range serializes");
                let kept = store
                    .save_branch(
                        self.run_id,
                        r.step,
                        BranchWrite::new(r.branch, SEQ_NODE, value),
                    )
                    .await?;
                if !kept {
                    self.seq = r.base;
                }
            }
            (Some(r), None) if r.step == self.steps + 1 => self.seq = r.base,
            _ => {}
        }
        self.steps += 1;
        self.status = GraphStatus::Running;
        self.merged.clear();
        let first_seq = self.seq;
        let seq = AtomicU64::new(self.seq);
        let em = Emitter {
            run_id: self.run_id,
            seq: &seq,
            io: io.agent(),
            attempt: first_seq,
        };
        if self.seq == 0 {
            em.emit(EventBody::RunStarted {
                workflow: self.workflow.name.clone(),
            });
        }
        self.failure = None;
        let marks = marks.filter(|m| m.step == self.steps);
        let mut seen = BTreeSet::new();
        self.child_ids(true, &mut seen);
        let mut carried = false;
        let worked = self
            .work(io, &em, store, marks, &mut seen, &mut carried)
            .await;
        let mut outcome = worked.or_else(|e| self.fail_unstored(e, store.is_some()))?;
        if let Some(store) = store {
            self.adopt_children(store).await?;
        }
        if carried {
            assert!(
                self.marks
                    .as_ref()
                    .is_some_and(|m| m.step == self.steps + 1),
                "a carried step's writes wait for the next step"
            );
            assert!(
                !self.recovered.is_empty(),
                "a carried step keeps its origins"
            );
            self.owed_taken = taken;
        }
        let mut live = BTreeSet::new();
        self.child_ids(false, &mut live);
        self.gone = seen.difference(&live).copied().collect();
        if let GraphOutcome::Failed(error) | GraphOutcome::RetryAt { error, .. } = &mut outcome
            && *error != self.step_check_error()
        {
            *error = self.scrub(error);
        }
        match &outcome {
            GraphOutcome::Continue | GraphOutcome::RetryAt { .. } => {
                self.status = GraphStatus::Checkpointed
            }
            GraphOutcome::Waiting(reason) => {
                self.status = match reason {
                    PauseReason::Budget { .. } => GraphStatus::WaitingBudget {
                        reason: reason.clone(),
                    },
                    _ => GraphStatus::WaitingHuman {
                        reason: reason.clone(),
                    },
                };
                em.emit(EventBody::RunPaused {
                    reason: reason.clone(),
                });
            }
            GraphOutcome::Done(_) => {
                self.status = GraphStatus::Done;
                em.emit(EventBody::RunFinished {
                    usage: self.usage(),
                });
            }
            GraphOutcome::Failed(error) => {
                self.failure.get_or_insert(Failure::Final);
                self.status = GraphStatus::Failed {
                    error: error.clone(),
                };
                em.emit(EventBody::RunFailed {
                    error: error.clone(),
                });
            }
        }
        let ended = !matches!(
            outcome,
            GraphOutcome::Continue | GraphOutcome::RetryAt { .. }
        );
        if ended && self.owes() {
            let _tried = self.settle_owed(io, false).await;
        } else if !ended && !self.owed.is_empty() {
            self.settle_own_owed(io).await;
        }
        self.seq = seq.load(Ordering::SeqCst);
        check_seq_range(first_seq, self.seq);
        Ok(outcome)
    }

    /// Moves the branch writes the next step would read past a step bump:
    /// loaded marks move with their origins, and a run loaded with
    /// `from_checkpoint`, which never read its writes, records the next
    /// step as recovered so a later `restore` still reads it.
    fn carry_recovered(&mut self) {
        let next = self.steps + 1;
        if let Some(m) = self.marks.as_mut().filter(|m| m.step == next) {
            m.step += 1;
            self.recovered.clone_from(&m.origins);
        } else if self.unread_kept {
            assert!(
                self.recovered.last().is_none_or(|s| *s < next),
                "recovered steps precede the next step"
            );
            self.recovered.push(next);
        }
        self.unread_kept = false;
        if let Some(r) = self.reserve.as_mut().filter(|r| r.step == next) {
            r.step += 1;
        }
    }

    /// Records what the kept tool node spend and, with `agents`, the agent
    /// nodes of a finished run still owe, at any depth of child flows; an
    /// agent node whose kept write for the next step recorded it is skipped.
    /// The step that ends a run passes `agents` false: its agents are not at
    /// rest. Output: true when a cost was owed, so the caller saves the run.
    fn settle_owed<'a>(
        &'a mut self,
        io: &'a dyn GraphIo,
        agents: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            self.take_pending_kept_owed();
            let mut tried = !self.owed.is_empty();
            self.settle_own_owed(io).await;
            let settled = self.kept_settled();
            for (branch, settled) in self.branches.iter_mut().zip(settled) {
                match &mut branch.at {
                    At::Agent { run, .. } if agents && run.owes() && !settled => {
                        let _still_owed = run.settle_owed(io.agent()).await;
                        tried = true;
                    }
                    At::Flow { run } if run.owes() => {
                        tried |= run.settle_owed(io, agents).await;
                    }
                    _ => {}
                }
            }
            self.owed_tries = if self.owes() {
                self.owed_tries.saturating_add(1)
            } else {
                0
            };
            tried
        })
    }

    /// Moves the refused spend of each pending kept tool result into `owed`
    /// and names its slot in `owed_taken`, so the step that later applies
    /// or drops that result never moves it again. Output: none.
    fn take_pending_kept_owed(&mut self) {
        let pending: Vec<(Slot, Vec<Owed>)> = self
            .pending_kept_owed()
            .map(|(slot, owed)| (slot.clone(), owed))
            .collect();
        for (slot, owed) in pending {
            self.owed.extend(owed);
            self.owed_taken.push(slot);
        }
        assert!(
            self.pending_kept_owed().next().is_none(),
            "every pending kept debt moved once"
        );
    }

    /// Records this run's own `owed` list in order, by hold, op or plainly,
    /// dropping each entry its key took and leaving agent debt taken in this
    /// step owed; agent and child branches settle on their own. Stops at the
    /// first ledger failure; the holds behind the debt end once none is left.
    /// Output: none.
    async fn settle_own_owed(&mut self, io: &dyn GraphIo) {
        let mut at = 0;
        while let Some(Owed {
            key,
            usage,
            hold,
            op,
            taken,
        }) = self.owed.get(at).cloned()
        {
            if taken {
                at += 1;
                continue;
            }
            let ledger = io.agent().ledger();
            let (_, recorded) = record_owed(ledger, &key, usage, hold, op.as_deref()).await;
            if recorded.is_err() {
                return;
            }
            self.owed.remove(at);
        }
        assert!(
            self.owed.iter().all(|o| o.taken),
            "only debt taken in this step is left"
        );
        if self.owed.is_empty() {
            self.rooms.0.clear();
            self.owed_guards.0.clear();
        }
    }

    /// Clears the `taken` mark of every owed entry at any depth of child
    /// flows, at the start of a step, once the step that took the debt is
    /// behind its saved checkpoint, so this step may record it under the op
    /// that checkpoint holds. Output: none.
    fn clear_taken(&mut self) {
        for o in &mut self.owed {
            o.taken = false;
        }
        for b in &mut self.branches {
            if let At::Flow { run } = &mut b.at {
                run.clear_taken();
            }
        }
        assert!(self.owed.iter().all(|o| !o.taken));
    }

    /// Removes and returns everything this run owes: its own refused tool
    /// spend, the refused spend of its pending kept tool results, and what
    /// its agent and child flow branches owe at any depth,
    /// per key with its hold id, for a parent that drops this run. The
    /// in-process holds and handed rooms behind them move to `guards` and
    /// `rooms`. The run then owes nothing. Output: the entries.
    fn take_owed(&mut self, guards: &mut OwedGuards, rooms: &mut Vec<HeldRoom>) -> Vec<Owed> {
        self.take_pending_kept_owed();
        let mut out = std::mem::take(&mut self.owed);
        guards.0.append(&mut self.owed_guards.0);
        rooms.append(&mut self.rooms.0);
        for b in &mut self.branches {
            out.extend(take_branch_owed(&mut b.at, guards, rooms));
        }
        assert!(!self.owes(), "a run that gave up its debt owes nothing");
        assert!(self.rooms.0.is_empty() && self.owed_guards.0.is_empty());
        out
    }

    /// Ends branch `i` at its node: moves what its agent or child flow run
    /// owes into this run's `owed`, so dropping the run never drops a cost
    /// the ledger has not taken, then marks the branch left.
    fn leave(&mut self, i: usize) {
        let debt = take_branch_owed(
            &mut self.branches[i].at,
            &mut self.owed_guards,
            &mut self.rooms.0,
        );
        self.owed.extend(debt);
        self.branches[i].at = At::Left;
    }

    fn queue(&mut self) {
        self.carry_recovered();
        self.steps += 1;
        self.status = GraphStatus::Queued;
    }

    fn node(&self, id: &str) -> &Node {
        self.workflow
            .node(id)
            .expect("branches sit at workflow nodes")
    }

    /// Runs the step's branches, applying the kept results in `marks`.
    /// When a tool hold crosses before any branch runs, the kept results
    /// move to the next step with their origins in `recovered` and
    /// `carried` is set, so the resume applies them instead of paying
    /// again. Output: the step's outcome, or a store or checkpoint error.
    async fn work(
        &mut self,
        io: &dyn GraphIo,
        em: &Emitter<'_>,
        store: Option<&dyn CheckpointStore>,
        marks: Option<Marks>,
        seen: &mut BTreeSet<RunId>,
        carried: &mut bool,
    ) -> Result<GraphOutcome, GraphError> {
        let held = self.steps <= u64::from(self.workflow.max_steps);
        trace!(
            level: if held { Level::Debug } else { Level::Info },
            Trace::Laws,
            "law.check",
            law = "step_stays_within_max_steps",
            held = held,
            steps = self.steps,
            max_steps = self.workflow.max_steps,
        );
        if !held {
            return Ok(GraphOutcome::Failed(self.step_check_error()));
        }
        if let Some((failure, error)) = self.failed_branch() {
            self.failure = Some(failure);
            self.keep_marks(marks, carried);
            return Ok(GraphOutcome::Failed(error));
        }
        let had: BTreeSet<RunId> = self
            .branches
            .iter()
            .filter_map(|b| match &b.at {
                At::Flow { run } => Some(run.run_id),
                _ => None,
            })
            .collect();
        let base = self.children;
        let settled = self.settle(io).await;
        self.child_ids(true, seen);
        if let (Ok(false), None, Some(shared)) = (&settled, store, io.checkpoints())
            && let Err(e) = self.adopt_children(shared.as_ref()).await
        {
            return Ok(GraphOutcome::Failed(e.to_string()));
        }
        if let (Ok(false), Some(store)) = (&settled, store)
            && let Err(e) = self.load_made(store, &had, base, None).await
        {
            let none = BTreeMap::new();
            let done = marks.as_ref().map_or(&none, |m| &m.done);
            return Err(owing(e, &self.step_debt(done, &BTreeMap::new())));
        }
        match settled {
            Err(e) => return Ok(GraphOutcome::Failed(e)),
            Ok(true) => return Ok(GraphOutcome::Done(self.state.clone())),
            Ok(false) => {}
        }
        if let Err(e) = self.prepare_registries(io).await {
            return Ok(GraphOutcome::Failed(e));
        }
        if let Err(e) = self.read_persona_caps(io).await {
            return Ok(GraphOutcome::Failed(e));
        }
        let carry = marks.clone();
        let done = marks.map(|m| m.done).unwrap_or_default();
        let (checked, owed) = self.check_kept(io, store, done).await;
        let done = checked.map_err(|e| owing(e, &owed))?;
        let period =
            troupekit_agent::budget::period_room(&self.limits, io.agent().ledger()).await?;
        let holds = match self.hold_tools(io, &done, period).await? {
            Ok(holds) => holds,
            Err(reason) => {
                self.keep_marks(carry.filter(|_| !done.is_empty()), carried);
                return Ok(GraphOutcome::Waiting(reason));
            }
        };
        let (results, failed_save) = self.run_branches(io, em, store, done, period, holds).await;
        if let Some(e) = failed_save {
            return Err(e);
        }
        self.child_ids(true, seen);
        self.why = Why(first_failure(&results, &self.branches));
        Ok(self.apply(io, results).await)
    }

    /// Ends a step on `e`: with a store, `e` itself. Without one the step
    /// fails; a store error there is the usage ledger's, so it is named and
    /// the failure is one `retry` continues.
    fn fail_unstored(&mut self, e: GraphError, durable: bool) -> Result<GraphOutcome, GraphError> {
        let error = match e {
            e if durable => return Err(e),
            GraphError::Store(e) => {
                self.failure = Some(Failure::Transient);
                format!("usage ledger: {e}")
            }
            e => e.to_string(),
        };
        Ok(GraphOutcome::Failed(error))
    }

    /// Moves the kept results of a step that ends before any branch runs to
    /// the next step, with their origins, and sets `carried`.
    fn keep_marks(&mut self, marks: Option<Marks>, carried: &mut bool) {
        if let Some(m) = marks.filter(|m| !m.done.is_empty()) {
            assert_eq!(m.step, self.steps, "the marks are this step's");
            self.recovered.clone_from(&m.origins);
            self.marks = Some(Marks {
                step: m.step + 1,
                ..m
            });
            *carried = true;
        }
    }

    /// Matches each kept write of the step to its live branch and checks it
    /// fits that branch. A kept agent or child run takes the branch's
    /// current limits where they are stricter, so a load-time `tighten`
    /// never refuses it and it never runs on looser limits than the
    /// branch. A write with no live branch is traced as
    /// `graph.kept_dropped` and refused, as its row would conflict with the
    /// branch that reruns. Output: the kept results by branch index.
    fn check_marks(
        &self,
        done: BTreeMap<Slot, Finished>,
    ) -> Result<BTreeMap<usize, Finished>, GraphError> {
        let mut out = BTreeMap::new();
        let workers = self.workers();
        let live = slots(&self.branches);
        for (slot, mut finished) in done {
            let node = slot.node.clone();
            let bad = |m: String| {
                GraphError::Checkpoint(format!(
                    "kept write for `{node}` at step {}: {m}",
                    self.steps
                ))
            };
            if self.workflow.node(&node).is_none() {
                return Err(bad(format!("node `{node}` is not in the workflow")));
            }
            let Some(i) = live.iter().position(|s| *s == slot) else {
                trace!(
                    level: Level::Error,
                    Trace::Graphs,
                    "graph.kept_dropped",
                    reason = "kept_write_unmatched",
                    node = node_value(&node),
                    step = self.steps,
                    nth = u64::try_from(slot.nth).unwrap_or(u64::MAX),
                    mapped = slot.item.is_some(),
                );
                return Err(bad(
                    "it matches no branch of this step; restore_dropping_kept drops it".into(),
                ));
            };
            let b = &self.branches[i];
            if !workers[i] {
                return Err(bad(format!("the branch at `{node}` has no work this step")));
            }
            match (&mut finished, &b.at) {
                (Finished::Tool { .. }, At::Enter) => {}
                (Finished::Agent { run: kept, .. }, At::Agent { run: current, .. }) => {
                    let (k, c) = (kept.checkpoint(), current.checkpoint());
                    kept.check_loaded().map_err(|e| bad(e.to_string()))?;
                    let caps = |cp: &Checkpoint| {
                        serde_json::from_value::<Limits>(cp.state["limits"].clone()).ok()
                    };
                    let same = k.run_id == c.run_id
                        && k.step >= c.step
                        && k.state["spec"] == c.state["spec"]
                        && caps(&k).is_some()
                        && caps(&c).is_some();
                    if !same {
                        return Err(bad(
                            "it is not this branch's agent run (run id, step or persona differ)"
                                .into(),
                        ));
                    }
                    kept.tighten(current.limits());
                    assert!(
                        limits_within(kept.limits(), current.limits()),
                        "a tightened kept run is within the branch"
                    );
                }
                (Finished::Flow { run: kept, .. }, At::Flow { run: current }) => {
                    child_key_of(kept).map_err(|e| bad(e.to_string()))?;
                    loaded_shape(kept, 0).map_err(bad)?;
                    if kept.run_id == current.run_id
                        && (kept.workflow != current.workflow || kept.flow != current.flow)
                    {
                        return Err(changed_flow(current.run_id, &node));
                    }
                    let same = kept.status != GraphStatus::Running
                        && kept.run_id == current.run_id
                        && kept.steps >= current.steps
                        && kept.workflow == current.workflow
                        && kept.flow == current.flow;
                    if !same {
                        return Err(bad(
                            "it is not this branch's child run (run id, step or flow differ)"
                                .into(),
                        ));
                    }
                    kept.tighten(&current.limits);
                    assert!(
                        limits_within(&kept.limits, &current.limits),
                        "a tightened kept child is within the branch"
                    );
                }
                _ => return Err(bad(format!("its kind does not fit the work at `{node}`"))),
            }
            out.insert(i, finished);
        }
        Ok(out)
    }

    /// The cost of every entry owed by the step that applies `done`: this
    /// run's own, each kept result's, and each live branch's that no kept
    /// result replaces. A child run counts its own next step the same way,
    /// or as `ahead` has it by branch index.
    fn step_debt(
        &self,
        done: &BTreeMap<Slot, Finished>,
        ahead: &BTreeMap<usize, Vec<u64>>,
    ) -> Vec<u64> {
        let own = self.owed.iter().map(|o| o.usage.cost_usd_micros);
        let mut out: Vec<u64> = own.collect();
        let live = slots(&self.branches).into_iter().zip(&self.branches);
        for (i, (slot, b)) in live.enumerate() {
            match (&b.at, done.get(&slot)) {
                (At::Agent { run, .. }, Some(Finished::Agent { run: kept, .. }))
                    if kept.run_id() == run.run_id() => {}
                (At::Flow { run }, Some(Finished::Flow { run: kept, .. }))
                    if kept.run_id == run.run_id => {}
                (At::Agent { run, .. }, _) => {
                    out.extend(run.owed().into_iter().map(|o| o.1.cost_usd_micros))
                }
                (At::Flow { run }, _) => match ahead.get(&i) {
                    Some(owed) => out.extend(owed),
                    None => {
                        let none = BTreeMap::new();
                        let next = run.next_marks().map_or(&none, |m| &m.done);
                        out.extend(run.step_debt(next, &BTreeMap::new()));
                    }
                },
                _ => {}
            }
        }
        let kept = done
            .iter()
            .filter(|(slot, _)| !self.owed_taken.contains(slot));
        out.extend(kept.flat_map(|(_, f)| f.costs()));
        out
    }

    /// The marks of the step this run takes next.
    fn next_marks(&self) -> Option<&Marks> {
        self.marks.as_ref().filter(|m| m.step == self.steps + 1)
    }

    /// Whether a crash left kept writes for the next step of this run or of
    /// a child run it holds.
    fn was_cut(&self) -> bool {
        let next = self.steps + 1;
        self.next_marks().is_some()
            || self.cut.as_ref().is_some_and(|c| c.0 == next)
            || self.branches.iter().any(|b| match &b.at {
                At::Flow { run } => run.was_cut(),
                _ => false,
            })
    }

    /// Checks the kept results `done` of this step with `check_marks`, then,
    /// with a `store`, the next step of every child run a branch is about to
    /// step that a crash cut, at any depth, so a refusal comes before any
    /// branch starts and pays. Returns this run's kept results by branch
    /// index, or the first refusal, and the debt of the step. A cut child run
    /// is known by its `#child` rows, so a store edited by hand to miss one
    /// lets a neighbour pay once before the refusal.
    fn check_kept<'a>(
        &'a self,
        io: &'a dyn GraphIo,
        store: Option<&'a dyn CheckpointStore>,
        done: BTreeMap<Slot, Finished>,
    ) -> CheckedKept<'a> {
        Box::pin(async move {
            let mut ahead = BTreeMap::new();
            let mut refused = Ok(());
            if let Some(store) = store {
                let workers = self.workers();
                let live = slots(&self.branches).into_iter().zip(&self.branches);
                for (i, (slot, b)) in live.enumerate() {
                    let At::Flow { run: child } = &b.at else {
                        continue;
                    };
                    let steps_it = workers[i]
                        && !done.contains_key(&slot)
                        && matches!(
                            child.status,
                            GraphStatus::Queued | GraphStatus::Checkpointed
                        )
                        && child.steps < u64::from(child.workflow.max_steps);
                    if steps_it && child.was_cut() {
                        let (checked, owed) = child.check_next_step(io, store).await;
                        ahead.insert(i, owed);
                        refused = refused.and(checked);
                    }
                }
            }
            let owed = self.step_debt(&done, &ahead);
            let checked = self.check_marks(done);
            (checked.and_then(|done| refused.map(|()| done)), owed)
        })
    }

    /// Settles a copy of this child run as its next step would, without
    /// trace lines, loads the kept results of the child runs that settle
    /// makes, and checks what the step would apply. A copy that cannot
    /// settle is left for the step to report. Returns the first refusal and
    /// the debt of the step.
    async fn check_next_step(
        &self,
        io: &dyn GraphIo,
        store: &dyn CheckpointStore,
    ) -> (Result<(), GraphError>, Vec<u64>) {
        let mut next = self.clone();
        next.steps += 1;
        let mut had = BTreeSet::new();
        next.child_ids(false, &mut had);
        let base = next.children;
        let marks = next.marks.take().filter(|m| m.step == next.steps);
        let mut done = marks.map(|m| m.done).unwrap_or_default();
        let settle = next.settle(io);
        let settled = match quiet() {
            Some(off) => off.in_scope(settle).await,
            None => settle.await,
        };
        if settled != Ok(false) {
            return (Ok(()), self.step_debt(&done, &BTreeMap::new()));
        }
        let taken = std::mem::take(&mut next.owed_taken);
        let slots_refused = clear_taken_owed(next.run_id, &taken, &mut done);
        let cut = next.cut.take().filter(|c| c.0 == next.steps);
        let rows = cut.map(|c| c.1).unwrap_or_default();
        let loaded = next.load_made(store, &had, base, Some(&rows)).await;
        let (checked, owed) = next.check_kept(io, Some(store), done).await;
        let refused = slots_refused.and(loaded).and(checked.map(drop));
        (refused, owed)
    }

    /// Binds the runs of the settled step to their owner and loads the kept
    /// results of each child run the settle made since child count `base`,
    /// none of them in `had`. Without `kept`, records each in `store` first.
    /// With the recorded rows in `kept`, refuses a child another row names,
    /// as recording it would. Returns a store error at once, and the first
    /// refusal after trying every child, so the debt of the others is known.
    async fn load_made(
        &mut self,
        store: &dyn CheckpointStore,
        had: &BTreeSet<RunId>,
        base: u64,
        kept: Option<&BTreeMap<u32, Value>>,
    ) -> Result<(), GraphError> {
        self.adopt_children(store).await?;
        let (run_id, step, made) = (self.run_id, self.steps, base..self.children);
        let mut first = Ok(());
        for b in &mut self.branches {
            let At::Flow { run: child } = &mut b.at else {
                continue;
            };
            if had.contains(&child.run_id) {
                continue;
            }
            let nth = made
                .clone()
                .find(|n| child_id(run_id, &b.node, *n) == child.run_id)
                .expect("a child the settle made has an id from its count");
            let offset = u32::try_from(nth - base)
                .ok()
                .and_then(|o| CHILD_BRANCH.checked_add(o))
                .filter(|branch| *branch < UNSAVED_BRANCH);
            let branch = offset.ok_or_else(|| {
                GraphError::Checkpoint(format!("step {step} made too many child runs"))
            })?;
            let value = serde_json::to_value(MadeChild {
                node: b.node.clone(),
                nth,
            })
            .expect("a child write serializes");
            let recorded = match kept {
                Some(rows) if rows.get(&branch).is_some_and(|row| *row != value) => {
                    Err(other_child(child.run_id, &b.node))
                }
                Some(_) => Ok(()),
                None => store
                    .save_branch(run_id, step, BranchWrite::new(branch, CHILD_NODE, value))
                    .await
                    .map(drop)
                    .map_err(|e| match e {
                        CoreError::Conflict { expected, actual } if expected == actual => {
                            other_child(child.run_id, &b.node)
                        }
                        e => GraphError::Store(e),
                    }),
            };
            let loaded = match recorded {
                Ok(()) => mark_child(child, &b.node, store, true).await,
                Err(e) => Err(e),
            };
            note(&mut first, loaded)?;
        }
        first
    }

    async fn apply(&mut self, io: &dyn GraphIo, mut results: Vec<Work>) -> GraphOutcome {
        let mut retry: Option<(String, Option<u64>)> = None;
        let mut child_retry: Option<(i64, String)> = None;
        let mut reduced: Vec<Reduced> = Vec::new();
        for (index, w) in results.iter_mut().enumerate() {
            if let Work::Tool(result, spent) = w {
                self.usage += *spent;
                if let Err(failure) = result
                    && let Some(args) = failure.args.take()
                {
                    self.pin(index, args);
                }
            }
        }
        self.clear_interrupted_step();
        for (i, w) in failures_last(results, &self.branches) {
            let node = self.node(&self.branches[i].node).clone();
            match w {
                Work::Idle
                | Work::Agent(StepOutcome::Continue | StepOutcome::Paused(_))
                | Work::Flow(GraphOutcome::Continue | GraphOutcome::Waiting(_)) => {}
                Work::Flow(GraphOutcome::RetryAt { at_ms, error }) => {
                    let error = format!("node `{}`: subflow: {error}", node.id);
                    if child_retry.as_ref().is_none_or(|(at, _)| at_ms < *at) {
                        child_retry = Some((at_ms, error));
                    }
                }
                Work::Flow(GraphOutcome::Failed(e)) => {
                    match &self.branches[i].at {
                        At::Flow { run } if run.host_failed() => self.failure = Some(Failure::Host),
                        At::Flow { run } if run.retryable() => self.failure = Some(Failure::Child),
                        _ => {}
                    }
                    return self.fail_after(reduced, format!("node `{}`: subflow: {e}", node.id));
                }
                Work::Flow(GraphOutcome::Done(child)) => {
                    let At::Flow { run } = &self.branches[i].at else {
                        unreachable!("flow work comes from flow branches");
                    };
                    self.usage += run.usage();
                    let Some(FlowKind::Flow { returns, .. }) = self.flow_kind(&node.id) else {
                        unreachable!("flow branches sit at flow nodes");
                    };
                    let value = child.get(returns).cloned().unwrap_or(Value::Null);
                    self.leave(i);
                    if let Err(e) = self.write(&node, i, value, &mut reduced) {
                        return GraphOutcome::Failed(e);
                    }
                }
                Work::Agent(StepOutcome::Retry {
                    error,
                    retry_after_ms,
                }) => {
                    retry.get_or_insert((error, retry_after_ms));
                }
                Work::Agent(StepOutcome::Failed(e)) => {
                    let At::Agent { run, .. } = &self.branches[i].at else {
                        unreachable!("agent work comes from agent branches");
                    };
                    if run.host_failed() {
                        self.failure = Some(Failure::Host);
                    }
                    return self.fail_after(reduced, format!("node `{}`: {e}", node.id));
                }
                Work::Tool(Err(f), _) => {
                    if f.transient {
                        self.failure = Some(Failure::Tool);
                    }
                    return self.fail_after(reduced, format!("node `{}`: {}", node.id, f.message));
                }
                Work::Agent(StepOutcome::Done(output)) => {
                    let At::Agent { run, .. } = &self.branches[i].at else {
                        unreachable!("agent work comes from agent branches");
                    };
                    self.usage += run.usage();
                    self.leave(i);
                    let target = match self.goto(&node.id) {
                        None => None,
                        Some(targets) => match goto_choice(&output, targets) {
                            Ok(t) => Some(t),
                            Err(e) => {
                                return self
                                    .fail_after(reduced, format!("node `{}`: {e}", node.id));
                            }
                        },
                    };
                    if let Err(e) = self.write_sets(&node, i, &output, &mut reduced) {
                        return GraphOutcome::Failed(e);
                    }
                    if let Err(e) = self.write(&node, i, output, &mut reduced) {
                        return GraphOutcome::Failed(e);
                    }
                    if let Some(t) = target {
                        if let Err(e) = self.count_goto(&t) {
                            return self.fail_after(reduced, format!("node `{}`: {e}", node.id));
                        }
                        graph_edge(&node.id, &t, None);
                        self.branches[i] = Branch::enter(&t);
                    }
                }
                Work::Tool(Ok(output), _) => {
                    self.branches[i].at = At::Left;
                    self.branches[i].call = None;
                    if let Err(e) = self.write(&node, i, output, &mut reduced) {
                        return GraphOutcome::Failed(e);
                    }
                }
            }
        }
        if let Err(e) = self.reduce(reduced) {
            return GraphOutcome::Failed(e);
        }
        match self.settle(io).await {
            Err(e) => return GraphOutcome::Failed(e),
            Ok(true) => return GraphOutcome::Done(self.state.clone()),
            Ok(false) => {}
        }
        if let Some((error, after)) = retry {
            self.retries += 1;
            if self.retries > self.workflow.max_retries {
                self.failure = Some(Failure::Transient);
                return GraphOutcome::Failed(format!(
                    "error after {} retries: {error}",
                    self.workflow.max_retries
                ));
            }
            let backoff = BASE_RETRY_DELAY_MS.saturating_mul(1 << (self.retries - 1).min(20));
            let delay = after.unwrap_or(backoff.min(MAX_RETRY_DELAY_MS));
            let at_ms = io.agent().clock().now_ms() + i64::try_from(delay).unwrap_or(i64::MAX / 2);
            return GraphOutcome::RetryAt { at_ms, error };
        }
        if let Some((at_ms, error)) = child_retry {
            return GraphOutcome::RetryAt { at_ms, error };
        }
        self.retries = 0;
        self.wait_or_continue()
    }

    fn fail_after(&mut self, reduced: Vec<Reduced>, error: String) -> GraphOutcome {
        match self.reduce(reduced) {
            Ok(()) => GraphOutcome::Failed(error),
            Err(e) => {
                self.failure = None;
                GraphOutcome::Failed(e)
            }
        }
    }

    fn wait_or_continue(&self) -> GraphOutcome {
        if self.workers().into_iter().any(|w| w) {
            return GraphOutcome::Continue;
        }
        if let Some(b) = self
            .branches
            .iter()
            .find(|b| matches!(b.at, At::Human { .. }))
        {
            let NodeKind::Human { ask, .. } = &self.node(&b.node).kind else {
                unreachable!("human branches sit at human nodes");
            };
            let node = b.node.clone();
            return GraphOutcome::Waiting(match ask {
                Ask::Approval => PauseReason::Approval { node },
                Ask::Question => PauseReason::Question { node },
            });
        }
        let child = self.branches.iter().find_map(|b| match &b.at {
            At::Flow { run } => match &run.status {
                GraphStatus::WaitingHuman { reason } | GraphStatus::WaitingBudget { reason } => {
                    Some(reason)
                }
                _ => None,
            },
            _ => None,
        });
        let reason = child
            .or_else(|| self.branches.iter().find_map(Branch::budget_paused))
            .expect("a run that cannot work waits for a human, a budget or a waiting subflow");
        GraphOutcome::Waiting(reason.clone())
    }

    fn has_work(&self, b: &Branch) -> bool {
        match &b.at {
            At::Agent { run, .. } => run.owes() || b.budget_paused().is_none(),
            At::Enter => self.at_tool(b),
            At::Flow { run } => matches!(
                run.status,
                GraphStatus::Queued | GraphStatus::Checkpointed | GraphStatus::Done
            ),
            At::Human { .. } | At::Answered | At::Joined | At::Left => false,
        }
    }

    fn workers(&self) -> Vec<bool> {
        let window = self.openings();
        self.branches
            .iter()
            .zip(window)
            .map(|(b, open)| open && self.has_work(b))
            .collect()
    }

    fn flow_kind(&self, id: &str) -> Option<&FlowKind> {
        self.flow.as_ref()?.kind(id)
    }

    /// Counts a goto move to node `target`; a move to an end node is not
    /// one. Fails once the moves pass the flow's `max_gotos`, such as a
    /// handoff's `max_handoffs`. Output: nothing, or the cap reached.
    fn count_goto(&mut self, target: &str) -> Result<(), String> {
        let ends = matches!(
            self.workflow.node(target).map(|n| &n.kind),
            Some(NodeKind::End)
        );
        if ends {
            return Ok(());
        }
        self.gotos = self.gotos.saturating_add(1);
        match self.flow.as_ref().and_then(|f| f.max_gotos()) {
            Some(max) if self.gotos > max => Err(format!("max_gotos {max} reached")),
            _ => Ok(()),
        }
    }

    fn goto(&self, id: &str) -> Option<&[String]> {
        match self.flow_kind(id) {
            Some(FlowKind::Agent { goto, .. }) if !goto.is_empty() => Some(goto),
            _ => None,
        }
    }

    fn switch_to(&self, id: &str, on: &str) -> Result<String, String> {
        let view = self.view();
        let label = match view.get(on) {
            Some(Value::String(v)) => v.clone(),
            Some(Value::Bool(v)) => v.to_string(),
            Some(Value::Null) | None => return Err(format!("reads `{on}`, which is not set")),
            Some(other) => {
                return Err(format!(
                    "`{on}` is not a string, enum or bool: {}",
                    crate::flow::shape(other)
                ));
            }
        };
        self.workflow
            .next(id)
            .into_iter()
            .find(|e| e.when.as_deref() == Some(label.as_str()))
            .map(|e| e.to.clone())
            .ok_or_else(|| format!("no edge for value `{label}` of `{on}`"))
    }

    fn deferred(&self, id: &str) -> bool {
        match self.flow_kind(id) {
            Some(
                FlowKind::Agent { defer, .. }
                | FlowKind::Tool { defer, .. }
                | FlowKind::Flow { defer, .. },
            ) => *defer,
            _ => false,
        }
    }

    fn is_any(&self, id: &str) -> bool {
        matches!(
            self.flow_kind(id),
            Some(FlowKind::Join {
                mode: JoinMode::Any
            })
        )
    }

    fn openings(&self) -> Vec<bool> {
        let window = self.windows();
        if !self.branches.iter().any(|b| self.deferred(&b.node)) {
            return window;
        }
        let others_parked = self
            .branches
            .iter()
            .all(|b| self.deferred(&b.node) || b.at == At::Joined);
        self.branches
            .iter()
            .zip(window)
            .map(|(b, open)| open && (others_parked || !self.deferred(&b.node)))
            .collect()
    }

    fn fork_outs(&self, id: &str) -> Option<Vec<String>> {
        let outs = self.workflow.next(id);
        (outs.len() >= 2 && outs.iter().all(|e| e.when.is_none()))
            .then(|| outs.iter().map(|e| e.to.clone()).collect())
    }

    fn join_of(&self, fork: &str, depth: usize) -> String {
        assert!(
            depth <= self.workflow.nodes.len(),
            "fan-outs nest at most once per node"
        );
        let outs = self.fork_outs(fork).expect("join_of walks from a fork");
        let mut cur = outs[0].clone();
        for _ in 0..=self.workflow.nodes.len() {
            if matches!(self.node(&cur).kind, NodeKind::Join) {
                return cur;
            }
            let from = if self.fork_outs(&cur).is_some() {
                self.join_of(&cur, depth + 1)
            } else {
                cur.clone()
            };
            let next = self.workflow.next(&from);
            assert_eq!(next.len(), 1, "a fan-out branch leads on by one edge");
            cur = next[0].to.clone();
        }
        unreachable!("a validated fan-out branch ends at its join");
    }

    fn region(&self, fork: &str, join: &str, out: &mut BTreeSet<String>, depth: usize) {
        assert!(
            depth <= self.workflow.nodes.len(),
            "fan-outs nest at most once per node"
        );
        for first in self.fork_outs(fork).expect("region walks from a fork") {
            let mut cur = first;
            for _ in 0..=self.workflow.nodes.len() {
                if cur == join {
                    break;
                }
                out.insert(cur.clone());
                if let Some(FlowKind::Map { body, .. }) = self.flow_kind(&cur) {
                    out.insert(body.clone());
                }
                let from = if self.fork_outs(&cur).is_some() {
                    let inner = self.join_of(&cur, depth + 1);
                    self.region(&cur, &inner, out, depth + 1);
                    out.insert(inner.clone());
                    inner
                } else {
                    cur.clone()
                };
                let next = self.workflow.next(&from);
                assert_eq!(next.len(), 1, "a fan-out branch leads on by one edge");
                cur = next[0].to.clone();
            }
            assert_eq!(cur, join, "every branch of the fan-out ends at its join");
        }
    }

    fn any_region(&self, join: &str) -> BTreeSet<String> {
        let fork = self
            .workflow
            .nodes
            .iter()
            .map(|n| n.id.clone())
            .find(|id| self.fork_outs(id).is_some() && self.join_of(id, 0) == join)
            .expect("every join closes one fan-out");
        let mut region = BTreeSet::new();
        self.region(&fork, join, &mut region, 0);
        region.insert(join.to_string());
        region
    }

    fn lost_to_any(&self, node: &str) -> bool {
        self.branches
            .iter()
            .filter(|b| b.at == At::Joined && self.is_any(&b.node))
            .any(|b| self.any_region(&b.node).contains(node))
    }

    fn close_any(&mut self) -> bool {
        let Some(join) = self
            .branches
            .iter()
            .find(|b| b.at == At::Joined && self.is_any(&b.node))
            .map(|b| b.node.clone())
        else {
            return false;
        };
        let region = self.any_region(&join);
        let before = self.usage();
        let mut first = None;
        let mut kept = Vec::with_capacity(self.branches.len());
        for mut b in std::mem::take(&mut self.branches) {
            if !region.contains(&b.node) {
                kept.push(b);
                continue;
            }
            first.get_or_insert(kept.len());
            match &b.at {
                At::Agent { run, .. } => self.usage += run.usage(),
                At::Flow { run } => self.usage += run.usage(),
                _ => {}
            }
            let debt = take_branch_owed(&mut b.at, &mut self.owed_guards, &mut self.rooms.0);
            self.owed.extend(debt);
        }
        let at = first.expect("the join has a parked branch");
        kept.insert(
            at,
            Branch {
                node: join,
                at: At::Left,
                call: None,
                item: None,
            },
        );
        self.branches = kept;
        check_kept_usage(&before, &self.usage());
        true
    }

    fn windows(&self) -> Vec<bool> {
        windows(&self.branches, |map| match self.flow_kind(map) {
            Some(FlowKind::Map { concurrency, .. }) => *concurrency as usize,
            _ => unreachable!("item branches belong to map nodes"),
        })
    }

    fn expand_map(&mut self, i: usize) -> Result<(), String> {
        let id = self.branches[i].node.clone();
        let Some(FlowKind::Map {
            over,
            item,
            body,
            max_items,
            ..
        }) = self.flow_kind(&id).cloned()
        else {
            unreachable!("only map nodes expand");
        };
        let fail = |m: String| format!("node `{id}`: {m}");
        let list = match self.step_inputs().get(&over) {
            Some(Value::Array(list)) => list.clone(),
            Some(Value::Null) | None => {
                return Err(fail(format!("reads `{over}`, which is not set")));
            }
            Some(other) => {
                return Err(fail(format!(
                    "`{over}` is {}, not a list",
                    crate::flow::shape(other)
                )));
            }
        };
        if list.len() > max_items as usize {
            return Err(fail(format!(
                "{} items in `{over}` are over the cap of {max_items}",
                list.len()
            )));
        }
        if list.is_empty() {
            let node = self.node(&id).clone();
            self.write_map(&node, Vec::new())?;
            self.branches[i].at = At::Left;
            return Ok(());
        }
        for (index, value) in list.iter().enumerate() {
            let errs = self.workflow.check_value(&item, value);
            if !errs.is_empty() {
                return Err(fail(format!(
                    "item {index} does not match `{item}`: {}",
                    errs.join("; ")
                )));
            }
        }
        let items: Vec<Branch> = list
            .into_iter()
            .enumerate()
            .map(|(index, value)| Branch {
                node: body.clone(),
                at: At::Enter,
                call: None,
                item: Some(Box::new(Item {
                    map: id.clone(),
                    index,
                    key: item.clone(),
                    value,
                    result: None,
                })),
            })
            .collect();
        self.branches.splice(i..=i, items);
        Ok(())
    }

    fn write_state(&mut self, key: String, value: Value) {
        self.stopped_inputs.remove(&key);
        self.state.insert(key, value);
    }

    fn write_map(&mut self, node: &Node, results: Vec<(usize, Value)>) -> Result<(), String> {
        let key = node.writes.clone().expect("map nodes write");
        let value = match self.reducer(&key) {
            Some(_) if results.is_empty() => return Ok(()),
            Some(reducer) => {
                let fail = |m: String| format!("node `{}`: reducing `{key}`: {m}", node.id);
                let value = reducer
                    .reduce(self.state.get(&key), &results)
                    .map_err(fail)?;
                let writes: Vec<(&str, &Value)> =
                    results.iter().map(|(_, v)| (node.id.as_str(), v)).collect();
                self.note_merge(&key, &writes).map_err(fail)?;
                value
            }
            None => Value::Array(results.into_iter().map(|(_, v)| v).collect()),
        };
        let errs = self.workflow.check_value(&key, &value);
        if !errs.is_empty() {
            return Err(format!(
                "node `{}`: result does not match `{key}`: {}",
                node.id,
                errs.join("; ")
            ));
        }
        self.write_state(key, value);
        Ok(())
    }

    fn collect_maps(&mut self) -> Result<bool, String> {
        let Some((map, first)) = ready_map(&self.branches) else {
            return Ok(false);
        };
        let mut results: Vec<(usize, Value)> = self
            .branches
            .iter()
            .filter_map(|b| b.item.as_ref().filter(|it| it.map == map))
            .map(|it| {
                (
                    it.index,
                    it.result.clone().expect("a finished item holds its result"),
                )
            })
            .collect();
        results.sort_by_key(|(index, _)| *index);
        assert!(
            results
                .iter()
                .enumerate()
                .all(|(n, (index, _))| n == *index),
            "a map collects every item exactly once"
        );
        let node = self.node(&map).clone();
        self.write_map(&node, results)?;
        self.branches.retain(|b| !b.of_map(&map));
        let at = first.min(self.branches.len());
        self.branches.insert(
            at,
            Branch {
                node: map,
                at: At::Left,
                call: None,
                item: None,
            },
        );
        Ok(true)
    }

    /// Lowers the persona caps of every agent branch in flight to its
    /// persona's current budget, once per loaded run, and tightens the
    /// branch with them, so a budget lowered while the run was saved binds
    /// a branch that started before. Output: the persona load failure.
    async fn read_persona_caps(&mut self, io: &dyn GraphIo) -> Result<(), String> {
        if self.caps_read {
            return Ok(());
        }
        let agents: Vec<(usize, String)> = self
            .branches
            .iter()
            .enumerate()
            .filter(|(_, b)| matches!(b.at, At::Agent { .. }))
            .map(|(i, b)| match &self.node(&b.node).kind {
                NodeKind::Agent { persona, .. } => (i, persona.clone()),
                _ => unreachable!("agent branches sit at agent nodes"),
            })
            .collect();
        let lower = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };
        for (i, name) in agents {
            let node = self.branches[i].node.clone();
            let p = io
                .persona(&name)
                .await
                .map_err(|e| format!("node `{node}`: {e}"))?;
            let spent = self.usage().cost_usd_micros;
            let base = self.limits.clone();
            let At::Agent {
                run,
                call_cap,
                run_cap,
                ..
            } = &mut self.branches[i].at
            else {
                unreachable!("collected as an agent branch");
            };
            *call_cap = lower(*call_cap, p.budget.call_usd_micros);
            *run_cap = lower(*run_cap, p.budget.run_usd_micros);
            let own = run.usage().cost_usd_micros;
            run.tighten(&node_limits(
                &base,
                spent.saturating_sub(own),
                *call_cap,
                *run_cap,
            ));
            assert!(
                run_cap.is_none_or(|cap| run.limits().run.is_some_and(|r| r <= cap)),
                "a branch never runs past its persona's run cap"
            );
        }
        self.caps_read = true;
        Ok(())
    }

    async fn prepare_registries(&mut self, io: &dyn GraphIo) -> Result<(), String> {
        let missing: Vec<String> = self
            .branches
            .iter()
            .filter(|b| matches!(b.at, At::Agent { .. }))
            .map(|b| b.node.clone())
            .filter(|id| !self.registries.0.contains_key(id))
            .filter(|id| !node_delegates(self.flow.as_deref(), id).is_empty())
            .collect();
        for id in missing {
            let NodeKind::Agent { persona, .. } = &self.node(&id).kind else {
                unreachable!("agent branches sit at agent nodes");
            };
            let fail = |m: String| format!("node `{id}`: {m}");
            let p = io.persona(persona).await.map_err(|e| fail(e.to_string()))?;
            let delegates = node_delegates(self.flow.as_deref(), &id).to_vec();
            let (reg, _) = node_registry(io, &delegates, &p.tools, &self.limits)
                .await
                .map_err(fail)?;
            self.registries.0.insert(id, Arc::new(reg));
        }
        Ok(())
    }

    /// The number of branches that work this step, at least 1.
    fn working(workers: &[bool]) -> u64 {
        u64::try_from(workers.iter().filter(|w| **w).count().max(1))
            .expect("a step has far fewer than 2^64 branches")
    }

    /// The cap of each tool node entered this step: an even part of the
    /// run's room among the `workers`, at most an even part of the
    /// `period` room. Output: the cap, `None` when nothing caps it.
    fn tool_cap(&self, workers: &[bool], period: Option<u64>) -> Option<u64> {
        let working = Self::working(workers);
        let tool_cap = [
            self.tool_run_cap(workers),
            period.map(|room| room / working),
        ]
        .into_iter()
        .flatten()
        .min();
        assert!(!self.even() || tool_cap.is_some_and(|c| c <= self.free(false)));
        tool_cap
    }

    /// The run part of `tool_cap`: an even part of the run's room among
    /// the `workers`, without the period room. A member run a tool starts
    /// takes it as its run cap. Output: the part, `None` with no run cap.
    fn tool_run_cap(&self, workers: &[bool]) -> Option<u64> {
        let working = Self::working(workers);
        self.limits.run.map(|max| {
            let left = match self.even() {
                true => self.free(false),
                false => max.saturating_sub(self.usage().cost_usd_micros),
            };
            left / working
        })
    }

    /// The run's remaining room, before any split among branches.
    /// Output: the room, `None` with no run cap.
    fn run_left(&self) -> Option<u64> {
        self.limits
            .run
            .map(|max| max.saturating_sub(self.usage().cost_usd_micros))
    }

    /// Holds the tool cap under the period caps once per tool branch that
    /// enters this step with a tool that `needs_held_room`, so another run
    /// of the same user cannot spend that room while the tools run. Such a
    /// branch is refused with the `run` pause when the run cap is spent. Output:
    /// the holds by branch, or the budget pause when another run took the
    /// room, with every hold taken released.
    async fn hold_tools(
        &self,
        io: &dyn GraphIo,
        done: &BTreeMap<usize, Finished>,
        period: Option<u64>,
    ) -> Result<Result<Vec<Option<PeriodHold>>, PauseReason>, CoreError> {
        let workers = self.workers();
        let tool_cap = self.tool_cap(&workers, period).unwrap_or(0);
        let starved = period.is_some_and(|room| room / Self::working(&workers) == 0);
        let run_spent = self.run_left() == Some(0);
        let ledger = io.agent().ledger();
        let mut holds: Vec<Option<PeriodHold>> = Vec::with_capacity(self.branches.len());
        for (i, (b, works)) in self.branches.iter().zip(&workers).enumerate() {
            let node = self
                .workflow
                .node(&b.node)
                .expect("branches sit at workflow nodes");
            let held = *works
                && !done.contains_key(&i)
                && matches!(b.at, At::Enter)
                && matches!(&node.kind, NodeKind::Tool { tool }
                    if io.agent().tools().get(tool).is_some_and(|t| t.needs_held_room()));
            let taken = match held {
                true if run_spent => Ok(Some(Err(troupekit_agent::budget::spent_run()))),
                true if starved || tool_cap > 0 => {
                    let amount = if starved { 0 } else { tool_cap };
                    troupekit_agent::budget::hold_room(&self.limits, amount, ledger).await
                }
                true => Ok(None),
                false => Ok(None),
            };
            let failed = match taken {
                Ok(None) => {
                    holds.push(None);
                    continue;
                }
                Ok(Some(Ok(hold))) => {
                    holds.push(Some(hold));
                    continue;
                }
                Ok(Some(Err(layer))) => Ok(Err(PauseReason::Budget {
                    limit: layer.into(),
                })),
                Err(e) => Err(e),
            };
            for hold in holds.into_iter().flatten() {
                release_hold(ledger, hold).await;
            }
            return failed;
        }
        assert_eq!(holds.len(), self.branches.len(), "one entry per branch");
        Ok(Ok(holds))
    }

    async fn mark_unsaved(
        &self,
        store: &dyn CheckpointStore,
        workers: &[bool],
        live: &[Slot],
        done: &BTreeMap<usize, Finished>,
    ) -> Result<(), GraphError> {
        let mut unsaved = Vec::new();
        for (i, b) in self.branches.iter().enumerate() {
            if !workers[i] || done.contains_key(&i) || !self.at_tool(b) {
                continue;
            }
            let item = b.item.as_ref().map(|it| &it.key);
            if matches!(CallArgs::of(b.call.as_ref()), CallArgs::Read)
                && self
                    .node(&b.node)
                    .reads
                    .iter()
                    .any(|k| Some(k) != item && self.scratch.get(k).is_some_and(|v| !v.is_null()))
            {
                unsaved.push(&live[i]);
            }
        }
        if unsaved.is_empty() {
            return Ok(());
        }
        let value = serde_json::to_value(&unsaved).expect("tool slots serialize");
        let row = BranchWrite::new(UNSAVED_BRANCH, UNSAVED_NODE, value);
        if !store.save_branch(self.run_id, self.steps, row).await? {
            return Err(GraphError::Checkpoint(
                "a tool reading an untracked value needs durable branch writes".into(),
            ));
        }
        Ok(())
    }

    async fn run_branches(
        &mut self,
        io: &dyn GraphIo,
        em: &Emitter<'_>,
        store: Option<&dyn CheckpointStore>,
        mut done: BTreeMap<usize, Finished>,
        period: Option<u64>,
        holds: Vec<Option<PeriodHold>>,
    ) -> (Vec<Work>, Option<GraphError>) {
        let workers = self.workers();
        assert_eq!(holds.len(), workers.len(), "one hold entry per branch");
        let tool_cap = self.tool_cap(&workers, period);
        let run_cap = self.tool_run_cap(&workers);
        let live = slots(&self.branches);
        if let Some(store) = store
            && !self.scratch.is_empty()
            && let Err(e) = self.mark_unsaved(store, &workers, &live, &done).await
        {
            for hold in holds.into_iter().flatten() {
                release_hold(io.agent().ledger(), hold).await;
            }
            return (Vec::new(), Some(e));
        }
        self.worked |= workers.iter().any(|w| *w);
        let tool_step = self.stopped_step.unwrap_or(self.steps);
        let lost_calls = &self.lost_calls;
        let ledger = LedgerId::of(io.agent().ledger());
        let ledger_keys = troupekit_agent::budget::period_keys(&self.limits);
        let ledger_keys = &ledger_keys;
        let periods = (self.limits.scope.clone(), self.limits.user.clone());
        let periods = &periods;
        let (wf, run_id, step) = (&self.workflow, self.run_id, self.steps);
        let state = StepInputs {
            state: &self.state,
            before: &self.stopped_inputs,
            scratch: Some(&self.scratch),
        };
        let regs = &self.registries.0;
        let stop = &self.stop.0;
        let untracked: &[String] = self.flow.as_ref().map_or(&[], |f| f.untracked());
        let print = (store.is_some() && self.steps == 1).then(|| self.flow_print());
        let print = print.as_ref();
        let flow = self.flow.as_deref();
        let keep = store.is_some();
        let owed = std::sync::Mutex::new(Vec::new());
        let owed = &owed;
        let rooms = std::sync::Mutex::new(Vec::new());
        let rooms = &rooms;
        let futures = self
            .branches
            .iter_mut()
            .zip(workers)
            .zip(holds)
            .enumerate()
            .map(|(i, ((b, works), mut hold))| {
                let kept = done.remove(&i);
                let slot = live[i].clone();
                async move {
                    if let Some(finished) = kept {
                        return (apply_finished(b, finished, owed), None);
                    }
                    if !works {
                        return (Work::Idle, None);
                    }
                    let node = wf.node(&b.node).expect("branches sit at workflow nodes");
                    let (work, finished) = match (&mut b.at, &node.kind) {
                        (At::Flow { run }, _) => {
                            run.set_stop(stop.clone());
                            let out = match store {
                                Some(store) => match Box::pin(run.step_with(io, Some(store))).await
                                {
                                    Ok(out) => out,
                                    Err(e) => return (Work::Idle, Some(e)),
                                },
                                None => Box::pin(run.step(io)).await,
                            };
                            let finished =
                                FlowDone::of(&out)
                                    .filter(|_| keep)
                                    .map(|outcome| Finished::Flow {
                                        run: run.clone(),
                                        outcome,
                                    });
                            (Work::Flow(out), finished)
                        }
                        (At::Agent { run, .. }, NodeKind::Agent { persona, .. }) => {
                            run.set_stop(stop.clone());
                            let nio = NodeIo::new(em, &node.id, persona)
                                .with_tools(regs.get(&node.id).map(|r| r.as_ref()));
                            let span = graph_step_span(&node.id, "agent", step);
                            let outcome = step_agent(run, &nio, span).await;
                            let finished =
                                AgentDone::of(&outcome).filter(|_| keep).map(|outcome| {
                                    Finished::Agent {
                                        run: run.clone(),
                                        outcome,
                                    }
                                });
                            (Work::Agent(outcome), finished)
                        }
                        (At::Enter, NodeKind::Tool { tool }) => {
                            let (at, index) = b
                                .call
                                .as_ref()
                                .map_or((tool_step, i), |c| (c.step, c.index));
                            let ctx = ToolContext::for_call(run_id, at, index)
                                .with_max_usd_micros(tool_cap)
                                .with_max_run_usd_micros(run_cap)
                                .with_ledger(ledger, ledger_keys.clone())
                                .with_periods(periods.0.clone(), periods.1.clone())
                                .with_stop(stop.clone());
                            let span = graph_step_span(&node.id, "tool", step);
                            let target = ToolNode {
                                node,
                                tool,
                                item: b.item.as_deref(),
                                args: if lost_calls.contains(&slot) {
                                    CallArgs::Lost
                                } else {
                                    CallArgs::of(b.call.as_ref())
                                },
                            };
                            let held = hold.take();
                            let call = call_tool(
                                io,
                                em,
                                wf,
                                target,
                                state,
                                ctx,
                                held.as_ref().and_then(PeriodHold::stored),
                            );
                            let (result, spent, refused, room) = step_tool(span, call).await;
                            match held {
                                Some(held) if refused.is_empty() => {
                                    release_hold(io.agent().ledger(), held).await
                                }
                                Some(held) => rooms
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .push(HeldRoom(Arc::new(held))),
                                None => {}
                            }
                            owed.lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .extend(refused.iter().cloned());
                            rooms.lock().unwrap_or_else(|p| p.into_inner()).extend(room);
                            let finished = result.as_ref().ok().filter(|_| keep).map(|output| {
                                Finished::Tool {
                                    output: output.clone(),
                                    usage: spent,
                                    owed: refused,
                                }
                            });
                            (Work::Tool(result, spent), finished)
                        }
                        _ => unreachable!("only agent and tool branches work"),
                    };
                    assert!(hold.is_none(), "only an entered tool node takes a hold");
                    let secret = node.writes.as_ref().is_some_and(|w| untracked.contains(w))
                        || node_sets(flow, &node.id)
                            .values()
                            .any(|k| untracked.contains(k));
                    let (Some(store), Some(finished), false) = (store, finished, secret) else {
                        return (work, None);
                    };
                    let branch = u32::try_from(i).expect("a step has far fewer than 2^32 branches");
                    let write = KeptWrite::Slotted {
                        item: slot.item,
                        nth: slot.nth,
                        finished,
                        flow: print.cloned(),
                    };
                    let value = serde_json::to_value(&write).expect("a finished unit serializes");
                    let saved = store
                        .save_branch(run_id, step, BranchWrite::new(branch, &node.id, value))
                        .await;
                    (work, saved.err().map(GraphError::Store))
                }
            });
        let results = join_all(futures).await;
        self.owed
            .extend(owed.lock().unwrap_or_else(|p| p.into_inner()).drain(..));
        self.rooms
            .0
            .extend(rooms.lock().unwrap_or_else(|p| p.into_inner()).drain(..));
        let mut works = Vec::with_capacity(results.len());
        let mut failed = None;
        for (work, error) in results {
            works.push(work);
            failed = failed.or(error);
        }
        assert!(
            done.is_empty(),
            "every kept write belongs to a branch of the step"
        );
        (works, failed)
    }

    fn write(
        &mut self,
        node: &Node,
        branch: usize,
        value: Value,
        reduced: &mut Vec<Reduced>,
    ) -> Result<(), String> {
        let Some(key) = &node.writes else {
            return Ok(());
        };
        self.write_key(node, key, branch, value, reduced)
    }

    fn write_sets(
        &mut self,
        node: &Node,
        branch: usize,
        output: &Value,
        reduced: &mut Vec<Reduced>,
    ) -> Result<(), String> {
        let sets = node_sets(self.flow.as_deref(), &node.id);
        assert!(
            sets.is_empty() || self.branches[branch].item.is_none(),
            "map bodies never set state keys, checked at parse"
        );
        for (field, key) in sets {
            let value = output.get(&field).cloned().unwrap_or(Value::Null);
            self.write_key(node, &key, branch, value, reduced)?;
        }
        Ok(())
    }

    fn write_key(
        &mut self,
        node: &Node,
        key: &str,
        branch: usize,
        value: Value,
        reduced: &mut Vec<Reduced>,
    ) -> Result<(), String> {
        if self.branches[branch].item.is_some() {
            let errs = self.workflow.check_value(key, &value);
            if !errs.is_empty() {
                return Err(self.mismatch(&node.id, key, &errs));
            }
            let item = self.branches[branch].item.as_mut().expect("checked above");
            item.result = Some(value);
            return Ok(());
        }
        if self.reducer(key).is_some() {
            reduced.push(Reduced {
                key: key.to_string(),
                branch,
                node: node.id.clone(),
                value,
            });
            return Ok(());
        }
        let errs = self.workflow.check_value(key, &value);
        if !errs.is_empty() {
            return Err(self.mismatch(&node.id, key, &errs));
        }
        if self.untracked(key) {
            self.scratch.insert(key.to_string(), value);
        } else {
            self.write_state(key.to_string(), value);
        }
        Ok(())
    }

    /// Describes an output of node `id` that does not fit `key`. Schema
    /// errors quote the value, so for an untracked key the text names only
    /// the key: the failure reason is checkpointed. Returns the text.
    fn mismatch(&self, id: &str, key: &str, errs: &[String]) -> String {
        if self.untracked(key) {
            return format!(
                "node `{id}`: output for untracked key `{key}` does not match its schema"
            );
        }
        format!(
            "node `{id}`: output does not match `{key}`: {}",
            errs.join("; ")
        )
    }

    /// Replaces every untracked value held in memory with `[untracked]` in
    /// `text`, as a string and as JSON, so a tool or condition error that
    /// echoes one never reaches a checkpoint. Returns the scrubbed text.
    fn scrub(&self, text: &str) -> String {
        let mut out = text.to_string();
        let held = self
            .branches
            .iter()
            .filter_map(|b| b.call.as_ref()?.held.0.as_ref())
            .flat_map(|args| args.iter().filter(|(k, _)| self.untracked(k)))
            .map(|(_, v)| v);
        for v in self.scratch.values().chain(held).filter(|v| !v.is_null()) {
            let json = v.to_string();
            for form in [v.as_str(), Some(json.as_str())].into_iter().flatten() {
                if !form.is_empty() {
                    out = out.replace(form, "[untracked]");
                }
            }
        }
        out
    }

    fn untracked(&self, key: &str) -> bool {
        self.flow
            .as_ref()
            .is_some_and(|f| f.untracked().iter().any(|k| k == key))
    }

    /// Keep answered branches in their slots until replay finishes so
    /// their successors cannot shift an interrupted tool's call index or
    /// read inputs saved for that earlier step.
    fn clear_interrupted_step(&mut self) {
        if self.stopped_step.take().is_some() {
            for branch in &mut self.branches {
                if branch.at == At::Answered {
                    branch.at = At::Left;
                }
            }
        }
        self.stopped_inputs.clear();
        self.lost_calls.clear();
    }

    fn node_inputs(&self, node: &Node, item: Option<&Item>) -> Result<Map<String, Value>, String> {
        reads(&self.workflow, self.step_inputs(), &node.reads, item)
    }

    fn step_inputs(&self) -> StepInputs<'_> {
        StepInputs {
            state: &self.state,
            before: &self.stopped_inputs,
            scratch: None,
        }
    }

    fn view(&self) -> std::borrow::Cow<'_, Map<String, Value>> {
        let mut inputs = std::borrow::Cow::Borrowed(&self.state);
        for (key, before) in &self.stopped_inputs {
            match before {
                PreviousInput::Missing => {
                    inputs.to_mut().remove(key);
                }
                PreviousInput::Present(value) => {
                    inputs.to_mut().insert(key.clone(), value.clone());
                }
            }
        }
        if !self.scratch.is_empty() {
            inputs
                .to_mut()
                .extend(self.scratch.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        inputs
    }

    fn reducer(&self, key: &str) -> Option<crate::flow::Reducer> {
        self.flow.as_ref().and_then(|f| f.reducer(key))
    }

    fn note_merge(&mut self, key: &str, writes: &[(&str, &Value)]) -> Result<(), String> {
        if !matches!(self.reducer(key), Some(crate::flow::Reducer::Merge)) {
            return Ok(());
        }
        let seen = self.merged.entry(key.to_string()).or_default();
        let mut fresh = Vec::new();
        for (node, value) in writes {
            for field in value.as_object().into_iter().flat_map(|o| o.keys()) {
                if let Some(other) = seen.get(field) {
                    return Err(format!(
                        "`merge`: nodes `{other}` and `{node}` both write `{field}` in one step; use `last` to keep the later write"
                    ));
                }
                fresh.push((field.clone(), node.to_string()));
            }
        }
        seen.extend(fresh);
        Ok(())
    }

    fn reduce(&mut self, reduced: Vec<Reduced>) -> Result<(), String> {
        assert!(
            reduced.windows(2).all(|w| w[0].branch <= w[1].branch),
            "results are applied in ascending branch index"
        );
        let mut keys: Vec<String> = Vec::new();
        for r in &reduced {
            if !keys.contains(&r.key) {
                keys.push(r.key.clone());
            }
        }
        for key in keys {
            let reducer = self.reducer(&key).expect("only reducer keys are deferred");
            let group: Vec<&Reduced> = reduced.iter().filter(|r| r.key == key).collect();
            let last = group.last().expect("a reduced key has a write");
            let writes: Vec<(usize, Value)> =
                group.iter().map(|r| (r.branch, r.value.clone())).collect();
            let fail = |m: String| format!("node `{}`: reducing `{key}`: {m}", last.node);
            let value = reducer
                .reduce(self.state.get(&key), &writes)
                .map_err(fail)?;
            let noted: Vec<(&str, &Value)> =
                group.iter().map(|r| (r.node.as_str(), &r.value)).collect();
            self.note_merge(&key, &noted).map_err(fail)?;
            let errs = self.workflow.check_value(&key, &value);
            if !errs.is_empty() {
                return Err(fail(format!(
                    "result does not match `{key}`: {}",
                    errs.join("; ")
                )));
            }
            self.write_state(key, value);
        }
        Ok(())
    }

    async fn settle(&mut self, io: &dyn GraphIo) -> Result<bool, String> {
        let passes = 3 * self.workflow.nodes.len() + 8;
        for _ in 0..passes {
            let mut changed = false;
            let mut next = Vec::with_capacity(self.branches.len());
            for b in std::mem::take(&mut self.branches) {
                if b.at != At::Left || b.item.is_some() {
                    next.push(b);
                    continue;
                }
                changed = true;
                assert!(
                    self.goto(&b.node).is_none(),
                    "goto agents route on their choice, never by leaving"
                );
                let out = self.workflow.next(&b.node);
                assert!(!out.is_empty(), "only end nodes have no out-edges");
                for e in &out {
                    graph_edge(&b.node, &e.to, e.when.as_deref());
                }
                next.extend(out.into_iter().map(|e| Branch::enter(&e.to)));
            }
            self.branches = next;
            let window = self.openings();
            let mut entering = (0..self.branches.len())
                .filter(|&i| {
                    window[i]
                        && self.branches[i].at == At::Enter
                        && self.spends(&self.branches[i].node)
                })
                .count();
            for i in 0..self.branches.len() {
                if self.branches[i].at != At::Enter {
                    continue;
                }
                let node = self.node(&self.branches[i].node).clone();
                let fail = |m: String| format!("node `{}`: {m}", node.id);
                if matches!(self.flow_kind(&node.id), Some(FlowKind::Map { .. })) {
                    if self.lost_to_any(&node.id) {
                        continue;
                    }
                    self.expand_map(i)?;
                    changed = true;
                    break;
                }
                if let Some(FlowKind::Flow { flow: name, .. }) = self.flow_kind(&node.id) {
                    if !window[i] {
                        continue;
                    }
                    let name = name.clone();
                    let item = self.branches[i].item.clone();
                    let mut input = self.node_inputs(&node, item.as_deref()).map_err(fail)?;
                    input.retain(|_, v| !v.is_null());
                    let child = io.flow(&name).await.map_err(|e| fail(e.to_string()))?;
                    let FlowKind::Flow { returns, .. } = self
                        .flow_kind(&node.id)
                        .expect("a flow node has its flow kind")
                    else {
                        unreachable!("a flow node has its flow kind");
                    };
                    let mut path = vec![self.workflow.name.clone()];
                    check_child(&child, &name, returns, io, &mut path)
                        .await
                        .map_err(fail)?;
                    let limits = match self.share(&mut entering) {
                        Some(s) => Limits {
                            run: Some(s),
                            ..self.limits.clone()
                        },
                        None => node_limits(&self.limits, self.usage().cost_usd_micros, None, None),
                    };
                    let mut child = GraphRun::start_child(child, input, limits, io)
                        .await
                        .map_err(|e| fail(e.to_string()))?;
                    child.run_id = child_id(self.run_id, &node.id, self.children);
                    child.key = Some(child_key(&node.id, self.children));
                    self.children = self
                        .children
                        .checked_add(1)
                        .ok_or_else(|| fail("the run made too many child runs".into()))?;
                    self.branches[i].at = At::Flow {
                        run: Box::new(child),
                    };
                    changed = true;
                    continue;
                }
                if let Some(FlowKind::Switch { on }) = self.flow_kind(&node.id) {
                    let to = self.switch_to(&node.id, on).map_err(fail)?;
                    graph_edge(&node.id, &to, None);
                    self.branches[i] = Branch::enter(&to);
                    changed = true;
                    continue;
                }
                let item = self.branches[i].item.clone();
                match &node.kind {
                    NodeKind::Tool { .. } => continue,
                    NodeKind::End => {
                        assert_eq!(self.branches.len(), 1, "branches join before an end");
                        return Ok(true);
                    }
                    NodeKind::Join => self.branches[i].at = At::Joined,
                    NodeKind::Router { condition } => {
                        let f = io.conditions().get(&condition.name).ok_or_else(|| {
                            fail(format!("condition `{}` is not registered", condition.name))
                        })?;
                        let label = f(&self.view(), &condition.args).map_err(fail)?;
                        let edge = self
                            .workflow
                            .next(&node.id)
                            .into_iter()
                            .find(|e| e.when.as_deref() == Some(label.as_str()))
                            .ok_or_else(|| fail(format!("no edge for label `{label}`")))?;
                        graph_edge(&node.id, &edge.to, Some(label.as_str()));
                        self.branches[i] = Branch::enter(&edge.to);
                    }
                    NodeKind::Human { .. } => {
                        let live = StepInputs {
                            before: &BTreeMap::new(),
                            ..self.step_inputs()
                        };
                        let data = reads(&self.workflow, live, &node.reads, item.as_deref())
                            .map_err(fail)?;
                        self.branches[i].at = At::Human { data };
                    }
                    NodeKind::Agent { persona, prompt } => {
                        if !window[i] {
                            continue;
                        }
                        let data = self.node_inputs(&node, item.as_deref()).map_err(fail)?;
                        let p = io.persona(persona).await.map_err(|e| fail(e.to_string()))?;
                        let mut p =
                            node_persona(self.flow.as_deref(), io, &node.id, p).map_err(fail)?;
                        let delegates = node_delegates(self.flow.as_deref(), &node.id).to_vec();
                        let tools = if delegates.is_empty() {
                            None
                        } else {
                            let (reg, names) =
                                node_registry(io, &delegates, &p.tools, &self.limits)
                                    .await
                                    .map_err(fail)?;
                            p.tools.extend(names);
                            let reg = Arc::new(reg);
                            self.registries.0.insert(node.id.clone(), reg.clone());
                            Some(reg)
                        };
                        let (call_cap, run_cap) =
                            (p.budget.call_usd_micros, p.budget.run_usd_micros);
                        let share = self
                            .share(&mut entering)
                            .map(|s| run_cap.map_or(s, |c| c.min(s)));
                        let mut limits = node_limits(
                            &self.limits,
                            self.usage().cost_usd_micros,
                            call_cap,
                            run_cap,
                        );
                        if share.is_some() {
                            limits.run = share;
                        }
                        let input = vec![agent_input(prompt.as_deref(), data)];
                        let mut run = match &tools {
                            None => AgentRun::new(&p, input, limits, io.agent()).await,
                            Some(reg) => {
                                let tio = ToolsIo {
                                    inner: io.agent(),
                                    tools: reg,
                                };
                                AgentRun::new(&p, input, limits, &tio).await
                            }
                        }
                        .map_err(|e| fail(e.to_string()))?
                        .with_run_id(agent_id(
                            self.run_id,
                            &node.id,
                            self.agents,
                        ));
                        let key = agent_key(&node.id, self.agents);
                        self.agents = self
                            .agents
                            .checked_add(1)
                            .ok_or_else(|| fail("the run made too many agent runs".into()))?;
                        if let Some(spec) = io.persona_trace(persona).await {
                            run.set_trace(spec);
                        }
                        self.branches[i].at = At::Agent {
                            run: Box::new(run),
                            call_cap,
                            run_cap,
                            share,
                            key: Some(key),
                        };
                    }
                }
                changed = true;
            }
            changed |= self.close_joins();
            changed |= self.collect_maps()?;
            if !changed {
                changed = self.close_any();
            }
            if !changed {
                if self.even() {
                    self.top_up(false)?;
                }
                return Ok(false);
            }
        }
        Err(format!(
            "routing passed {passes} control nodes without work; check router loops"
        ))
    }

    fn close_joins(&mut self) -> bool {
        let ready = self.branches.iter().find_map(|b| {
            let parked = self
                .branches
                .iter()
                .filter(|o| o.node == b.node && o.at == At::Joined)
                .count();
            (b.at == At::Joined
                && !self.is_any(&b.node)
                && parked == self.workflow.in_degree(&b.node))
            .then(|| b.node.clone())
        });
        let Some(join) = ready else {
            return false;
        };
        let first = self
            .branches
            .iter()
            .position(|b| b.node == join)
            .expect("the join has parked branches");
        self.branches.retain(|b| b.node != join);
        self.branches.insert(
            first.min(self.branches.len()),
            Branch {
                node: join,
                at: At::Left,
                call: None,
                item: None,
            },
        );
        true
    }
}

/// Applies kept result `finished` to its branch `b`: a tool result puts
/// the spend its ledger refused into the step's `owed`, an agent or child
/// run replaces the branch's run. Output: the work the result stands for.
fn apply_finished(b: &mut Branch, finished: Finished, owed: &std::sync::Mutex<Vec<Owed>>) -> Work {
    match finished {
        Finished::Tool {
            output,
            usage,
            owed: refused,
        } => {
            assert_eq!(
                b.at,
                At::Enter,
                "kept tool results apply to branches at their tool"
            );
            owed.lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend(refused);
            Work::Tool(Ok(output), usage)
        }
        Finished::Agent { run: kept, outcome } => {
            let At::Agent { run, .. } = &mut b.at else {
                unreachable!("kept agent results apply to agent branches, checked before");
            };
            *run = kept;
            Work::Agent(outcome.outcome())
        }
        Finished::Flow { run: kept, outcome } => {
            let At::Flow { run } = &mut b.at else {
                unreachable!("kept child results apply to flow branches, checked before");
            };
            *run = kept;
            Work::Flow(outcome.outcome())
        }
    }
}

fn node_sets(flow: Option<&Flow>, id: &str) -> BTreeMap<String, String> {
    match flow.and_then(|f| f.kind(id)) {
        Some(FlowKind::Agent { sets, .. }) => sets.clone(),
        _ => BTreeMap::new(),
    }
}

fn node_persona(
    flow: Option<&Flow>,
    io: &dyn GraphIo,
    id: &str,
    mut p: Persona,
) -> Result<Persona, String> {
    let Some(FlowKind::Agent {
        goto,
        model,
        fields,
        ..
    }) = flow.and_then(|f| f.kind(id))
    else {
        return Ok(p);
    };
    if let Some(model) = model.as_ref().filter(|m| **m != p.model) {
        io.allow_model(id, &p, model).map_err(|reason| {
            format!(
                "model override `{model}` is not allowed for persona `{}`: {reason}",
                p.name
            )
        })?;
        p.model = model.clone();
    }
    if !goto.is_empty() || !fields.is_empty() {
        let mut table: toml::Table = fields
            .iter()
            .map(|(k, v)| (k.clone(), toml::Value::String(v.clone())))
            .collect();
        if !goto.is_empty() {
            table.insert(
                "next".into(),
                toml::Value::String(format!("enum({})", goto.join(", "))),
            );
            table.insert("reason".into(), toml::Value::String("string".into()));
        }
        p.output = Some(compile_output(&table).map_err(|e| format!("reply fields: {e}"))?);
    }
    Ok(p)
}

fn node_delegates<'f>(flow: Option<&'f Flow>, id: &str) -> &'f [String] {
    match flow.and_then(|f| f.kind(id)) {
        Some(FlowKind::Agent { delegates, .. }) => delegates,
        _ => &[],
    }
}

/// Builds the tool registry of an agent node with `delegates`: its
/// persona tools plus the delegation tools. Members run under the graph's
/// call, scope and user `limits`; their run cap is the caller's share,
/// set per call. Output: the registry and the delegation tool names.
async fn node_registry(
    io: &dyn GraphIo,
    delegates: &[String],
    persona_tools: &[String],
    limits: &Limits,
) -> Result<(ToolRegistry, Vec<String>), String> {
    let shared = io
        .agent_arc()
        .ok_or("delegates need a GraphIo that shares its AgentIo (agent_arc)")?;
    let mut settings = DelegateSettings::default().with_limits(Limits {
        run: None,
        ..limits.clone()
    });
    if let Some(store) = io.checkpoints() {
        settings = settings.with_store(store);
    }
    let mut coworkers = Vec::with_capacity(delegates.len());
    for name in delegates {
        let member = io
            .persona(name)
            .await
            .map_err(|e| format!("delegate `{name}`: {e}"))?;
        let description = format!("{}: {}", member.display_name, member.role);
        let tool = AgentTool::new(name, &description, member, shared.clone(), settings.clone())
            .map_err(|e| e.to_string())?;
        coworkers.push((name.clone(), tool));
    }
    let delegation = DelegationTools::new(coworkers, settings).map_err(|e| e.to_string())?;
    let mut reg = ToolRegistry::new();
    for name in persona_tools {
        let tool = io
            .agent()
            .tools()
            .get(name)
            .ok_or_else(|| format!("tool `{name}` is not registered"))?;
        reg.register(tool).map_err(|e| e.to_string())?;
    }
    let mut names = Vec::new();
    for tool in delegation.tools() {
        names.push(tool.spec().name.clone());
        reg.register(tool).map_err(|e| e.to_string())?;
    }
    Ok((reg, names))
}

fn goto_choice(output: &Value, targets: &[String]) -> Result<String, String> {
    let next = output
        .get("next")
        .and_then(Value::as_str)
        .unwrap_or_default();
    targets
        .iter()
        .find(|t| t.as_str() == next)
        .cloned()
        .ok_or_else(|| format!("chose `{next}`, which is not one of its goto targets"))
}

fn run_plain(kind: &FlowKind) -> FlowKind {
    match kind.clone() {
        FlowKind::Agent {
            persona, prompt, ..
        } => FlowKind::Agent {
            persona,
            prompt,
            goto: Vec::new(),
            delegates: Vec::new(),
            model: None,
            defer: false,
            fields: BTreeMap::new(),
            sets: BTreeMap::new(),
        },
        FlowKind::Tool { tool, .. } => FlowKind::Tool { tool, defer: false },
        FlowKind::Join { .. } => FlowKind::Join {
            mode: JoinMode::All,
        },
        other => other,
    }
}

const MAX_SUBFLOW_DEPTH: usize = 4;

/// Checks before any step that every node of `workflow` can run: agent
/// personas, overrides, delegates and models load, tools and conditions
/// are registered. Map, switch and flow nodes are checked elsewhere.
/// Returns the failing node's id and why.
async fn check_nodes(
    workflow: &Workflow,
    flow: Option<&Flow>,
    io: &dyn GraphIo,
) -> Result<(), (String, String)> {
    let setup = |id: &str, m: String| (id.to_string(), m);
    for n in &workflow.nodes {
        if flow.is_some_and(|f| {
            matches!(
                f.kind(&n.id),
                Some(FlowKind::Map { .. } | FlowKind::Switch { .. } | FlowKind::Flow { .. })
            )
        }) {
            continue;
        }
        match &n.kind {
            NodeKind::Agent { persona, .. } => {
                let p = io
                    .persona(persona)
                    .await
                    .map_err(|e| setup(&n.id, e.to_string()))?;
                let p = node_persona(flow, io, &n.id, p).map_err(|e| setup(&n.id, e))?;
                let delegates = node_delegates(flow, &n.id);
                if !delegates.is_empty() && io.agent_arc().is_none() {
                    return Err(setup(
                        &n.id,
                        "delegates need a GraphIo that shares its AgentIo (agent_arc)".into(),
                    ));
                }
                for d in delegates {
                    io.persona(d)
                        .await
                        .map_err(|e| setup(&n.id, format!("delegate `{d}`: {e}")))?;
                }
                let probe = vec![Message::text(Role::User, "setup check")];
                AgentRun::new(&p, probe, Limits::default(), io.agent())
                    .await
                    .map_err(|e| setup(&n.id, e.to_string()))?;
            }
            NodeKind::Tool { tool } if io.agent().tools().get(tool).is_none() => {
                return Err(setup(&n.id, format!("tool `{tool}` is not registered")));
            }
            NodeKind::Router { condition } if io.conditions().get(&condition.name).is_none() => {
                return Err(setup(
                    &n.id,
                    format!("condition `{}` is not registered", condition.name),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Loads and checks every child flow `flow` runs through its flow nodes, at
/// any depth below `path`: no cycle, at most `MAX_SUBFLOW_DEPTH` levels, a
/// kind this engine runs, the return key and runnable nodes. Output: the
/// first problem as a Setup error naming the flow node.
fn check_children<'a>(
    flow: &'a Flow,
    io: &'a dyn GraphIo,
    path: &'a mut Vec<String>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GraphError>> + Send + 'a>> {
    Box::pin(async move {
        assert!(
            path.len() <= MAX_SUBFLOW_DEPTH + 1,
            "deeper paths are refused before recursing"
        );
        for n in &flow.workflow().nodes {
            let Some(FlowKind::Flow {
                flow: name,
                returns,
                ..
            }) = flow.kind(&n.id)
            else {
                continue;
            };
            let setup = |m: String| GraphError::Setup(format!("node `{}`: {m}", n.id));
            let child = io.flow(name).await.map_err(|e| setup(e.to_string()))?;
            check_child(&child, name, returns, io, path)
                .await
                .map_err(setup)?;
        }
        Ok(())
    })
}

/// Checks one child flow `name`, already loaded, that a flow node returning
/// `returns` runs from the flow at the end of `path`: no cycle through
/// `path`, at most `MAX_SUBFLOW_DEPTH` levels, a kind this engine runs, a
/// return key that is tracked, runnable nodes, then every flow below it.
/// Output: the first problem.
async fn check_child(
    child: &Flow,
    name: &str,
    returns: &str,
    io: &dyn GraphIo,
    path: &mut Vec<String>,
) -> Result<(), String> {
    if path.iter().any(|p| p == name) {
        return Err(format!(
            "flow `{name}` reaches itself: {} > {name}",
            path.join(" > ")
        ));
    }
    if path.len() > MAX_SUBFLOW_DEPTH {
        return Err(format!(
            "subflows nest deeper than {MAX_SUBFLOW_DEPTH}: {} > {name}",
            path.join(" > ")
        ));
    }
    if let Some(feature) = unsupported(child) {
        return Err(format!(
            "flow `{name}`: {feature} is not run by this engine yet"
        ));
    }
    if let Some(m) = untracked_misuse(child) {
        return Err(format!("flow `{name}`: {m}"));
    }
    if !child.workflow().state.contains_key(returns) {
        return Err(format!(
            "flow `{name}` has no state key `{returns}` to return"
        ));
    }
    if child.untracked().iter().any(|k| k == returns) {
        return Err(lost_answer(name, returns));
    }
    check_nodes(child.workflow(), Some(child), io)
        .await
        .map_err(|(id, m)| format!("flow `{name}`, node `{id}`: {m}"))?;
    path.push(name.to_string());
    let below = check_children(child, io, path).await;
    path.pop();
    below.map_err(|e| match e {
        GraphError::Setup(m) => m,
        other => other.to_string(),
    })
}

/// Says why flow `name` cannot return its untracked key `returns`.
fn lost_answer(name: &str, returns: &str) -> String {
    format!(
        "flow `{name}` cannot return untracked key `{returns}`: its answer is read from the checkpoint"
    )
}

/// Refuses a parsed run of `cp` with another format or header, a running
/// status, or a part `loaded_shape` refuses.
fn check_restored(run: &GraphRun, cp: &Checkpoint) -> Result<(), String> {
    let expected = if run.flow.is_some() {
        GRAPH_FORMAT_FLOW
    } else {
        GRAPH_FORMAT
    };
    if run.format != expected {
        return Err(format!("graph format {} is not {expected}", run.format));
    }
    if run.run_id != cp.run_id || run.steps != cp.step {
        return Err("checkpoint header does not match its state".into());
    }
    if run.status == GraphStatus::Running {
        return Err("a checkpoint never holds a running step".into());
    }
    loaded_shape(run, 0)
}

/// Adds to the refusal `why` the count of `micros` and their sum, capped at
/// `u64::MAX`, when there are any.
fn with_debt(why: String, micros: impl Iterator<Item = u64>) -> String {
    let (entries, sum) = micros.fold((0usize, 0u64), |(entries, sum), cost| {
        (entries + 1, sum.saturating_add(cost))
    });
    match entries {
        0 => why,
        _ => format!(
            "{why}; this checkpoint lists {entries} owed entries of {sum} micro-USD, one \
             for each call and ledger key"
        ),
    }
}

/// Clears what the `taken` slots of the kept results `done` of run `run_id`
/// owe, as the run already lists it. Fails for a slot with a kept child run.
fn clear_taken_owed(
    run_id: RunId,
    taken: &[Slot],
    done: &mut BTreeMap<Slot, Finished>,
) -> Result<(), GraphError> {
    let mut out = Ok(());
    for slot in taken {
        match done.get_mut(slot) {
            None => {}
            Some(Finished::Tool { owed, .. }) => owed.clear(),
            Some(Finished::Agent { run, .. }) => {
                let _moved = run.take_owed();
            }
            Some(Finished::Flow { .. }) => {
                out = Err(GraphError::Checkpoint(format!(
                    "run {run_id}: owed slot {slot:?} holds a kept flow result, not a tool or agent result"
                )));
            }
        }
    }
    out
}

/// A trace scope that records nothing, for a settle whose lines the real
/// step writes, or `None` while no thread can start to build it.
fn quiet() -> Option<&'static troupekit_trace::Ctx> {
    static QUIET: std::sync::OnceLock<troupekit_trace::Ctx> = std::sync::OnceLock::new();
    QUIET.get().or_else(|| {
        let built = quiet_on(std::thread::Builder::new())?;
        Some(QUIET.get_or_init(|| built))
    })
}

/// Builds the scope of `quiet` on `thread`, where no scope is current to
/// join.
fn quiet_on(thread: std::thread::Builder) -> Option<troupekit_trace::Ctx> {
    let build = || {
        let off = troupekit_trace::Tracer::builder()
            .log(troupekit_trace::LogLevel::Off)
            .build()
            .expect("a tracer with a log level builds");
        off.enter(troupekit_trace::current)
            .expect("an entered tracer is current")
    };
    thread.spawn(build).ok()?.join().ok()
}

/// Adds the debt `owed` to a `Checkpoint` refusal; other errors pass as is.
fn owing(e: GraphError, owed: &[u64]) -> GraphError {
    match e {
        GraphError::Checkpoint(why) => GraphError::Checkpoint(with_debt(why, owed.iter().copied())),
        other => other,
    }
}

/// Keeps the first `Checkpoint` refusal of `next` in `first`, so the caller
/// goes on with the other child runs; returns any other error at once.
fn note(
    first: &mut Result<(), GraphError>,
    next: Result<(), GraphError>,
) -> Result<(), GraphError> {
    match next {
        Err(e @ GraphError::Checkpoint(_)) if first.is_ok() => *first = Err(e),
        Err(GraphError::Checkpoint(_)) => {}
        other => return other,
    }
    Ok(())
}

/// Checks the graph a loaded run walks, and every child run it holds:
/// a stored flow passed its own check on load, so it must match the run's
/// workflow and be one this engine runs; a 0.1 run's workflow gets the
/// check `Flow::parse` gives it. The run's trace settings and every agent
/// run must load too. `depth` counts subflow levels. Returns the first
/// problem, so a malformed checkpoint fails to load instead of panicking a
/// later step.
fn loaded_shape(run: &GraphRun, depth: usize) -> Result<(), String> {
    if depth > MAX_SUBFLOW_DEPTH {
        return Err(format!("subflows nest deeper than {MAX_SUBFLOW_DEPTH}"));
    }
    if let Some(saved) = &run.trace {
        saved.check_loaded()?;
    }
    match &run.flow {
        Some(flow) => {
            if flow.workflow() != &run.workflow {
                return Err("the stored flow and workflow differ".into());
            }
            if let Some(feature) = unsupported(flow) {
                return Err(format!("{feature} is not run by this engine yet"));
            }
            if let Some(m) = untracked_misuse(flow) {
                return Err(m);
            }
        }
        None => Flow::check_stored_workflow(&run.workflow)?,
    }
    for b in &run.branches {
        let Some(node) = run.workflow.node(&b.node) else {
            return Err(format!("a branch sits at unknown node `{}`", b.node));
        };
        if b.at == At::Answered {
            if run.stopped_step.is_none() {
                return Err(format!(
                    "node `{}` has no interrupted step for its answer",
                    b.node
                ));
            }
            if !node.writes.as_ref().is_some_and(|key| {
                run.state
                    .get(key)
                    .is_some_and(|v| run.workflow.check_value(key, v).is_empty())
            }) {
                return Err(format!("node `{}` has no valid answer", b.node));
            }
        }
        if matches!(b.at, At::Human { .. } | At::Answered)
            && !matches!(node.kind, NodeKind::Human { .. })
        {
            return Err(format!(
                "a branch waits for a human at `{}`, which is not a human node",
                b.node
            ));
        }
        if let At::Agent {
            run: agent, key, ..
        } = &b.at
        {
            agent
                .check_loaded()
                .map_err(|e| format!("node `{}`: {e}", b.node))?;
            if let Some(key) = key
                && RunId::derived(run.run_id, key) != agent.run_id()
            {
                return Err(format!(
                    "node `{}`: key `{key}` does not derive agent run {} of run {}",
                    b.node,
                    agent.run_id(),
                    run.run_id
                ));
            }
        }
        if let At::Flow { run: child } = &b.at {
            loaded_child(run, b, child, depth)?;
        }
    }
    loaded_calls(run)
}

/// Checks the child run `child` that branch `b` of `run` holds: its id
/// derives from its key, its answer is a tracked key, and its own graph
/// loads. `depth` is the subflow level of `run`. Returns the first problem.
fn loaded_child(run: &GraphRun, b: &Branch, child: &GraphRun, depth: usize) -> Result<(), String> {
    let Some(key) = child.key.as_deref() else {
        return Err(format!(
            "node `{}`: child run {} of run {} has no derivation key",
            b.node, child.run_id, run.run_id
        ));
    };
    if RunId::derived(run.run_id, key) != child.run_id {
        return Err(format!(
            "node `{}`: key `{key}` does not derive child run {} of run {}",
            b.node, child.run_id, run.run_id
        ));
    }
    if let Some(FlowKind::Flow { returns, .. }) = run.flow_kind(&b.node)
        && child.untracked(returns)
    {
        let lost = lost_answer(&child.workflow.name, returns);
        return Err(format!("node `{}`: {lost}", b.node));
    }
    loaded_shape(child, depth + 1).map_err(|m| format!("node `{}`: {m}", b.node))?;
    Ok(())
}

/// Refuses what `retry` cannot repeat: a call kept with other arguments than
/// its node reads, and a tool failure with no branch at a tool. Every branch
/// of `run` sits at a node of its workflow.
fn loaded_calls(run: &GraphRun) -> Result<(), String> {
    if run.stopped_step.is_some_and(|s| s == 0 || s > run.steps) {
        return Err("the stopped step must be a step the run has reached".into());
    }
    for (key, before) in &run.stopped_inputs {
        if run.stopped_step.is_none()
            || !run.workflow.state.contains_key(key)
            || !run.state.contains_key(key)
            || run.untracked(key)
            || matches!(before, PreviousInput::Present(v) if !run.workflow.check_value(key, v).is_empty())
        {
            return Err(format!("invalid stopped input for `{key}`"));
        }
    }
    for b in &run.branches {
        let Some(args) = b.call.as_ref().and_then(|c| c.args.as_ref()) else {
            continue;
        };
        let reads = &run.node(&b.node).reads;
        if !args.keys().all(|k| reads.contains(k)) || !reads.iter().all(|k| args.contains_key(k)) {
            return Err(format!(
                "node `{}`: a kept call has other arguments than the node reads",
                b.node
            ));
        }
    }
    let tool_failed = run.stopped.is_none() && run.failure == Some(Failure::Tool);
    if tool_failed && !run.branches.iter().any(|b| run.at_tool(b)) {
        return Err("a tool failed, but no branch is at a tool".into());
    }
    Ok(())
}

/// Whether count `n` is zero, so a run that never made a child run
/// serializes as before child counts existed.
fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// How far `restore_dropping_kept` moves the child and agent counts, so
/// every child and agent id the next step makes is new: far more than one
/// step makes.
const CHILD_STRIDE: u64 = 1 << 32;

/// The `below` bound that drops every kept write of a run: `i64::MAX`,
/// the largest step a SQL store holds, far above any `max_steps`.
const ALL_STEPS: u64 = i64::MAX.unsigned_abs();

/// Loads the kept branch writes of child run `child`, held at parent node
/// `node`, for the child step it runs next, as its marks, so a crash
/// inside that durable child step never runs its finished branches again.
/// With `made`, the child was just made from the flow source, so a write
/// stamped by another flow is refused rather than applied or re-run.
/// Returns the store error, or the first refusal once every write it can
/// read is marked.
async fn mark_child(
    child: &mut GraphRun,
    node: &str,
    store: &dyn CheckpointStore,
    made: bool,
) -> Result<(), GraphError> {
    let step = child.steps + 1;
    let print = made.then(|| child.flow_print());
    let mut kept = BTreeMap::new();
    let mut rows = BTreeMap::new();
    let mut first = Ok(());
    for w in store.branch_writes(child.run_id, step).await? {
        if w.node() == SEQ_NODE {
            continue;
        }
        if w.node() == UNSAVED_NODE {
            if let Err(m) = child.read_unsaved(&w) {
                first = first.and(Err(GraphError::Checkpoint(m)));
            }
            continue;
        }
        if w.node() == CHILD_NODE {
            rows.insert(w.branch(), w.write().clone());
            continue;
        }
        let bad = |m: String| {
            GraphError::Checkpoint(format!(
                "branch write {} of child step {step} of node `{node}`: {m}",
                w.branch()
            ))
        };
        let (slot, finished, flow) = match decode_kept(&w) {
            Ok(read) => read,
            Err(m) => {
                first = first.and(Err(bad(m)));
                continue;
            }
        };
        if let (Some(now), Some(then)) = (&print, &flow)
            && now != then
        {
            return Err(changed_flow(child.run_id, node));
        }
        if kept.insert(w.branch(), (slot, finished)).is_some() {
            first = first.and(Err(bad("the branch has two writes".into())));
        }
    }
    child.cut = (!rows.is_empty()).then_some((step, rows));
    if !kept.is_empty() {
        let done: BTreeMap<Slot, Finished> = kept.into_values().collect();
        child.marks = Some(Marks {
            step,
            origins: vec![step],
            done,
        });
    }
    first
}

/// The ids of the child runs `kept` holds the finished step of.
fn flow_ids<'a>(kept: impl Iterator<Item = &'a Finished>) -> BTreeSet<RunId> {
    kept.filter_map(|f| match f {
        Finished::Flow { run, .. } => Some(run.run_id),
        _ => None,
    })
    .collect()
}

/// Removes and returns what the agent or child flow run at `at` owes, per
/// key with its hold id, and moves the in-process holds and handed rooms
/// behind it to `guards` and `rooms`; other branches owe nothing. An agent's
/// entries come marked `taken`. Input: the branch's place, the guards and
/// the rooms. Output: the entries.
fn take_branch_owed(at: &mut At, guards: &mut OwedGuards, rooms: &mut Vec<HeldRoom>) -> Vec<Owed> {
    match at {
        At::Agent { run, .. } => {
            let (owed, holds) = run.take_owed_entries_with_holds();
            guards.0.push(holds);
            owed.into_iter()
                .map(|e| Owed {
                    taken: true,
                    ..Owed::from(e)
                })
                .collect()
        }
        At::Flow { run } => run.take_owed(guards, rooms),
        _ => Vec::new(),
    }
}

/// Reads one kept branch write `w`: the slot of the branch it belongs to
/// and its finished unit. Returns the decode error as text.
fn decode_kept(w: &BranchWrite) -> Result<(Slot, Finished, Option<String>), String> {
    let write: KeptWrite = serde_json::from_value(w.write().clone()).map_err(|e| e.to_string())?;
    let (item, nth, finished, flow) = match write {
        KeptWrite::Slotted {
            item,
            nth,
            finished,
            flow,
        } => (item, nth, finished, flow),
        KeptWrite::Plain(finished) => (None, 0, finished, None),
    };
    Ok((
        Slot {
            node: w.node().to_string(),
            item,
            nth,
        },
        finished,
        flow,
    ))
}

/// Returns the 64-bit FNV-1a hash of `bytes`, stable across builds and
/// platforms. Input: the bytes. Output: the hash.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The error for child run `child` at parent node `node` when the kept
/// attempt of the same step made a different child in its place, so the
/// routing changed since: never a quiet retry, which could spend again.
fn other_child(child: RunId, node: &str) -> GraphError {
    GraphError::Checkpoint(format!(
        "child run {child} at node `{node}`: the kept attempt of this step made a different child here, so its routing changed since; restore what it routed on and run the step again, or drop the run's kept writes, which runs the child again"
    ))
}

/// The error for a kept write of child run `child` at parent node `node`
/// made by a flow other than the one the child runs now. Names the run,
/// the node and both ways out.
fn changed_flow(child: RunId, node: &str) -> GraphError {
    GraphError::Checkpoint(format!(
        "child run {child} at node `{node}`: its flow changed since its kept write; restore that flow and run the step again, or drop the run's kept writes, which runs the child again"
    ))
}

fn untracked_misuse(flow: &Flow) -> Option<String> {
    let secret = |k: &str| flow.untracked().iter().any(|u| u == k);
    if let Some(k) = flow.untracked().iter().find(|k| flow.reducer(k).is_some()) {
        return Some(format!(
            "untracked key `{k}` cannot have a reducer: reduced values are kept per step"
        ));
    }
    for n in &flow.workflow().nodes {
        let kind = flow.kind(&n.id);
        let keeps_reads = matches!(
            kind,
            Some(FlowKind::Agent { .. } | FlowKind::Human { .. } | FlowKind::Flow { .. })
        );
        if let Some(k) = n.reads.iter().find(|k| keeps_reads && secret(k)) {
            return Some(format!(
                "node `{}` cannot read untracked key `{k}`: agent, human and flow nodes keep what they read in the checkpoint",
                n.id
            ));
        }
        if let Some(FlowKind::Map { over, body, .. }) = kind {
            if secret(over) || n.writes.as_deref().is_some_and(secret) {
                return Some(format!(
                    "map node `{}` cannot run over or write an untracked key",
                    n.id
                ));
            }
            let body = flow.workflow().nodes.iter().find(|b| b.id == *body);
            if let Some(b) = body
                && let Some(k) = b.writes.as_deref().filter(|k| secret(k))
            {
                return Some(format!(
                    "map body `{}` cannot write untracked key `{k}`: its result is kept in the checkpoint",
                    b.id
                ));
            }
        }
        if matches!(kind, Some(FlowKind::Human { .. })) && n.writes.as_deref().is_some_and(secret) {
            return Some(format!(
                "human node `{}` cannot write untracked key: its answer is checkpointed",
                n.id
            ));
        }
        if matches!(kind, Some(FlowKind::Flow { .. })) && n.writes.as_deref().is_some_and(secret) {
            return Some(format!(
                "flow node `{}` cannot write untracked key `{}`: its answer is checkpointed",
                n.id,
                n.writes.as_deref().unwrap_or_default()
            ));
        }
        if let Some(FlowKind::Agent { sets, .. }) = kind
            && let Some(k) = n.writes.iter().chain(sets.values()).find(|k| secret(k))
        {
            return Some(format!(
                "agent node `{}` cannot write or set untracked key `{k}`: its replies stay in the agent run, which is checkpointed",
                n.id
            ));
        }
    }
    None
}

fn unsupported(flow: &Flow) -> Option<String> {
    let node = flow
        .workflow()
        .nodes
        .iter()
        .find(|n| match flow.kind(&n.id) {
            Some(FlowKind::Map { .. } | FlowKind::Switch { .. } | FlowKind::Flow { .. }) => false,
            kind => kind.map(run_plain) != Some(FlowKind::from_v1(&n.kind)),
        })?;
    Some(format!("node `{}` of a 0.5 kind or option", node.id))
}

const MAX_LINEAGE: usize = 64;

fn check_grants(granted: u64, free: u64) {
    assert!(
        granted <= free,
        "paused branches never get more than the free budget"
    );
}

fn check_seq_range(first: u64, last: u64) {
    assert!(
        last - first < SEQ_STRIDE,
        "one attempt of a step stays inside its seq range"
    );
}

/// Returns what `kept` spent past `counted`, field by field, never below
/// zero: the part of a kept run's usage its live branch does not carry yet.
fn usage_past(kept: Usage, counted: Usage) -> Usage {
    Usage {
        input_tokens: kept.input_tokens.saturating_sub(counted.input_tokens),
        output_tokens: kept.output_tokens.saturating_sub(counted.output_tokens),
        cost_usd_micros: kept.cost_usd_micros.saturating_sub(counted.cost_usd_micros),
        cache_read_tokens: kept
            .cache_read_tokens
            .saturating_sub(counted.cache_read_tokens),
        cache_write_tokens: kept
            .cache_write_tokens
            .saturating_sub(counted.cache_write_tokens),
        local_cache_hits: kept
            .local_cache_hits
            .saturating_sub(counted.local_cache_hits),
        cache_write_1h_tokens: kept
            .cache_write_1h_tokens
            .saturating_sub(counted.cache_write_1h_tokens),
    }
}

fn check_kept_usage(before: &Usage, after: &Usage) {
    assert!(
        after.cost_usd_micros >= before.cost_usd_micros
            && after.input_tokens >= before.input_tokens,
        "dropped branches keep their usage"
    );
}

/// A tool name in a record: in clear when it passes [`valid_tool_name`],
/// else as content.
fn tool_value(name: &str) -> troupekit_trace::Value {
    if valid_tool_name(name) {
        name.into()
    } else {
        content(name)
    }
}

/// A node id or an edge label in a record: in clear when it is 1 to 64 of
/// `[a-z_][a-z0-9_]*`, the rule of a node id, else as content.
fn node_value(id: &str) -> troupekit_trace::Value {
    if is_ident(id) && id.len() <= 64 {
        id.into()
    } else {
        content(id)
    }
}

/// Opens the `graph.step` span for one branch's work at `node`.
/// The span is disabled when the `graphs` category is off.
fn graph_step_span(node: &str, kind: &'static str, step: u64) -> Span {
    trace_span!(
        Trace::Graphs,
        "graph.step",
        node = node_value(node),
        kind = kind,
        step = step
    )
}

/// Writes one `graph.edge` event for the edge taken from `from` to `to`,
/// with its label, if any.
fn graph_edge(from: &str, to: &str, label: Option<&str>) {
    trace!(
        Trace::Graphs,
        "graph.edge",
        from = node_value(from),
        to = node_value(to),
        label = label.map_or_else(|| "".into(), node_value)
    );
}

fn node_limits(
    base: &Limits,
    spent_by_others: u64,
    call_cap: Option<u64>,
    run_cap: Option<u64>,
) -> Limits {
    let mut limits = base.clone();
    limits.run = limits.run.map(|r| r.saturating_sub(spent_by_others));
    limits.with_budget(&Budget {
        call_usd_micros: call_cap,
        run_usd_micros: run_cap,
    })
}

fn reads(
    workflow: &Workflow,
    state: StepInputs<'_>,
    keys: &[String],
    item: Option<&Item>,
) -> Result<Map<String, Value>, String> {
    keys.iter()
        .map(|k| {
            match item
                .filter(|it| &it.key == k)
                .map(|it| &it.value)
                .or_else(|| state.get(k))
            {
                Some(v) => Ok((k.clone(), v.clone())),
                None if nullable(workflow, k) => Ok((k.clone(), Value::Null)),
                None => Err(format!("reads `{k}`, which is not set")),
            }
        })
        .collect()
}

fn nullable(workflow: &Workflow, key: &str) -> bool {
    workflow
        .state
        .get(key)
        .is_some_and(|schema| match &schema["type"] {
            Value::Array(types) => types.iter().any(|t| t == "null"),
            _ => false,
        })
}

fn agent_input(prompt: Option<&str>, data: Map<String, Value>) -> Message {
    let mut parts: Vec<String> = prompt.map(str::to_string).into_iter().collect();
    if !data.is_empty() {
        let json = serde_json::to_string(&Value::Object(data)).expect("state serializes");
        parts.push(fence_untrusted("workflow state", &json, false));
    }
    assert!(!parts.is_empty(), "agent nodes have a prompt or reads");
    Message::text(Role::User, parts.join("\n\n"))
}

/// The tool node a branch calls: the node, the tool it names and the map
/// item the branch runs for, if any. Built per call by `step`.
#[derive(Clone, Copy)]
struct ToolNode<'a> {
    node: &'a Node,
    tool: &'a str,
    item: Option<&'a Item>,
    args: CallArgs<'a>,
}

/// Calls `target`'s tool on its node's reads with `ctx`, capped at the
/// branch's part of the run budget, and records its unrecorded spend and
/// handed debt as `record_owed` picks, so a landed write counts once.
/// Returns the output or failure, the spend, the refused entries, which
/// keep their op, and the room the tool handed over when any was refused.
async fn call_tool(
    io: &dyn GraphIo,
    em: &Emitter<'_>,
    workflow: &Workflow,
    target: ToolNode<'_>,
    state: StepInputs<'_>,
    ctx: ToolContext,
    hold: Option<u64>,
) -> ToolRun {
    let ToolNode {
        node,
        tool,
        item,
        args: pinned,
    } = target;
    let idem = ctx.idempotency_key.clone();
    let args = match pinned {
        CallArgs::Read => reads(workflow, state, &node.reads, item),
        CallArgs::Pinned(args) => Ok(args.clone()),
        CallArgs::Lost => Err("an untracked value it reads was lost, \
                               so its call cannot be repeated"
            .to_string()),
    };
    let args = match args {
        Ok(args) => args,
        Err(message) => {
            let failure = ToolFailure {
                message,
                transient: false,
                reason: "missing_input",
                args: None,
            };
            return (Err(failure), Usage::default(), Vec::new(), None);
        }
    };
    let key = ctx.idempotency_key.clone().expect("for_call sets the key");
    let step = format!("{}/tool", node.id);
    em.emit(EventBody::StepStarted {
        step: step.clone(),
        persona: None,
    });
    em.emit(EventBody::ToolCallStarted {
        call_id: key.clone(),
        name: tool.to_string(),
    });
    let span = trace_span!(
        Trace::Tools,
        "tool.call",
        name = tool_value(tool),
        call_id = key.as_str(),
        node = node_value(&node.id),
        args = content(serde_json::to_string(&args).expect("tool arguments serialize")),
    );
    let sent = args.clone();
    let call = io.agent().tools().call(tool, Value::Object(args), &ctx);
    let result = span.instrument(call).await;
    end_tool_span(span, &result);
    em.emit(EventBody::ToolCallFinished {
        call_id: key,
        is_error: !matches!(&result, Ok(o) if !o.is_error),
    });
    em.emit(EventBody::StepFinished {
        step,
        usage: Usage::default(),
    });
    let spent = result.as_ref().map_or(Usage::default(), |o| o.usage);
    let recorded = result
        .as_ref()
        .map_or(&[][..], |o| o.recorded_keys.as_slice());
    let handed = result.as_ref().map_or(&[][..], |o| o.owed.as_slice());
    let unrecorded = ctx.ledger_keys.iter().filter(|k| !recorded.contains(k));
    let mut due: Vec<(String, Usage, Option<u64>, Option<String>)> = unrecorded
        .filter(|_| spent != Usage::default())
        .map(|k| (k.clone(), spent, hold, None))
        .collect();
    due.extend(
        handed
            .iter()
            .filter(|e| ctx.ledger_keys.contains(&e.key))
            .map(|e| (e.key.clone(), e.usage, e.hold, e.op.clone())),
    );
    let mut refused: Vec<Owed> = Vec::new();
    for (n, (k, usage, hold, op)) in due.into_iter().enumerate() {
        let ledger = io.agent().ledger();
        let (_, recorded) = record_owed(ledger, &k, usage, hold, op.as_deref()).await;
        if recorded.is_err() {
            let op = op.or_else(|| {
                idem.as_ref()
                    .filter(|_| hold.is_none())
                    .map(|i| format!("{i}@{}#{n}", em.attempt))
            });
            refused.push(Owed {
                key: k,
                usage,
                hold,
                op,
                taken: false,
            });
        }
    }
    let room = result
        .as_ref()
        .ok()
        .and_then(|o| o.room.clone())
        .filter(|_| !refused.is_empty());
    let result = match result {
        Ok(out) if !out.is_error => {
            Ok(serde_json::from_str(&out.content).unwrap_or(Value::String(out.content)))
        }
        Ok(out) => Err(ToolFailure {
            message: format!("tool `{tool}` failed: {}", out.content),
            transient: false,
            reason: "tool_error",
            args: Some(sent),
        }),
        Err(e) => Err(ToolFailure {
            reason: e.code(),
            message: format!("tool `{tool}`: {e}"),
            transient: matches!(e, ToolError::Failed(_) | ToolError::Http(_)),
            args: Some(sent),
        }),
    };
    (result, spent, refused, room)
}

/// Ends `hold` on `ledger`, tracing a store that fails to; the store
/// expires it then. Output: none.
async fn release_hold(ledger: &dyn troupekit_core::store::UsageLedger, hold: PeriodHold) {
    if let Err(e) = hold.release(ledger).await {
        trace!(
            level: Level::Error,
            Trace::Budget,
            "budget.release",
            ok = false,
            reason = e.code(),
            error = content(e.to_string())
        );
    }
}

fn windows(branches: &[Branch], cap: impl Fn(&str) -> usize) -> Vec<bool> {
    let mut open = vec![true; branches.len()];
    let mut maps: BTreeMap<&str, Vec<(usize, usize, bool)>> = BTreeMap::new();
    for (pos, b) in branches.iter().enumerate() {
        if let Some(it) = &b.item {
            maps.entry(it.map.as_str())
                .or_default()
                .push((it.index, pos, b.at != At::Left));
        }
    }
    for (map, mut items) in maps {
        let cap = cap(map);
        items.sort_unstable_by_key(|(index, ..)| *index);
        assert!(
            items.windows(2).all(|w| w[0].0 < w[1].0),
            "a map has one branch per item"
        );
        let mut ahead = 0usize;
        for (_, pos, unfinished) in items {
            open[pos] = ahead < cap;
            ahead += usize::from(unfinished);
        }
    }
    open
}

fn ready_map(branches: &[Branch]) -> Option<(String, usize)> {
    let mut maps: Vec<(&str, usize, bool)> = Vec::new();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for (pos, b) in branches.iter().enumerate() {
        let Some(it) = &b.item else {
            continue;
        };
        let left = b.at == At::Left;
        match seen.get(it.map.as_str()) {
            Some(&k) => maps[k].2 &= left,
            None => {
                seen.insert(it.map.as_str(), maps.len());
                maps.push((it.map.as_str(), pos, left));
            }
        }
    }
    maps.into_iter()
        .find(|(_, _, ready)| *ready)
        .map(|(map, first, _)| (map.to_string(), first))
}

/// Tells whether `kept` caps spending no more than `current`: each cap
/// `current` sets is also set in `kept`, no larger, and a period cap
/// keeps its key. A run's own work under a raised budget still fits.
/// Returns true when `kept` fits inside `current`.
fn limits_within(kept: &Limits, current: &Limits) -> bool {
    let cap = |k: Option<u64>, c: Option<u64>| c.is_none_or(|c| k.is_some_and(|k| k <= c));
    let period = |k: &Option<troupekit_agent::budget::PeriodLimit>,
                  c: &Option<troupekit_agent::budget::PeriodLimit>| {
        c.as_ref().is_none_or(|c| {
            k.as_ref()
                .is_some_and(|k| k.key == c.key && k.max_usd_micros <= c.max_usd_micros)
        })
    };
    cap(kept.call, current.call)
        && cap(kept.run, current.run)
        && period(&kept.scope, &current.scope)
        && period(&kept.user, &current.user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quiet_scope_is_none_when_its_thread_cannot_start() {
        let huge = std::thread::Builder::new().stack_size(usize::MAX / 2);
        assert!(quiet_on(huge).is_none());
    }

    #[test]
    fn kept_limits_fit_when_no_cap_is_larger() {
        use troupekit_agent::budget::PeriodLimit;
        let l = |run: Option<u64>, scope: Option<u64>| Limits {
            call: None,
            run,
            scope: scope.map(|m| PeriodLimit {
                key: "s".into(),
                max_usd_micros: m,
            }),
            user: None,
        };
        assert!(
            limits_within(&l(Some(5), None), &l(Some(9), None)),
            "a raise keeps the old work"
        );
        assert!(limits_within(&l(Some(9), None), &l(Some(9), None)));
        assert!(
            limits_within(&l(Some(5), None), &l(None, None)),
            "no cap now fits any"
        );
        assert!(
            !limits_within(&l(Some(10), None), &l(Some(9), None)),
            "a larger cap is refused"
        );
        assert!(
            !limits_within(&l(None, None), &l(Some(9), None)),
            "an uncapped run is refused"
        );
        assert!(limits_within(&l(None, Some(3)), &l(None, Some(4))));
        assert!(!limits_within(&l(None, Some(5)), &l(None, Some(4))));
        assert!(!limits_within(&l(None, None), &l(None, Some(4))));
        let mut other = l(None, Some(3));
        other.scope.as_mut().unwrap().key = "t".into();
        assert!(
            !limits_within(&other, &l(None, Some(4))),
            "another period key is refused"
        );
    }

    fn item(map: &str, index: usize, at: At) -> Branch {
        Branch {
            node: "w".into(),
            at,
            call: None,
            item: Some(Box::new(Item {
                map: map.into(),
                index,
                key: "x".into(),
                value: Value::Null,
                result: None,
            })),
        }
    }

    #[test]
    fn window_counts_unfinished_lower_items_in_item_order() {
        let branches = vec![
            item("m", 3, At::Enter),
            Branch::enter("t"),
            item("m", 1, At::Left),
            item("m", 2, At::Enter),
            item("m", 0, At::Joined),
            item("n", 0, At::Enter),
        ];
        let open = windows(&branches, |map| if map == "m" { 2 } else { 1 });
        assert_eq!(open, vec![false, true, true, true, true, true]);
    }

    #[test]
    fn ready_map_is_the_first_map_whose_items_all_left() {
        let branches = vec![
            Branch::enter("t"),
            item("m", 0, At::Left),
            item("n", 0, At::Left),
            item("m", 1, At::Enter),
            item("n", 1, At::Left),
        ];
        assert_eq!(ready_map(&branches), Some(("n".to_string(), 2)));
        assert_eq!(ready_map(&branches[..2]), Some(("m".to_string(), 1)));
        assert_eq!(ready_map(&branches[..1]), None);
    }

    #[test]
    fn a_kept_tool_write_without_owed_loads_and_an_empty_one_keeps_its_shape() {
        let old = serde_json::json!({"kind": "tool", "output": "x", "usage": Usage::default()});
        let finished: Finished = serde_json::from_value(old.clone()).unwrap();
        let Finished::Tool { owed, .. } = &finished else {
            panic!("a tool write reads as a tool result");
        };
        assert!(owed.is_empty());
        assert_eq!(serde_json::to_value(&finished).unwrap(), old);
    }

    mod asserts {
        use super::*;
        use crate::io::SimpleGraphIo;
        use crate::testing::{FnModel, FnTool, text_reply};
        use crate::workflow::Edge;
        use troupekit_agent::{MemorySource, PersonaLoader, SimpleIo};
        use troupekit_core::inmem::InMemCheckpoints;
        use troupekit_providers::Price;
        use troupekit_tools::ToolOutput;

        const PRICE: Price = Price {
            input_usd_micros_per_mtok: 1_000_000,
            output_usd_micros_per_mtok: 2_000_000,
            verified: true,
            long_context: None,
            search_usd_micros: 0,
            cache_read_usd_micros_per_mtok: None,
            cache_write_usd_micros_per_mtok: None,
        };

        const WRITER: &str = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";

        const FORK: &str = "name = 'f'\nstart = 's'\n[state]\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'a'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

        fn io() -> SimpleGraphIo {
            let mut tools = ToolRegistry::new();
            for name in ["s", "a", "b", "l", "r"] {
                tools
                    .register(FnTool::new(name, |_, _| async {
                        Ok(ToolOutput::text("ok"))
                    }))
                    .unwrap();
            }
            let model = Arc::new(FnModel::new("fake/m", |_| text_reply("ok", 1)));
            let agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
            let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
                "test",
                [("writer.toml".to_string(), WRITER.to_string())],
            ))]);
            SimpleGraphIo::new(Arc::new(agent), personas)
        }

        async fn started(text: &str, limits: Limits) -> (GraphRun, SimpleGraphIo) {
            let io = io();
            let flow = Flow::parse("test/a.toml", text).unwrap();
            let run = GraphRun::start(flow, Map::new(), limits, &io)
                .await
                .unwrap();
            (run, io)
        }

        fn branch(node: &str, at: At, item: Option<(&str, usize, Option<Value>)>) -> Branch {
            Branch {
                node: node.into(),
                at,
                call: None,
                item: item.map(|(map, index, result)| {
                    Box::new(Item {
                        map: map.into(),
                        index,
                        key: "x".into(),
                        value: Value::Null,
                        result,
                    })
                }),
            }
        }

        fn looping(run: &mut GraphRun) {
            run.workflow.edges.push(Edge {
                from: "a".into(),
                to: "e".into(),
                when: Some("x".into()),
            });
        }

        async fn unshared_agent(io: &SimpleGraphIo, run_cap: Option<u64>) -> Branch {
            let persona = io.persona("writer").await.unwrap();
            let limits = Limits {
                run: run_cap,
                ..Limits::default()
            };
            let input = vec![Message::text(Role::User, "Go.")];
            let run = AgentRun::new(&persona, input, limits, io.agent())
                .await
                .unwrap();
            branch(
                "a",
                At::Agent {
                    run: Box::new(run),
                    call_cap: None,
                    run_cap: None,
                    share: None,
                    key: Some("a:agent:0".into()),
                },
                None,
            )
        }

        #[tokio::test]
        async fn even_split_reserves_what_an_unshared_branch_may_still_spend() {
            let cap = Limits {
                run: Some(1_000),
                ..Limits::default()
            };
            let (run, io) = started(FORK, cap).await;
            let mut run = run.with_budget_split(BudgetSplit::Even);
            run.branches = vec![unshared_agent(&io, Some(600)).await];
            assert_eq!(run.unspent(false), 600, "the old branch keeps its run cap");
            assert_eq!(
                run.free(false),
                400,
                "an entering branch splits only the rest"
            );
            let mut entering = 1;
            assert_eq!(run.share(&mut entering), Some(400));
            run.branches = vec![unshared_agent(&io, None).await];
            assert_eq!(
                run.free(false),
                0,
                "an uncapped branch may spend all of the budget"
            );
        }

        #[tokio::test]
        #[should_panic(expected = "state is edited between steps")]
        async fn update_state_mid_step_trips() {
            let (mut run, _) = started(FORK, Limits::default()).await;
            run.status = GraphStatus::Running;
            let _ = run.update_state("x", Value::Null, None);
        }

        #[tokio::test]
        #[should_panic(expected = "every spending branch that enters was counted")]
        async fn share_without_a_counted_branch_trips() {
            let limits = Limits {
                run: Some(100),
                ..Limits::default()
            };
            let (run, _) = started(FORK, limits).await;
            let _ = run.share(&mut 0);
        }

        #[test]
        #[should_panic(expected = "paused branches never get more than the free budget")]
        fn grants_above_free_trip() {
            check_grants(2, 1);
        }

        #[test]
        fn owed_reads_both_shapes_and_refuses_a_bad_op() {
            let usage = Usage {
                cost_usd_micros: 700,
                ..Usage::default()
            };
            let plain = serde_json::to_value(Owed::from(OwedEntry::new("k", usage, Some(3), None)))
                .unwrap();
            assert_eq!(plain.as_array().map(Vec::len), Some(3));
            let with_op = Owed {
                key: "k".into(),
                usage,
                hold: None,
                op: Some("r:1:0@7#0".into()),
                taken: false,
            };
            let value = serde_json::to_value(&with_op).unwrap();
            assert_eq!(serde_json::from_value::<Owed>(value).unwrap(), with_op);
            assert_eq!(serde_json::from_value::<Owed>(plain).unwrap().op, None);
            let max = troupekit_core::store::RECORD_OP_MAX_CHARS;
            for op in [String::new(), "x".repeat(max + 1), "é".repeat(max + 1)] {
                let bad = serde_json::json!(["k", usage, null, op]);
                assert!(serde_json::from_value::<Owed>(bad).is_err());
            }
            let wide = "é".repeat(max);
            assert!(wide.len() > max, "the multi-byte op is over 512 bytes");
            let taken = serde_json::from_value::<Owed>(serde_json::json!(["k", usage, null, wide]));
            assert_eq!(taken.unwrap().op, Some(wide));
        }
        #[tokio::test]
        #[should_panic(expected = "a reserved attempt emits from its range")]
        async fn reservation_off_its_range_trips() {
            let (mut run, io) = started(FORK, Limits::default()).await;
            run.reserve = Some(Reserve {
                step: run.steps + 1,
                branch: 0,
                range: SeqRange {
                    from: run.seq + 5,
                    by: None,
                },
                base: run.seq,
            });
            let store = InMemCheckpoints::default();
            let _ = run.step_with(&io, Some(&store)).await;
        }

        #[test]
        #[should_panic(expected = "one attempt of a step stays inside its seq range")]
        fn seq_past_its_range_trips() {
            check_seq_range(0, SEQ_STRIDE);
        }

        #[tokio::test]
        #[should_panic(expected = "fan-outs nest at most once per node")]
        async fn join_of_too_deep_trips() {
            let (run, _) = started(FORK, Limits::default()).await;
            let _ = run.join_of("s", run.workflow.nodes.len() + 1);
        }

        #[tokio::test]
        #[should_panic(expected = "a fan-out branch leads on by one edge")]
        async fn join_of_on_a_forking_branch_trips() {
            let (mut run, _) = started(FORK, Limits::default()).await;
            looping(&mut run);
            let _ = run.join_of("s", 0);
        }

        #[tokio::test]
        #[should_panic(expected = "fan-outs nest at most once per node")]
        async fn region_too_deep_trips() {
            let (run, _) = started(FORK, Limits::default()).await;
            run.region("s", "j", &mut BTreeSet::new(), run.workflow.nodes.len() + 1);
        }

        #[tokio::test]
        #[should_panic(expected = "a fan-out branch leads on by one edge")]
        async fn region_on_a_forking_branch_trips() {
            let (mut run, _) = started(FORK, Limits::default()).await;
            looping(&mut run);
            run.region("s", "j", &mut BTreeSet::new(), 0);
        }

        #[tokio::test]
        #[should_panic(expected = "every branch of the fan-out ends at its join")]
        async fn region_that_misses_its_join_trips() {
            let (mut run, _) = started(FORK, Limits::default()).await;
            run.workflow.edges.push(Edge {
                from: "e".into(),
                to: "a".into(),
                when: None,
            });
            run.region("s", "zz", &mut BTreeSet::new(), 0);
        }

        #[test]
        #[should_panic(expected = "dropped branches keep their usage")]
        fn usage_lost_on_close_trips() {
            let before = Usage {
                input_tokens: 1,
                output_tokens: 0,
                cost_usd_micros: 5,
                ..Default::default()
            };
            check_kept_usage(&before, &Usage::default());
        }

        #[tokio::test]
        #[should_panic(expected = "a map collects every item exactly once")]
        async fn duplicate_map_items_trip_collect() {
            let (mut run, _) = started(FORK, Limits::default()).await;
            run.branches = vec![
                branch("w", At::Left, Some(("m", 0, Some(Value::Null)))),
                branch("w", At::Left, Some(("m", 0, Some(Value::Null)))),
            ];
            let _ = run.collect_maps();
        }

        #[test]
        #[should_panic(expected = "a map has one branch per item")]
        fn duplicate_map_items_trip_windows() {
            let branches = vec![
                branch("w", At::Enter, Some(("m", 0, None))),
                branch("w", At::Enter, Some(("m", 0, None))),
            ];
            let _ = windows(&branches, |_| 1);
        }

        #[tokio::test]
        #[should_panic(expected = "every kept write belongs to a branch of the step")]
        async fn kept_write_for_no_branch_trips() {
            let (mut run, io) = started(FORK, Limits::default()).await;
            let seq = AtomicU64::new(0);
            let em = Emitter {
                run_id: run.run_id,
                seq: &seq,
                io: io.agent(),
                attempt: 0,
            };
            let mut done = BTreeMap::new();
            done.insert(
                99,
                Finished::Tool {
                    output: Value::Null,
                    usage: Usage::default(),
                    owed: Vec::new(),
                },
            );
            let holds = run.branches.iter().map(|_| None).collect();
            let _ = run.run_branches(&io, &em, None, done, None, holds).await;
        }

        #[tokio::test]
        #[should_panic(expected = "map bodies never set state keys")]
        async fn sets_on_an_item_branch_trip() {
            let text = "name = 'm'\nstart = 'a'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Go.'\nfields = { answer = 'string' }\nsets = { answer = 'out' }\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
            let (mut run, _) = started(text, Limits::default()).await;
            run.branches = vec![branch("a", At::Enter, Some(("m", 0, None)))];
            let node = run.node("a").clone();
            let output = serde_json::json!({"answer": "x"});
            let _ = run.write_sets(&node, 0, &output, &mut Vec::new());
        }

        #[tokio::test]
        #[should_panic(expected = "results are applied in ascending branch index")]
        async fn reduce_out_of_order_trips() {
            let (mut run, _) = started(FORK, Limits::default()).await;
            let r = |branch| Reduced {
                key: "k".into(),
                branch,
                node: "a".into(),
                value: Value::Null,
            };
            let _ = run.reduce(vec![r(1), r(0)]);
        }

        #[tokio::test]
        #[should_panic(expected = "goto agents route on their choice, never by leaving")]
        async fn goto_agent_leaving_trips() {
            let text = "name = 'g'\nstart = 'a'\n[state]\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Pick.'\ngoto = ['l', 'r']\n[[nodes]]\nid = 'l'\nkind = 'tool'\ntool = 'l'\n[[nodes]]\nid = 'r'\nkind = 'tool'\ntool = 'r'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'l'\nto = 'e'\n[[edges]]\nfrom = 'r'\nto = 'e'\n";
            let (mut run, io) = started(text, Limits::default()).await;
            run.branches = vec![branch("a", At::Left, None)];
            let _ = run.settle(&io).await;
        }

        #[test]
        #[should_panic(expected = "kept tool results apply to branches at their tool")]
        fn kept_tool_result_off_its_tool_trips() {
            let mut b = branch("a", At::Joined, None);
            let owed = std::sync::Mutex::new(Vec::new());
            let _ = apply_finished(
                &mut b,
                Finished::Tool {
                    output: Value::Null,
                    usage: Usage::default(),
                    owed: Vec::new(),
                },
                &owed,
            );
        }

        #[tokio::test]
        #[should_panic(expected = "deeper paths are refused before recursing")]
        async fn subflow_path_too_deep_trips() {
            let io = io();
            let flow = Flow::parse("test/a.toml", FORK).unwrap();
            let mut path = vec!["x".to_string(); MAX_SUBFLOW_DEPTH + 2];
            let _ = check_children(&flow, &io, &mut path).await;
        }
    }
}
