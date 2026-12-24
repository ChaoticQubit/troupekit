//! The agent run state machine: states, outcomes, steps, checkpoints and billing.

use crate::budget::{self, Limits};
use crate::dsl::Call;
use crate::error::AgentError;
use crate::eval::{judge_request, judge_verdict, repair_message};
use crate::io::{AgentIo, ModelHandle};
use crate::persona::{
    CacheMatch, CacheSettings, Persona, RunLog, SavedTrace, check_judge, open_trace, valid_model,
    valid_name,
};
use crate::record::{self, Shrink};
use crate::schema::{parse_json, validate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Instant;
use troupekit_context::ContextError;
use troupekit_context::embed::{Embedder, Meter, embed_checked, worst_cost_usd_micros};
use troupekit_core::error::{CoreError, ProviderErrorKind};
use troupekit_core::event::{Event, EventBody, PauseReason, Usage};
use troupekit_core::ids::RunId;
use troupekit_core::join::join_all;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::redact::{RedactConfig, Redactor};
use troupekit_core::store::{
    CacheEntry, Checkpoint, CheckpointStore, Filter, InteractionRow, LedgerId, ReplySource,
    ResponseCache, ToolRow, VectorRecord, VectorStore, check_record_op,
};
use troupekit_providers::{
    CompletionRequest, CompletionResponse, Delta, FailedCall, Price, StopReason,
};
use troupekit_tools::{OwedEntry, StopFlag, ToolContext, ToolError, ToolOutput, valid_tool_name};
use troupekit_trace::{Ctx, Instrumented, Level, Trace, TraceSpec, content, trace, trace_span};

/// Version of the serialized run.
/// [`AgentRun::from_checkpoint`] refuses any other, so a deploy never resumes
/// a run it cannot read.
pub const RUN_FORMAT: u32 = 1;

/// A tool call the model asked for and the run has not answered yet.
/// Kept in the run state, so a resumed run re-runs the whole batch:
/// tool calls are at least once across a crash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingCall {
    /// The call id the model gave.
    pub id: String,
    /// The tool name.
    pub name: String,
    /// The JSON arguments.
    pub arguments: Value,
}

/// Where a run stands. `CallModel`, `CallTools`, `Check` and `Repair` each
/// do one step of work; `Done` and `Failed` are final; `Paused` waits for
/// [`AgentRun::resume`] and then returns to the state in `resume`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunState {
    /// Calls the model next.
    CallModel,
    /// Runs the tool batch the model asked for next.
    CallTools {
        /// The tool calls not answered yet.
        calls: Vec<PendingCall>,
    },
    /// Checks the answer against the output schema and evals next.
    Check {
        /// The model's answer.
        answer: String,
    },
    /// Asks the model for one corrected answer next.
    Repair {
        /// The failed checks.
        errors: Vec<String>,
    },
    /// Finished.
    Done {
        /// The final output: the answer as a JSON string, or the typed
        /// output when the persona has one.
        output: Value,
    },
    /// Failed.
    Failed {
        /// What went wrong.
        error: String,
    },
    /// Waiting for [`AgentRun::resume`].
    Paused {
        /// Why the run waits.
        reason: PauseReason,
        /// The state to return to.
        resume: Box<RunState>,
    },
}

impl RunState {
    fn step_name(&self) -> &'static str {
        match self {
            RunState::CallModel => "call_model",
            RunState::CallTools { .. } => "call_tools",
            RunState::Check { .. } => "check",
            RunState::Repair { .. } => "repair",
            RunState::Done { .. } | RunState::Failed { .. } | RunState::Paused { .. } => {
                unreachable!("only working states take steps")
            }
        }
    }
}

/// What one `step` did. `Continue`: step again. `Retry`: a transient
/// provider or ledger failure left the state unchanged; step again later.
/// `Paused`, `Done` and `Failed` repeat on every further step. A run that
/// owes reports `Retry` instead of them until its cost is recorded.
#[derive(Debug, Clone, PartialEq)]
pub enum StepOutcome {
    /// Step again.
    Continue,
    /// A transient provider or ledger failure; step again later.
    ///
    /// The run may still owe the ledger a call's spend: when that spend is
    /// not recorded yet, a step that ends the run returns `Retry` with the
    /// state already done, failed or paused. Each later step tries to
    /// record that spend, returning `Retry` again while the ledger fails,
    /// and returns the final outcome once it is recorded.
    Retry {
        /// The failure.
        error: String,
        /// The wait the provider asked for, in milliseconds, when it named
        /// one.
        retry_after_ms: Option<u64>,
    },
    /// The run paused; holds why.
    Paused(PauseReason),
    /// The run finished; holds the output.
    Done(Value),
    /// The run failed; holds the reason.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunSpec {
    persona: String,
    model: String,
    system: String,
    tools: Vec<String>,
    evals: Vec<Call>,
    output: Option<Value>,
    max_turns: u32,
    max_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    record: Option<RedactConfig>,
    #[serde(default, skip_serializing_if = "is_default_cache")]
    cache: CacheSettings,
}

/// Leaves default cache settings out of the checkpoint, so a run that
/// sets none saves the same state as before. Input: the settings.
fn is_default_cache(c: &CacheSettings) -> bool {
    *c == CacheSettings::default()
}

/// Where a request's reply lives in the local response cache: the
/// agent's scope, the request's canonical bytes and their index hash.
struct LocalKey {
    scope: String,
    hash: u64,
    key: Vec<u8>,
    similar: Option<SimilarKey>,
}

/// What a lookup by meaning needs: the threshold, the request's text to
/// embed, the exact-match filter on everything else, and the vector once
/// the text is embedded.
struct SimilarKey {
    threshold: f32,
    text: String,
    filter: Filter,
    vector: Option<Vec<f32>>,
}

/// How many nearest entries one search of a lookup by meaning checks.
const SIMILAR_CANDIDATES: usize = 8;

/// Most searches one lookup by meaning runs. Each search after the first
/// follows the deletion of expired near matches, so expired entries do
/// not hide a live one below them.
const SIMILAR_ROUNDS: usize = 4;

/// How many expired similar entries one batch of the sweep takes.
const EXPIRED_VECTORS_BATCH: usize = 64;

/// Most batches one stored reply sweeps before it leaves the rest of the
/// expired similar entries, and the prune, to the next stored reply.
const EXPIRED_VECTORS_ROUNDS: usize = 16;

/// The key prefix of every entry stored for matching by meaning.
const SIMILAR_PREFIX: &str = "similar:";

/// How long a handed entry may be recorded or handed again: one day less
/// than the 30 days the SQLite and Postgres stores keep an ended hold, so
/// `record_held` still finds the hold and counts the key at most once. The
/// day also covers clock skew between the app and its ledger (the SQLite
/// store clock, the Postgres database clock); more than a day can re-count.
const HANDED_MAX_AGE_MS: i64 = 29 * 24 * 3_600_000;

/// One cost this run owes: the ledger key, the usage, the id of the hold
/// that covers it, the clock time in ms it was spent (`None` for an entry
/// a 0.4 checkpoint saved without one), the record-once `op` of the call
/// that spent it (`call_op`, saved, so a restore records it under the same
/// op), and the `slot` that `stamp_ops` gives it at a step start, which
/// names the op of a hold-less entry saved without one. Saved as an array
/// without `slot`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "OwedSaved", into = "OwedSaved")]
struct Owed {
    key: String,
    usage: Usage,
    hold: Option<u64>,
    at_ms: Option<i64>,
    op: Option<String>,
    slot: Option<(u64, usize)>,
}

/// The model call a step has admitted and is awaiting: the estimate the
/// call was admitted at, `extra_calls` included, the id of the store hold
/// that covers it, the record-once `op` a hold-less call is billed under
/// and the clock time in ms it started. A step dropped in the call leaves
/// it set; the next `step` or `settle_owed` bills the estimate, and a
/// checkpoint saves it as the owed entries that bill makes, so no saved
/// field is new. A normal reply or failure takes it back and bills under
/// the same op. It keeps the period keys it was admitted under, so a
/// change to the run's limits before the debt is billed does not move it to
/// keys its hold does not cover.
#[derive(Debug, Clone, PartialEq)]
struct InFlight {
    estimate: u64,
    keys: Vec<String>,
    hold: Option<u64>,
    op: Option<String>,
    at_ms: i64,
}

/// How many entries of the owed list saved at step `.0` this run has
/// recorded since, in memory only: a step cut inside its settle leaves
/// the run at that step, and the entries left keep their index in the
/// saved list. Two runs compare equal whatever it holds.
#[derive(Debug, Clone, Copy, Default)]
struct Taken(Option<(u64, usize)>);

impl PartialEq for Taken {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl PartialEq for Owed {
    fn eq(&self, other: &Owed) -> bool {
        (&self.key, self.usage, self.hold, self.at_ms)
            == (&other.key, other.usage, other.hold, other.at_ms)
    }
}

/// The `stop` of a `model.call` record: a reason this framework names, in
/// clear, and the provider's own word as content.
fn stop_value(stop: &StopReason) -> troupekit_trace::Value {
    let text = format!("{stop:?}");
    match stop {
        StopReason::Other(_) => content(text),
        StopReason::EndTurn
        | StopReason::ToolUse
        | StopReason::MaxTokens
        | StopReason::Refusal
        | StopReason::PauseTurn => text.into(),
    }
}

/// The `persona` of a record: in clear when the name passes [`valid_name`],
/// else as content, since a restored checkpoint can hold any text.
fn persona_value(name: &str) -> troupekit_trace::Value {
    if valid_name(name) {
        name.into()
    } else {
        content(name)
    }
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

/// A judge's model selector in a record: in clear when it passes
/// [`valid_model`], the rule a persona is parsed under, else as content.
fn selector_value(selector: &str) -> troupekit_trace::Value {
    if valid_model(selector) {
        selector.into()
    } else {
        content(selector)
    }
}

/// A model's id in a record: in clear when each of its comma-joined parts
/// passes [`valid_model`], as the id of a fallback chain does, else as
/// content.
fn model_value(id: &str) -> troupekit_trace::Value {
    if id.split(',').all(valid_model) {
        id.into()
    } else {
        content(id)
    }
}

/// The record-once op of the hold-less entry at `index` of the owed list
/// of run `run_id` as it stands at the start of step `steps`: the id
/// 0.4.3 derives too, so a checkpoint either line saved dedups the same.
/// Output: the op.
fn op_at(run_id: RunId, steps: u64, index: usize) -> String {
    format!("{run_id}@{steps}#{index}")
}

/// A record-once op for one call of run `run_id` that no other call ever
/// takes, not even the same step run again after a lost save: the run id
/// and a fresh time-ordered id. Output: the op, 73 characters.
fn call_op(run_id: RunId) -> String {
    let op = format!("{run_id}/{}", RunId::new());
    assert_eq!(op.len(), 73, "two hyphenated ids and a slash");
    op
}

impl Owed {
    /// The entry as key, usage and hold id, the shape `owed` and
    /// `take_owed` return. Output: the tuple.
    fn tuple(&self) -> (String, Usage, Option<u64>) {
        (self.key.clone(), self.usage, self.hold)
    }
}

/// The saved form of `Owed`: five items with the spend time and the
/// call's record-once op, four with the spend time for an entry saved
/// without an op, or the three a 0.4 checkpoint wrote, which a run with no
/// known time writes back unchanged. Read in that order.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum OwedSaved {
    Op(String, Usage, Option<u64>, i64, String),
    At(String, Usage, Option<u64>, i64),
    Untimed(String, Usage, Option<u64>),
}

impl From<OwedSaved> for Owed {
    fn from(saved: OwedSaved) -> Owed {
        let (key, usage, hold, at_ms, op) = match saved {
            OwedSaved::Op(key, usage, hold, at, op) => (key, usage, hold, Some(at), Some(op)),
            OwedSaved::At(key, usage, hold, at) => (key, usage, hold, Some(at), None),
            OwedSaved::Untimed(key, usage, hold) => (key, usage, hold, None, None),
        };
        Owed {
            key,
            usage,
            hold,
            at_ms,
            op,
            slot: None,
        }
    }
}

impl From<Owed> for OwedSaved {
    fn from(o: Owed) -> OwedSaved {
        match (o.at_ms, o.op) {
            (Some(at), Some(op)) => OwedSaved::Op(o.key, o.usage, o.hold, at, op),
            (Some(at), None) => OwedSaved::At(o.key, o.usage, o.hold, at),
            (None, op) => {
                assert!(op.is_none(), "an entry with a call op has its spend time");
                OwedSaved::Untimed(o.key, o.usage, o.hold)
            }
        }
    }
}

/// One debt this run handed its caller: the key, the usage, the id of the
/// hold that covers it, and the clock time in ms it was spent, or handed
/// when that is unknown; `None` for an entry an earlier 0.5 build saved
/// without one. Saved as an array.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "HandedSaved", into = "HandedSaved")]
struct Handed {
    key: String,
    usage: Usage,
    hold: u64,
    at_ms: Option<i64>,
}

/// The saved form of `Handed`: four items with the hand-over time, or the
/// three an earlier 0.5 build wrote. Read in that order.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum HandedSaved {
    At(String, Usage, u64, i64),
    Untimed(String, Usage, u64),
}

impl From<HandedSaved> for Handed {
    fn from(saved: HandedSaved) -> Handed {
        match saved {
            HandedSaved::At(key, usage, hold, at) => Handed {
                key,
                usage,
                hold,
                at_ms: Some(at),
            },
            HandedSaved::Untimed(key, usage, hold) => Handed {
                key,
                usage,
                hold,
                at_ms: None,
            },
        }
    }
}

impl From<Handed> for HandedSaved {
    fn from(h: Handed) -> HandedSaved {
        match h.at_ms {
            Some(at) => HandedSaved::At(h.key, h.usage, h.hold, at),
            None => HandedSaved::Untimed(h.key, h.usage, h.hold),
        }
    }
}

