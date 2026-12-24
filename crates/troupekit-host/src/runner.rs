use crate::error::HostError;
use crate::job_io::JobIo;
use crate::queue::{JobQueue, JobState, Lease};
use serde_json::Value;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::watch;
use troupekit_agent::persona::open_log;
use troupekit_agent::{Limits, UsageLedger};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::join::join_all;
use troupekit_core::store::{CheckpointStore, ForkLink, LeaseKeeper, check_lease_ms};
use troupekit_graph::settle::{lost_text, settle_lost};
use troupekit_graph::{ChildStep, GraphError, GraphIo, GraphOutcome, GraphRun, GraphStatus, Stop};
use troupekit_trace::{Level, Span, Trace, TraceSink, Tracer, trace, trace_span};

const DEFAULT_LEASE_MS: i64 = 300_000;
const STORE_RETRY_MS: i64 = 1_000;

static STEPPING: Mutex<BTreeSet<(RunId, u64)>> = Mutex::new(BTreeSet::new());

/// The right to step one run under one lease in this process, through any
/// runner. It is taken before a step task spawns and held by the supervisor
/// task until the step's outcome is handled, a panicked job included, so a
/// dropped `process` future or a second runner given the same lease never
/// makes the same paid calls twice. A
/// worker that takes the run over holds a new lease with a new token, so
/// it is not blocked; other processes are covered by the lease.
struct StepClaim {
    key: (RunId, u64),
}

impl StepClaim {
    fn try_take(lease: &Lease) -> Option<StepClaim> {
        let key = (lease.run_id, lease.token);
        let fresh = STEPPING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
        fresh.then(|| StepClaim { key })
    }
}

impl Drop for StepClaim {
    fn drop(&mut self) {
        let mut held = STEPPING.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(held.remove(&self.key), "a step claim is held once");
    }
}

/// The longest wait before a done, failed or waiting run that still owes
/// a cost is picked up again to record it, in milliseconds.
const MAX_OWED_RETRY_MS: i64 = 300_000;

/// The most characters of a panic message a failed job records.
const PANIC_TEXT_MAX: usize = 500;

/// Reads the message of a task's panic `payload`. Output: the `&str` or
/// `String` it carries without control characters, a NUL byte among them,
/// which a text column refuses, cut to `PANIC_TEXT_MAX` characters, else
/// `"step panicked"`.
fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    let text = match payload.downcast::<String>() {
        Ok(s) => *s,
        Err(p) => match p.downcast::<&'static str>() {
            Ok(s) => (*s).to_string(),
            Err(_) => return "step panicked".into(),
        },
    };
    let clean: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(PANIC_TEXT_MAX)
        .collect();
    if clean.is_empty() {
        return "step panicked".into();
    }
    clean
}

/// The text a panicked job fails with when the store refuses its message.
const PANIC_FIXED_TEXT: &str = "the step panicked";

/// The wait before the next try to record what a done, failed or waiting
/// run owes, after `tries` owing steps in a row, the step that ended it
/// included: `STORE_RETRY_MS` doubled per step, at most `MAX_OWED_RETRY_MS`.
/// Output: the wait in milliseconds.
fn owed_retry_ms(tries: u32) -> i64 {
    let wait = STORE_RETRY_MS.saturating_mul(1i64 << tries.min(20));
    let wait = wait.min(MAX_OWED_RETRY_MS);
    assert!((STORE_RETRY_MS..=MAX_OWED_RETRY_MS).contains(&wait));
    wait
}

/// Owing steps in a row of a done, failed or waiting run (the step that
/// ended it included), or paid tries past `PAID_STORE_FAILURES_MAX` that
/// owe, before the job fails naming the debt: 295 on `owed_retry_ms`, 511
/// seconds for the first nine and 300 each after, is about one day, so a
/// ledger outage of hours is still recorded. The debt stays in the run.
const OWED_TRIES_MAX: u32 = 295;

/// The error a job fails with when `run` still owes after `tries` owing steps:
/// `base`, when given, then `GraphRun::debt_text`. Output: the error text.
fn owed_error(run: &GraphRun, tries: u32, base: Option<&str>) -> String {
    let owed = run.debt_text(tries);
    match base {
        Some(base) => format!("{base}; {owed}"),
        None => owed,
    }
}

/// Claims in a row that ended without the job ending, before a job that does
/// not owe fails on its next claim instead of running again. The cap is
/// deliberate: any claim that ends by lease expiry counts (a worker crash
/// or shutdown mid-step, a `LeaseKeeper::start` error, a queue error after
/// a good save, a lease lost to another worker), and each such claim may
/// pay again while the run total never records it. After five in a row a run
/// that does not owe fails on its sixth claim, never retried forever. A run
/// that owes is bounded later, at `OWED_TRIES_MAX` more claims, so its debt
/// can still be recorded. Counted by the queue, so it holds across workers,
/// restarts and step mode.
const PAID_STORE_FAILURES_MAX: u32 = 5;

/// The text a job fails with when the store refuses its claim-cap message.
const CLAIM_CAP_FIXED_TEXT: &str = "the job was claimed too many times without ending";

/// The text a job fails with when the store refuses its saved-try message.
const PAID_FIXED_TEXT: &str = "paid tries in a row could not be saved";

/// The text a job fails with when the store refuses a step error message.
const STEP_FIXED_TEXT: &str = "the step failed";

/// The least time between two records of one reason a queue cannot be
/// claimed, in milliseconds.
const CLAIM_LOG_EVERY_MS: u64 = 300_000;

