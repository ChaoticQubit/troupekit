use crate::error::HostError;
use crate::queue::{JobQueue, Lease};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use troupekit_agent::Limits;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::join::join_all;
use troupekit_core::store::CheckpointStore;
use troupekit_graph::{GraphIo, GraphOutcome, GraphRun, Stop};
use troupekit_trace::{Trace, TraceSink, Tracer, trace_span};

const DEFAULT_LEASE_MS: i64 = 300_000;
const STORE_RETRY_MS: i64 = 1_000;

/// The longest wait before a failed or waiting run that still owes a
/// cost is picked up again to record it, in milliseconds.
const MAX_OWED_RETRY_MS: i64 = 300_000;

/// Returns the wait in milliseconds before the next try to record what a
/// failed or waiting run owes, after `tries` failed tries in a row:
/// `STORE_RETRY_MS` doubled per try, at most `MAX_OWED_RETRY_MS`.
fn owed_retry_ms(tries: u32) -> i64 {
    let wait = STORE_RETRY_MS.saturating_mul(1i64 << tries.min(20));
    let wait = wait.min(MAX_OWED_RETRY_MS);
    assert!((STORE_RETRY_MS..=MAX_OWED_RETRY_MS).contains(&wait));
    wait
}

/// What [`Runner::process`] did with one lease.
///
/// `Stepped`: the run moved and was saved. `Unchanged`: it was waiting or
/// final, nothing saved. `Lost`: another worker advanced the run first; the
/// job was left alone.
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

/// Runs graph runs from a job queue.
///
/// Claims due jobs, loads each run's latest checkpoint, steps it once,
/// saves it and reschedules, completes or fails the job. Time comes from
/// the io's clock.
pub struct Runner {
    queue: Arc<dyn JobQueue>,
    checkpoints: Arc<dyn CheckpointStore>,
    io: Arc<dyn GraphIo>,
    lease_ms: i64,
    trace_sink: Option<Arc<dyn TraceSink>>,
    trace_content: bool,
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

    async fn step(&self, run: &mut GraphRun) -> GraphOutcome {
        let io = self.io.as_ref();
        let scope = troupekit_trace::current();
        let (Some(sink), Some(spec), None) = (&self.trace_sink, run.trace(), scope) else {
            return run.step(io).await;
        };
        let tracer = Tracer::builder()
            .categories(spec.categories())
            .content(self.trace_content && spec.content())
            .name(&run.workflow().name)
            .sink(sink.clone())
            .build();
        match tracer {
            Ok(tracer) => tracer.in_scope(run.step(io)).await,
            Err(_) => run.step(io).await,
        }
    }