/// One agent run as plain serializable data: the persona snapshot, the
/// conversation, the state, counters, usage and the event sequence. The
/// host calls [`AgentRun::step`] and saves [`AgentRun::checkpoint`] after
/// every step, or lets [`drive`] do both.
///
/// # Examples
///
/// A run restored from its checkpoint goes on where it was saved; the
/// crate root shows a whole run with [`drive`].
///
/// ```
/// # use async_trait::async_trait;
/// # use std::sync::Arc;
/// # use troupekit_core::error::ProviderError;
/// # use troupekit_core::event::Usage;
/// # use troupekit_core::message::{Message, Role};
/// # use troupekit_providers::{CompletionRequest, CompletionResponse, Delta, Model, Price, StopReason};
/// # use troupekit_tools::ToolRegistry;
/// use troupekit_agent::{AgentRun, Limits, Persona, SimpleIo, StepOutcome};
/// # struct Hello;
/// # #[async_trait]
/// # impl Model for Hello {
/// #     fn id(&self) -> &str {
/// #         "fake/m"
/// #     }
/// #     async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
/// #         let usage = Usage { input_tokens: 10, output_tokens: 5, cost_usd_micros: 0, ..Usage::default() };
/// #         Ok(CompletionResponse {
/// #             message: Message::text(Role::Assistant, "hello"),
/// #             usage,
/// #             stop: StopReason::EndTurn,
/// #         })
/// #     }
/// #     async fn stream(
/// #         &self,
/// #         req: &CompletionRequest,
/// #         _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
/// #     ) -> Result<CompletionResponse, ProviderError> {
/// #         self.complete(req).await
/// #     }
/// # }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), troupekit_agent::AgentError> {
/// # let price = Price {
/// #     input_usd_micros_per_mtok: 1_000_000,
/// #     output_usd_micros_per_mtok: 2_000_000,
/// #     verified: true,
/// #     long_context: None,
/// #     search_usd_micros: 0,
/// #     cache_read_usd_micros_per_mtok: None,
/// #     cache_write_usd_micros_per_mtok: None,
/// # };
/// # let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", Arc::new(Hello), price);
/// let text = "name = 'helper'\ndisplay_name = 'Helper'\nrole = 'Greets.'\n\
///             goal = 'Say hello.'\ninstructions = 'Be brief.'\nmodel = 'fake/m'\n";
/// let persona = Persona::parse("helper.toml", text)?;
/// let input = vec![Message::text(Role::User, "Hi")];
/// let run = AgentRun::new(&persona, input, Limits::default(), &io).await?;
/// let saved = run.checkpoint();
/// assert_eq!(saved.step, 0);
///
/// let mut run = AgentRun::from_checkpoint(&saved)?;
/// while run.step(&io).await == StepOutcome::Continue {}
/// assert_eq!(run.step(&io).await, StepOutcome::Done("hello".into()));
/// assert_eq!(run.usage().cost_usd_micros, 20);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRun {
    format: u32,
    run_id: RunId,
    spec: RunSpec,
    limits: Limits,
    messages: Vec<Message>,
    state: RunState,
    model_calls: u32,
    repaired: bool,
    usage: Usage,
    seq: u64,
    steps: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    retries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace: Option<SavedTrace>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    host_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<(RunId, u64)>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    replies: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unrecorded_rows: Vec<Unrecorded>,
    #[serde(skip)]
    record_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unrecorded: Vec<Owed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    handed: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    handed_out: Vec<Handed>,
    #[serde(skip)]
    passed: Vec<u64>,
    #[serde(skip)]
    kept: KeptHolds,
    #[serde(skip)]
    taken: Taken,
    #[serde(skip)]
    last_embed: EmbedMemo,
    #[serde(skip)]
    in_flight: Option<InFlight>,
    #[serde(skip)]
    parked: ParkedHold,
    #[serde(skip)]
    stop: RunStop,
    #[serde(skip)]
    log: RunLog,
    #[serde(skip)]
    why: Why,
}