/// What the log was told about claims of the queue, so one that stays down
/// is recorded at a bounded rate.
///
/// A reason is recorded at most once per `CLAIM_LOG_EVERY_MS`, a queue that
/// fails and answers in turn included; a recovery only after a new record of
/// a failure. Reasons are fixed codes, so the list stays short.
#[derive(Default)]
struct ClaimOutage {
    said: Vec<(&'static str, i64)>,
    open: bool,
}

impl ClaimOutage {
    /// Notes a claim that failed for `reason` at `now`. Returns whether to
    /// record it.
    fn failed(&mut self, reason: &'static str, now: i64) -> bool {
        self.said
            .retain(|(_, at)| now.abs_diff(*at) < CLAIM_LOG_EVERY_MS);
        if self.said.iter().any(|(said, _)| *said == reason) {
            return false;
        }
        self.said.push((reason, now));
        self.open = true;
        true
    }

    /// Notes a claim that succeeded. Returns whether to record the recovery.
    fn recovered(&mut self) -> bool {
        std::mem::take(&mut self.open)
    }
}

/// The log trace for what happens outside any job and any trace scope.
/// Its file is opened by its first record.
fn runner_log() -> Option<Tracer> {
    match troupekit_trace::current() {
        Some(_) => None,
        None => open_log("host-runner"),
    }
}

/// Why a claim failed its run or job, for its `graph.job` span.
type Why = Option<&'static str>;

/// The `graph.job` span of a claim. Dropped before the claim ended, it fails
/// as `panic` when its step panics, else as `cancelled`, as when a runtime
/// shutdown drops it.
struct JobSpan {
    span: Span,
    ended: bool,
}

impl Drop for JobSpan {
    fn drop(&mut self) {
        if !self.ended {
            self.span.fail("job failed");
            let reason = if std::thread::panicking() {
                "panic"
            } else {
                "cancelled"
            };
            self.span.record("reason", reason);
        }
    }
}

/// Returns why the step that ended in `outcome` failed `run` or its job,
/// `None` when it did neither. `had_failed` says the run was failed before
/// the step. A run that ended and still owes is claimed again until
/// `OWED_TRIES_MAX`: the claim that failed it and the one that uses up its
/// tries fail the job's record, those between do not.
fn job_failure(outcome: &GraphOutcome, run: &GraphRun, had_failed: bool) -> Why {
    match outcome {
        GraphOutcome::Continue | GraphOutcome::RetryAt { .. } => None,
        _ if run.owes() && run.owed_tries() >= OWED_TRIES_MAX => Some("unrecorded_spend"),
        GraphOutcome::Failed(_) if run.owes() => (!had_failed).then(|| run.failure_code()),
        _ if run.owes() => None,
        GraphOutcome::Failed(_) => Some(run.failure_code()),
        GraphOutcome::Waiting(_) | GraphOutcome::Done(_) => None,
    }
}

/// What `process` did with one lease. `Stepped`: the run moved and was
/// saved. `Unchanged`: it was waiting or final, nothing saved. `Lost`:
/// another worker advanced the run first, or a step for this run and lease
/// is already running in this process; the job was left alone.
#[derive(Debug, Clone, PartialEq)]
pub enum Processed {
    Stepped(GraphOutcome),
    Unchanged(GraphOutcome),
    Lost,
}

/// Limits for one [`Runner::tick`].
///
/// At most `max_jobs` are processed, and no new claim starts once
/// `budget_ms` has passed. The defaults (16 jobs, 250 s) fit a serverless
/// request capped at 300 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickOptions {
    pub max_jobs: usize,
    pub budget_ms: i64,
}

impl Default for TickOptions {
    fn default() -> Self {
        Self {
            max_jobs: 16,
            budget_ms: 250_000,
        }
    }
}

/// What one [`Runner::tick`] did.
///
/// Holds the jobs processed, how many of them were lost to another worker,
/// and the error text of each that failed. A quiet tick processes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    pub processed: usize,
    pub lost: usize,
    pub errors: Vec<String>,
}

/// Worker mode settings for [`Runner::work`].
///
/// Holds the options of every tick and how long to sleep when a tick found
/// nothing to do or its claim failed. The default sleeps one second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkOptions {
    pub tick: TickOptions,
    pub idle_ms: u64,
}

impl Default for WorkOptions {
    fn default() -> Self {
        Self {
            tick: TickOptions::default(),
            idle_ms: 1_000,
        }
    }
}

type LedgerFor = Arc<
    dyn Fn(RunId) -> Pin<Box<dyn Future<Output = Result<Arc<dyn UsageLedger>, CoreError>> + Send>>
        + Send
        + Sync,
>;

type LimitsFor = Arc<
    dyn Fn(RunId) -> Pin<Box<dyn Future<Output = Result<Limits, CoreError>> + Send>> + Send + Sync,
>;

/// Runs graph runs from a job queue.
///
/// Claims due jobs, loads each run's latest checkpoint, steps it once,
/// saves it and reschedules, completes or fails the job. Time comes from
/// the io's clock.
#[derive(Clone)]
pub struct Runner {
    queue: Arc<dyn JobQueue>,
    checkpoints: Arc<dyn CheckpointStore>,
    io: Arc<dyn GraphIo>,
    lease_ms: i64,
    trace_sink: Option<Arc<dyn TraceSink>>,
    trace_content: bool,
    ledger_for: Option<LedgerFor>,
    limits_for: Option<LimitsFor>,
    claim_outage: Arc<Mutex<ClaimOutage>>,
}

impl Runner {
    /// Builds a runner over `queue`, `checkpoints` and `io` with a 300 s
    /// lease.
    ///
    /// Several runners may share the same three.
    pub fn new(
        queue: Arc<dyn JobQueue>,
        checkpoints: Arc<dyn CheckpointStore>,
        io: Arc<dyn GraphIo>,
    ) -> Self {
        Self {
            queue,
            checkpoints,
            io,
            lease_ms: DEFAULT_LEASE_MS,
            trace_sink: None,
            trace_content: false,
            ledger_for: None,
            limits_for: None,
            claim_outage: Arc::default(),
        }
    }