    /// Sets the lease length to `lease_ms`, which must be longer than one
    /// step takes.
    ///
    /// # Panics
    ///
    /// Panics when `lease_ms` is not positive.
    pub fn with_lease_ms(mut self, lease_ms: i64) -> Self {
        assert!(lease_ms > 0, "a lease lasts some time");
        self.lease_ms = lease_ms;
        self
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

    /// Processes one claimed `lease`.
    ///
    /// Loads the run, steps it (timed as active work, or stopped instead
    /// once over its time limit), saves it when it moved, then queues the
    /// outcome. A save or queue conflict returns [`Processed::Lost`]. A
    /// failed or waiting run that still owes a cost is rescheduled to record
    /// it, with a wait that doubles per failed try up to five minutes.
    ///
    /// # Errors
    ///
    /// - [`HostError::NoCheckpoint`] when the run has no checkpoint; the job
    ///   is failed.
    /// - [`HostError::Graph`] when the checkpoint does not restore; the job
    ///   is failed.
    /// - [`HostError::Store`] when loading or saving the checkpoint fails,
    ///   after the job is rescheduled one second later, or when the queue
    ///   fails.
    pub async fn process(&self, lease: &Lease) -> Result<Processed, HostError> {
        let mut span = trace_span!(Trace::Graphs, "graph.job", run = lease.run_id.to_string());
        let result = span.instrument(self.process_leased(lease)).await;
        match &result {
            Ok(Processed::Stepped(_)) => span.record("outcome", "stepped"),
            Ok(Processed::Unchanged(_)) => span.record("outcome", "unchanged"),
            Ok(Processed::Lost) => span.record("outcome", "lost"),
            Err(e) => {
                span.fail("job failed");
                span.record("error_kind", e.kind());
                span.record("error", troupekit_trace::content(e.to_string()));
            }
        }
        result
    }

    async fn process_leased(&self, lease: &Lease) -> Result<Processed, HostError> {
        let cp = match self.checkpoints.latest(lease.run_id).await {
            Ok(Some(cp)) => cp,
            Ok(None) => {
                self.queue.fail(lease, "no checkpoint").await?;
                return Err(HostError::NoCheckpoint(lease.run_id));
            }
            Err(e) => return Err(self.store_failed(lease, e).await),
        };
        let mut run = match GraphRun::from_checkpoint(&cp) {
            Ok(run) => run,
            Err(e) => {
                self.queue.fail(lease, &e.to_string()).await?;
                return Err(e.into());
            }
        };
        let before = run.steps();
        let outcome = if run.over_time() {
            let limit_ms = run
                .time_limit_ms()
                .expect("only a limited run is over time");
            let _finished = run.stop(Stop::TimeLimit { limit_ms });
            self.step(&mut run).await
        } else {
            let started = self.now();
            let outcome = self.step(&mut run).await;
            run.add_active_ms(u64::try_from(self.now() - started).unwrap_or(0));
            outcome
        };
        let moved = run.steps() != before;
        if moved {
            match self.checkpoints.save(run.checkpoint()).await {
                Ok(()) => {}
                Err(CoreError::Conflict { .. }) => return Ok(Processed::Lost),
                Err(e) => return Err(self.store_failed(lease, e).await),
            }
        }
        let queued = match &outcome {
            GraphOutcome::Continue => self.queue.reschedule(lease, self.now()).await,
            GraphOutcome::RetryAt { at_ms, .. } => self.queue.reschedule(lease, *at_ms).await,
            GraphOutcome::Failed(_) | GraphOutcome::Waiting(_) if run.owes() => {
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
        Ok(if moved {
            Processed::Stepped(outcome)
        } else {
            Processed::Unchanged(outcome)
        })
    }

    async fn store_failed(&self, lease: &Lease, e: CoreError) -> HostError {
        let _ = self
            .queue
            .reschedule(lease, self.now() + STORE_RETRY_MS)
            .await;
        e.into()
    }

    /// Step mode: claims due jobs and processes each batch concurrently.
    ///
    /// Stops when nothing is due, `max_jobs` were processed or `budget_ms`
    /// has passed (checked before each claim). A job that fails to process
    /// adds its error text to the report instead of failing the tick.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Store`] when a claim fails.
    pub async fn tick(&self, opts: TickOptions) -> Result<TickReport, HostError> {
        let start = self.now();
        let mut report = TickReport::default();
        while report.processed < opts.max_jobs && self.now() - start < opts.budget_ms {
            let leases = self
                .queue
                .claim_due(opts.max_jobs - report.processed, self.lease_ms)
                .await?;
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
    /// processed nothing or failed to claim.
    ///
    /// Returns once `shutdown` is true (or its sender is gone), after the
    /// tick in progress.
    pub async fn work(&self, opts: WorkOptions, mut shutdown: watch::Receiver<bool>) {
        while !*shutdown.borrow() {
            let idle = self
                .tick(opts.tick)
                .await
                .map_or(true, |r| r.processed == 0);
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

    /// Answers human node `node` of `run_id` with `answer`, saves the run
    /// under the next-step rule and enqueues it now.
    ///
    /// # Errors
    ///
    /// - [`HostError::NoCheckpoint`] when the run has no checkpoint.
    /// - [`HostError::Graph`] when the checkpoint does not restore, or with
    ///   `GraphError::Resume` when no branch waits at `node` or the answer
    ///   does not fit.
    /// - [`HostError::Store`] when the store or queue fails, with
    ///   [`CoreError::Conflict`] when the run moved meanwhile.
    pub async fn resume(&self, run_id: RunId, node: &str, answer: Value) -> Result<(), HostError> {
        let mut run = self.load(run_id).await?;
        run.resume(node, answer)?;
        self.save_and_enqueue(&run).await
    }

    /// Replaces the limits of `run_id` with `limits`, resumes its budget
    /// pauses, saves it under the next-step rule and enqueues it now.
    ///
    /// # Errors
    ///
    /// - [`HostError::NoCheckpoint`] when the run has no checkpoint.
    /// - [`HostError::Graph`] when the checkpoint does not restore, or with
    ///   `GraphError::Resume` when the run is finished.
    /// - [`HostError::Store`] when the store or queue fails, with
    ///   [`CoreError::Conflict`] when the run moved meanwhile.
    pub async fn raise_budget(&self, run_id: RunId, limits: Limits) -> Result<(), HostError> {
        let mut run = self.load(run_id).await?;
        run.raise_budget(limits)?;
        self.save_and_enqueue(&run).await
    }

    async fn load(&self, run_id: RunId) -> Result<GraphRun, HostError> {
        let cp = self
            .checkpoints
            .latest(run_id)
            .await?
            .ok_or(HostError::NoCheckpoint(run_id))?;
        Ok(GraphRun::from_checkpoint(&cp)?)
    }

    async fn save_and_enqueue(&self, run: &GraphRun) -> Result<(), HostError> {
        self.checkpoints.save(run.checkpoint()).await?;
        self.queue.enqueue(run.run_id(), self.now()).await?;
        Ok(())
    }
}