/// The code of the run's last failure, for trace records. It is never saved
/// and takes no part in comparing runs.
#[derive(Debug, Clone, Default)]
struct Why(Option<&'static str>);

impl PartialEq for Why {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// The stop flag a host gives a run, passed to the tools it calls. Kept in
/// this process only, never saved; two runs compare equal whatever it holds.
#[derive(Debug, Clone, Default)]
struct RunStop(StopFlag);

impl PartialEq for RunStop {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// The last text this run embedded for a lookup by meaning, keyed by the
/// embedder's id and size, with its vector, so the model calls of one
/// tool loop embed the same user text once. Kept in this process only: a
/// restored run embeds once more. Two runs compare equal whatever it holds.
#[derive(Debug, Clone, Default)]
struct EmbedMemo(Option<(String, usize, String, Vec<f32>)>);

impl PartialEq for EmbedMemo {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// The reservations of calls whose cost the ledger has not taken yet,
/// held in this process until `settle` records the cost. A clone starts
/// empty, so only the original run releases them, and two runs compare
/// equal whatever they hold.
#[derive(Debug, Default)]
struct KeptHolds(Vec<budget::Reservation>);

impl Clone for KeptHolds {
    fn clone(&self) -> Self {
        KeptHolds::default()
    }
}

/// The reservation of the model call in flight, parked on the run so a
/// step dropped in the call does not release it. `absorb_in_flight` moves
/// it to the kept holds. A clone starts empty, and two runs compare equal
/// whatever they hold.
#[derive(Debug, Default)]
struct ParkedHold(Option<budget::Reservation>);

impl Clone for ParkedHold {
    fn clone(&self) -> Self {
        ParkedHold::default()
    }
}

impl PartialEq for ParkedHold {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// The in-process holds of calls whose cost a caller took over with
/// `take_owed_with_holds`, kept by that caller until it records the cost,
/// so a concurrent run in this process still sees the spend held. A clone
/// starts empty, so only the original releases them; dropping releases.
#[derive(Debug, Default)]
pub struct OwedHolds {
    _held: Vec<budget::Reservation>,
}

impl Clone for OwedHolds {
    fn clone(&self) -> Self {
        OwedHolds::default()
    }
}

impl PartialEq for KeptHolds {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A record row the store refused, kept in the checkpoint so the next
/// step writes it before anything else and the billed call that produced
/// it is never made again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Unrecorded {
    Call(InteractionRow),
    Tool(ToolRow),
}

/// Leaves a zero reply count out of the checkpoint, so a run without the
/// record saves the same state as before. Input: the count.
fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// Tells serde to leave a zero retry count out of the checkpoint, so a
/// run that never retried saves the same state as before the count.
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Ends hold `reservation` after its call's cost is recorded, tracing a
/// failed store release; the store then expires the hold.
async fn release(io: &dyn AgentIo, reservation: budget::Reservation) {
    if let Err(e) = reservation.release(io.ledger()).await {
        ledger_failed("budget.release", &e);
    }
}

/// Traces the ledger failure `e` as the event `name`, its text as content.
fn ledger_failed(name: &'static str, e: &CoreError) {
    trace!(
        level: Level::Error,
        Trace::Budget,
        name,
        ok = false,
        reason = e.code(),
        error = content(e.to_string()),
    );
}

/// Makes one tool call of a step under its `tool.call` span, which ends
/// failed with a fixed reason when the call was refused or did not succeed.
/// A tool the persona does not list is not called, and its name is content;
/// a listed one is named as [`tool_value`] allows.
async fn call_traced(
    io: &dyn AgentIo,
    pending: &PendingCall,
    allowed: bool,
    ctx: &ToolContext,
    key: String,
) -> ToolOutput {
    let name = if allowed {
        tool_value(&pending.name)
    } else {
        content(pending.name.as_str())
    };
    let mut span = trace_span!(
        Trace::Tools,
        "tool.call",
        name = name,
        call_id = content(pending.id.as_str()),
        call = key,
        args = content(pending.arguments.to_string()),
    );
    let (out, reason) = if allowed {
        let call = io
            .tools()
            .call(&pending.name, pending.arguments.clone(), ctx);
        let result = span.instrument(call).await;
        let reason = match &result {
            Ok(out) => out.is_error.then_some("tool_error"),
            Err(e) => Some(ToolError::code(e)),
        };
        (ToolOutput::from_result(result), reason)
    } else {
        let refusal = format!("tool `{}` is not allowed for this agent", pending.name);
        (ToolOutput::error(refusal), Some("not_allowed"))
    };
    if let Some(reason) = reason {
        span.fail("tool call failed");
        span.record("reason", reason);
    }
    if span.is_enabled() {
        span.record("is_error", out.is_error);
        span.record("output", content(out.content.as_str()));
    }
    out
}

/// Returns the fixed code of an embedding failure for trace records.
fn embed_code(error: &ContextError) -> &'static str {
    match error {
        ContextError::Core(e) => e.code(),
        ContextError::Invalid(_) => "invalid_input",
        ContextError::Embed(_) => "embed",
    }
}

/// Traces the question embedding a cache lookup went without, as the event
/// `name`, with its fixed reason and the failure's text as content.
fn embed_skipped(name: &'static str, reason: &'static str, error: String) {
    trace!(
        level: Level::Warn,
        Trace::Agents,
        name,
        reason = reason,
        error = content(error)
    );
}

/// What [`shared_cache_warning`] says after the persona file, and all that
/// its record says.
const SHARED_CACHE: &str = "cache.match similar is on with no user or scope key, so cached answers may be shared across users; set a user or scope limit key, or turn similar matching off";

/// The warning for a local cache that matches by meaning under `limits`
/// with neither a user key nor a scope key: such a cache is shared by
/// every caller of the agent, so one user's answer may be served to
/// another. Input: the persona and the run's limits. Output: the warning
/// naming the setting and the fix, or `None`.
pub fn shared_cache_warning(persona: &Persona, limits: &Limits) -> Option<String> {
    let similar = matches!(persona.cache.matching, CacheMatch::Similar(_));
    let keyed = limits.user.is_some() || limits.scope.is_some();
    (similar && persona.cache.mode.uses_local() && !keyed)
        .then(|| format!("{}: {SHARED_CACHE}", persona.source))
}

/// Refuses a cache TTL a step would panic on. Output: why, naming the
/// setting.
fn check_ttl(cache: CacheSettings) -> Result<(), String> {
    if cache.ttl_ms.is_some_and(|ttl| i64::try_from(ttl).is_err()) {
        return Err(format!("cache.ttl is above {} ms", i64::MAX));
    }
    Ok(())
}

/// Refuses only the `judge` arguments a step panics on: a criterion that is
/// not a string or a minimum score that is not a number. A restored run keeps
/// every other call an older release ran; [`check_judge`] holds new runs to
/// what a persona file may declare.
fn check_judge_readable(call: &Call) -> Result<(), String> {
    let readable = call.args.first().is_some_and(Value::is_string)
        && call.args.get(1).and_then(Value::as_f64).is_some();
    if call.name == "judge" && !readable {
        return Err("judge needs a criteria string and a min_score number".into());
    }
    Ok(())
}

/// The highest `steps`, `seq` and `replies` a checkpoint loads with. A run
/// adds one to a counter per step, event or reply, so no real run comes near
/// it, and a run loaded at it can count about as far again before a counter
/// passes `i64::MAX`, the highest step a SQL store holds.
const MAX_COUNTER: u64 = 1 << 62;

/// Returns the retry of a step that could not record a call's cost: the
/// run waits with its state unchanged, so no paid call is made again.
fn unrecorded_retry(error: &CoreError) -> StepOutcome {
    StepOutcome::Retry {
        error: format!("usage ledger: {error}"),
        retry_after_ms: None,
    }
}

impl AgentRun {
    /// Starts a run of `persona` on `input` under `limits` tightened by the
    /// persona budget. Checks before any model call that every tool, eval and
    /// model it names is available in `io`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Setup`] naming the persona file when `input` is
    /// empty, the instructions are not loaded, a tool or eval is not
    /// registered, `cache.ttl` is above `i64::MAX` milliseconds, a `judge`
    /// eval has arguments no persona file may declare, or `io` serves no
    /// model for the persona or a judge.
    pub async fn new(
        persona: &Persona,
        input: Vec<Message>,
        limits: Limits,
        io: &dyn AgentIo,
    ) -> Result<AgentRun, AgentError> {
        let setup = |m: String| AgentError::Setup(format!("{}: {m}", persona.source));
        if input.is_empty() {
            return Err(setup("a run needs at least one input message".into()));
        }
        if persona.instructions.trim().is_empty() {
            return Err(setup("instructions are not loaded".into()));
        }
        check_ttl(persona.cache)
            .and_then(|()| persona.evals.iter().try_for_each(check_judge))
            .map_err(&setup)?;
        if let Some(t) = persona.tools.iter().find(|t| io.tools().get(t).is_none()) {
            return Err(setup(format!("tool `{t}` is not registered")));
        }
        if let Some(schema) = &persona.output {
            troupekit_tools::compile_schema(schema)
                .map_err(|e| setup(format!("output schema: {e}")))?;
        }
        let mut models = vec![persona.model.clone()];
        for e in &persona.evals {
            if e.name == "judge" {
                models.extend(e.args.get(2).and_then(Value::as_str).map(str::to_string));
            } else if io.evals().get(&e.name).is_none() {
                return Err(setup(format!("eval `{}` is not registered", e.name)));
            }
        }
        for m in &models {
            io.model(m).await.map_err(|e| setup(e.to_string()))?;
        }
        let cache = persona.cache;
        if shared_cache_warning(persona, &limits).is_some() {
            trace!(
                level: Level::Warn,
                Trace::Agents,
                "cache.shared_across_users",
                persona = persona_value(&persona.name),
                warning = SHARED_CACHE
            );
        }
        if let CacheMatch::Similar(threshold) = cache.matching {
            if !(0.0..=1.0).contains(&threshold) {
                return Err(setup(format!(
                    "cache.match similar = {threshold} is outside 0.0 to 1.0"
                )));
            }
            let Some(embedder) = io.cache_embedder() else {
                return Err(setup(
                    "cache.match similar needs an embedder; none is configured".into(),
                ));
            };
            let Some(vectors) = io.cache_vectors() else {
                return Err(setup(
                    "cache.match similar needs a vector store; none is configured".into(),
                ));
            };
            if embedder.dims() != vectors.dims() {
                return Err(setup(format!(
                    "cache.match similar: the embedder gives {} dimensions but the vector store holds {}",
                    embedder.dims(),
                    vectors.dims()
                )));
            }
        }
        if cache.mode.uses_local() {
            let missing = match (persona.record.is_some(), cache.ttl_ms.is_some()) {
                (false, _) => Some("the record is off"),
                (true, false) => Some("cache.ttl is not set"),
                (true, true) => None,
            };
            match missing {
                Some(why) => trace!(
                    Trace::Agents,
                    "cache.local_inactive",
                    persona = persona_value(&persona.name),
                    missing = why
                ),
                None if io.response_cache().is_none() => {
                    return Err(setup(
                        "the local cache is on but the host gives no response cache store".into(),
                    ));
                }
                None => {}
            }
        }
        if let Some(config) = &persona.record {
            Redactor::new(config).map_err(|e| setup(format!("record.redact: {e}")))?;
            if io.interactions().is_none() {
                return Err(setup(
                    "record is on but the host gives no interaction store".into(),
                ));
            }
        }
        Ok(AgentRun {
            format: RUN_FORMAT,
            run_id: RunId::new(),
            spec: RunSpec {
                persona: persona.name.clone(),
                model: persona.model.clone(),
                system: persona.system_prompt(),
                tools: persona.tools.clone(),
                evals: persona.evals.clone(),
                output: persona.output.clone(),
                max_turns: persona.max_turns,
                max_tokens: persona.max_tokens,
                record: persona.record.clone(),
                cache: persona.cache,
            },
            limits: limits.with_budget(&persona.budget),
            messages: input,
            state: RunState::CallModel,
            model_calls: 0,
            repaired: false,
            usage: Usage::default(),
            seq: 0,
            steps: 0,
            retries: 0,
            retry_at_ms: None,
            trace: None,
            host_failed: false,
            parent: None,
            replies: 0,
            unrecorded_rows: Vec::new(),
            record_error: None,
            unrecorded: Vec::new(),
            handed: Vec::new(),
            handed_out: Vec::new(),
            passed: Vec::new(),
            kept: KeptHolds::default(),
            taken: Taken::default(),
            last_embed: EmbedMemo::default(),
            in_flight: None,
            parked: ParkedHold::default(),
            stop: RunStop::default(),
            log: RunLog::default(),
            why: Why::default(),
        })
    }

    /// Gives the run the host's stop flag, which every tool call of the run
    /// carries on its [`ToolContext`], so a tool that runs work of its own
    /// stops between its steps once the host sets it. The run never reads
    /// the flag itself and never saves it.
    pub fn set_stop(&mut self, stop: StopFlag) {
        self.stop = RunStop(stop);
    }

    /// Replaces the id of a run that has not stepped yet, such as a member
    /// run whose id is derived from the call that started it.
    /// Returns the run.
    pub fn with_run_id(mut self, run_id: RunId) -> AgentRun {
        assert_eq!(self.steps, 0, "only a fresh run takes a new id");
        assert_eq!(self.seq, 0, "only a run without events takes a new id");
        self.run_id = run_id;
        self
    }

    /// Copies this run under a new run id: steps and the event sequence
    /// restart at 0; messages, state, counters and usage are kept; the
    /// parent is this run at its current step. Spend the parent still owes
    /// the ledger stays with the parent, so it is recorded once; a model call
    /// the parent's dropped step left in flight counts in the copy's usage at
    /// its estimate, as a checkpoint of the parent would. Tool calls
    /// of the copy get new idempotency keys, which contain the run id. The
    /// copy opens its own log trace.
    /// Returns the copy.
    pub fn fork(&self) -> AgentRun {
        let mut child = self.clone();
        child.run_id = RunId::new();
        child.steps = 0;
        child.seq = 0;
        child.parent = Some((self.run_id, self.steps));
        child.log = RunLog::default();
        child.unrecorded.clear();
        if let Some(flight) = self.in_flight.as_ref() {
            child.usage += Usage {
                cost_usd_micros: flight.estimate,
                ..Usage::default()
            };
        }
        child.in_flight = None;
        child.parked = ParkedHold::default();
        child.unrecorded_rows.clear();
        child.taken = Taken::default();
        child.replies = 0;
        child.handed.clear();
        child.handed_out.clear();
        assert_ne!(child.run_id, self.run_id, "a fork has its own run id");
        assert!(!child.owes(), "the parent alone records what it owes");
        assert_eq!(
            child.messages, self.messages,
            "a fork keeps the conversation"
        );
        child
    }

    /// Forks the run saved in `cp`, keeps its first `index` messages, adds
    /// the user message `input` and leaves the fork ready for a model call.
    /// The cut follows a user or tool message with every earlier tool call
    /// answered, so it never splits a tool exchange. The fork's turn count is
    /// the assistant turns kept, its retries and host failure are cleared,
    /// and its usage stays the source's, so spend caps count the whole
    /// history. Returns the fork, or `Setup` for a bad cut or input and
    /// `Checkpoint` for a bad checkpoint.
    pub fn fork_at_message(
        cp: &Checkpoint,
        index: usize,
        input: Option<Message>,
    ) -> Result<AgentRun, AgentError> {
        let source = AgentRun::from_checkpoint(cp)?;
        let bad = |m: &str| Err(AgentError::Setup(format!("fork at message {index}: {m}")));
        if index == 0 || index > source.messages.len() {
            let range = format!("index must be 1 to {}", source.messages.len());
            return bad(&range);
        }
        if !matches!(source.messages[index - 1].role, Role::User | Role::Tool) {
            return bad("the cut must follow a user or tool message");
        }
        if let Some(id) = unanswered_call(&source.messages[..index]) {
            return bad(&format!("the cut leaves tool call `{id}` without a result"));
        }
        if input.as_ref().is_some_and(|m| m.role != Role::User) {
            return bad("input must be a user message");
        }
        let kept = &source.messages[..index];
        let answered: Vec<&str> = kept
            .iter()
            .flat_map(|m| &m.parts)
            .filter_map(|p| match p {
                ContentPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        if let Some((id, _, _)) = kept
            .iter()
            .flat_map(|m| m.tool_calls())
            .find(|(id, _, _)| !answered.contains(id))
        {
            return bad(&format!("tool call `{id}` would lose its result"));
        }
        let mut child = source.fork();
        child.messages.truncate(index);
        child.messages.extend(input);
        child.state = RunState::CallModel;
        child.repaired = false;
        let turns = child
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        child.model_calls = u32::try_from(turns)
            .unwrap_or(u32::MAX)
            .min(source.model_calls);
        child.retries = 0;
        child.retry_at_ms = None;
        child.host_failed = false;
        assert!(child.messages.len() >= index, "the fork keeps the cut");
        assert!(
            child.messages.len() <= index + 1,
            "the fork adds at most one message"
        );
        Ok(child)
    }

    /// Returns the period keys this run records its spend under.
    /// Empty without scope and user limits.
    /// A member tool reports these when it shares its caller's ledger.
    pub(crate) fn period_keys(&self) -> Vec<String> {
        budget::period_keys(&self.limits)
    }

    /// Returns the run and step this run was forked from, if any.
    /// A run started with `new` has no parent.
    /// The parent's checkpoints are never changed by a fork.
    pub fn parent(&self) -> Option<(RunId, u64)> {
        self.parent
    }

    /// Restores a run from `cp`. Returns `Checkpoint` when the state does
    /// not parse, has unknown fields or does not match the checkpoint's run
    /// id and step, or when the run has another `RUN_FORMAT`, unsafe trace
    /// settings, an owed op outside `check_record_op`'s bounds, a setting or
    /// state a step would panic on, a hold handed twice or a counter above
    /// its bound. A refusal of a run that owes spend also names how many
    /// entries are owed and their sum, which no ledger has recorded.
    pub fn from_checkpoint(cp: &Checkpoint) -> Result<AgentRun, AgentError> {
        let run: AgentRun = serde_json::from_value(cp.state.clone())
            .map_err(|e| AgentError::Checkpoint(format!("run {}: {e}", cp.run_id)))?;
        let header = run.run_id == cp.run_id && run.steps == cp.step;
        run.load_fault()
            .and_then(|()| match header {
                true => Ok(()),
                false => Err("checkpoint header does not match its state".into()),
            })
            .map_err(|why| run.refused(why))?;
        Ok(run)
    }

    /// Checks a run that was read from saved state, for
    /// [`AgentRun::from_checkpoint`] and for a graph that holds agent runs.
    ///
    /// # Errors
    ///
    /// Returns `Checkpoint` for every refusal
    /// [`AgentRun::from_checkpoint`] lists for the run itself. It does not
    /// name what the run owes: the caller does, for the run it holds.
    #[doc(hidden)]
    pub fn check_loaded(&self) -> Result<(), AgentError> {
        self.load_fault().map_err(AgentError::Checkpoint)
    }

    /// Why this run must not be stepped, if it must not.
    fn load_fault(&self) -> Result<(), String> {
        let id = self.run_id;
        if self.format != RUN_FORMAT {
            return Err(format!("run format {} is not {RUN_FORMAT}", self.format));
        }
        if let Some(saved) = &self.trace {
            saved.check_loaded()?;
        }
        for op in self.unrecorded.iter().filter_map(|o| o.op.as_deref()) {
            check_record_op(op).map_err(|e| format!("run {id}: a saved owed op: {e}"))?;
        }
        check_ttl(self.spec.cache)
            .and_then(|()| self.spec.evals.iter().try_for_each(check_judge_readable))
            .map_err(|e| format!("run {id}: {e}"))?;
        let mut state = &self.state;
        while let RunState::Paused { resume, .. } = state {
            state = resume;
        }
        match state {
            RunState::CallTools { calls } if calls.is_empty() => {
                return Err(format!("run {id}: a tool step without a call"));
            }
            RunState::Repair { errors } if errors.is_empty() => {
                return Err(format!("run {id}: a repair without a failed check"));
            }
            _ => {}
        }
        let mut handed = std::collections::HashSet::new();
        if !self.handed.iter().all(|hold| handed.insert(hold)) {
            return Err(format!("run {id}: a hold handed twice"));
        }
        let counters = [
            ("steps", self.steps),
            ("seq", self.seq),
            ("replies", self.replies),
        ];
        match counters.iter().find(|(_, count)| *count > MAX_COUNTER) {
            Some((name, _)) => Err(format!("run {id}: {name} is above {MAX_COUNTER}")),
            None => Ok(()),
        }
    }

    /// The `Checkpoint` error for `why`. A run that owes spend adds the count
    /// and the sum, and nothing else it saved.
    fn refused(&self, why: String) -> AgentError {
        let entries = self.owed().len();
        AgentError::Checkpoint(match entries {
            0 => why,
            _ => format!(
                "{why}; this checkpoint lists {entries} owed entries of {} micro-USD, one \
                 for each call and ledger key",
                self.owed_micros()
            ),
        })
    }

    /// The sum of what the run owes, capped at `u64::MAX`.
    pub(crate) fn owed_micros(&self) -> u64 {
        self.owed().iter().fold(0, |sum, (_, usage, _)| {
            sum.saturating_add(usage.cost_usd_micros)
        })
    }

    /// Snapshots the run for a [`CheckpointStore`]: step 0 before the first
    /// step, then one more after each step, whatever its outcome.
    ///
    /// A model call whose step was dropped is saved as owed at its
    /// estimate, so a restored run bills it as the live run would.
    pub fn checkpoint(&self) -> Checkpoint {
        let state = if self.in_flight.is_some() {
            let mut billed = self.clone();
            billed.absorb_in_flight();
            serde_json::to_value(&billed)
        } else {
            serde_json::to_value(self)
        };
        Checkpoint {
            run_id: self.run_id,
            step: self.steps,
            state: state.expect("run state serializes"),
        }
    }

    /// Returns how many steps of this run ended in `Retry`, over its whole
    /// life: the count is saved in every checkpoint, so a host's retry cap
    /// holds across resumes. Checkpoints from before the field load as 0.
    pub fn retries(&self) -> u32 {
        self.retries
    }

    /// Returns when the host may step again after a `Retry`, in Unix
    /// milliseconds on the io clock, as set by [`AgentRun::set_retry_at_ms`]. `None`
    /// when no wait is pending. Saved in every checkpoint, so a wait
    /// holds across resumes; checkpoints from before the field load `None`.
    pub fn retry_at_ms(&self) -> Option<i64> {
        self.retry_at_ms
    }

    /// Records the retry wait the host chose after a `Retry` outcome, or
    /// clears it with `None`, in Unix milliseconds on the io clock. The run
    /// never reads it; the host honors it.
    pub fn set_retry_at_ms(&mut self, at_ms: Option<i64>) {
        self.retry_at_ms = at_ms;
    }

    /// Reports whether a host model failed this run in its own callback: its
    /// model call ended in [`ProviderErrorKind::Host`]. Set from the error kind,
    /// never from its text, and saved in every checkpoint.
    pub fn host_failed(&self) -> bool {
        self.host_failed
    }

    /// Returns the fixed code of the failure this value saw last, `failed`
    /// when it saw none, as after a restore.
    #[doc(hidden)]
    pub fn failure_code(&self) -> &'static str {
        self.why.0.unwrap_or("failed")
    }

    /// Returns why a model call ended in `outcome` without a reply. A retry
    /// no model failure asked for is the ledger's.
    fn incomplete_code(&self, outcome: &StepOutcome) -> &'static str {
        match outcome {
            StepOutcome::Paused(PauseReason::Budget { limit }) => budget::refusal_codes(limit).0,
            StepOutcome::Paused(_) => "over_budget",
            StepOutcome::Retry { .. } => self.why.0.unwrap_or("store"),
            StepOutcome::Continue | StepOutcome::Done(_) | StepOutcome::Failed(_) => {
                self.failure_code()
            }
        }
    }

    /// Returns true while a call's cost is not yet in the ledger: the
    /// next `step` records it before anything else, even on a run that is
    /// done, failed or paused. A restored checkpoint keeps it.
    /// A call's debt is durable once its step is saved: a lost save loses it;
    /// the rerun records its own. A model call whose step was dropped counts
    /// as owed at its estimate.
    pub fn owes(&self) -> bool {
        !self.unrecorded.is_empty() || self.in_flight.as_ref().is_some_and(|f| f.estimate > 0)
    }

    /// Returns true while an interaction record row the store refused
    /// waits for the next `step` to write it. Read only.
    pub(crate) fn rows_pending(&self) -> bool {
        !self.unrecorded_rows.is_empty()
    }

    /// Returns what this run owes, per key with the id of the hold that
    /// covers it, in the order owed, for a caller that reads a saved run's
    /// debt without taking it. Returns an owned copy: the run is unchanged.
    pub fn owed(&self) -> Vec<(String, Usage, Option<u64>)> {
        if self.in_flight.is_some() {
            let mut billed = self.clone();
            billed.absorb_in_flight();
            return billed.owed();
        }
        self.unrecorded.iter().map(Owed::tuple).collect()
    }

    /// Records the cost this run still owes and nothing else: no model or
    /// tool call. For a caller holding a run it will not step again, such
    /// as a failed graph's agent node or a run past its retry cap. A run
    /// that owed takes the next step once the settle returns, so a caller
    /// saves it as such; a settle cut before it returns leaves the step
    /// unchanged, so the next stamp keeps the entries' slots.
    /// Output: the first ledger failure, with the rest still owed.
    pub async fn settle_owed(&mut self, io: &dyn AgentIo) -> Result<(), CoreError> {
        self.absorb_in_flight();
        if !self.owes() {
            return Ok(());
        }
        self.stamp_ops();
        let settled = self.settle(io).await;
        self.steps += 1;
        settled
    }

    /// Turns the in-flight model call a dropped step left into owed entries
    /// billed at its estimate, one per period key, under the hold or op it
    /// was admitted with, and adds the estimate to the run's usage. Does
    /// nothing when no call is in flight or its estimate is 0.
    /// Output: none.
    fn absorb_in_flight(&mut self) {
        let Some(flight) = self.in_flight.take() else {
            return;
        };
        let parked = self.parked.0.take();
        if flight.estimate == 0 {
            return;
        }
        self.kept.0.extend(parked);
        let usage = Usage {
            cost_usd_micros: flight.estimate,
            ..Usage::default()
        };
        self.usage += usage;
        self.unrecorded
            .extend(flight.keys.into_iter().map(|key| Owed {
                key,
                usage,
                hold: flight.hold,
                at_ms: Some(flight.at_ms),
                op: flight.op.clone(),
                slot: None,
            }));
        assert!(self.in_flight.is_none());
    }

    /// Gives each entry owed at this step start its slot: the steps and
    /// its index in the list a resume of the step's checkpoint loads, so a
    /// hold-less entry's op `op_at` counts once when a lost save repeats the
    /// settle. Entries a settle cut at these same steps already took keep
    /// their place, so the rest keep their index. An entry billed later in
    /// the step has none and records plainly. Output: none.
    fn stamp_ops(&mut self) {
        let steps = self.steps;
        let base = self.taken_at(steps);
        for (i, o) in self.unrecorded.iter_mut().enumerate() {
            o.slot = Some((steps, base + i));
        }
        assert!(self.unrecorded.iter().all(|o| o.slot.is_some()));
    }

    /// Returns how many entries of the list saved at step `steps` this
    /// run recorded since, 0 when it took none or the run moved past it.
    /// Output: the count.
    fn taken_at(&self, steps: u64) -> usize {
        match self.taken.0 {
            Some((at, taken)) if at == steps => taken,
            _ => 0,
        }
    }

    /// Returns what this run owes, as `owed` does, as entries carrying the
    /// record-once op each hold-less one takes at the next step start, so a
    /// caller that records them dedups against this run's own settle.
    /// A call's debt is durable once its step is saved: a lost save loses it;
    /// the rerun records its own. Returns an owned copy: the run is unchanged.
    pub fn owed_entries(&self) -> Vec<OwedEntry> {
        if self.in_flight.is_some() {
            let mut billed = self.clone();
            billed.absorb_in_flight();
            return billed.owed_entries();
        }
        let entries: Vec<OwedEntry> = self
            .unrecorded
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let e = OwedEntry::new(o.key.clone(), o.usage, o.hold, o.at_ms);
                let op = o.op.clone().filter(|op| check_record_op(op).is_ok());
                match o.hold {
                    None => e
                        .with_op(op.unwrap_or_else(|| {
                            op_at(self.run_id, self.steps, self.taken_at(self.steps) + i)
                        }))
                        .expect("an op built from a run id and step fits 512 characters"),
                    Some(_) => e,
                }
            })
            .collect();
        assert_eq!(entries.len(), self.unrecorded.len());
        entries
    }

    /// Removes and returns everything this run owes, as
    /// `take_owed_with_holds` does, as entries carrying the ops
    /// `owed_entries` gives, with the in-process holds behind them.
    /// Output: the entries in the order owed, and the holds.
    pub fn take_owed_entries_with_holds(&mut self) -> (Vec<OwedEntry>, OwedHolds) {
        self.absorb_in_flight();
        let entries = self.owed_entries();
        let (taken, holds) = self.take_owed_with_holds();
        assert_eq!(taken.len(), entries.len(), "every owed entry is taken once");
        (entries, holds)
    }

    /// Removes and returns everything this run owes, per key with the id
    /// of the hold that covers it, for a caller that drops the run and
    /// takes the debt over, such as a graph leaving a node. The run then
    /// owes nothing. Output: the entries in the order owed.
    pub fn take_owed(&mut self) -> Vec<(String, Usage, Option<u64>)> {
        self.absorb_in_flight();
        let taken = std::mem::take(&mut self.unrecorded);
        self.handed.clear();
        self.handed_out.clear();
        assert!(!self.owes());
        taken.iter().map(Owed::tuple).collect()
    }

    /// Removes and returns everything this run owes, as `take_owed` does,
    /// together with the in-process holds of the calls behind it, so a
    /// caller that drops the run keeps the spend held until it records it.
    /// Output: the entries in the order owed, and the holds.
    pub fn take_owed_with_holds(&mut self) -> (Vec<(String, Usage, Option<u64>)>, OwedHolds) {
        self.absorb_in_flight();
        let holds = OwedHolds {
            _held: std::mem::take(&mut self.kept.0),
        };
        let owed = self.take_owed();
        assert!(self.kept.0.is_empty());
        (owed, holds)
    }

    /// Removes and returns what this run owes under `keys`, per key, for
    /// a caller that takes the debt over, such as the caller of a member
    /// run on its ledger. Entries under other keys stay owed here. Taking
    /// any moves the run to its next step, so the caller saves it as such.
    /// With `kept_at`, a hold a taken entry shares with one left here is
    /// marked handed, so this run never releases it while the caller may
    /// record under it, and a taken entry with a hold id is kept in
    /// `handed_out` with its spend time, or that time when unknown, so a
    /// rerun after a caller crash can hand it again. A handed id no entry
    /// left here names is passed on.
    /// Output: the entries taken, with hold ids and call ops.
    pub(crate) fn hand_over_owed(
        &mut self,
        keys: &[String],
        kept_at: Option<i64>,
    ) -> Vec<OwedEntry> {
        self.absorb_in_flight();
        let before = self.unrecorded.len();
        let (taken, left): (Vec<Owed>, Vec<Owed>) = std::mem::take(&mut self.unrecorded)
            .into_iter()
            .partition(|o| keys.contains(&o.key));
        self.unrecorded = left;
        for o in taken.iter().filter(|_| kept_at.is_some()) {
            let shared = o
                .hold
                .filter(|id| self.unrecorded.iter().any(|l| l.hold == Some(*id)));
            if let Some(id) = shared.filter(|id| !self.handed.contains(id)) {
                self.handed.push(id);
            }
            if let Some(id) = o.hold {
                self.handed_out.push(Handed {
                    key: o.key.clone(),
                    usage: o.usage,
                    hold: id,
                    at_ms: o.at_ms.or(kept_at),
                });
            }
        }
        let was = self.handed.clone();
        self.prune_handed();
        self.passed = was
            .into_iter()
            .filter(|id| !self.handed.contains(id))
            .collect();
        assert_eq!(taken.len() + self.unrecorded.len(), before);
        if !taken.is_empty() {
            self.steps += 1;
        }
        taken
            .into_iter()
            .map(|o| {
                let e = OwedEntry::new(o.key, o.usage, o.hold, o.at_ms);
                match o.op {
                    Some(op) => e
                        .with_op(op)
                        .expect("a call op is 73 characters, within 512"),
                    None => e,
                }
            })
            .collect()
    }

    /// Puts back entries `hand_over_owed` took, hold ids and call ops
    /// included, when the caller could not take them over, such as when
    /// the member checkpoint failed to save, and lists again the handed ids
    /// it passed on. A hold it marked handed stays marked: never released
    /// here, it ends per key on record or expires. Undoes the step
    /// `hand_over_owed` took, so the run is the step the store holds and the
    /// next save is the next step. `kept` says
    /// `hand_over_owed` kept the entries with a hold id in `handed_out`.
    /// Output: none.
    pub(crate) fn take_back_owed(&mut self, owed: Vec<OwedEntry>, kept: bool) {
        assert!(!owed.is_empty(), "hand_over_owed steps only when it takes");
        self.steps -= 1;
        for e in &owed {
            let Some(id) = e.hold else { continue };
            let at = self
                .handed_out
                .iter()
                .rposition(|h| h.key == e.key && h.usage == e.usage && h.hold == id);
            match at {
                Some(at) => {
                    self.handed_out.remove(at);
                }
                None => assert!(!kept, "hand_over_owed kept every entry with an id"),
            }
        }
        let back = owed.into_iter().map(|e| Owed {
            key: e.key,
            usage: e.usage,
            hold: e.hold,
            at_ms: e.spent_at_ms,
            op: e.op,
            slot: None,
        });
        self.unrecorded.splice(0..0, back);
        self.handed.append(&mut self.passed);
    }

    /// Returns the entries with a hold id this run handed over under `keys`
    /// in earlier calls and has not recorded itself, after dropping stale
    /// ones as `drop_stale_handed` does at `now_ms`. A caller that crashed
    /// before saving its step reruns the call and gets them again.
    /// Output: the entries, with hold ids, in the order handed.
    pub(crate) fn handed_again(&mut self, keys: &[String], now_ms: i64) -> Vec<OwedEntry> {
        self.drop_stale_handed(now_ms);
        self.handed_out
            .iter()
            .filter(|h| keys.contains(&h.key))
            .map(|h| OwedEntry::new(h.key.clone(), h.usage, Some(h.hold), h.at_ms))
            .collect()
    }

    /// Records each entry handed over earlier with `record_held`, dropping
    /// it once recorded, so a restored run frees a crashed caller's room
    /// and never records it twice. A stale entry is only traced: its caller
    /// normally recorded it, so a debt report would invite a double count.
    /// Output: true when the entries changed, so the run is saved.
    pub(crate) async fn record_handed(&mut self, io: &dyn AgentIo) -> bool {
        let before = self.handed_out.clone();
        self.drop_stale_handed(io.clock().now_ms());
        while let Some(h) = self.handed_out.first().cloned() {
            if let Err(e) = io.ledger().record_held(&h.key, h.usage, h.hold).await {
                ledger_failed("budget.record", &e);
                break;
            }
            self.handed_out.remove(0);
        }
        assert!(
            self.handed_out.len() <= before.len(),
            "recording only drops entries"
        );
        self.handed_out != before
    }

    /// Gives an entry an earlier 0.5 build saved without a time `now_ms`,
    /// then drops each entry spent `HANDED_MAX_AGE_MS` or more ago, whose
    /// hold the store may have swept, so a record could count it twice.
    /// Each dropped entry is reported as a failed `budget.handed` trace.
    /// Output: none.
    fn drop_stale_handed(&mut self, now_ms: i64) {
        let (stale, fresh): (Vec<Handed>, Vec<Handed>) = std::mem::take(&mut self.handed_out)
            .into_iter()
            .map(|mut h| {
                h.at_ms.get_or_insert(now_ms);
                h
            })
            .partition(|h| {
                now_ms.saturating_sub(h.at_ms.expect("stamped above")) >= HANDED_MAX_AGE_MS
            });
        self.handed_out = fresh;
        for h in stale {
            trace!(
                level: Level::Error,
                Trace::Budget,
                "budget.handed",
                ok = false,
                reason = "stale_hold",
                key = content(h.key.as_str()),
                cost_usd_micros = h.usage.cost_usd_micros,
                hold = h.hold,
                age_ms = now_ms.saturating_sub(h.at_ms.expect("stamped above")),
            );
        }
        assert!(self.handed_out.iter().all(|h| h.at_ms.is_some()));
    }

    /// Saves this run to `store` as its next step, after `record_handed`
    /// changed it outside a step. A refused save leaves the step count as
    /// it was, so the next save in order still fits the store.
    /// Output: none.
    pub(crate) async fn save_next(&mut self, store: &dyn CheckpointStore) {
        self.steps += 1;
        if store.save(self.checkpoint()).await.is_err() {
            self.steps -= 1;
        }
    }

    /// Keeps in `handed` only the hold ids an entry still owed here names,
    /// so the list never outlives the debt that brought each id in.
    /// Input: none. Output: none.
    fn prune_handed(&mut self) {
        let owed = &self.unrecorded;
        self.handed
            .retain(|id| owed.iter().any(|o| o.hold == Some(*id)));
        assert!(self.handed.len() <= self.unrecorded.len());
    }

    /// Takes over the debt a tool call handed back in `owed`, per caller
    /// key in `keys`, with the hold id each entry was admitted under or the
    /// op of the call that spent it. The id lets `settle` record it with
    /// `record_held`, and the op with `record_once`, so a retried settle
    /// counts it once; the hold belongs to the run that took it, so this
    /// run never releases it. Each entry keeps its spend time, capped at
    /// `at_ms`, the take-over time, since a spend cannot be in this run's
    /// future, or takes `at_ms` when it has none. Output: none.
    fn take_over(&mut self, owed: &[OwedEntry], keys: &[String], at_ms: i64) {
        for e in owed.iter().filter(|e| keys.contains(&e.key)) {
            let spent = e.spent_at_ms.map_or(at_ms, |t| t.min(at_ms));
            assert!(spent <= at_ms, "a taken-over spend is never in the future");
            self.unrecorded.push(Owed {
                key: e.key.clone(),
                usage: e.usage,
                hold: e.hold,
                at_ms: Some(spent),
                op: e.op.clone(),
                slot: None,
            });
            if let Some(id) = e.hold.filter(|id| !self.handed.contains(id)) {
                self.handed.push(id);
            }
        }
    }

    /// Moves out the in-process room this run's kept holds take under
    /// `keys`, for a caller that takes the keys' debt over and must keep it
    /// held until it records. Store holds travel by id instead.
    /// Output: the moved holds.
    pub(crate) fn hand_room(&mut self, keys: &[String]) -> Vec<budget::Reservation> {
        let room: Vec<budget::Reservation> = self
            .kept
            .0
            .iter_mut()
            .filter_map(|r| r.split_off(keys))
            .collect();
        assert!(room.iter().all(|r| r.stored().is_none()));
        room
    }

    /// Takes the room a tool call handed over with its debt into this
    /// run's kept holds, so `settle` frees it only after recording.
    /// Input: the output's room. Output: none.
    fn take_room(&mut self, room: Option<&troupekit_tools::HeldRoom>) {
        let handed = room.and_then(|r| r.0.downcast_ref::<budget::HandedRoom>());
        if let Some(handed) = handed {
            self.kept.0.extend(handed.take());
        }
    }

    /// Hands the store holds of the debt in `handed` over with it: this run
    /// forgets each one without ending it, so the hold keeps the debt's
    /// room until whoever records a key ends it there with `record_held`,
    /// or it expires; `hand_over_owed` already marked a hold this run still
    /// owes under. Once nothing is owed, settles to end the rest.
    pub(crate) async fn hand_holds_over(&mut self, io: &dyn AgentIo, handed: &[OwedEntry]) {
        self.passed.clear();
        let mut ids: Vec<u64> = handed.iter().filter_map(|e| e.hold).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            self.kept.0.retain(|r| r.stored() != Some(id));
            let owed_here = self.unrecorded.iter().any(|o| o.hold == Some(id));
            assert!(
                !owed_here || self.handed.contains(&id),
                "a shared hold is marked handed"
            );
        }
        if !self.owes() {
            let settled = self.settle(io).await;
            assert!(settled.is_ok(), "settling nothing records nothing");
            assert!(self.kept.0.is_empty(), "a settled run keeps no hold");
        }
    }

    /// Ends the store holds of the debt in `handed` at hand-over, for a
    /// ledger whose `record_held` may count a key twice: each hold no entry
    /// still owed here names is released, kept or known only by id, so its
    /// room frees now and the caller records the debt itself. Once nothing
    /// is owed, settles to end the rest. Output: none.
    pub(crate) async fn release_handed_holds(&mut self, io: &dyn AgentIo, handed: &[OwedEntry]) {
        self.passed.clear();
        let mut ids: Vec<u64> = handed.iter().filter_map(|e| e.hold).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.retain(|id| self.unrecorded.iter().all(|o| o.hold != Some(*id)));
        for id in ids {
            if let Some(at) = self.kept.0.iter().position(|r| r.stored() == Some(id)) {
                release(io, self.kept.0.remove(at)).await;
                continue;
            }
            if let Err(e) = io.ledger().release(id).await {
                ledger_failed("budget.release", &e);
            }
        }
        if !self.owes() {
            let settled = self.settle(io).await;
            assert!(settled.is_ok(), "settling nothing records nothing");
            assert!(self.kept.0.is_empty(), "a settled run keeps no hold");
        }
    }

    /// Returns the run's id.
    /// Every event and checkpoint of the run carries it.
    /// It never changes.
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Returns the current state.
    /// Hosts read it to show progress or the final output.
    /// It changes only in [`AgentRun::step`] and [`AgentRun::resume`].
    pub fn state(&self) -> &RunState {
        &self.state
    }

    /// Returns the conversation so far: input, replies, tool results
    /// and repair requests, in order.
    /// The system prompt is not part of it.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Returns tokens and cost of every model call so far.
    /// Judge calls are included; costs use the handle's price.
    /// Compare it with the run budget.
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// Returns the limits the run spends under now: the ones it started
    /// with, tightened by the persona budget, or the ones a resume set.
    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Returns how many agent model calls ran.
    /// This is the count `max_turns` caps; the repair call counts,
    /// judge calls do not.
    pub fn model_calls(&self) -> u32 {
        self.model_calls
    }

    /// Returns the persona name the run was started with.
    /// Hosts compare it before resuming a checkpoint.
    /// It never changes.
    pub fn persona(&self) -> &str {
        &self.spec.persona
    }

    /// Tightens the run's limits with `limits`, each layer the stricter
    /// of the two (see [`Limits::stricter`]). A period limit with a different
    /// key replaces the saved one, moving the run to the host's current
    /// ledger, and is not a tightening.
    pub fn tighten(&mut self, limits: &Limits) {
        self.limits = self.limits.clone().stricter(limits);
    }

    /// Leaves a pause with new `limits` (for example after an owner raised
    /// a budget), back in the state that paused. The next step checks the
    /// budget again.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Setup`] when the run is not paused.
    pub fn resume(&mut self, limits: Limits) -> Result<(), AgentError> {
        let RunState::Paused { resume, .. } = &self.state else {
            return Err(AgentError::Setup("run is not paused".into()));
        };
        self.state = (**resume).clone();
        self.limits = limits;
        Ok(())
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

    /// Returns the trace spec set with [`AgentRun::set_trace`], if any.
    pub fn trace(&self) -> Option<TraceSpec> {
        self.trace
            .as_ref()
            .map(|saved| saved.spec().expect("trace spec checked when set or loaded"))
    }

    /// Runs one step: one model call, one tool batch, one output check or
    /// one repair prompt, emitting its events through `io`. Final and paused
    /// runs return their outcome again and change nothing. With a trace
    /// spec the step nests in an active scope that has a sink, keeping content
    /// only when both the scope and the spec keep it, or writes its trace
    /// file. A step outside every scope also feeds the process log at
    /// [`LogLevel::for_process`](troupekit_trace::LogLevel::for_process),
    /// under one trace per run and process.
    /// After a failed save, drop the in-memory run and restore it from the store;
    /// stepping it on records its debt under ops a restore will not reproduce.
    /// A ledger write that commits and then errors stays owed under its
    /// call op or hold, so a ledger that overrides `record_once` and
    /// `record_held` counts it once when the next step settles it.
    ///
    /// # Cancel safety
    ///
    /// Dropping this future during a model call is safe: the run keeps the
    /// call as in flight, and the next `step` or `settle_owed` bills its
    /// estimate once, as reserved, `extra_calls` included. A dropped call is
    /// billed only once the run is stepped, settled, checkpointed or its
    /// debt taken; until then `owes` is true and the run keeps its
    /// reservation held. A checkpoint taken after the drop saves that
    /// estimate as owed. Dropping it during
    /// a tool, embed or judge call still loses that call's spend from the
    /// run cap. Dropping it while it settles can record an owed entry again
    /// on a ledger that does not override `record_once`. The kit builders,
    /// the bindings and the host's `Runner` step on a task they never
    /// abort, so dropping their futures only stops the run after the step
    /// in flight.
    pub async fn step(&mut self, io: &dyn AgentIo) -> StepOutcome {
        match self.step_scope() {
            Some(scope) => self.step_in(&scope, io).await,
            None => self.step_once(io).await,
        }
    }

    /// Returns [`AgentRun::step_once`] wrapped in `scope`. Built outside
    /// `step`, so that `step` holds no copy of the future on the stack.
    fn step_in<'a>(
        &'a mut self,
        scope: &Ctx,
        io: &'a dyn AgentIo,
    ) -> Instrumented<impl Future<Output = StepOutcome> + 'a> {
        scope.in_scope(self.step_once(io))
    }

    /// Returns the scope a step runs under when it is not the current one.
    /// With no scope current the run's log is entered first.
    fn step_scope(&mut self) -> Option<Ctx> {
        let name = Some(self.spec.persona.as_str()).filter(|n| valid_name(n));
        match self.log.tracer(name.unwrap_or_default()) {
            Some(log) => log.enter(|| self.spec_scope().or_else(troupekit_trace::current)),
            None => self.spec_scope(),
        }
    }

    /// Returns the scope of the run's trace spec, when it has one and the
    /// run can work: nested in a current scope that has a sink, or else
    /// writing its own file.
    fn spec_scope(&self) -> Option<Ctx> {
        let working = !matches!(
            self.state,
            RunState::Done { .. } | RunState::Failed { .. } | RunState::Paused { .. }
        );
        let spec = self.trace().filter(|_| working)?;
        if let Some(scope) = troupekit_trace::current().filter(|s| s.has_sink()) {
            let content = scope.content() && spec.content();
            let nested = scope.nest(spec.categories(), Some(content));
            assert!(!nested.content() || scope.content());
            return Some(nested);
        }
        let tracer = open_trace(&spec, &self.spec.persona, self.run_id).ok()?;
        tracer.enter(troupekit_trace::current)
    }

    async fn step_once(&mut self, io: &dyn AgentIo) -> StepOutcome {
        self.absorb_in_flight();
        self.stamp_ops();
        if self.owes() || !self.unrecorded_rows.is_empty() {
            if let Err(e) = self.settle(io).await {
                self.steps += 1;
                self.retries = self.retries.saturating_add(1);
                return unrecorded_retry(&e);
            }
            for row in std::mem::take(&mut self.unrecorded_rows) {
                self.write_row(io, row).await;
            }
            if let Some(outcome) = self.record_retry() {
                return outcome;
            }
            if let Some(outcome) = self.finished_outcome() {
                self.steps += 1;
                self.emit_finish(io, &outcome);
                return outcome;
            }
        }
        match &self.state {
            RunState::Done { output } => return StepOutcome::Done(output.clone()),
            RunState::Failed { error } => return StepOutcome::Failed(error.clone()),
            RunState::Paused { reason, .. } => return StepOutcome::Paused(reason.clone()),
            _ => {}
        }
        if self.seq == 0 {
            self.emit(
                io,
                EventBody::RunStarted {
                    workflow: self.spec.persona.clone(),
                },
            );
        }
        self.steps += 1;
        let name = self.state.step_name();
        let mut span = trace_span!(
            Trace::Agents,
            "agent.step",
            run = self.run_id.to_string(),
            state = name,
            persona = persona_value(&self.spec.persona),
        );
        self.emit(
            io,
            EventBody::StepStarted {
                step: name.into(),
                persona: None,
            },
        );
        let mut used = Usage::default();
        let outcome = span
            .instrument(async {
                match self.state.clone() {
                    RunState::CallModel => self.call_model(io, &mut used).await,
                    RunState::CallTools { calls } => self.call_tools(io, &calls).await,
                    RunState::Check { answer } => self.check(io, &answer, &mut used).await,
                    RunState::Repair { errors } => {
                        self.messages.push(repair_message(&errors));
                        self.state = RunState::CallModel;
                        StepOutcome::Continue
                    }
                    RunState::Done { .. } | RunState::Failed { .. } | RunState::Paused { .. } => {
                        unreachable!("handled above")
                    }
                }
            })
            .await;
        if let StepOutcome::Failed(error) = &outcome {
            span.fail("step failed");
            span.record("reason", self.failure_code());
            span.record("error", content(error.as_str()));
        }
        let finishing = matches!(
            outcome,
            StepOutcome::Done(_) | StepOutcome::Failed(_) | StepOutcome::Paused(_)
        );
        let outcome = if finishing && !self.unrecorded.is_empty() {
            unrecorded_retry(&CoreError::Store(
                "the call's cost is not recorded yet".into(),
            ))
        } else {
            outcome
        };
        self.emit(
            io,
            EventBody::StepFinished {
                step: name.into(),
                usage: used,
            },
        );
        if !matches!(outcome, StepOutcome::Retry { .. })
            && let Some(retry) = self.record_retry()
        {
            return retry;
        }
        match &outcome {
            StepOutcome::Retry { .. } => self.retries = self.retries.saturating_add(1),
            StepOutcome::Continue => {}
            _ => self.emit_finish(io, &outcome),
        }
        outcome
    }

    /// Returns the outcome a finished, failed or paused run repeats, else
    /// `None`.
    fn finished_outcome(&self) -> Option<StepOutcome> {
        match &self.state {
            RunState::Done { output } => Some(StepOutcome::Done(output.clone())),
            RunState::Failed { error } => Some(StepOutcome::Failed(error.clone())),
            RunState::Paused { reason, .. } => Some(StepOutcome::Paused(reason.clone())),
            _ => None,
        }
    }

    /// Emits the event that ends a step with `outcome`: run paused,
    /// finished or failed. A run that owes the ledger emits it on the step
    /// that records the cost.
    fn emit_finish(&mut self, io: &dyn AgentIo, outcome: &StepOutcome) {
        assert!(
            self.unrecorded.is_empty(),
            "a run ends once its cost is recorded"
        );
        match outcome {
            StepOutcome::Paused(reason) => self.emit(
                io,
                EventBody::RunPaused {
                    reason: reason.clone(),
                },
            ),
            StepOutcome::Done(_) => self.emit(io, EventBody::RunFinished { usage: self.usage }),
            StepOutcome::Failed(error) => self.emit(
                io,
                EventBody::RunFailed {
                    error: error.clone(),
                },
            ),
            StepOutcome::Retry { .. } | StepOutcome::Continue => {
                unreachable!("only a finishing outcome ends a run")
            }
        }
    }

    /// Turns record rows the store refused into a `Retry`, so the host
    /// steps again and the rows are written before any more work.
    /// Output: the retry, or `None` when every row was written.
    fn record_retry(&mut self) -> Option<StepOutcome> {
        if self.unrecorded_rows.is_empty() {
            self.record_error = None;
            return None;
        }
        self.retries = self.retries.saturating_add(1);
        let error = self
            .record_error
            .take()
            .unwrap_or_else(|| "store refused a row".into());
        Some(StepOutcome::Retry {
            error: format!("interaction record: {error}"),
            retry_after_ms: None,
        })
    }

    /// Writes one record row. A row above the store's size cap is written
    /// again with images dropped, then with its bodies omitted, each with a
    /// marker saying so; any other refusal keeps the row for the next step.
    async fn write_row(&mut self, io: &dyn AgentIo, row: Unrecorded) {
        let Some(store) = io.interactions() else {
            self.record_error = Some("the host gives no interaction store".into());
            self.unrecorded_rows.push(row);
            return;
        };
        let mut last = row.clone();
        for shrink in [Shrink::Keep, Shrink::Images, Shrink::Bodies] {
            let Some(next) = (match &row {
                Unrecorded::Call(r) => record::shrink_call(r, shrink).map(Unrecorded::Call),
                Unrecorded::Tool(r) => record::shrink_tool(r, shrink).map(Unrecorded::Tool),
            }) else {
                continue;
            };
            let result = match &next {
                Unrecorded::Call(r) => store.record_call(r.clone()).await,
                Unrecorded::Tool(r) => store.record_tool(r.clone()).await,
            };
            last = next;
            match result {
                Ok(_) => return,
                Err(CoreError::TooLarge(e)) => self.record_error = Some(e),
                Err(e) => {
                    self.record_error = Some(e.to_string());
                    break;
                }
            }
        }
        self.unrecorded_rows.push(last);
    }

    fn emit(&mut self, io: &dyn AgentIo, body: EventBody) {
        io.events().emit(Event {
            run_id: self.run_id,
            seq: self.seq,
            at_ms: io.clock().now_ms(),
            body,
        });
        self.seq += 1;
    }

    fn fail(&mut self, why: &'static str, error: String) -> StepOutcome {
        self.why = Why(Some(why));
        self.state = RunState::Failed {
            error: error.clone(),
        };
        StepOutcome::Failed(error)
    }

    fn request(&self, io: &dyn AgentIo) -> CompletionRequest {
        let tools = io
            .tools()
            .specs()
            .into_iter()
            .filter(|s| self.spec.tools.contains(&s.name))
            .filter_map(|mut s| {
                if let Some(h) = s.hosted {
                    let used: u64 = self.messages.iter().map(|m| m.hosted_calls(h.name())).sum();
                    let left = u64::from(h.max_uses()).saturating_sub(used);
                    if left == 0 {
                        return None;
                    }
                    s.hosted = Some(
                        h.with_max_uses(u32::try_from(left).expect("left is at most max_uses")),
                    );
                }
                Some(s)
            })
            .collect();
        CompletionRequest {
            model: None,
            system: Some(self.spec.system.clone()),
            messages: self.messages.clone(),
            tools,
            max_tokens: self.spec.max_tokens,
            temperature: None,
            output_schema: self.spec.output.clone(),
            cache: Some(self.spec.cache.mode),
            cache_scope: Some(self.spec.persona.clone()),
            keep_reasoning: self.spec.record.is_some(),
        }
    }

    async fn call_model(&mut self, io: &dyn AgentIo, used: &mut Usage) -> StepOutcome {
        let held = self.model_calls < self.spec.max_turns;
        trace!(
            level: if held { Level::Debug } else { Level::Info },
            Trace::Laws,
            "law.check",
            law = "step_keeps_model_calls_within_max_turns",
            held = held,
            model_calls = self.model_calls,
            max_turns = self.spec.max_turns,
        );
        if !held {
            let error = format!("max_turns {} reached", self.spec.max_turns);
            return self.fail("max_turns", error);
        }
        let handle = match io.model(&self.spec.model).await {
            Ok(h) => h,
            Err(e) => return self.fail("no_model", e.to_string()),
        };
        let req = self.request(io);
        let reply = match self
            .call(io, &handle, &req, true, used, RunState::CallModel)
            .await
        {
            Ok(r) => r,
            Err(outcome) => return outcome,
        };
        self.model_calls += 1;
        let calls: Vec<PendingCall> = reply
            .message
            .tool_calls()
            .map(|(id, name, arguments)| PendingCall {
                id: id.into(),
                name: name.into(),
                arguments: arguments.clone(),
            })
            .collect();
        let answer = reply.message.final_text();
        let kept = reply
            .message
            .parts
            .iter()
            .any(|p| !matches!(p, ContentPart::Text { text } if text.trim().is_empty()));
        if kept {
            self.messages.push(reply.message);
        }
        self.state = if reply.stop == StopReason::PauseTurn {
            RunState::CallModel
        } else if calls.is_empty() {
            RunState::Check { answer }
        } else {
            RunState::CallTools { calls }
        };
        StepOutcome::Continue
    }

    async fn call(
        &mut self,
        io: &dyn AgentIo,
        handle: &ModelHandle,
        req: &CompletionRequest,
        stream: bool,
        used: &mut Usage,
        resume: RunState,
    ) -> Result<CompletionResponse, StepOutcome> {
        let started_ms = io.clock().now_ms();
        let mut local = self.local_key(handle, req)?;
        if let Some(k) = &mut local
            && let Some(hit) = self.cached_reply(io, k, used).await
        {
            return self
                .serve_hit(io, handle, req, hit, stream, used, started_ms)
                .await;
        }
        let estimate = budget::estimate_calls(req, &handle.price, handle.model.extra_calls(req));
        let reservation = match budget::admit(
            &self.limits,
            &handle.price,
            self.usage.cost_usd_micros,
            estimate,
            io.ledger(),
        )
        .await
        {
            Err(e) => {
                return Err(StepOutcome::Retry {
                    error: format!("usage ledger: {e}"),
                    retry_after_ms: None,
                });
            }
            Ok(Err(layer)) => {
                let reason = PauseReason::Budget {
                    limit: layer.into(),
                };
                self.state = RunState::Paused {
                    reason: reason.clone(),
                    resume: Box::new(resume),
                };
                return Err(StepOutcome::Paused(reason));
            }
            Ok(Ok(reservation)) => reservation,
        };
        assert!(
            self.in_flight.is_none(),
            "at most one model call is in flight per run"
        );
        let hold = reservation.stored();
        self.in_flight = Some(InFlight {
            estimate,
            keys: budget::period_keys(&self.limits),
            hold,
            op: hold.is_none().then(|| call_op(self.run_id)),
            at_ms: io.clock().now_ms(),
        });
        self.parked.0 = Some(reservation);
        let result = self
            .call_admitted(io, handle, req, stream, used, local, started_ms)
            .await;
        self.in_flight = None;
        if let Some(unbilled) = self.parked.0.take() {
            self.end_hold(io, unbilled).await;
        }
        result
    }

    /// Ends the hold `reservation` once its cost is in the ledger, or
    /// keeps it with the run until `settle` records what is still owed.
    /// Output: none.
    async fn end_hold(&mut self, io: &dyn AgentIo, reservation: budget::Reservation) {
        if self.unrecorded.is_empty() {
            release(io, reservation).await;
        } else {
            self.kept.0.push(reservation);
        }
    }

    /// Records the cost the ledger has not taken yet, key by key, dropping
    /// each entry once its key took it, so a key already charged is never
    /// charged again. When nothing is left, releases the holds kept for
    /// that cost, and the store holds this run took that the owed entries
    /// name, which a restored or cancelled run only knows by id; a hold a
    /// tool call handed over stays with the run that took it.
    /// Records and in-process releases run inside the admission turn of the
    /// ledger the kept holds were admitted on, so no admission there sees a
    /// cost both recorded and held, or neither.
    /// Output: the first ledger failure, with the rest kept.
    async fn settle(&mut self, io: &dyn AgentIo) -> Result<(), CoreError> {
        let mut ids: Vec<u64> = self.unrecorded.iter().filter_map(|o| o.hold).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.retain(|id| !self.handed.contains(id));
        let foreign = self.handed.clone();
        self.prune_handed();
        let turn = budget::settling(&self.kept.0).await;
        while !self.unrecorded.is_empty() {
            let run_id = self.run_id;
            if let Some(first) = self
                .unrecorded
                .first_mut()
                .filter(|f| f.hold.is_none() && f.op.is_none() && f.slot.is_none())
            {
                first.op = Some(call_op(run_id));
                first.at_ms.get_or_insert_with(|| io.clock().now_ms());
            }
            let o = self.unrecorded[0].clone();
            match (o.hold, &o.op, o.slot) {
                (Some(id), _, _) => io.ledger().record_held(&o.key, o.usage, id).await?,
                (None, Some(op), _) => io.ledger().record_once(&o.key, o.usage, op).await?,
                (None, None, Some((at, index))) => {
                    let op = op_at(self.run_id, at, index);
                    io.ledger().record_once(&o.key, o.usage, &op).await?
                }
                (None, None, None) => unreachable!("an entry with no hold, op or slot got an op"),
            }
            self.unrecorded.remove(0);
            if let Some((at, index)) = o.slot {
                self.taken = Taken(Some((at, index + 1)));
            }
            self.prune_handed();
        }
        assert!(self.unrecorded.is_empty() && self.handed.is_empty());
        for reservation in std::mem::take(&mut self.kept.0) {
            ids.retain(|id| Some(*id) != reservation.stored());
            if reservation.stored().is_none_or(|id| !foreign.contains(&id)) {
                release(io, reservation).await;
            }
        }
        drop(turn);
        for id in ids {
            if let Err(e) = io.ledger().release(id).await {
                ledger_failed("budget.release", &e);
            }
        }
        assert!(self.kept.0.is_empty());
        Ok(())
    }

    /// Makes one admitted model call and bills it, on success and on a
    /// failed call that reported usage, moving the parked reservation into
    /// the run's kept holds with the bill; it stays parked for the caller
    /// when nothing was billed. A fresh reply is stored under the missed `local` key.
    /// Output: the reply, or the step outcome.
    #[allow(clippy::too_many_arguments)]
    async fn call_admitted(
        &mut self,
        io: &dyn AgentIo,
        handle: &ModelHandle,
        req: &CompletionRequest,
        stream: bool,
        used: &mut Usage,
        local: Option<LocalKey>,
        started_ms: i64,
    ) -> Result<CompletionResponse, StepOutcome> {
        let mut span = trace_span!(
            Trace::Models,
            "model.call",
            model = model_value(handle.model.id()),
            stream = stream,
            messages = content(serde_json::to_string(&req.messages).expect("messages serialize")),
        );
        let started = span.is_enabled().then(Instant::now);
        let mut first_delta: Option<Instant> = None;
        let result = if stream {
            let (sink, clock, run_id, seq) = (io.events(), io.clock(), self.run_id, &mut self.seq);
            let first = &mut first_delta;
            let timed = started.is_some();
            let mut on_delta = |d: &Delta| {
                if timed {
                    first.get_or_insert_with(Instant::now);
                }
                if let Delta::TextDelta { text } = d {
                    sink.emit(Event {
                        run_id,
                        seq: *seq,
                        at_ms: clock.now_ms(),
                        body: EventBody::TextDelta { text: text.clone() },
                    });
                    *seq += 1;
                }
            };
            span.instrument(handle.model.stream_billed(req, &mut on_delta))
                .await
        } else {
            span.instrument(handle.model.complete_billed(req)).await
        };
        if let (Some(started), Some(at)) = (started, first_delta) {
            span.record(
                "ttft_us",
                at.saturating_duration_since(started).as_micros() as u64,
            );
        }
        if let Err(FailedCall { error: e, .. }) = &result {
            span.fail("model call failed");
            span.record("reason", e.kind.code());
            span.record("retryable", e.is_retryable());
            span.record("error", content(e.to_string()));
        }
        let mut reply = match result {
            Ok(r) => r,
            Err(FailedCall { error: e, usage }) => {
                drop(span);
                if usage != Usage::default() {
                    let billed = priced_failure(handle, req, usage);
                    let held = self.parked.0.take();
                    self.bill(io, billed, used, held).await;
                    let error = e.to_string();
                    self.record_call(
                        io,
                        handle,
                        req,
                        Err(&error),
                        billed,
                        started_ms,
                        ReplySource::Model,
                    )
                    .await?;
                }
                if e.is_retryable() {
                    self.why = Why(Some(e.kind.code()));
                    return Err(StepOutcome::Retry {
                        error: e.to_string(),
                        retry_after_ms: e.retry_after_ms,
                    });
                }
                self.host_failed = e.kind == ProviderErrorKind::Host;
                return Err(self.fail(e.kind.code(), e.to_string()));
            }
        };
        reply.usage = priced_reply(handle, &reply);
        if span.is_enabled() {
            span.record("input_tokens", reply.usage.input_tokens);
            span.record("output_tokens", reply.usage.output_tokens);
            span.record("cost_usd_micros", reply.usage.cost_usd_micros);
            span.record("stop", stop_value(&reply.stop));
            span.record("reply", content(reply.message.text_content()));
        }
        drop(span);
        let held = self.parked.0.take();
        self.bill(io, reply.usage, used, held).await;
        self.record_call(
            io,
            handle,
            req,
            Ok(&reply),
            reply.usage,
            started_ms,
            ReplySource::Model,
        )
        .await?;
        if let Some(k) = local {
            self.cache_reply(io, k, &reply).await;
        }
        Ok(reply)
    }

    /// The local cache key of `req`, when the local cache is active: the
    /// request's mode `local` or `both` (a judge request sets none, so a
    /// verdict is never replayed), the record on and a TTL set. A request that
    /// redaction would change has no key, so it is never looked up or
    /// stored and no stored key holds what redaction removes. The scope
    /// holds the run's scope and user limit keys when set, so callers with
    /// other keys never share an entry. Matching by
    /// meaning keys the entry by scope and request hash, embeds the latest
    /// user text, and filters on the exact bytes of everything else; a
    /// request with no user text has no key.
    /// Output: the key, `None`, or the failed outcome for a bad redactor.
    fn local_key(
        &mut self,
        handle: &ModelHandle,
        req: &CompletionRequest,
    ) -> Result<Option<LocalKey>, StepOutcome> {
        let cache = self.spec.cache;
        if !req.cache.unwrap_or_default().uses_local() || cache.ttl_ms.is_none() {
            return Ok(None);
        }
        let Some(redactor) = self.redactor()? else {
            return Ok(None);
        };
        if record::request(&redactor, req).1 {
            return Ok(None);
        }
        let key =
            serde_json::to_vec(&serde_json::json!({"model": handle.model.id(), "request": req}))
                .expect("a request serializes");
        let spec = serde_json::to_vec(&self.spec).expect("a run spec serializes");
        let mut scope = format!("{}:{:016x}", self.spec.persona, sip(&spec));
        let keys =
            [&self.limits.scope, &self.limits.user].map(|l| l.as_ref().map(|l| l.key.as_str()));
        if keys.iter().any(Option::is_some) {
            let keyed = serde_json::to_vec(&keys).expect("period keys serialize");
            scope = format!("{scope}:{:016x}", sip(&keyed));
        }
        let CacheMatch::Similar(threshold) = cache.matching else {
            return Ok(Some(LocalKey {
                scope,
                hash: sip(&key),
                key,
                similar: None,
            }));
        };
        let text = request_text(req);
        if text.trim().is_empty() {
            return Ok(None);
        }
        let reference = format!("{SIMILAR_PREFIX}{scope}:{:016x}", sip(&key)).into_bytes();
        let shape = format!("{:016x}", sip(&request_shape(handle.model.id(), req)));
        let filter = Filter(BTreeMap::from([
            ("cache_scope".to_string(), scope.clone()),
            ("cache_shape".to_string(), shape),
        ]));
        Ok(Some(LocalKey {
            scope,
            hash: sip(&reference),
            key: reference,
            similar: Some(SimilarKey {
                threshold,
                text,
                filter,
                vector: None,
            }),
        }))
    }

    /// Looks `k` up in the host's response cache, before the model call
    /// is admitted. Matching by meaning embeds the text through
    /// `embed_admitted`, or reuses the run's last vector for the same text
    /// and embedder, keeps the vector in `k` for storing, and takes the
    /// first live entry among the nearest at or above the threshold. A
    /// refused or failed embed, a store error or a stored reply that no
    /// longer decodes is a miss. Output: the reply, or `None`.
    async fn cached_reply(
        &mut self,
        io: &dyn AgentIo,
        k: &mut LocalKey,
        used: &mut Usage,
    ) -> Option<CompletionResponse> {
        let store = io.response_cache()?;
        let now = io.clock().now_ms();
        let Some(similar) = &mut k.similar else {
            let found = store
                .cached(&k.scope, k.hash, &k.key, now)
                .await
                .ok()
                .flatten();
            return found.and_then(|v| serde_json::from_value(v).ok());
        };
        let (Some(embedder), Some(vectors)) = (io.cache_embedder(), io.cache_vectors()) else {
            return None;
        };
        let id = embedder.id().unwrap_or_default();
        similar
            .filter
            .0
            .insert("cache_embedder".to_string(), id.clone());
        let vector = match &self.last_embed.0 {
            Some((was, dims, text, v))
                if *was == id && *dims == embedder.dims() && *text == similar.text =>
            {
                v.clone()
            }
            _ => {
                let v = self
                    .embed_admitted(io, embedder, &similar.text, used)
                    .await?;
                self.last_embed.0 = Some((id, embedder.dims(), similar.text.clone(), v.clone()));
                v
            }
        };
        let found = similar_hit(store, vectors, &k.scope, &vector, similar, now).await;
        similar.vector = Some(vector);
        found
    }

    /// Embeds `text` for a lookup by meaning as its own admitted spend:
    /// its worst cost, one token per byte at the embedder's price, is
    /// admitted against every layer of the run's limits and held under
    /// the period keys, so the embed and the model call after it never
    /// pass a cap together. What it costs is billed to the run, `used` and
    /// the ledger. Output: the vector, or `None` when refused or failed.
    async fn embed_admitted(
        &mut self,
        io: &dyn AgentIo,
        embedder: &dyn Embedder,
        text: &str,
        used: &mut Usage,
    ) -> Option<Vec<f32>> {
        let texts = [text.to_string()];
        let rate = embedder.price_usd_micros_per_mtok();
        let estimate = worst_cost_usd_micros(&texts, rate);
        let price = Price {
            input_usd_micros_per_mtok: rate,
            output_usd_micros_per_mtok: 0,
            verified: embedder.price_verified(),
            long_context: None,
            search_usd_micros: 0,
            cache_read_usd_micros_per_mtok: None,
            cache_write_usd_micros_per_mtok: None,
        };
        let admitted = budget::admit(
            &self.limits,
            &price,
            self.usage.cost_usd_micros,
            estimate,
            io.ledger(),
        )
        .await;
        let reservation = match admitted {
            Ok(Ok(reservation)) => reservation,
            Ok(Err(layer)) => {
                let (reason, _) = budget::refusal_codes(layer);
                trace!(level: Level::Warn, Trace::Agents, "cache.embed_refused", layer = layer, reason = reason);
                return None;
            }
            Err(e) => {
                embed_skipped("cache.embed_refused", e.code(), e.to_string());
                return None;
            }
        };
        let spent = std::sync::Mutex::new(Usage::default());
        let meter =
            Meter::new(embedder, &spent).with_cap((!self.limits.is_empty()).then_some(estimate));
        let embedded = embed_checked(&meter, &texts).await;
        let spent = spent.into_inner().unwrap_or_else(|p| p.into_inner());
        let mut held = Some(reservation);
        if spent != Usage::default() {
            self.bill(io, spent, used, held.take()).await;
        }
        if let Some(unbilled) = held {
            self.end_hold(io, unbilled).await;
        }
        match embedded {
            Ok(mut v) => Some(v.pop().expect("one vector per text")),
            Err(e) => {
                embed_skipped("cache.embed_failed", embed_code(&e), e.to_string());
                None
            }
        }
    }

    /// Answers from the local cache without a model call: replays the
    /// text as a delta event when streaming, bills the original token
    /// counts at cost 0 with one local hit, and records a `local_cache`
    /// row. Output: the reply, or the failed outcome of billing.
    #[allow(clippy::too_many_arguments)]
    async fn serve_hit(
        &mut self,
        io: &dyn AgentIo,
        handle: &ModelHandle,
        req: &CompletionRequest,
        mut reply: CompletionResponse,
        stream: bool,
        used: &mut Usage,
        started_ms: i64,
    ) -> Result<CompletionResponse, StepOutcome> {
        reply.usage = Usage {
            cost_usd_micros: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_1h_tokens: 0,
            local_cache_hits: 1,
            ..reply.usage
        };
        let text = reply.message.text_content();
        if stream && !text.is_empty() {
            self.emit(io, EventBody::TextDelta { text });
        }
        self.bill(io, reply.usage, used, None).await;
        self.record_call(
            io,
            handle,
            req,
            Ok(&reply),
            reply.usage,
            started_ms,
            ReplySource::LocalCache,
        )
        .await?;
        Ok(reply)
    }

    /// Stores a fresh reply under `k` until the TTL passes, unless it is
    /// a stop other than an end of turn or a tool call, holds hosted tool
    /// blocks, or redaction would change it. Matching by meaning stores
    /// only end-of-turn replies whose text was embedded, so a near match
    /// never replays another prompt's tool calls, and adds the vector
    /// beside the entry. A store error only loses the entry; expired
    /// entries are pruned on the way.
    async fn cache_reply(&mut self, io: &dyn AgentIo, k: LocalKey, reply: &CompletionResponse) {
        let Some(store) = io.response_cache() else {
            return;
        };
        let Ok(Some(redactor)) = self.redactor() else {
            return;
        };
        let vector = match &k.similar {
            None => None,
            Some(similar) => match (&similar.vector, io.cache_vectors()) {
                (Some(v), Some(vectors)) if reply.stop == StopReason::EndTurn => {
                    Some((v.clone(), vectors))
                }
                _ => return,
            },
        };
        let stop_ok = matches!(reply.stop, StopReason::EndTurn | StopReason::ToolUse);
        let hosted = reply
            .message
            .parts
            .iter()
            .any(|p| matches!(p, ContentPart::Hosted { .. }));
        if !stop_ok || hosted || record::response(&redactor, reply).1 {
            return;
        }
        let ttl = self.spec.cache.ttl_ms.expect("a local key needs a TTL");
        let now = io.clock().now_ms();
        let similar = vector.zip(k.similar).map(|((vector, vectors), similar)| {
            let record = VectorRecord {
                id: String::from_utf8(k.key.clone()).expect("a similar reference is text"),
                vector,
                text: String::new(),
                meta: similar.filter.0,
            };
            (record, vectors)
        });
        let entry = CacheEntry {
            scope: k.scope,
            hash: k.hash,
            key: k.key,
            reply: serde_json::to_value(reply).expect("a reply serializes"),
            expires_ms: now.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX)),
        };
        let swept = match io.cache_vectors() {
            Some(vectors) => delete_expired_vectors(store, vectors, now).await,
            None => true,
        };
        if swept {
            let _ = store.prune_cache(now).await;
        }
        if store.cache(entry).await.is_err() {
            return;
        }
        if let Some((record, vectors)) = similar {
            let _ = vectors.upsert(vec![record]).await;
        }
    }

    /// Compiles the redactor of a run with the record on. Output: `None`
    /// with the record off, else the redactor or the failed outcome.
    fn redactor(&mut self) -> Result<Option<Redactor>, StepOutcome> {
        let Some(config) = &self.spec.record else {
            return Ok(None);
        };
        match Redactor::new(config) {
            Ok(r) => Ok(Some(r)),
            Err(e) => Err(self.fail("record_redact", format!("record.redact: {e}"))),
        }
    }

    /// Writes one billed call to the interaction record, redacted, when
    /// the record is on: the reply, or the error of a failed call that
    /// reached the vendor. Every billed call of the run gets the next
    /// sequence number, so a resumed step writes the same keys and changes
    /// nothing. A refused row waits in `unrecorded_rows`; only a redaction
    /// config that does not compile fails the step.
    #[allow(clippy::too_many_arguments)]
    async fn record_call(
        &mut self,
        io: &dyn AgentIo,
        handle: &ModelHandle,
        req: &CompletionRequest,
        reply: Result<&CompletionResponse, &str>,
        usage: Usage,
        started_ms: i64,
        source: ReplySource,
    ) -> Result<(), StepOutcome> {
        let Some(redactor) = self.redactor()? else {
            return Ok(());
        };
        let seq = self.replies;
        self.replies += 1;
        let response = match reply {
            Ok(reply) => record::response(&redactor, reply).0,
            Err(error) => serde_json::json!({"error": redactor.text(error)}),
        };
        let row = InteractionRow {
            run_id: self.run_id,
            step: self.steps,
            seq,
            persona: self.spec.persona.clone(),
            model: handle.model.id().to_string(),
            source,
            request: record::request(&redactor, req).0,
            response,
            usage,
            started_ms,
            finished_ms: io.clock().now_ms(),
        };
        self.write_row(io, Unrecorded::Call(row)).await;
        Ok(())
    }

    /// Adds `usage`, a reply's or a failed call's, already priced by
    /// `priced_reply` or `priced`, to the run, to `used` and to the
    /// ledger, and moves the call's reservation `held` to the holds kept
    /// for that cost. A key the ledger fails to take stays in
    /// `unrecorded`, saved with the run, and its hold is kept; the next
    /// step records it before anything else, so the paid call is never
    /// made again.
    async fn bill(
        &mut self,
        io: &dyn AgentIo,
        usage: Usage,
        used: &mut Usage,
        held: Option<budget::Reservation>,
    ) {
        self.usage += usage;
        *used += usage;
        let at_ms = Some(io.clock().now_ms());
        let hold = held.as_ref().and_then(budget::Reservation::stored);
        let (op, keys) = match self.in_flight.take() {
            Some(flight) => {
                assert_eq!(flight.hold, hold, "the call is billed under its own hold");
                (flight.op, flight.keys)
            }
            None => (
                hold.is_none().then(|| call_op(self.run_id)),
                budget::period_keys(&self.limits),
            ),
        };
        self.unrecorded.extend(keys.into_iter().map(|key| Owed {
            key,
            usage,
            hold,
            at_ms,
            op: op.clone(),
            slot: None,
        }));
        self.kept.0.extend(held);
        if let Err(e) = self.settle(io).await {
            ledger_failed("budget.record", &e);
        }
    }

    /// Runs the step's tool `calls` at once, each allowed an even part of
    /// the smaller of the run's and the periods' remaining room, then adds
    /// the spend they report to the run and to each ledger key the tool did
    /// not record already, plus what a tool hands over as owed. A key the
    /// ledger refuses stays owed, as in `bill`, and the next step records
    /// it first. The spend is counted and its holds ended before the calls
    /// are written to the interaction record, so a record that fails never
    /// drops paid spend. Returns `Continue`, `Retry` when the ledger cannot
    /// be read, or `Failed` when the record's redaction does not compile.
    async fn call_tools(&mut self, io: &dyn AgentIo, calls: &[PendingCall]) -> StepOutcome {
        assert!(!calls.is_empty(), "a tool step has at least one call");
        let count = u64::try_from(calls.len()).expect("a step has far fewer than 2^64 calls");
        let period = match budget::period_room(&self.limits, io.ledger()).await {
            Ok(room) => room,
            Err(e) => return unrecorded_retry(&e),
        };
        let run = self
            .limits
            .run
            .map(|max| max.saturating_sub(self.usage.cost_usd_micros));
        let each = [run, period]
            .into_iter()
            .flatten()
            .min()
            .map(|room| room / count);
        let starved = period.is_some_and(|room| room / count == 0);
        let run_spent = run == Some(0);
        let holds = match self.hold_tools(io, calls, each, starved, run_spent).await {
            Ok(holds) => holds,
            Err(outcome) => return outcome,
        };
        assert_eq!(holds.len(), calls.len());
        let ledger = LedgerId::of(io.ledger());
        let keys = budget::period_keys(&self.limits);
        let (scope, user) = (self.limits.scope.clone(), self.limits.user.clone());
        let (scope, user) = (&scope, &user);
        for c in calls {
            self.emit(
                io,
                EventBody::ToolCallStarted {
                    call_id: c.id.clone(),
                    name: c.name.clone(),
                },
            );
        }
        let (run_id, step) = (self.run_id, self.steps);
        let started_ms = io.clock().now_ms();
        let allowed = &self.spec.tools;
        let stop = &self.stop.0;
        let outputs = join_all(calls.iter().enumerate().map(|(i, c)| {
            let ctx = ToolContext::for_call(run_id, step, i)
                .with_max_usd_micros(each)
                .with_max_run_usd_micros(run.map(|room| room / count))
                .with_ledger(ledger, keys.clone())
                .with_periods(scope.clone(), user.clone())
                .with_stop(stop.clone());
            let allowed = allowed.contains(&c.name);
            async move {
                let key = format!("{run_id}:{step}:{i}");
                let out = call_traced(io, c, allowed, &ctx, key).await;
                (out, io.clock().now_ms())
            }
        }))
        .await;
        let (outputs, finished): (Vec<ToolOutput>, Vec<i64>) = outputs.into_iter().unzip();
        assert_eq!(outputs.len(), calls.len());
        let spent = outputs
            .iter()
            .fold(Usage::default(), |acc, o| acc + o.usage);
        let before = self.usage.cost_usd_micros;
        self.usage += spent;
        assert!(self.usage.cost_usd_micros >= before, "tool spend only adds");
        for ((out, held), done_ms) in outputs.iter().zip(&holds).zip(&finished) {
            let hold = held.as_ref().and_then(budget::Reservation::stored);
            let op = hold.is_none().then(|| call_op(self.run_id));
            let unrecorded = keys.iter().filter(|k| !out.recorded_keys.contains(k));
            let spent = unrecorded.filter(|_| out.usage != Usage::default());
            self.unrecorded.extend(spent.map(|k| Owed {
                key: k.clone(),
                usage: out.usage,
                hold,
                at_ms: Some(*done_ms),
                op: op.clone(),
                slot: None,
            }));
            self.take_room(out.room.as_ref());
            self.take_over(&out.owed, &keys, *done_ms);
        }
        self.kept.0.extend(holds.into_iter().flatten());
        if let Err(e) = self.settle(io).await {
            ledger_failed("budget.record", &e);
        }
        if let Err(outcome) = self
            .record_tools(io, calls, &outputs, started_ms, &finished)
            .await
        {
            return outcome;
        }
        let mut parts = Vec::with_capacity(calls.len());
        for (c, out) in calls.iter().zip(outputs) {
            self.emit(
                io,
                EventBody::ToolCallFinished {
                    call_id: c.id.clone(),
                    is_error: out.is_error,
                },
            );
            parts.push(ContentPart::ToolResult {
                call_id: c.id.clone(),
                content: out.content,
                is_error: out.is_error,
            });
        }
        self.messages
            .push(Message::new(Role::Tool, parts).expect("tool results form a valid tool message"));
        self.state = RunState::CallModel;
        StepOutcome::Continue
    }

    /// Holds `each` under the period caps, once per call in `calls` whose
    /// allowed tool `needs_held_room`, so another run of the same user
    /// cannot spend that room while the tools run. Each call gets its own
    /// hold, since `record_held` ends a hold on a key at its first record.
    /// A call whose tool `needs_held_room` is refused at once when the run
    /// cap is `run_spent`, with the `run` pause of a model call.
    /// Output: the holds by call index, or `Retry` when the ledger fails and
    /// `Paused` when another run took the room, with every hold released.
    async fn hold_tools(
        &mut self,
        io: &dyn AgentIo,
        calls: &[PendingCall],
        each: Option<u64>,
        starved: bool,
        run_spent: bool,
    ) -> Result<Vec<Option<budget::Reservation>>, StepOutcome> {
        let periods = Limits {
            scope: self.limits.scope.clone(),
            user: self.limits.user.clone(),
            ..Limits::default()
        };
        let amount = match each {
            Some(_) if starved => 0,
            Some(each) if each > 0 && (periods.scope.is_some() || periods.user.is_some()) => {
                each.min(i64::MAX as u64)
            }
            _ if run_spent => 0,
            _ => return Ok(calls.iter().map(|_| None).collect()),
        };
        let mut holds = Vec::with_capacity(calls.len());
        for c in calls {
            let held = self.spec.tools.contains(&c.name)
                && io.tools().get(&c.name).is_some_and(|t| t.needs_held_room());
            if !held {
                holds.push(None);
                continue;
            }
            let admitted = match amount {
                0 if run_spent => Ok(Err(budget::spent_run())),
                0 => match budget::spent_layer(&periods, io.ledger()).await {
                    Ok(Some(layer)) => Ok(Err(layer)),
                    Ok(None) => {
                        holds.push(None);
                        continue;
                    }
                    Err(e) => Err(e),
                },
                _ => budget::admit(&periods, &Price::FREE, 0, amount, io.ledger()).await,
            };
            let failed = match admitted {
                Ok(Ok(reservation)) => {
                    holds.push(Some(reservation));
                    continue;
                }
                Ok(Err(layer)) => {
                    let reason = PauseReason::Budget {
                        limit: layer.into(),
                    };
                    assert!(
                        matches!(self.state, RunState::CallTools { .. }),
                        "tools are held in a tool step"
                    );
                    self.state = RunState::Paused {
                        reason: reason.clone(),
                        resume: Box::new(self.state.clone()),
                    };
                    StepOutcome::Paused(reason)
                }
                Err(e) => unrecorded_retry(&e),
            };
            for reservation in holds.into_iter().flatten() {
                release(io, reservation).await;
            }
            return Err(failed);
        }
        assert_eq!(holds.len(), calls.len(), "one entry per call");
        Ok(holds)
    }

    /// Writes the step's tool calls to the interaction record, redacted,
    /// when the record is on; a refused row waits in `unrecorded_rows`.
    /// Output: the failed outcome when the redaction config is bad.
    async fn record_tools(
        &mut self,
        io: &dyn AgentIo,
        calls: &[PendingCall],
        outputs: &[ToolOutput],
        started_ms: i64,
        finished: &[i64],
    ) -> Result<(), StepOutcome> {
        assert_eq!(calls.len(), outputs.len());
        assert_eq!(calls.len(), finished.len());
        let Some(redactor) = self.redactor()? else {
            return Ok(());
        };
        for ((c, out), &finished_ms) in calls.iter().zip(outputs).zip(finished) {
            let row = ToolRow {
                run_id: self.run_id,
                step: self.steps,
                call_id: c.id.clone(),
                name: c.name.clone(),
                arguments: redactor.value(&c.arguments).0,
                result: record::tool_result(&redactor, &out.content).0,
                is_error: out.is_error,
                started_ms,
                finished_ms,
            };
            self.write_row(io, Unrecorded::Tool(row)).await;
        }
        Ok(())
    }

    async fn check(&mut self, io: &dyn AgentIo, answer: &str, used: &mut Usage) -> StepOutcome {
        let (output, mut errors) = match &self.spec.output {
            None => (Value::String(answer.to_string()), Vec::new()),
            Some(schema) => match parse_json(answer) {
                Err(e) => (Value::Null, vec![e]),
                Ok(v) => {
                    let errs = validate(schema, &v);
                    (v, errs)
                }
            },
        };
        if errors.is_empty() {
            for call in self.spec.evals.clone() {
                if call.name == "judge" {
                    match self.judge(io, &call, &output, answer, used).await {
                        Ok(None) => {}
                        Ok(Some(reason)) => errors.push(format!("judge: {reason}")),
                        Err(outcome) => return outcome,
                    }
                    continue;
                }
                let Some(f) = io.evals().get(&call.name) else {
                    let error = format!("eval `{}` is not registered", call.name);
                    return self.fail("unknown_eval", error);
                };
                let mut span = trace_span!(Trace::Evals, "eval.run", name = call.name.as_str());
                let passed = f(&output, &call.args);
                span.record("passed", passed.is_ok());
                if let Err(e) = passed {
                    errors.push(format!("{}: {e}", call.name));
                }
            }
        }
        if errors.is_empty() {
            self.state = RunState::Done {
                output: output.clone(),
            };
            return StepOutcome::Done(output);
        }
        if !self.repaired && self.model_calls < self.spec.max_turns {
            self.repaired = true;
            self.state = RunState::Repair { errors };
            return StepOutcome::Continue;
        }
        self.fail("eval_failed", errors.join("; "))
    }

    async fn judge(
        &mut self,
        io: &dyn AgentIo,
        call: &Call,
        output: &Value,
        answer: &str,
        used: &mut Usage,
    ) -> Result<Option<String>, StepOutcome> {
        let criteria = call
            .args
            .first()
            .and_then(Value::as_str)
            .expect("judge criteria checked at persona load");
        let min_score = call
            .args
            .get(1)
            .and_then(Value::as_f64)
            .expect("judge min_score checked at persona load");
        let selector = call
            .args
            .get(2)
            .and_then(Value::as_str)
            .unwrap_or(self.spec.model.as_str())
            .to_string();
        let mut span = trace_span!(
            Trace::Evals,
            "eval.judge",
            name = "judge",
            selector = selector_value(&selector),
        );
        let handle = match io.model(&selector).await {
            Ok(h) => h,
            Err(e) => {
                span.fail("judge model unavailable");
                span.record("reason", "no_model");
                span.record("error", content(e.to_string()));
                return Err(self.fail("no_model", format!("judge: {e}")));
            }
        };
        let req = judge_request(criteria, output);
        let resume = RunState::Check {
            answer: answer.to_string(),
        };
        self.why = Why::default();
        let reply = match span
            .instrument(self.call(io, &handle, &req, false, used, resume))
            .await
        {
            Ok(reply) => reply,
            Err(outcome) => {
                span.fail("judge call did not complete");
                span.record("reason", self.incomplete_code(&outcome));
                return Err(outcome);
            }
        };
        let text = reply.message.text_content();
        let verdict = judge_verdict(&text, min_score);
        if span.is_enabled() {
            span.record("passed", verdict.is_ok());
            if let Some(score) = parse_json(&text).ok().and_then(|v| v["score"].as_f64()) {
                span.record("score", score);
            }
        }
        Ok(verdict.err())
    }
}