    /// Sends the trace of every run with a trace spec (set in code or by
    /// the workflow's `trace` keys) to `sink` instead of its JSONL file.
    pub fn with_trace_sink(mut self, sink: Arc<dyn TraceSink>) -> Self {
        self.trace_sink = Some(sink);
        self
    }

    /// Lets runs keep content in the trace sink when `content` is true and
    /// their spec also asks for it.
    ///
    /// Off by default, so a workflow file cannot turn content on for the
    /// host's sink.
    pub fn with_trace_content(mut self, content: bool) -> Self {
        self.trace_content = content;
        self
    }

    /// Gives each job the ledger `f` returns for its run id, in place of the
    /// io's ledger, on every path the job's own io reaches the ledger: graph
    /// and agent nodes and the settling of owed or lost spend. A tool that
    /// carries its own `AgentIo` (a built agent or an `AgentTool`) uses its
    /// own ledger, and such a delegated member that restores from a member
    /// checkpoint store is refused when its ledger is not the job's.
    ///
    /// A worker shared by tenants that write their own checkpoints must give
    /// each job its tenant's ledger, because the money fields of a checkpoint
    /// (stored limits, owed entries, hold ids) name any key and hold on the
    /// one shared ledger. Use one that refuses keys the job's tenant does not
    /// own, such as `troupekit_store_shard::TenantLedger`;
    /// `Sharded::tenant_ledgers` builds `f` from a sharded store. This keeps
    /// every tenant's keys and holds out of other tenants' reach; it does not
    /// bind a tenant that writes its own checkpoints to its own period cap,
    /// because a run's owed spend and hold ids live in its checkpoint. When
    /// `f` fails with a store error the job is retried; any other error fails
    /// the job without stepping it. Off by default.
    #[must_use]
    pub fn ledger_for<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(RunId) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Arc<dyn UsageLedger>, CoreError>> + Send + 'static,
    {
        self.ledger_for = Some(Arc::new(move |id| Box::pin(f(id))));
        self
    }

    /// Tightens each restored run with the `Limits` that `f` returns for its
    /// run id, after the restore and before its first step or any settle.
    ///
    /// Tightening keeps the stricter of the stored and the host's layer, and
    /// keeps a stored period layer (`scope`, `user`) that the host leaves
    /// unset, so set every period key a tenant must not leave. Run caps
    /// (`call`, `run`) live in the checkpoint, which a tenant that writes its
    /// checkpoints can lower or lift, so only period caps on host-set keys
    /// hold against such a tenant. A shared worker over tenant stores must
    /// set these limits and give each job its tenant's ledger with
    /// [`ledger_for`](Self::ledger_for), which refuses a stored key outside
    /// the tenant's scope. Under `TenantLedger` a host limit key outside the
    /// tenant's `"<tenant>:"` prefix fails the job closed. When `f` fails with a store error the job is
    /// retried; any other error fails the job. Off by default.
    #[must_use]
    pub fn limits_for<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(RunId) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Limits, CoreError>> + Send + 'static,
    {
        self.limits_for = Some(Arc::new(move |id| Box::pin(f(id))));
        self
    }

    /// Returns the io job `run_id` steps on: the runner's io, or that io
    /// with the ledger `ledger_for` returns for the run.
    async fn job_io(&self, run_id: RunId) -> Result<Arc<dyn GraphIo>, CoreError> {
        let Some(ledger_for) = &self.ledger_for else {
            return Ok(self.io.clone());
        };
        let ledger = ledger_for(run_id).await?;
        Ok(Arc::new(JobIo::new(self.io.clone(), ledger)))
    }

    /// Tightens `run` with the limits `limits_for` returns for it, if set.
    async fn apply_limits(&self, run: &mut GraphRun) -> Result<(), CoreError> {
        if let Some(limits_for) = &self.limits_for {
            let limits = limits_for(run.run_id()).await?;
            run.tighten(&limits);
        }
        Ok(())
    }

    async fn step(&self, run: &mut GraphRun, io: &dyn GraphIo) -> Result<GraphOutcome, GraphError> {
        let store = self.checkpoints.as_ref();
        let scope = troupekit_trace::current().filter(|s| s.has_sink());
        let (Some(sink), Some(spec), None) = (&self.trace_sink, run.trace(), scope) else {
            return run.step_durable(io, store).await;
        };
        let tracer = Tracer::builder()
            .categories(spec.categories())
            .content(self.trace_content && spec.content())
            .name(&run.workflow().name)
            .sink(sink.clone())
            .build();
        match tracer {
            Ok(tracer) => tracer.in_scope(run.step_durable(io, store)).await,
            Err(_) => run.step_durable(io, store).await,
        }
    }

    /// Sets the lease length to `lease_ms`, at least `MIN_LEASE_MS`
    /// (1_000) or `tick`, `process` and the held edits refuse to claim. A
    /// job in progress renews its lease every third of it, so a step may
    /// take longer; a worker that stops renewing loses the job once it
    /// expires. Returns the runner.
    pub fn with_lease_ms(mut self, lease_ms: i64) -> Self {
        self.lease_ms = lease_ms;
        self
    }

    /// Checks this runner's lease length against `MIN_LEASE_MS` before it
    /// claims. Output: `Ok`, or `GraphError::Setup` naming the length and
    /// the floor.
    fn check_lease(&self) -> Result<(), HostError> {
        check_lease_ms(self.lease_ms).map_err(|m| GraphError::Setup(m).into())
    }

    fn now(&self) -> i64 {
        self.io.agent().clock().now_ms()
    }

    /// Saves `run` as step 0 when it has no checkpoint yet and enqueues
    /// its job now.
    ///
    /// Call it once after `GraphRun::new`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Store`] when the checkpoint store or the queue
    /// fails, including a [`CoreError::Conflict`] when another worker saved
    /// step 0 first.
    pub async fn enqueue(&self, run: &GraphRun) -> Result<(), HostError> {
        if self.checkpoints.latest(run.run_id()).await?.is_none() {
            self.checkpoints.save(run.checkpoint()).await?;
        }
        self.queue.enqueue(run.run_id(), self.now()).await?;
        Ok(())
    }

