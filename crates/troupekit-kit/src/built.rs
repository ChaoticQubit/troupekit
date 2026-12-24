use crate::error::KitError;
use crate::laws::Laws;
use crate::trace::{Traced, Tracing, path_of, root_span};
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use troupekit_agent::delegate::{AgentTool, DelegateSettings};
use troupekit_agent::{
    AgentError, AgentIo, AgentRun, EventSink, Limits, Persona, RunState, SimpleIo, StepOutcome,
    UsageLedger, shared_cache_warning,
};
use troupekit_core::event::{Event, Usage};
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{CheckpointStore, JobQueue, LeaseKeeper};
use troupekit_tools::Tool;
use troupekit_trace::Trace;

mod start;
mod stream;

pub use start::{MAX_STEPS_PER_WINDOW, Progress};
pub(crate) use stream::{
    Cancel, Claim, Held, Queue, StreamIo, detached, held_store, kept_store, lease, leased,
    settle_if_lost, try_lease,
};
pub use stream::{RunStream, StreamSettings};

const BASE_RETRY_MS: u64 = 500;
const MAX_RETRY_MS: u64 = 30_000;

pub(crate) struct Discard;

impl EventSink for Discard {
    fn emit(&self, _event: Event) {}
}

/// What an agent runs on: one user text, or a prepared conversation.
/// Built from `&str`, `String`, one `Message` or a `Vec<Message>`.
/// An empty conversation fails when the run starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Input(Vec<Message>);

impl Input {
    pub(crate) fn into_messages(self) -> Vec<Message> {
        self.0
    }
}

impl From<&str> for Input {
    fn from(text: &str) -> Self {
        Input(vec![Message::text(Role::User, text)])
    }
}

impl From<String> for Input {
    fn from(text: String) -> Self {
        Input(vec![Message::text(Role::User, text)])
    }
}

impl From<Message> for Input {
    fn from(message: Message) -> Self {
        Input(vec![message])
    }
}

impl From<Vec<Message>> for Input {
    fn from(messages: Vec<Message>) -> Self {
        Input(messages)
    }
}

/// The result of one finished run: the answer and how it was reached.
/// `text` is the answer as text; `output` is the raw final value.
/// Read it through the getters.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RunOutcome {
    text: String,
    output: Value,
    usage: Usage,
    model_calls: u32,
    run_id: RunId,
    messages: Vec<Message>,
    trace_path: Option<PathBuf>,
    pub(crate) member_runs: Vec<RunId>,
}

impl RunOutcome {
    /// Returns the answer as text: a string output as is, any other
    /// output as JSON text.
    /// The same text `run` returns.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns the final output value of the run.
    /// A string for plain agents, a JSON value for typed output.
    /// Never null for a finished run.
    pub fn output(&self) -> &Value {
        &self.output
    }

    /// Returns the tokens and cost the run used, summed over calls.
    /// Cost is in millionths of a US dollar.
    /// Includes eval and repair calls.
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// Returns how many model calls the run made.
    /// Retried calls count once per attempt that reached the model.
    /// At least one for a finished single-agent run; 0 for a team run,
    /// whose calls happen inside its flow nodes.
    pub fn model_calls(&self) -> u32 {
        self.model_calls
    }

    /// Returns the id of the run, for `resume` and logs.
    /// Unique per run.
    /// Stable across checkpoints.
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Returns the whole conversation, input first.
    /// Includes tool calls and tool results.
    /// The last message is the answer.
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Returns the trace file this run was written to.
    /// `None` when tracing is off or goes to a custom sink.
    /// Every run of one built agent shares the file.
    pub fn trace_path(&self) -> Option<&Path> {
        self.trace_path.as_deref()
    }

    /// Returns the run ids of the member agents this run called, through
    /// `agent_tool` or `delegates`, in call order. Empty for an agent
    /// without members. With a store, each id opens the member's own
    /// checkpoints; without one, a member id is fresh and has none.
    pub fn member_runs(&self) -> &[RunId] {
        &self.member_runs
    }
}

/// An agent that passed every `build` check, ready to run many times.
/// Cheap to clone and safe to share across tasks; each run gets its own
/// state, and in-memory checkpoints are dropped after the run.
#[derive(Clone)]
pub struct BuiltAgent {
    inner: Arc<Inner>,
}