/// Drives `run` until it is done, failed, paused or asks for a retry,
/// saving a checkpoint to `store` before the first step (when the store has
/// none) and after every step. Returns the last outcome. After a failed
/// save, drop the in-memory run and restore it from the store; stepping it
/// on records its debt under ops a restore will not reproduce. A ledger
/// write that commits and then errors stays owed under its call op or
/// hold, and the next settle records it once as `AgentRun::step` says.
/// Dropping this future is cancel-unsafe as `AgentRun::step`'s
/// "Cancel safety" section says.
pub async fn drive(
    run: &mut AgentRun,
    io: &dyn AgentIo,
    store: &dyn CheckpointStore,
) -> Result<StepOutcome, AgentError> {
    if store.latest(run.run_id).await?.is_none() {
        store.save(run.checkpoint()).await?;
    }
    loop {
        let outcome = run.step(io).await;
        store.save(run.checkpoint()).await?;
        if outcome != StepOutcome::Continue {
            return Ok(outcome);
        }
    }
}

/// Returns `usage` with its cost from `handle`'s price, or as the model set
/// it when it routes or is metered at the handle price.
fn priced(handle: &ModelHandle, mut usage: Usage) -> Usage {
    if repriced(handle) {
        usage.cost_usd_micros = handle.price.cost_usd_micros(&usage);
    }
    usage
}