    /// Processes one claimed `lease`: fail its job on a queue that cannot
    /// renew, else renew the lease and keep renewing it while it runs; restore with its kept
    /// branch writes, step durably (timed as active work, or stopped once
    /// over its time limit), save when it moved and the lease is still
    /// held, then queue the outcome. A conflict or a lost lease returns
    /// `Lost`; backend store errors reschedule after one second,
    /// unsaved, at most five tries in a row once branch work ran, unless
    /// the run still owes a cost; an error no retry fixes fails the job.
    ///
    /// Outside any trace scope, a claim that logs has its own log trace.
    ///
    /// Runs the step on its own task, inside the caller's trace scope:
    /// dropping this future no longer cancels it, so the in-flight call's
    /// spend is still saved and recorded and the lease stays renewed until
    /// the step ends. While that task runs, another `process` on the same
    /// run and lease through any runner in this process steps
    /// nothing and returns `Lost`; `tick` counts it as lost and the job
    /// stays with the running step. A panic in the step does not panic
    /// here: the job is failed with the panic message (at most
    /// `PANIC_TEXT_MAX` characters) and the error is returned, so one
    /// poisoned job never stops the worker or runs again; the job is failed
    /// even when the caller dropped this future. A spend hold the
    /// ledger keeps in its store stays until the store expires it, so the
    /// caps keep counting it; a hold kept only in process memory is kept
    /// held, so caps on its keys count its bound until the process ends.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Store`] when the step task is cancelled by a
    /// runtime shutdown; that error reschedules nothing, so the job is
    /// claimed again once its lease expires. Returns [`HostError::Store`]
    /// naming the panic when the step panicked, after the job is failed.
    /// Otherwise the errors named above.
    pub async fn process(&self, lease: &Lease) -> Result<Processed, HostError> {
        self.check_lease()?;
        let Some(claim) = StepClaim::try_take(lease) else {
            return Ok(Processed::Lost);
        };
        let runner = self.clone();
        let lease = lease.clone();
        let log = match troupekit_trace::current() {
            Some(_) => None,
            None => open_log("host-runner"),
        };
        let scope = match &log {
            Some(log) => log.enter(troupekit_trace::current),
            None => troupekit_trace::current(),
        };
        let step = {
            let runner = runner.clone();
            let lease = lease.clone();
            let task = async move { runner.process_traced(&lease).await };
            match &scope {
                Some(scope) => tokio::spawn(scope.in_scope(task)),
                None => tokio::spawn(task),
            }
        };
        let supervised = async move {
            let _claim = claim;
            runner.supervise(step, &lease).await
        };
        let supervisor = match scope {
            Some(scope) => tokio::spawn(scope.in_scope(supervised)),
            None => tokio::spawn(supervised),
        };
        match supervisor.await {
            Ok(result) => result,
            Err(e) => Err(CoreError::Store(format!("the step task was cancelled: {e}")).into()),
        }
    }

    /// Awaits the step task and, when it panicked, fails its job. It runs
    /// on its own task, so a caller that drops `process` after the step
    /// started still gets the panicked job failed.
    async fn supervise(
        &self,
        step: tokio::task::JoinHandle<Result<Processed, HostError>>,
        lease: &Lease,
    ) -> Result<Processed, HostError> {
        match step.await {
            Ok(result) => result,
            Err(e) if e.is_panic() => {
                let mut text = format!("the step panicked: {}", panic_text(e.into_panic()));
                trace!(
                    level: Level::Error,
                    Trace::Graphs,
                    "graph.job_panicked",
                    run = lease.run_id.to_string(),
                    reason = "panic",
                );
                if let Some(owed) = self.name_debt(lease.run_id, &text).await {
                    text = owed;
                }
                match self.fail_job(lease, &text, PANIC_FIXED_TEXT).await {
                    Ok(()) => Err(CoreError::Store(text).into()),
                    Err(e) => Err(e.into()),
                }
            }
            Err(e) => Err(CoreError::Store(format!("the step task was cancelled: {e}")).into()),
        }
    }

    /// Names the debt of a panicked job's run on its own task, so a panic
    /// while reading the checkpoint is contained. Returns `None` when the
    /// run owes nothing, cannot be restored or the task panicked.
    async fn name_debt(&self, run_id: RunId, base: &str) -> Option<String> {
        let checkpoints = self.checkpoints.clone();
        let base = base.to_owned();
        tokio::spawn(async move {
            let run = GraphRun::restore(checkpoints.as_ref(), run_id).await.ok()?;
            run.owes()
                .then(|| owed_error(&run, run.owed_tries(), Some(&base)))
        })
        .await
        .ok()
        .flatten()
    }

    async fn process_traced(&self, lease: &Lease) -> Result<Processed, HostError> {
        let span = trace_span!(Trace::Graphs, "graph.job", run = lease.run_id.to_string());
        let mut job = JobSpan { span, ended: false };
        let mut why = None;
        let result = job
            .span
            .instrument(self.process_leased(lease, &mut why))
            .await;
        job.ended = true;
        let span = &mut job.span;
        match &result {
            Ok(Processed::Stepped(_)) => span.record("outcome", "stepped"),
            Ok(Processed::Unchanged(_)) => span.record("outcome", "unchanged"),
            Ok(Processed::Lost) => span.record("outcome", "lost"),
            Err(e) => {
                span.record("error_kind", e.kind());
                span.record("error", troupekit_trace::content(e.to_string()));
            }
        }
        if let Some(reason) = why.or_else(|| result.as_ref().err().map(HostError::code)) {
            span.fail("job failed");
            span.record("reason", reason);
        }
        result
    }

