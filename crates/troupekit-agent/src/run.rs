//! The agent run state machine: states, outcomes, steps, checkpoints and billing.

use crate::budget::{self, Limits};
use crate::dsl::Call;
use crate::error::AgentError;
use crate::eval::{judge_request, judge_verdict, repair_message};
use crate::io::{AgentIo, ModelHandle};
use crate::persona::{Persona, SavedTrace, open_trace};
use crate::schema::{parse_json, validate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Instant;
use troupekit_core::error::{CoreError, ProviderErrorKind};
use troupekit_core::event::{Event, EventBody, PauseReason, Usage};
use troupekit_core::ids::RunId;
use troupekit_core::join::join_all;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{Checkpoint, CheckpointStore};
use troupekit_providers::{CompletionRequest, CompletionResponse, Delta, FailedCall, StopReason};
use troupekit_tools::{ToolContext, ToolOutput};
use troupekit_trace::{Trace, TraceSpec, content, trace, trace_span};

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

/// What one [`AgentRun::step`] did.
///
/// `Paused`, `Done` and `Failed` repeat on every further step.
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
/// #         let usage = Usage { input_tokens: 10, output_tokens: 5, cost_usd_micros: 0 };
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unrecorded: Vec<(String, Usage, Option<u64>)>,
    #[serde(skip)]
    kept: KeptHolds,
    #[serde(skip)]
    taken: Taken,
}

/// How many entries of the owed list saved at step `.0` this run took
/// since, in memory only: a step cut inside its settle leaves the run at
/// that step, and the entries left keep their index in the saved list.
/// Two runs compare equal whatever it holds.
#[derive(Debug, Clone, Copy, Default)]
struct Taken(Option<(u64, usize)>);

impl PartialEq for Taken {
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

impl PartialEq for KeptHolds {
    fn eq(&self, _: &Self) -> bool {
        true
    }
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
        trace!(
            Trace::Budget,
            "budget.release",
            ok = false,
            error = content(e.to_string()),
        );
    }
}