/// Reports whether the run prices `handle`'s calls itself: the model does
/// not price its replies, or meters them at a price other than the
/// handle's.
fn repriced(handle: &ModelHandle) -> bool {
    let metered_elsewhere = handle
        .model
        .meter_price()
        .is_some_and(|p| p != handle.price);
    !handle.model.prices_replies() || metered_elsewhere
}

/// Returns a failed call's usage to bill: as `priced`, and when the run sets the
/// cost, plus the fee of every hosted web search `req` allows, since a
/// call that reached the provider may have run them and no reply says how
/// many.
fn priced_failure(handle: &ModelHandle, req: &CompletionRequest, usage: Usage) -> Usage {
    let mut billed = priced(handle, usage);
    if repriced(handle) {
        let fees = req
            .max_web_searches()
            .saturating_mul(handle.price.search_usd_micros);
        billed.cost_usd_micros = billed.cost_usd_micros.saturating_add(fees);
    }
    billed
}

/// Returns a reply's usage to bill: as `priced`, and when the run sets the
/// cost, at least the handle price of the whole reply, its tokens plus the
/// fee of every hosted web search it ran.
fn priced_reply(handle: &ModelHandle, reply: &CompletionResponse) -> Usage {
    let mut usage = priced(handle, reply.usage);
    if repriced(handle) {
        usage.cost_usd_micros = usage
            .cost_usd_micros
            .max(handle.price.reply_cost_usd_micros(reply));
    }
    usage
}