    /// One claim of a job. A claim past `PAID_STORE_FAILURES_MAX` fails the
    /// job without stepping, because every claim that ended by lease expiry
    /// counts and may have paid again; a run that owes gets
    /// `OWED_TRIES_MAX` more claims, then fails naming its debt.
    async fn process_leased(&self, lease: &Lease, why: &mut Why) -> Result<Processed, HostError> {
        if !self.queue.renews() {
            let error = match self.queue.renew(lease, self.lease_ms).await {
                Err(e) => e,
                Ok(()) => CoreError::Store("the job queue does not renew leases".into()),
            };
            self.queue.fail(lease, &error.to_string()).await?;
            return Err(error.into());
        }
        let keeper = match LeaseKeeper::start(self.queue.clone(), lease.clone(), self.lease_ms)
            .await
        {
            Ok(keeper) => keeper,
            Err(CoreError::Conflict { .. } | CoreError::NotFound(_)) => return Ok(Processed::Lost),
            Err(e) => return Err(e.into()),
        };
        match self.checkpoints.latest(lease.run_id).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                self.queue.fail(lease, "no checkpoint").await?;
                return Err(HostError::NoCheckpoint(lease.run_id));
            }
            Err(e) => return Err(self.store_failed(lease, e).await),
        }
        let mut run = match GraphRun::restore(self.checkpoints.as_ref(), lease.run_id).await {
            Ok(run) => run,
            Err(GraphError::Store(e)) => return Err(self.store_failed(lease, e).await),
            Err(e) => {
                self.queue.fail(lease, &e.to_string()).await?;
                return Err(e.into());
            }
        };
        let before = run.steps();
        let owed = run.owes();
        let had_failed = matches!(run.status(), GraphStatus::Failed { .. });
        let claims_max = if owed {
            PAID_STORE_FAILURES_MAX + OWED_TRIES_MAX
        } else {
            PAID_STORE_FAILURES_MAX
        };
        if lease.attempts > claims_max {
            *why = Some("claim_cap");
            return Err(self.claim_capped(lease, &run, owed).await);
        }
        if let Err(e) = self.apply_limits(&mut run).await {
            return Err(self.store_failed(lease, e).await);
        }
        let io = match self.job_io(lease.run_id).await {
            Ok(io) => io,
            Err(e) => return Err(self.store_failed(lease, e).await),
        };
        if keeper.check().await.is_err() {
            return Ok(Processed::Lost);
        }
        let stepped = if run.over_time() {
            let limit_ms = run
                .time_limit_ms()
                .expect("only a limited run is over time");
            let _finished = run.stop(Stop::TimeLimit { limit_ms });
            self.step(&mut run, io.as_ref()).await
        } else {
            let started = self.now();
            let stepped = self.step(&mut run, io.as_ref()).await;
            run.add_active_ms(u64::try_from(self.now() - started).unwrap_or(0));
            stepped
        };
        let outcome = match stepped {
            Ok(outcome) => outcome,
            Err(GraphError::Store(CoreError::Conflict { .. })) => {
                return self.lost(&run, io.as_ref()).await;
            }
            Err(GraphError::Store(e)) => {
                let owing = (owed && run.owes()).then_some(&run);
                return Err(self
                    .paid_store_failed(lease, e, run.ran_work(), owing)
                    .await);
            }
            Err(e) => return Err(self.step_failed(lease, e).await),
        };
        let moved = run.steps() != before;
        if moved {
            if keeper.check().await.is_err() {
                return self.lost(&run, io.as_ref()).await;
            }
            match self.save_run(&run).await {
                Ok(()) => {}
                Err(CoreError::Conflict { .. }) => return self.lost(&run, io.as_ref()).await,
                Err(e) => {
                    let owing = (owed && run.owes()).then_some(&run);
                    return Err(self
                        .paid_store_failed(lease, e, run.ran_work(), owing)
                        .await);
                }
            }
        }
        keeper.stop();
        if run.owes() {
            *why = job_failure(&outcome, &run, had_failed);
        }
        let queued = match &outcome {
            GraphOutcome::Continue => self.queue.reschedule(lease, self.now()).await,
            GraphOutcome::RetryAt { at_ms, .. } => self.queue.reschedule(lease, *at_ms).await,
            GraphOutcome::Failed(_) | GraphOutcome::Waiting(_) | GraphOutcome::Done(_)
                if run.owes() && run.owed_tries() >= OWED_TRIES_MAX =>
            {
                let base = match &outcome {
                    GraphOutcome::Failed(error) => Some(error.as_str()),
                    _ => None,
                };
                let error = owed_error(&run, run.owed_tries(), base);
                self.queue.fail(lease, &error).await
            }
            GraphOutcome::Failed(_) | GraphOutcome::Waiting(_) | GraphOutcome::Done(_)
                if run.owes() =>
            {
                let wait = owed_retry_ms(run.owed_tries());
                self.queue.reschedule(lease, self.now() + wait).await
            }
            GraphOutcome::Waiting(_) | GraphOutcome::Done(_) => self.queue.complete(lease).await,
            GraphOutcome::Failed(error) => self.queue.fail(lease, error).await,
        };
        match queued {
            Ok(()) => {}
            Err(CoreError::Conflict { .. }) => return Ok(Processed::Lost),
            Err(e) => return Err(e.into()),
        }
        *why = job_failure(&outcome, &run, had_failed);
        Ok(if moved {
            Processed::Stepped(outcome)
        } else {
            Processed::Unchanged(outcome)
        })
    }

    /// Fails the job on `lease`, claimed past its cap, without stepping
    /// `run`, naming its debt when `owed`. Output: the error.
    async fn claim_capped(&self, lease: &Lease, run: &GraphRun, owed: bool) -> HostError {
        let base = format!(
            "the job was claimed {} times without ending; it is not run again",
            lease.attempts
        );
        let error = if owed {
            let tries = lease.attempts - PAID_STORE_FAILURES_MAX + 1;
            owed_error(run, tries, Some(&base))
        } else {
            base
        };
        match self.fail_job(lease, &error, CLAIM_CAP_FIXED_TEXT).await {
            Ok(()) => CoreError::Store(error).into(),
            Err(failed) => failed.into(),
        }
    }

    async fn store_failed(&self, lease: &Lease, e: CoreError) -> HostError {
        self.step_failed(lease, e.into()).await
    }

    /// Settles once what `run` owed after another holder took the run
    /// before its step was saved, as `settle_lost` does, leaving the job to
    /// that holder. Output: `Lost`, or the store error naming each entry the
    /// ledger did not record.
    async fn lost(&self, run: &GraphRun, io: &dyn GraphIo) -> Result<Processed, HostError> {
        let run_id = run.run_id();
        let unsettled = settle_lost(run_id, io.agent().ledger(), run.owed_entries()).await;
        if unsettled.is_empty() {
            return Ok(Processed::Lost);
        }
        Err(HostError::Store(CoreError::Store(lost_text(
            run_id, &unsettled,
        ))))
    }

    /// Queues a store failure `e` of a step attempt. A non-backend error,
    /// or one before any branch work ran (`worked` false), goes to
    /// `store_failed`, which resets the count. After work ran, the job is
    /// retried keeping its attempt count, so `lease.attempts` counts paid
    /// tries in a row across workers and restarts; at
    /// `PAID_STORE_FAILURES_MAX` the job fails, unless the run's checkpoint
    /// owed a cost the ledger refused again in this try (`owing` is that
    /// run): that job keeps retrying on the owed backoff, since a failed job
    /// never records it, until `OWED_TRIES_MAX` more paid tries that owe,
    /// then fails naming the debt. Returns the error.
    async fn paid_store_failed(
        &self,
        lease: &Lease,
        e: CoreError,
        worked: bool,
        owing: Option<&GraphRun>,
    ) -> HostError {
        if !worked || !matches!(e, CoreError::Store(_)) {
            return self.store_failed(lease, e).await;
        }
        let tries = lease.attempts.max(1);
        if tries < PAID_STORE_FAILURES_MAX {
            let _ = self.queue.retry(lease, self.now() + STORE_RETRY_MS).await;
            return e.into();
        }
        if let Some(run) = owing {
            let owed_tries = tries - PAID_STORE_FAILURES_MAX + 1;
            if owed_tries < OWED_TRIES_MAX {
                let wait = owed_retry_ms(owed_tries);
                let _ = self.queue.retry(lease, self.now() + wait).await;
                return e.into();
            }
            let base = format!("{e} ({tries} paid tries in a row could not be saved)");
            let error = owed_error(run, owed_tries, Some(&base));
            return match self.fail_job(lease, &error, PAID_FIXED_TEXT).await {
                Ok(()) => e.into(),
                Err(failed) => failed.into(),
            };
        }
        let error = format!("{e} ({tries} paid tries in a row could not be saved)");
        match self.fail_job(lease, &error, PAID_FIXED_TEXT).await {
            Ok(()) => e.into(),
            Err(failed) => failed.into(),
        }
    }

    /// Fails the job on `lease` with `text`, else with `fixed` when the
    /// store refuses `text`. Output: `Ok` once either is recorded, else the
    /// store error naming `text`, both refusals.
    async fn fail_job(&self, lease: &Lease, text: &str, fixed: &str) -> Result<(), CoreError> {
        let Err(first) = self.queue.fail(lease, text).await else {
            return Ok(());
        };
        match self.queue.fail(lease, fixed).await {
            Ok(()) => Ok(()),
            Err(second) => Err(CoreError::Store(format!(
                "{text}; the job could not be failed: {first}; nor with the fixed text: {second}"
            ))),
        }
    }

    /// Queues the outcome of a failed step or store call `e` on `lease`: a
    /// backend error a retry can fix reschedules the job after one second;
    /// any other error, such as a kept write refused or a value above a
    /// store cap, fails the job, since every attempt would fail the same
    /// way and run the step's paid work again. Returns the error.
    async fn step_failed(&self, lease: &Lease, e: GraphError) -> HostError {
        if matches!(&e, GraphError::Store(CoreError::Store(_))) {
            let _ = self
                .queue
                .reschedule(lease, self.now() + STORE_RETRY_MS)
                .await;
        } else if let Err(failed) = self.fail_job(lease, &e.to_string(), STEP_FIXED_TEXT).await {
            return failed.into();
        }
        e.into()
    }

    /// Step mode: claims due jobs and processes each batch concurrently,
    /// until nothing is due, `max_jobs` were processed or `budget_ms` has
    /// passed (checked before each claim). Returns the report or the claim error.
    /// Each step runs on its own task, so dropping this future does not
    /// cancel a step in flight: its spend is still saved and recorded.
    /// While the queue does not renew, the check before a step or a save
    /// waits up to nine tenths of the lease (270 s by default), past
    /// `budget_ms`. The claim, the first renew of each claim and the call
    /// that ends it have no limit but the queue's own.
    pub async fn tick(&self, opts: TickOptions) -> Result<TickReport, HostError> {
        self.tick_logged(opts, runner_log().as_ref()).await
    }

    /// [`tick`](Self::tick), with each claim in the scope of `log` when set,
    /// so what a queue records about it is kept. Jobs are processed outside
    /// that scope, so each has its own log trace.
    async fn tick_logged(
        &self,
        opts: TickOptions,
        log: Option<&Tracer>,
    ) -> Result<TickReport, HostError> {
        self.check_lease()?;
        let start = self.now();
        let mut report = TickReport::default();
        while report.processed < opts.max_jobs && self.now() - start < opts.budget_ms {
            let claim = self
                .queue
                .claim_due(opts.max_jobs - report.processed, self.lease_ms);
            let leases = match log {
                Some(log) => log.in_scope(claim).await?,
                None => claim.await?,
            };
            if leases.is_empty() {
                break;
            }
            assert!(leases.len() <= opts.max_jobs - report.processed);
            for result in join_all(leases.iter().map(|l| self.process(l))).await {
                report.processed += 1;
                match result {
                    Ok(Processed::Lost) => report.lost += 1,
                    Ok(_) => {}
                    Err(e) => report.errors.push(e.to_string()),
                }
            }
        }
        Ok(report)
    }

    /// Worker mode: ticks in a loop, sleeping `idle_ms` after a tick that
    /// processed nothing or failed to claim. Returns once `shutdown` is
    /// true (or its sender is gone), after the tick in progress.
    /// A failed claim is logged when it starts, when its reason changes and
    /// then at most every five minutes; the next good claim is logged too.
    /// Each step runs on its own task, so dropping this future does not
    /// cancel a step in flight: its spend is still saved and recorded.
    /// A queue that does not renew holds that tick for up to nine tenths of
    /// the lease (270 s by default) before a step or a save. The claim, the
    /// first renew of each claim and the call that ends it hold it for as
    /// long as the queue takes to answer; `shutdown` is not read meanwhile.
    pub async fn work(&self, opts: WorkOptions, mut shutdown: watch::Receiver<bool>) {
        let log = runner_log();
        while !*shutdown.borrow() {
            let ticked = self.tick_logged(opts.tick, log.as_ref()).await;
            self.note_claim(ticked.as_ref().err(), log.as_ref());
            let idle = ticked.map_or(true, |r| r.processed == 0);
            if !idle || *shutdown.borrow() {
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(opts.idle_ms)) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Records, in `log` when set, that claims started or kept failing with
    /// `error`, or succeed again when `None`, as `ClaimOutage` allows.
    fn note_claim(&self, error: Option<&HostError>, log: Option<&Tracer>) {
        let now = self.now();
        let say = {
            let mut outage = self
                .claim_outage
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match error {
                Some(e) => outage.failed(e.code(), now),
                None => outage.recovered(),
            }
        };
        if !say {
            return;
        }
        let record = || match error {
            Some(e) => trace!(
                level: Level::Error,
                Trace::Graphs,
                "queue.claim_failed",
                reason = e.code(),
                error = troupekit_trace::content(e.to_string()),
            ),
            None => trace!(level: Level::Warn, Trace::Graphs, "queue.claim_recovered"),
        };
        match log {
            Some(log) => log.enter(record),
            None => record(),
        }
    }

    /// Answers human node `node` of `run_id` with `answer`, saves the run
    /// under the next-step rule and enqueues it now. Returns `Resume` when
    /// the answer does not fit, `Conflict` when the run moved meanwhile, or
    /// `Busy` while a worker steps it.
    pub async fn resume(&self, run_id: RunId, node: &str, answer: Value) -> Result<(), HostError> {
        self.held(run_id, async {
            let mut run = self.load(run_id).await?;
            run.resume(node, answer)?;
            Ok((Some(run), ()))
        })
        .await
    }

    /// Answers human node `node` of the child run reached by `path` in
    /// `run_id`, as [`resume`](Self::resume) does, for the case where two
    /// child runs wait at the same node id. Take `path` and `node` from the
    /// [`HumanAsk`](troupekit_graph::HumanAsk) of the loaded run's
    /// `pending_human`; an empty `path` is the run's own node.
    ///
    /// # Errors
    ///
    /// Returns `Resume` when no branch waits at `node` on `path` (an answer
    /// is never routed to another path), the answer does not fit, or the
    /// run is finished; `Conflict` when the run moved meanwhile; `Busy`
    /// while a worker steps it; or `NoCheckpoint` for an unknown run.
    pub async fn resume_at(
        &self,
        run_id: RunId,
        path: &[ChildStep],
        node: &str,
        answer: Value,
    ) -> Result<(), HostError> {
        self.held(run_id, async {
            let mut run = self.load(run_id).await?;
            run.resume_at(path, node, answer)?;
            Ok((Some(run), ()))
        })
        .await
    }

    /// Writes `value` to state key `key` of `run_id` as node `as_node`
    /// would, between steps, saves the run under the next-step rule and
    /// enqueues it now. The run is loaded with its kept branch writes, so
    /// a finished branch is never run again. Returns `Resume` on a refused
    /// edit, `Busy` while a worker steps the run, or the store or queue error.
    pub async fn update_state(
        &self,
        run_id: RunId,
        key: &str,
        value: Value,
        as_node: Option<&str>,
    ) -> Result<(), HostError> {
        self.held(run_id, async {
            let mut run = self.load(run_id).await?;
            run.update_state(key, value, as_node)?;
            Ok((Some(run), ()))
        })
        .await
    }

    /// Restores `run_id` without the kept branch results its next step
    /// would apply, for a run whose job failed because a kept write is
    /// refused on every attempt, then saves it and enqueues it now. The
    /// dropped branches run again, so their side effects can repeat; so do
    /// the children a queued run with subflow nodes makes next, such as
    /// one whose flow changed since its kept write, and the child runs whose
    /// own kept results were dropped. Returns the node of each dropped
    /// result, as `node/child node` for a child's; nothing changes when the
    /// step stays put. Each child run whose cut step the drop takes loses one
    /// of its `max_steps`. Returns `Busy` while a worker steps the run.
    pub async fn drop_kept(&self, run_id: RunId) -> Result<Vec<String>, HostError> {
        self.held(run_id, async {
            let Some(cp) = self.checkpoints.latest(run_id).await? else {
                return Err(HostError::NoCheckpoint(run_id));
            };
            let (run, dropped) =
                GraphRun::restore_dropping_kept(self.checkpoints.as_ref(), run_id).await?;
            let moved = run.steps() != cp.step;
            Ok((moved.then_some(run), dropped))
        })
        .await
    }

    /// Replaces the limits of `run_id` with `limits`, resumes its budget
    /// pauses, saves it under the next-step rule and enqueues it now.
    /// Returns the graph, store or queue error, or `Busy` while a worker
    /// steps the run.
    pub async fn raise_budget(&self, run_id: RunId, limits: Limits) -> Result<(), HostError> {
        self.held(run_id, async {
            let mut run = self.load(run_id).await?;
            run.raise_budget(limits)?;
            Ok((Some(run), ()))
        })
        .await
    }

    /// Forks run `run_id` at its kept step `step` into a new run: links the
    /// child to the parent, so a tenant store places it with the parent,
    /// saves it as its step 0 and enqueues it now.
    /// Returns the child id, or `NoCheckpoint` for a missing run or step.
    /// The parent run and its checkpoints never change.
    pub async fn fork(&self, run_id: RunId, step: u64) -> Result<RunId, HostError> {
        let cp = self
            .checkpoints
            .at(run_id, step)
            .await?
            .ok_or(HostError::NoCheckpoint(run_id))?;
        assert_eq!(cp.step, step, "a store returns the step asked for");
        let child = GraphRun::fork(&cp)?;
        assert_eq!(
            child.parent(),
            Some((run_id, step)),
            "a fork links to its source"
        );
        assert_eq!(child.steps(), 0, "a fork starts at step 0");
        let _kept = self
            .checkpoints
            .link_fork(ForkLink::new(child.run_id(), run_id, step))
            .await?;
        self.checkpoints.save(child.checkpoint()).await?;
        self.queue.enqueue(child.run_id(), self.now()).await?;
        Ok(child.run_id())
    }

    /// Loads run `run_id` with `GraphRun::restore`, so the branch writes
    /// its latest checkpoint carries stay pending across the change the
    /// caller makes next. Returns `NoCheckpoint` for an unknown run.
    async fn load(&self, run_id: RunId) -> Result<GraphRun, HostError> {
        if self.checkpoints.latest(run_id).await?.is_none() {
            return Err(HostError::NoCheckpoint(run_id));
        }
        Ok(GraphRun::restore(self.checkpoints.as_ref(), run_id).await?)
    }

    /// Saves `run`'s checkpoint, then drops the branch writes below the
    /// lowest step the saved run still reads, and the writes of its child
    /// runs the saved state settles. Input: a run between steps.
    /// Output: the save error, or the drop error after a durable save.
    async fn save_run(&self, run: &GraphRun) -> Result<(), CoreError> {
        self.checkpoints.save(run.checkpoint()).await?;
        let _dropped = self
            .checkpoints
            .drop_branch_writes(run.run_id(), run.kept_writes_from())
            .await?;
        for (child, below) in run.child_writes() {
            let _dropped = self.checkpoints.drop_branch_writes(child, below).await?;
        }
        Ok(())
    }

    /// Holds the job of `run_id` under a lease while `change` loads and
    /// edits the run, so no worker steps it meanwhile and no worker's
    /// branch writes or step usage are lost under the change's save.
    /// Saves the run `change` returns and queues it now; with no run, or
    /// on an error, puts the job back as it stood. Returns `change`'s
    /// value, `NoCheckpoint`, or `Busy` while a worker holds the job.
    async fn held<T>(
        &self,
        run_id: RunId,
        change: impl std::future::Future<Output = Result<(Option<GraphRun>, T), HostError>>,
    ) -> Result<T, HostError> {
        self.check_lease()?;
        if self.checkpoints.latest(run_id).await?.is_none() {
            return Err(HostError::NoCheckpoint(run_id));
        }
        let Some((lease, prior)) = self.queue.claim(run_id, self.lease_ms).await? else {
            return Err(HostError::Busy(run_id));
        };
        assert_eq!(lease.run_id, run_id, "a claim leases the run asked for");
        let outcome = match change.await {
            Ok((Some(run), value)) => {
                assert_eq!(run.run_id(), run_id, "a change saves the run it holds");
                match self.save_run(&run).await {
                    Ok(()) => {
                        self.queue.reschedule(&lease, self.now()).await?;
                        return Ok(value);
                    }
                    Err(e) => Err(e.into()),
                }
            }
            Ok((None, value)) => Ok(value),
            Err(e) => Err(e),
        };
        let released = self.release(&lease, prior).await;
        let value = outcome?;
        released?;
        Ok(value)
    }

    /// Ends `lease`, taken by `held`, with the job back as `prior` left
    /// it: ended, failed, or due when it was; a lease that had expired
    /// is due now. Output: the queue error.
    async fn release(&self, lease: &Lease, prior: Option<JobState>) -> Result<(), CoreError> {
        match prior {
            None | Some(JobState::Done) => self.queue.complete(lease).await,
            Some(JobState::Failed { error }) => self.queue.fail(lease, &error).await,
            Some(JobState::Pending { due_ms }) => self.queue.reschedule(lease, due_ms).await,
            Some(JobState::Leased { .. }) => self.queue.reschedule(lease, self.now()).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(run_id: RunId, token: u64) -> Lease {
        Lease {
            run_id,
            token,
            attempts: 1,
        }
    }

    #[test]
    fn a_claim_is_exclusive_per_run_and_token_and_released_on_drop_and_on_panic() {
        let id = RunId::new();
        let claim = StepClaim::try_take(&lease(id, 1)).expect("free");
        assert!(StepClaim::try_take(&lease(id, 1)).is_none());
        assert!(StepClaim::try_take(&lease(id, 2)).is_some());
        assert!(StepClaim::try_take(&lease(RunId::new(), 1)).is_some());
        drop(claim);
        let again = StepClaim::try_take(&lease(id, 1)).expect("released on drop");
        let panicked = std::panic::catch_unwind(move || {
            let _held = again;
            panic!("step panics");
        });
        assert!(panicked.is_err());
        assert!(
            StepClaim::try_take(&lease(id, 1)).is_some(),
            "released on panic"
        );
    }
}