struct Inner {
    persona: Persona,
    io: Arc<SimpleIo>,
    tool: Arc<AgentTool>,
    member_tools: Vec<String>,
    team: Option<crate::team_agent::TeamFlow>,
    limits: Limits,
    store: Option<Arc<dyn CheckpointStore>>,
    queue: Option<Arc<dyn JobQueue>>,
    lease_ms: i64,
    route_ledger: Arc<dyn UsageLedger>,
    retries: u32,
    private: bool,
    laws: Laws,
    trace: Tracing,
    #[cfg(feature = "knowledge")]
    preamble: Option<troupekit_context::tools::KnowledgeKit>,
}

impl BuiltAgent {
    pub(crate) fn new(
        persona: Persona,
        io: SimpleIo,
        limits: Limits,
        store: Option<Arc<dyn CheckpointStore>>,
        route_ledger: Arc<dyn UsageLedger>,
        retries: u32,
        laws: Laws,
    ) -> Self {
        let io = Arc::new(io);
        let settings = member_settings(&limits, store.as_ref());
        let tool = AgentTool::new(
            &persona.name,
            &describe(&persona),
            persona.clone(),
            io.clone(),
            settings,
        )
        .expect("a built persona is a valid agent tool");
        assert_eq!(tool.spec().name, persona.name);
        BuiltAgent {
            inner: Arc::new(Inner {
                persona,
                io,
                tool: Arc::new(tool),
                member_tools: Vec::new(),
                team: None,
                limits,
                store,
                queue: None,
                lease_ms: crate::graph::DEFAULT_LEASE_MS,
                route_ledger,
                retries,
                private: false,
                laws,
                trace: Tracing::default(),
                #[cfg(feature = "knowledge")]
                preamble: None,
            }),
        }
    }

    /// Sets the job queue this agent leases its runs on and the lease
    /// length, as `build` opened them from its storage. Returns the agent.
    pub(crate) fn with_queue(mut self, queue: Option<Arc<dyn JobQueue>>, lease_ms: i64) -> Self {
        assert!(lease_ms > 0, "a lease lasts some time");
        let inner = Arc::get_mut(&mut self.inner).expect("a fresh BuiltAgent is not shared");
        inner.queue = queue;
        inner.lease_ms = lease_ms;
        self
    }

    /// Leases run `run_id` on this agent's job queue, if any, and runs
    /// `work` given `store` behind the lease under `leased`. Called inside
    /// `detached`, so the lease is taken and ended on the detached task.
    /// Output: `work`'s result, or `Config` while another holder has it.
    pub(crate) async fn with_lease<T, F>(
        &self,
        run_id: RunId,
        store: Arc<dyn CheckpointStore>,
        work: impl FnOnce(Arc<dyn CheckpointStore>, Option<LeaseKeeper>) -> F,
    ) -> Result<T, KitError>
    where
        F: std::future::Future<Output = Result<T, KitError>> + Send + 'static,
        T: Send + 'static,
    {
        let held = self.lease(run_id).await?;
        let keeper = held.as_ref().map(Held::keeper);
        let store = kept_store(store, keeper.clone());
        leased(run_id, held, work(store, keeper)).await
    }

    /// Leases run `run_id` as `with_lease` does. Output: the lease, `None`
    /// without a queue, or `Config` while another holder has it.
    pub(crate) async fn lease(&self, run_id: RunId) -> Result<Option<Held>, KitError> {
        let inner = &self.inner;
        let owner = &inner.persona.name;
        lease(owner, inner.queue.as_ref(), run_id, inner.lease_ms).await
    }

    /// Leases run `run_id` as `lease` does. Output: `Some` lease, `Some(None)`
    /// without a queue, or `None` while another holder's lease is live.
    pub(crate) async fn try_lease(&self, run_id: RunId) -> Result<Option<Option<Held>>, KitError> {
        let inner = &self.inner;
        let owner = &inner.persona.name;
        try_lease(owner, inner.queue.as_ref(), run_id, inner.lease_ms).await
    }