/// Returns the record-once op of the entry at `index` of the owed list a run saved
/// at step `at`: `{run_id}@{at}#{index}`. A run restored from that
/// checkpoint derives the same op, so the ledger takes the entry once.
fn owed_op(run_id: RunId, at: u64, index: usize) -> String {
    format!("{run_id}@{at}#{index}")
}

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
    /// registered, or `io` serves no model for the persona or a judge.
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
        if let Some(t) = persona.tools.iter().find(|t| io.tools().get(t).is_none()) {
            return Err(setup(format!("tool `{t}` is not registered")));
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
            unrecorded: Vec::new(),
            kept: KeptHolds::default(),
            taken: Taken::default(),
        })
    }

    /// Restores a run from `cp`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::Checkpoint`] when the state does not parse, has
    /// unknown fields, has another [`RUN_FORMAT`], does not match the
    /// checkpoint's run id and step, or saves a trace with an unknown
    /// category or an unsafe file path.
    pub fn from_checkpoint(cp: &Checkpoint) -> Result<AgentRun, AgentError> {
        let run: AgentRun = serde_json::from_value(cp.state.clone())
            .map_err(|e| AgentError::Checkpoint(e.to_string()))?;
        if run.format != RUN_FORMAT {
            return Err(AgentError::Checkpoint(format!(
                "run format {} is not {RUN_FORMAT}",
                run.format
            )));
        }
        if run.run_id != cp.run_id || run.steps != cp.step {
            return Err(AgentError::Checkpoint(
                "checkpoint header does not match its state".into(),
            ));
        }
        if let Some(saved) = &run.trace {
            saved.check_loaded().map_err(AgentError::Checkpoint)?;
        }
        Ok(run)
    }

    /// Snapshots the run for a [`CheckpointStore`]: step 0 before the first
    /// step, then one more after each step, whatever its outcome.
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            run_id: self.run_id,
            step: self.steps,
            state: serde_json::to_value(self).expect("run state serializes"),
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

    /// Returns true while a call's cost is not yet in the ledger: the
    /// next `step` records it before anything else, even on a run that is
    /// done, failed or paused. A restored checkpoint keeps it.
    /// A call's debt is durable once its step is saved: a lost save loses it;
    /// the rerun records its own.
    pub fn owes(&self) -> bool {
        !self.unrecorded.is_empty()
    }

    /// Records the cost this run still owes and nothing else: no model or
    /// tool call. For a caller holding a run it will not step again, such
    /// as a failed graph's agent node or a run past its retry cap. A run
    /// that owed takes the next step once the settle returns, so a caller
    /// saves it as such; a settle cut before it returns leaves the step
    /// unchanged, so the next settle keeps the entries' indexes.
    ///
    /// # Errors
    ///
    /// Returns the first ledger failure, with the rest still owed.
    pub async fn settle_owed(&mut self, io: &dyn AgentIo) -> Result<(), CoreError> {
        if !self.owes() {
            return Ok(());
        }
        let at = self.steps;
        let settled = self.settle(io, Some(at)).await;
        self.steps += 1;
        settled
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
    /// spec the step nests in the active scope, keeping content only when
    /// both the scope and the spec keep it, or writes its trace file. After
    /// a failed save, or once a step's future was dropped before it returned,
    /// drop the in-memory run without saving it and restore it from the
    /// store; stepping or saving it on can record its debt twice. That
    /// restore does not cover a ledger write that commits and then returns
    /// an error: the cost stays owed in the run, and the next step records
    /// it again, which a host cannot prevent before 0.5. The SQLite and
    /// Postgres stores record through a store hold and are not affected.
    pub async fn step(&mut self, io: &dyn AgentIo) -> StepOutcome {
        let working = !matches!(
            self.state,
            RunState::Done { .. } | RunState::Failed { .. } | RunState::Paused { .. }
        );
        let Some(spec) = self.trace().filter(|_| working) else {
            return self.step_once(io).await;
        };
        if let Some(scope) = troupekit_trace::current() {
            let content = scope.content() && spec.content();
            let nested = scope.nest(spec.categories(), Some(content));
            assert!(!nested.content() || scope.content());
            return nested.in_scope(self.step_once(io)).await;
        }
        match open_trace(&spec, &self.spec.persona, self.run_id) {
            Ok(tracer) => tracer.in_scope(self.step_once(io)).await,
            Err(_) => self.step_once(io).await,
        }
    }

    async fn step_once(&mut self, io: &dyn AgentIo) -> StepOutcome {
        if !self.unrecorded.is_empty() {
            if let Err(e) = self.settle(io, Some(self.steps)).await {
                self.steps += 1;
                self.retries = self.retries.saturating_add(1);
                return unrecorded_retry(&e);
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
            persona = self.spec.persona.as_str(),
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

    fn emit(&mut self, io: &dyn AgentIo, body: EventBody) {
        io.events().emit(Event {
            run_id: self.run_id,
            seq: self.seq,
            at_ms: io.clock().now_ms(),
            body,
        });
        self.seq += 1;
    }

    fn fail(&mut self, error: String) -> StepOutcome {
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
        }
    }

    async fn call_model(&mut self, io: &dyn AgentIo, used: &mut Usage) -> StepOutcome {
        let held = self.model_calls < self.spec.max_turns;
        trace!(
            Trace::Laws,
            "law.check",
            law = "step_keeps_model_calls_within_max_turns",
            held = held,
            model_calls = self.model_calls,
            max_turns = self.spec.max_turns,
        );
        if !held {
            return self.fail(format!("max_turns {} reached", self.spec.max_turns));
        }
        let handle = match io.model(&self.spec.model).await {
            Ok(h) => h,
            Err(e) => return self.fail(e.to_string()),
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
        let mut held = Some(reservation);
        let result = self
            .call_admitted(io, handle, req, stream, used, &mut held)
            .await;
        if let Some(unbilled) = held {
            release(io, unbilled).await;
        }
        result
    }

    /// Records the cost the ledger has not taken yet, key by key, dropping
    /// each entry once its key took it, so a key already charged is never
    /// charged again. When nothing is left, releases the holds kept for
    /// that cost, an in-process one inside the ledger's turn, and the store
    /// holds named by the owed entries, which a restored or cancelled run
    /// only knows by the id saved with each entry. With `at`, the step the
    /// owed list was saved at, a hold-less entry of that list records with
    /// `record_once` under `owed_op`. Returns the first ledger failure,
    /// with the rest kept.
    async fn settle(&mut self, io: &dyn AgentIo, at: Option<u64>) -> Result<(), CoreError> {
        let mut ids: Vec<u64> = self.unrecorded.iter().filter_map(|(_, _, h)| *h).collect();
        ids.dedup();
        let before = match (at, self.taken.0) {
            (Some(at), Some((step, taken))) if step == at => taken,
            _ => 0,
        };
        let saved = at.map(|at| (at, before + self.unrecorded.len()));
        let turn = budget::settling(&self.kept.0).await;
        let mut index = before;
        while let Some((key, usage, hold)) = self.unrecorded.first().cloned() {
            match (hold, saved) {
                (Some(id), _) => io.ledger().record_held(&key, usage, id).await?,
                (None, Some((at, owed))) if index < owed => {
                    let op = owed_op(self.run_id, at, index);
                    io.ledger().record_once(&key, usage, &op).await?;
                }
                (None, _) => io.ledger().record(&key, usage).await?,
            }
            self.unrecorded.remove(0);
            index += 1;
            if let Some((at, _)) = saved {
                self.taken = Taken(Some((at, index)));
            }
        }
        assert!(self.unrecorded.is_empty());
        for reservation in std::mem::take(&mut self.kept.0) {
            ids.retain(|id| Some(*id) != reservation.stored());
            release(io, reservation).await;
        }
        drop(turn);
        for id in ids {
            if let Err(e) = io.ledger().release(id).await {
                trace!(
                    Trace::Budget,
                    "budget.release",
                    ok = false,
                    error = content(e.to_string()),
                );
            }
        }
        assert!(self.kept.0.is_empty());
        Ok(())
    }

    /// Makes one admitted model call and bills it, on success and on a
    /// failed call that reported usage, moving `held` to the run's kept
    /// holds with the bill. `held` is left for the caller to release when
    /// nothing was billed. Returns the reply, or the step outcome.
    async fn call_admitted(
        &mut self,
        io: &dyn AgentIo,
        handle: &ModelHandle,
        req: &CompletionRequest,
        stream: bool,
        used: &mut Usage,
        held: &mut Option<budget::Reservation>,
    ) -> Result<CompletionResponse, StepOutcome> {
        let mut span = trace_span!(
            Trace::Models,
            "model.call",
            model = handle.model.id(),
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
            span.record("retryable", e.is_retryable());
            span.record("error", content(e.to_string()));
        }
        let mut reply = match result {
            Ok(r) => r,
            Err(FailedCall { error: e, usage }) => {
                drop(span);
                if usage != Usage::default() {
                    self.bill(io, priced_failure(handle, req, usage), used, held)
                        .await;
                }
                if e.is_retryable() {
                    return Err(StepOutcome::Retry {
                        error: e.to_string(),
                        retry_after_ms: e.retry_after_ms,
                    });
                }
                self.host_failed = e.kind == ProviderErrorKind::Host;
                return Err(self.fail(e.to_string()));
            }
        };
        reply.usage = priced_reply(handle, &reply);
        if span.is_enabled() {
            span.record("input_tokens", reply.usage.input_tokens);
            span.record("output_tokens", reply.usage.output_tokens);
            span.record("cost_usd_micros", reply.usage.cost_usd_micros);
            span.record("stop", format!("{:?}", reply.stop));
            span.record("reply", content(reply.message.text_content()));
        }
        drop(span);
        self.bill(io, reply.usage, used, held).await;
        Ok(reply)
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
        held: &mut Option<budget::Reservation>,
    ) {
        let held = held
            .take()
            .expect("a call is billed once, while its hold is live");
        self.usage += usage;
        *used += usage;
        self.unrecorded.extend(
            budget::ledger_keys(&self.limits)
                .into_iter()
                .map(|k| (k, usage, held.stored())),
        );
        self.kept.0.push(held);
        if let Err(e) = self.settle(io, None).await {
            trace!(
                Trace::Budget,
                "budget.record",
                ok = false,
                error = content(e.to_string()),
            );
        }
    }

    async fn call_tools(&mut self, io: &dyn AgentIo, calls: &[PendingCall]) -> StepOutcome {
        assert!(!calls.is_empty(), "a tool step has at least one call");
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
        let allowed = &self.spec.tools;
        let outputs = join_all(calls.iter().enumerate().map(|(i, c)| {
            let ctx = ToolContext::for_call(run_id, step, i);
            async move {
                let mut span = trace_span!(
                    Trace::Tools,
                    "tool.call",
                    name = c.name.as_str(),
                    call_id = c.id.as_str(),
                    args = content(c.arguments.to_string()),
                );
                let out = if allowed.contains(&c.name) {
                    let call = io.tools().call(&c.name, c.arguments.clone(), &ctx);
                    ToolOutput::from_result(span.instrument(call).await)
                } else {
                    ToolOutput::error(format!("tool `{}` is not allowed for this agent", c.name))
                };
                if span.is_enabled() {
                    span.record("is_error", out.is_error);
                    span.record("output", content(out.content.as_str()));
                }
                out
            }
        }))
        .await;
        assert_eq!(outputs.len(), calls.len());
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
                    return self.fail(format!("eval `{}` is not registered", call.name));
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
        self.fail(errors.join("; "))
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
            selector = selector.as_str(),
        );
        let handle = match io.model(&selector).await {
            Ok(h) => h,
            Err(e) => {
                span.fail("judge model unavailable");
                span.record("error", content(e.to_string()));
                return Err(self.fail(format!("judge: {e}")));
            }
        };
        let req = judge_request(criteria, output);
        let resume = RunState::Check {
            answer: answer.to_string(),
        };
        let reply = match span
            .instrument(self.call(io, &handle, &req, false, used, resume))
            .await
        {
            Ok(reply) => reply,
            Err(outcome) => {
                span.fail("judge call did not complete");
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
/// save, or once this future was dropped before it returned, drop the
/// in-memory run without saving it and restore it from the store; stepping
/// or saving it on can record its debt twice. That restore does not cover a
/// ledger write that commits and then returns an error: the cost stays owed
/// in the run, and the next step records it again, which a host cannot
/// prevent before 0.5. The SQLite and Postgres stores record through a
/// store hold and are not affected.
///
/// # Errors
///
/// Returns [`AgentError::Store`] when the store fails to read or save a
/// checkpoint.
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