/// Finds a call of the last assistant message in `messages` that no tool
/// message after it answers. Takes the messages before a cut; returns the
/// first unanswered call id, or `None` when that exchange is complete.
fn unanswered_call(messages: &[Message]) -> Option<&str> {
    let last = messages.iter().rposition(|m| m.role == Role::Assistant)?;
    let answered: std::collections::HashSet<&str> = messages[last + 1..]
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match p {
            ContentPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    messages[last]
        .tool_calls()
        .map(|(id, _, _)| id)
        .find(|id| !answered.contains(id))
}

/// Index hash of the local cache: std SipHash with fixed zero keys. A
/// toolchain that changes it only makes old entries miss, since a hit
/// also compares the stored bytes. Input: the bytes. Output: the hash.
/// The position of the latest user message, the one a lookup by meaning
/// compares. Output: the index, or `None` without a user message.
fn last_user(req: &CompletionRequest) -> Option<usize> {
    req.messages.iter().rposition(|m| m.role == Role::User)
}

/// Searches `vectors` for the first live entry of `scope` near `vector`
/// at or above the threshold, in at most `SIMILAR_ROUNDS` searches with
/// one embedded vector. Near matches whose entry the cache no longer
/// holds are deleted, also on a hit, and the search runs again while a
/// full page of candidates held some and the delete removed any. A store
/// error never deletes a vector. Output: the stored reply, or `None`.
async fn similar_hit(
    store: &dyn ResponseCache,
    vectors: &dyn VectorStore,
    scope: &str,
    vector: &[f32],
    similar: &SimilarKey,
    now: i64,
) -> Option<CompletionResponse> {
    for _ in 0..SIMILAR_ROUNDS {
        let mut hits = vectors
            .search(vector, SIMILAR_CANDIDATES, &similar.filter)
            .await
            .ok()?;
        let full = hits.len() >= SIMILAR_CANDIDATES;
        hits.truncate(SIMILAR_CANDIDATES);
        let mut dead = Vec::new();
        let mut found = None;
        for hit in hits.into_iter().filter(|h| h.score >= similar.threshold) {
            let reference = hit.id.as_bytes();
            match store.cached(scope, sip(reference), reference, now).await {
                Ok(Some(value)) => {
                    if let Ok(reply) = serde_json::from_value(value) {
                        found = Some(reply);
                        break;
                    }
                }
                Ok(None) => dead.push(hit.id),
                Err(_) => {}
            }
        }
        if dead.is_empty() {
            return found;
        }
        let removed = vectors.delete(&dead).await.unwrap_or(0);
        if found.is_some() || !full || removed == 0 {
            return found;
        }
    }
    None
}

/// Takes expired entries stored for matching by meaning out of the cache
/// in batches of `EXPIRED_VECTORS_BATCH`, at most `EXPIRED_VECTORS_ROUNDS`
/// times, and deletes their vectors, so no expired entry is pruned
/// before its vector is deleted. Output: true when every expired similar
/// entry was taken, so the caller may prune the rest; false on an error
/// or when entries are left for the next stored reply.
async fn delete_expired_vectors(
    store: &dyn ResponseCache,
    vectors: &dyn VectorStore,
    now: i64,
) -> bool {
    for _ in 0..EXPIRED_VECTORS_ROUNDS {
        let Ok(mut keys) = store
            .take_expired(now, SIMILAR_PREFIX.as_bytes(), EXPIRED_VECTORS_BATCH)
            .await
        else {
            return false;
        };
        let full = keys.len() >= EXPIRED_VECTORS_BATCH;
        keys.truncate(EXPIRED_VECTORS_BATCH);
        let ids: Vec<String> = keys
            .into_iter()
            .filter_map(|k| String::from_utf8(k).ok())
            .collect();
        if !ids.is_empty() && vectors.delete(&ids).await.is_err() {
            return false;
        }
        if !full {
            return true;
        }
    }
    false
}

/// The text a lookup by meaning embeds: the text parts of the latest user
/// message, one blank line apart. Everything before it must match exactly,
/// so a shared history never makes two different questions look alike.
/// Output: the text, empty when there is none.
fn request_text(req: &CompletionRequest) -> String {
    let Some(i) = last_user(req) else {
        return String::new();
    };
    let parts = req.messages[i].parts.iter().filter_map(|p| match p {
        ContentPart::Text { text } => Some(text.as_str()),
        _ => None,
    });
    parts.collect::<Vec<_>>().join("\n\n")
}

/// The canonical bytes of everything a lookup by meaning matches
/// exactly: the model id and the request with the text parts of its
/// latest user message blanked, so the system prompt, the history, tool
/// calls, tool results, images, tools, schema and parameters must all be
/// equal. Output: the bytes.
fn request_shape(model: &str, req: &CompletionRequest) -> Vec<u8> {
    let mut value = serde_json::to_value(req).expect("a request serializes");
    let parts = last_user(req).and_then(|i| value.pointer_mut(&format!("/messages/{i}/parts")));
    for part in parts.and_then(Value::as_array_mut).into_iter().flatten() {
        if part["type"] == "text" {
            part["text"] = Value::from("");
        }
    }
    serde_json::to_vec(&serde_json::json!({"model": model, "request": value}))
        .expect("a request serializes")
}

fn sip(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::hash::DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::{Call, check_judge_readable};
    use serde_json::{Value, json};

    #[test]
    fn a_judge_min_score_loads_when_it_reads_as_a_float() {
        let judge = |score: Value| {
            check_judge_readable(&Call {
                name: "judge".into(),
                args: vec![json!("criteria"), score],
            })
        };
        for score in [json!(-1), json!(1e308), json!(i64::MIN), json!(u64::MAX)] {
            assert_eq!(judge(score.clone()), Ok(()), "{score}");
        }
        for score in [json!(null), json!("7"), json!([7])] {
            assert!(judge(score.clone()).is_err(), "{score}");
        }
    }
}