    pub(crate) fn with_private(mut self, private: bool) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("a fresh BuiltAgent is not shared");
        inner.private = private;
        self
    }

    pub(crate) fn with_trace(mut self, trace: Option<Traced>) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("a fresh BuiltAgent is not shared");
        inner.trace.traced = trace;
        self
    }

    pub(crate) fn with_bare(mut self, bare: Tracing) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("a fresh BuiltAgent is not shared");
        let traced = inner.trace.traced.take();
        inner.trace = Tracing { traced, ..bare };
        self
    }

    pub(crate) fn run_trace(&self) -> &Tracing {
        &self.inner.trace
    }

    /// Returns the trace file this agent writes, one root span for each call
    /// that runs, starts or continues a run.
    /// `None` when tracing is off or goes to a custom sink.
    /// The file is created at `build`.
    pub fn trace_path(&self) -> Option<&Path> {
        path_of(&self.inner.trace.traced)
    }

    pub(crate) async fn traced<T>(
        &self,
        run_id: Option<RunId>,
        work: impl Future<Output = Result<T, KitError>>,
        id_of: impl Fn(&T) -> RunId,
    ) -> Result<T, KitError> {
        let owner = self.inner.persona.name.as_str();
        root_span(
            &self.inner.trace,
            Trace::Agents,
            "agent.run",
            owner,
            run_id,
            work,
            id_of,
        )
        .await
    }

    #[cfg(feature = "knowledge")]
    pub(crate) fn with_preamble(
        mut self,
        preamble: Option<troupekit_context::tools::KnowledgeKit>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("a fresh BuiltAgent is not shared");
        inner.preamble = preamble;
        self
    }

    #[cfg(feature = "knowledge")]
    async fn messages(&self, input: Input) -> Result<Vec<Message>, KitError> {
        match &self.inner.preamble {
            Some(kit) => crate::memory::prepend(kit, input.0).await,
            None => Ok(input.0),
        }
    }

    #[cfg(not(feature = "knowledge"))]
    async fn messages(&self, input: Input) -> Result<Vec<Message>, KitError> {
        Ok(input.0)
    }

    /// Runs the agent once on `input` and returns the answer as text.
    ///
    /// Transient provider failures are retried up to the agent's retry
    /// budget. Dropping the future stops the run after the step in flight,
    /// which is billed and saved first.
    ///
    /// # Errors
    ///
    /// - [`KitError::Agent`] when the run cannot start, such as on an empty
    ///   conversation.
    /// - [`KitError::Failed`] or [`KitError::HostFailed`] when the run
    ///   failed, [`KitError::Paused`] when it paused, and
    ///   [`KitError::Retries`] when the retry budget ran out.
    /// - [`KitError::InRun`] when a step or a checkpoint save failed; it
    ///   names the run so it can be resumed.
    pub async fn run(&self, input: impl Into<Input>) -> Result<String, KitError> {
        Ok(self.run_with(input).await?.text)
    }

    /// Runs the agent once on `input` and returns the full outcome.
    ///
    /// The run id in the outcome works with [`resume`](Self::resume).
    ///
    /// # Errors
    ///
    /// Same as [`run`](Self::run).
    pub async fn run_with(&self, input: impl Into<Input>) -> Result<RunOutcome, KitError> {
        let input = input.into();
        self.traced(None, self.run_untraced(input), RunOutcome::run_id)
            .await
    }

    async fn run_untraced(&self, input: Input) -> Result<RunOutcome, KitError> {
        let inner = &self.inner;
        let store: Arc<dyn CheckpointStore> = match &inner.store {
            Some(store) => store.clone(),
            None => Arc::new(InMemCheckpoints::default()),
        };
        if let Some(team) = &inner.team {
            let (run, text) = team.start(self, input).await?;
            let claim = Claim::wait(run.run_id()).await;
            let agent = self.clone();
            return detached(claim, move |stop| async move {
                let lessor = agent.clone();
                lessor
                    .with_lease(run.run_id(), store, move |store, keeper| async move {
                        let team = agent.inner.team.as_ref().expect("a team agent");
                        let mut run = run;
                        let io = team.kept_io(keeper);
                        team.finish(&io, &mut run, store.as_ref(), &text, &stop)
                            .await
                    })
                    .await
            })
            .await;
        }
        let messages = self.messages(input).await?;
        let run = AgentRun::new(
            &inner.persona,
            messages,
            inner.limits.clone(),
            inner.io.as_ref(),
        )
        .await?;
        let claim = Claim::wait(run.run_id()).await;
        let agent = self.clone();
        detached(claim, move |stop| async move {
            let lessor = agent.clone();
            lessor
                .with_lease(run.run_id(), store, move |store, _| async move {
                    let mut run = run;
                    agent
                        .finish(agent.inner.io.as_ref(), &mut run, store.as_ref(), &stop)
                        .await
                })
                .await
        })
        .await
    }

    /// Continues run `run_id` from its latest checkpoint, after a crash
    /// or restart, and returns the answer.
    ///
    /// A finished run returns its answer again. Needs durable checkpoints:
    /// [`Storage::custom`](crate::Storage::custom), or `Storage::sqlite`
    /// with the `sqlite` feature. Limits become the stricter of the run's
    /// and this agent's, and the retry budget counts across resumes. Waits
    /// while another call in this process steps the run.
    ///
    /// # Errors
    ///
    /// - [`KitError::Config`] when the agent has in-memory checkpoints,
    ///   when no checkpoint exists for `run_id`, or when another agent
    ///   started the run.
    /// - [`KitError::Store`] when the checkpoint cannot be read, and
    ///   [`KitError::Agent`] when it cannot be restored.
    /// - [`KitError::Retries`] when an earlier call already used up the
    ///   retry budget; what the run owes is recorded first.
    /// - Otherwise as [`run`](Self::run).
    pub async fn resume(&self, run_id: RunId) -> Result<String, KitError> {
        self.traced(Some(run_id), self.resume_untraced(run_id), |_| run_id)
            .await
    }

    async fn resume_untraced(&self, run_id: RunId) -> Result<String, KitError> {
        let name = self.inner.persona.name.as_str();
        let Some(store) = self.inner.store.clone() else {
            return Err(KitError::config(
                name,
                "resume needs Storage::sqlite(..) or Storage::custom(..) checkpoints",
            ));
        };
        let claim = Claim::wait(run_id).await;
        if store.latest(run_id).await?.is_none() {
            return Err(KitError::config(
                name,
                format!("no checkpoint for run {run_id}"),
            ));
        }
        let agent = self.clone();
        detached(claim, move |stop| async move {
            let lessor = agent.clone();
            lessor
                .with_lease(run_id, store, move |store, keeper| async move {
                    agent
                        .resume_held(run_id, store.as_ref(), keeper, &stop)
                        .await
                })
                .await
        })
        .await
    }

    /// Continues run `run_id` under its claim and lease: a team run as the
    /// team does, else the agent run from its latest checkpoint in `store`
    /// under the stricter of its saved and current limits. Output: the
    /// answer, or `Config` for another agent's run.
    async fn resume_held(
        &self,
        run_id: RunId,
        store: &dyn CheckpointStore,
        keeper: Option<LeaseKeeper>,
        cancel: &Cancel,
    ) -> Result<String, KitError> {
        if let Some(team) = &self.inner.team {
            let io = team.kept_io(keeper);
            return team.resume(&io, self, store, run_id, cancel).await;
        }
        let mut run = self.restore(store, run_id).await?;
        let io = self.inner.io.as_ref();
        let outcome = self.finish(io, &mut run, store, cancel).await?;
        Ok(outcome.text)
    }

    /// Restores run `run_id` from its latest checkpoint in `store` under the
    /// stricter of its saved and current limits. Output: the run, or
    /// `Config` for an unknown run or another agent's run.
    async fn restore(
        &self,
        store: &dyn CheckpointStore,
        run_id: RunId,
    ) -> Result<AgentRun, KitError> {
        let name = self.inner.persona.name.as_str();
        let Some(checkpoint) = store.latest(run_id).await? else {
            return Err(KitError::config(
                name,
                format!("no checkpoint for run {run_id}"),
            ));
        };
        let mut run = AgentRun::from_checkpoint(&checkpoint)?;
        if run.persona() != name {
            return Err(KitError::config(
                name,
                format!(
                    "run {run_id} was started by agent `{}`; resume it with that agent",
                    run.persona()
                ),
            ));
        }
        let current = self
            .inner
            .limits
            .clone()
            .with_budget(&self.inner.persona.budget);
        run.tighten(&current);
        Ok(run)
    }

    /// Records what `run` owes past the retry cap, then reads how it ended,
    /// naming it `run_id`. Output: the output of a done run, `None` for a run
    /// to step or one that still owes, or the error of a failed or paused one.
    async fn ended(
        &self,
        run: &mut AgentRun,
        run_id: RunId,
        store: &dyn CheckpointStore,
    ) -> Result<Option<Value>, KitError> {
        self.settle_exhausted(run, store).await?;
        if run.owes() {
            return Ok(None);
        }
        match run.state().clone() {
            RunState::Done { output } => Ok(Some(output)),
            RunState::Failed { error } => Err(KitError::failed(run_id, error, run.host_failed())),
            RunState::Paused { reason, .. } => Err(KitError::Paused { run_id, reason }),
            _ => Ok(None),
        }
    }

    /// Returns the validated persona this agent runs, built from the
    /// builder settings by [`Persona::parse`].
    pub fn persona(&self) -> &Persona {
        &self.inner.persona
    }

    /// Returns what `build` warned about; the same warnings go to the
    /// `agents` trace at warn level. Today: a cache that matches by meaning
    /// with no user or scope key, so answers may be shared across users.
    /// Output: one line per warning, empty when there is none.
    pub fn warnings(&self) -> Vec<String> {
        shared_cache_warning(&self.inner.persona, &self.inner.limits)
            .into_iter()
            .collect()
    }

    /// Returns the laws checked at `build`.
    /// 0.2 stores them; runs do not prove them yet.
    /// Read only.
    pub fn laws(&self) -> &Laws {
        &self.inner.laws
    }

    /// Refuses a restored run whose saved retry count is past this agent's
    /// cap, before any step: an earlier call already ended it with
    /// `Retries`. A count equal to the cap may still take its last retry.
    /// `settle_exhausted` runs first, so what such a run owes is recorded.
    fn refuse_exhausted(&self, run: &AgentRun) -> Result<(), KitError> {
        let retries = run.retries();
        if retries <= self.inner.retries {
            return Ok(());
        }
        assert!(retries > 0);
        Err(KitError::Retries {
            run_id: run.run_id(),
            attempts: retries - 1,
            last_error: "retries were used up by an earlier call".into(),
        })
    }

    pub(crate) fn agent_tool(&self) -> &Arc<AgentTool> {
        &self.inner.tool
    }

    pub(crate) fn store(&self) -> Option<&Arc<dyn CheckpointStore>> {
        self.inner.store.as_ref()
    }

    pub(crate) fn io(&self) -> Arc<SimpleIo> {
        self.inner.io.clone()
    }

    /// Returns the ledger the agent's route records cloud spend in: its own
    /// ledger, else the durable one its storage opened, else its run ledger.
    /// A team's members share it, and routes built on one ledger share one
    /// table of reservations and unwritten spend in this process.
    pub(crate) fn route_ledger(&self) -> &Arc<dyn UsageLedger> {
        &self.inner.route_ledger
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.inner.limits
    }

    pub(crate) fn with_team(mut self, team: crate::team_agent::TeamFlow) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("a fresh BuiltAgent is not shared");
        assert!(inner.team.is_none(), "a team is set once");
        assert!(
            Arc::ptr_eq(&team.route_ledger, &inner.route_ledger),
            "a team records route spend in its leader's route ledger"
        );
        inner.team = Some(team);
        self
    }

    /// Returns true when the agent was built private, so it never calls a
    /// cloud model. A built agent used as a tool reports the network
    /// otherwise. Read only.
    pub(crate) fn is_private(&self) -> bool {
        self.inner.private
    }

    pub(crate) fn is_team(&self) -> bool {
        self.inner.team.is_some()
    }

    pub(crate) fn with_member_tools(mut self, names: Vec<String>) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("a fresh BuiltAgent is not shared");
        inner.member_tools = names;
        self
    }

    #[cfg(feature = "knowledge")]
    pub(crate) fn has_preamble(&self) -> bool {
        self.inner.preamble.is_some()
    }

    #[cfg(not(feature = "knowledge"))]
    pub(crate) fn has_preamble(&self) -> bool {
        false
    }

    /// Records what a run past this agent's retry cap still owes, without
    /// a step, and saves it to `store`: a resume of an exhausted run never
    /// makes a new model or tool call. Returns the store's error; a ledger
    /// that still fails keeps the cost owed.
    pub(crate) async fn settle_exhausted(
        &self,
        run: &mut AgentRun,
        store: &dyn CheckpointStore,
    ) -> Result<(), KitError> {
        if run.retries() <= self.inner.retries || !run.owes() {
            return Ok(());
        }
        let _still_owed = run.settle_owed(self.inner.io.as_ref()).await;
        match store.save(run.checkpoint()).await {
            Ok(()) => Ok(()),
            Err(e) => Err(self.lost(run, e.into()).await),
        }
    }

    /// Ties `e` to `run` and, when it says another holder took the run
    /// before its step was saved, records once what the run owed, as
    /// `settle_if_lost` does. Output: the error to return.
    pub(crate) async fn lost(&self, run: &AgentRun, e: KitError) -> KitError {
        let run_id = run.run_id();
        let e = KitError::in_run(run_id, e);
        let ledger = self.inner.io.ledger();
        settle_if_lost(run_id, ledger, run.owed_entries(), e).await
    }

    pub(crate) async fn finish(
        &self,
        io: &dyn AgentIo,
        run: &mut AgentRun,
        store: &dyn CheckpointStore,
        cancel: &Cancel,
    ) -> Result<RunOutcome, KitError> {
        let run_id = run.run_id();
        if let Some(output) = self.ended(run, run_id, store).await? {
            return Ok(self.outcome(run, output));
        }
        self.refuse_exhausted(run)?;
        cancel.stepped(run.owes(), None);
        let saved_wait = retry_left(run, io.clock().now_ms());
        if !saved_wait.is_zero() {
            tokio::time::sleep(saved_wait).await;
        }
        run.set_retry_at_ms(None);
        loop {
            let step = match drive_until(run, io, store, cancel).await {
                Ok(step) => step,
                Err(e) => return Err(self.lost(run, e.into()).await),
            };
            let Some(step) = step else {
                return Err(KitError::Cancelled {
                    run_id: run.run_id(),
                });
            };
            match step {
                StepOutcome::Done(output) => return Ok(self.outcome(run, output)),
                StepOutcome::Retry {
                    error,
                    retry_after_ms,
                } => {
                    assert!(run.retries() > 0);
                    let attempts = run.retries() - 1;
                    if attempts >= self.inner.retries {
                        return Err(KitError::Retries {
                            run_id: run.run_id(),
                            attempts,
                            last_error: error,
                        });
                    }
                    if cancel.sleep(retry_delay(attempts, retry_after_ms)).await {
                        return Err(KitError::Cancelled {
                            run_id: run.run_id(),
                        });
                    }
                }
                StepOutcome::Paused(reason) => {
                    return Err(KitError::Paused {
                        run_id: run.run_id(),
                        reason,
                    });
                }
                StepOutcome::Failed(reason) => {
                    return Err(KitError::failed(run.run_id(), reason, run.host_failed()));
                }
                StepOutcome::Continue => {
                    unreachable!("drive_until returns only a final, paused or retry outcome")
                }
            }
            assert!(run.retries() <= self.inner.retries);
        }
    }

    fn outcome(&self, run: &AgentRun, output: Value) -> RunOutcome {
        let mut outcome = outcome(run, output, &self.inner.member_tools);
        outcome.trace_path = self.trace_path().map(Path::to_path_buf);
        outcome
    }
}

impl fmt::Debug for BuiltAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        f.debug_struct("BuiltAgent")
            .field("name", &inner.persona.name)
            .field("model", &inner.persona.model)
            .field("tools", &inner.persona.tools)
            .field("retries", &inner.retries)
            .field("durable", &inner.store.is_some())
            .field("laws", &inner.laws)
            .finish_non_exhaustive()
    }
}

impl RunOutcome {
    pub(crate) fn team(
        text: String,
        output: Value,
        usage: Usage,
        run_id: RunId,
        messages: Vec<Message>,
    ) -> RunOutcome {
        assert_eq!(
            messages.len(),
            2,
            "a team outcome holds the input and the answer"
        );
        RunOutcome {
            text,
            output,
            usage,
            model_calls: 0,
            run_id,
            messages,
            trace_path: None,
            member_runs: Vec::new(),
        }
    }
}

/// Returns the text of `output`: a string as it is, else its JSON.
pub(crate) fn text_of(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn outcome(run: &AgentRun, output: Value, member_tools: &[String]) -> RunOutcome {
    let text = text_of(&output);
    RunOutcome {
        text,
        output,
        usage: run.usage(),
        model_calls: run.model_calls(),
        run_id: run.run_id(),
        messages: run.messages().to_vec(),
        trace_path: None,
        member_runs: member_runs(run.messages(), member_tools),
    }
}

/// Steps `run`, saving after every step, until a step ends in something
/// other than `Continue`, as `drive` does, but checks `cancel` around each
/// step, so a step in flight always finishes, is billed and saved, then
/// stops. Returns the outcome, `None` once a stop was asked for, or the
/// store error.
async fn drive_until(
    run: &mut AgentRun,
    io: &dyn AgentIo,
    store: &dyn CheckpointStore,
    cancel: &Cancel,
) -> Result<Option<StepOutcome>, AgentError> {
    if store.latest(run.run_id()).await?.is_none() {
        store.save(run.checkpoint()).await?;
    }
    run.set_stop(cancel.stop());
    loop {
        if cancel.is_set() {
            return Ok(None);
        }
        let outcome = run.step(io).await;
        store.save(run.checkpoint()).await?;
        cancel.stepped(run.owes(), step_word(&outcome));
        if cancel.is_set() {
            return Ok(None);
        }
        if outcome != StepOutcome::Continue {
            return Ok(Some(outcome));
        }
    }
}

/// Returns the trace word of an agent step that did not succeed: `paused`
/// or `failed`, a step to be retried included, else `None`.
pub(crate) fn step_word(outcome: &StepOutcome) -> Option<&'static str> {
    match outcome {
        StepOutcome::Continue | StepOutcome::Done(_) => None,
        StepOutcome::Paused(_) => Some("paused"),
        StepOutcome::Failed(_) | StepOutcome::Retry { .. } => Some("failed"),
    }
}

/// Returns the member run ids named in the replies to calls of
/// `member_tools`, in call order. A result counts only for a call of the
/// assistant message right before it, each call once; a call id repeated
/// within one message, or a reply without an id, is skipped.
fn member_runs(messages: &[Message], member_tools: &[String]) -> Vec<RunId> {
    if member_tools.is_empty() {
        return Vec::new();
    }
    let mut ids = Vec::new();
    let mut pending: Vec<&str> = Vec::new();
    let mut member_calls = 0usize;
    for message in messages {
        match message.role {
            Role::Assistant => {
                pending = turn_member_calls(message, member_tools);
                member_calls += pending.len();
            }
            Role::Tool => {
                for part in &message.parts {
                    let ContentPart::ToolResult {
                        call_id, content, ..
                    } = part
                    else {
                        continue;
                    };
                    let Some(at) = pending.iter().position(|c| c == call_id) else {
                        continue;
                    };
                    pending.swap_remove(at);
                    if let Some(id) = reply_run_id(content) {
                        ids.push(id);
                    }
                }
            }
            _ => pending.clear(),
        }
    }
    assert!(ids.len() <= member_calls, "each member call is used once");
    ids
}

/// Returns the ids of the member calls in one assistant message whose id
/// no other call in that message shares. Returns an empty list for a
/// message without member calls.
fn turn_member_calls<'a>(message: &'a Message, member_tools: &[String]) -> Vec<&'a str> {
    let calls: Vec<(&str, &str)> = message
        .parts
        .iter()
        .filter_map(|p| match p {
            ContentPart::ToolCall { id, name, .. } => Some((id.as_str(), name.as_str())),
            _ => None,
        })
        .collect();
    let unique = |id: &str| calls.iter().filter(|(c, _)| *c == id).count() == 1;
    let members: Vec<&str> = calls
        .iter()
        .filter(|(id, name)| member_tools.iter().any(|t| t == name) && unique(id))
        .map(|(id, _)| *id)
        .collect();
    assert!(members.len() <= calls.len());
    members
}

fn reply_run_id(content: &str) -> Option<RunId> {
    let reply: Value = serde_json::from_str(content).ok()?;
    serde_json::from_value(reply.get("member_run_id")?.clone()).ok()
}

/// Returns the delegate settings a member run of this agent uses: its own
/// limits as the base, and its store (its own storage, else the leader's
/// it inherited) behind the calling run's lease, so a member run resumes
/// from the store after a crash under the same derived run id and never
/// saves once that run is lost. Without a store a member run lives only
/// inside the call. The depth cap stays at its default.
pub(crate) fn member_settings(
    limits: &Limits,
    store: Option<&Arc<dyn CheckpointStore>>,
) -> DelegateSettings {
    let settings = DelegateSettings::default().with_limits(limits.clone());
    match store {
        Some(store) => settings.with_store(held_store(store.clone())),
        None => settings,
    }
}

/// Returns the tool description of an agent: its role and its goal.
/// Never empty, since `Persona::parse` requires both.
pub(crate) fn describe(persona: &Persona) -> String {
    let text = format!("{} Goal: {}", persona.role.trim(), persona.goal.trim());
    assert!(!text.trim().is_empty());
    text
}

/// Returns the wait before retry `attempt`, counted from 0: the server's
/// `retry_after_ms` when it gave one, else 500 ms doubled per attempt,
/// capped at 30 s either way. Output: the wait.
pub(crate) fn retry_delay(attempt: u32, retry_after_ms: Option<u64>) -> Duration {
    let backoff = BASE_RETRY_MS.saturating_mul(1u64 << attempt.min(16));
    Duration::from_millis(retry_after_ms.unwrap_or(backoff).min(MAX_RETRY_MS))
}

/// Records on `run` the wait after `step`, at `now_ms` on the io clock:
/// the backoff of a `Retry`, cleared for any other outcome, so the next
/// checkpoint carries it. Returns the wait of a `Retry`, else `None`.
fn note_retry(run: &mut AgentRun, step: &StepOutcome, now_ms: i64) -> Option<Duration> {
    let StepOutcome::Retry { retry_after_ms, .. } = step else {
        run.set_retry_at_ms(None);
        return None;
    };
    assert!(run.retries() > 0, "a retry step is counted");
    let wait = retry_delay(run.retries() - 1, *retry_after_ms);
    let wait_ms = i64::try_from(wait.as_millis()).expect("a retry wait is capped");
    run.set_retry_at_ms(Some(now_ms.saturating_add(wait_ms)));
    Some(wait)
}

/// Returns how much of the retry wait saved on `run` is left at `now_ms`,
/// capped at the longest retry wait so a skewed clock cannot stall a run.
/// Zero when no wait is saved or it has passed.
fn retry_left(run: &AgentRun, now_ms: i64) -> Duration {
    let left = run
        .retry_at_ms()
        .map_or(0, |at_ms| at_ms.saturating_sub(now_ms))
        .clamp(0, i64::try_from(MAX_RETRY_MS).expect("the cap fits"));
    let left = Duration::from_millis(u64::try_from(left).expect("left is clamped to 0 or more"));
    assert!(left <= Duration::from_millis(MAX_RETRY_MS));
    left
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str, name: &str) -> ContentPart {
        ContentPart::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({}),
        }
    }

    fn result(id: &str, run: RunId) -> ContentPart {
        ContentPart::ToolResult {
            call_id: id.into(),
            content: json!({"member_run_id": run.to_string(), "answer": "x"}).to_string(),
            is_error: false,
        }
    }

    fn msg(role: Role, parts: Vec<ContentPart>) -> Message {
        Message::new(role, parts).unwrap()
    }

    #[test]
    fn member_runs_pairs_results_with_calls_of_the_same_turn() {
        let (member, other, again) = (RunId::new(), RunId::new(), RunId::new());
        let tools = vec!["researcher".to_string()];
        let messages = vec![
            Message::text(Role::User, "Go"),
            msg(Role::Assistant, vec![call("call_0", "researcher")]),
            msg(Role::Tool, vec![result("call_0", member)]),
            msg(Role::Assistant, vec![call("call_0", "other")]),
            msg(Role::Tool, vec![result("call_0", other)]),
            msg(Role::Assistant, vec![call("call_0", "researcher")]),
            msg(
                Role::Tool,
                vec![result("call_0", again), result("call_0", other)],
            ),
            msg(
                Role::Assistant,
                vec![call("c1", "researcher"), call("c1", "other")],
            ),
            msg(Role::Tool, vec![result("c1", other), result("c1", other)]),
            Message::text(Role::Assistant, "Done."),
        ];
        assert_eq!(member_runs(&messages, &tools), [member, again]);
        assert!(member_runs(&messages, &[]).is_empty());
    }

    #[test]
    fn text_of_keeps_a_string_and_writes_other_values_as_json() {
        assert_eq!(text_of(&json!("plain")), "plain");
        assert_eq!(text_of(&json!({"a": 1})), r#"{"a":1}"#);
    }

    #[test]
    fn retry_delay_backs_off_and_caps() {
        assert_eq!(retry_delay(0, None), Duration::from_millis(500));
        assert_eq!(retry_delay(2, None), Duration::from_millis(2000));
        assert_eq!(retry_delay(20, None), Duration::from_millis(30_000));
        assert_eq!(retry_delay(0, Some(7)), Duration::from_millis(7));
        assert_eq!(retry_delay(0, Some(90_000)), Duration::from_millis(30_000));
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn team_members_share_the_leader_route_ledger() {
        use troupekit_graph::testing::{FnModel, text_reply};
        let model = || -> Arc<dyn troupekit_providers::Model> {
            Arc::new(FnModel::new("fake/m", |_| text_reply("ok", 1)))
        };
        let agent = |name: &str| {
            crate::Agent::new(name)
                .instructions("Do the work.")
                .model("fake/m")
                .model_client(model())
        };
        let dir = tempfile::tempdir().unwrap();
        let built = agent("lead")
            .checkpoints(crate::Storage::sqlite(dir.path().join("team.db")))
            .members([agent("a")], crate::TeamMode::Route)
            .build()
            .await
            .unwrap();
        let team = built.inner.team.as_ref().expect("a team agent");
        assert!(
            Arc::ptr_eq(&team.route_ledger, built.route_ledger()),
            "one ledger instance, so one reservation table"
        );
    }
}
