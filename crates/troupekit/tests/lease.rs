use async_trait::async_trait;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use troupekit::agent::{InMemoryLedger, Limits, PeriodLimit, PersonaLoader, SimpleIo};
use troupekit::core::clock::{Clock, FixedClock};
use troupekit::core::error::CoreError;
use troupekit::core::event::Usage;
use troupekit::core::ids::RunId;
use troupekit::core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory};
use troupekit::core::store::{
    BranchWrite, Checkpoint, CheckpointStore, JobQueue, JobState, Lease, UsageLedger,
};
use troupekit::graph::SimpleGraphIo;
use troupekit::graph::testing::FnTool;
use troupekit::host::{HostError, InMemQueue, Runner, TickOptions};
use troupekit::tools::{ToolOutput, ToolRegistry};
use troupekit::{BuiltGraph, Graph, GraphReport, KitError, Progress, Storage};
use troupekit_store_shard::{Router, Shard, ShardOpener, Sharded};

pub(crate) const LEASE_MS: i64 = troupekit::MIN_LEASE_MS as i64;

const COST: u64 = 700;

pub(crate) const START_MS: i64 = 1_000_000;

/// Holds the graph's only step until `open` is notified, so a test acts
/// while the step runs. `entered` is notified when the step starts, `run`
/// keeps its run id and `calls` counts its calls; each call costs `COST`.
#[derive(Default)]
struct Gate {
    entered: Notify,
    open: Notify,
    calls: AtomicUsize,
    run: Mutex<Option<RunId>>,
}

/// Lends a test tool to a kit graph step fed by the graph's input, so
/// its spec takes the one string argument `input`.
struct Step {
    tool: Arc<dyn troupekit::Tool>,
    spec: troupekit::tools::ToolSpec,
}

impl Step {
    fn new(tool: Arc<dyn troupekit::Tool>) -> Self {
        let spec = troupekit::tools::ToolSpec {
            schema: json!({
                "type": "object",
                "properties": {"input": {"type": "string"}},
                "required": ["input"]
            }),
            ..tool.spec().clone()
        };
        Step { tool, spec }
    }
}

#[async_trait]
impl troupekit::Tool for Step {
    fn spec(&self) -> &troupekit::tools::ToolSpec {
        &self.spec
    }

    async fn call(
        &self,
        args: serde_json::Value,
        ctx: &troupekit::ToolContext,
    ) -> Result<ToolOutput, troupekit::tools::ToolError> {
        self.tool.call(args, ctx).await
    }
}

/// Reports whether `result` is the refusal of a run another worker holds.
fn held<T>(result: &Result<T, KitError>) -> bool {
    matches!(result, Err(KitError::Config { message, .. }) if message.contains("held by another worker"))
}

/// An in-memory ledger that refuses its next `refusals` records.
#[derive(Default)]
pub(crate) struct Shaky {
    inner: InMemoryLedger,
    pub(crate) refusals: AtomicUsize,
}

impl Shaky {
    fn refuse(&self) -> Result<(), CoreError> {
        let left = self.refusals.load(Ordering::SeqCst);
        if left == 0 {
            return Ok(());
        }
        self.refusals.store(left - 1, Ordering::SeqCst);
        Err(CoreError::Store("database is locked".into()))
    }
}

#[async_trait]
impl UsageLedger for Shaky {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.refuse()?;
        self.inner.record(key, usage).await
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.refuse()?;
        self.inner.record_once(key, usage, op).await
    }
}

/// One store, one queue on a fixed clock and one ledger shared by kit
/// graphs and host workers, as one database serves both.
struct Shared {
    clock: Arc<FixedClock>,
    store: Arc<InMemCheckpoints>,
    queue: Arc<InMemQueue>,
    ledger: Arc<Shaky>,
}

impl Shared {
    fn new() -> Self {
        let clock = Arc::new(FixedClock::new(START_MS));
        Shared {
            queue: Arc::new(InMemQueue::new(clock.clone())),
            clock,
            store: Arc::new(InMemCheckpoints::with_history()),
            ledger: Arc::new(Shaky::default()),
        }
    }

    /// Builds the one-step graph `a` over this store and `queue`, its step
    /// held by `gate`, recording spend under key `user-1`.
    async fn graph(&self, gate: Arc<Gate>, queue: Arc<dyn JobQueue>) -> BuiltGraph {
        self.graph_on(gate, queue, self.store.clone()).await
    }

    /// Builds the graph `graph` builds over `store` in place of this one.
    async fn graph_on(
        &self,
        gate: Arc<Gate>,
        queue: Arc<dyn JobQueue>,
        store: Arc<dyn CheckpointStore>,
    ) -> BuiltGraph {
        self.spec(gate, queue, store)
            .lease_ms(LEASE_MS)
            .build()
            .await
            .unwrap()
    }

    /// Returns the graph `graph_on` builds, unbuilt and with the default
    /// lease length.
    fn spec(
        &self,
        gate: Arc<Gate>,
        queue: Arc<dyn JobQueue>,
        store: Arc<dyn CheckpointStore>,
    ) -> Graph {
        let spend = Usage {
            cost_usd_micros: COST,
            ..Default::default()
        };
        let step = FnTool::new("a", move |_, ctx| {
            let gate = gate.clone();
            async move {
                gate.calls.fetch_add(1, Ordering::SeqCst);
                *gate.run.lock().unwrap() = ctx.run_id;
                gate.entered.notify_one();
                gate.open.notified().await;
                Ok(ToolOutput::text("ok").with_usage(spend))
            }
        });
        Graph::new("lease")
            .step("a", Step::new(step))
            .checkpoints(Storage::custom_with_queue(store, queue))
            .ledger(self.ledger.clone())
            .limits(Limits {
                user: Some(PeriodLimit {
                    key: "user-1".into(),
                    max_usd_micros: 1_000_000,
                }),
                ..Default::default()
            })
    }

    /// Builds a host worker over this store and `queue` whose io has no
    /// tools, so it can take and edit jobs but steps nothing here.
    fn runner(&self, queue: Arc<dyn JobQueue>) -> Runner {
        let mut agent = SimpleIo::new(ToolRegistry::new());
        agent.ledger = self.ledger.clone();
        agent.clock = self.clock.clone();
        let io = SimpleGraphIo::new(Arc::new(agent), PersonaLoader::new(Vec::new()));
        Runner::new(queue, self.store.clone(), Arc::new(io)).with_lease_ms(LEASE_MS)
    }
}

/// Waits until `gate`'s step runs. Output: its run id.
async fn entered(gate: &Gate) -> RunId {
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    gate.run.lock().unwrap().expect("the step ran in a run")
}

pub(crate) fn lease_wait() -> Duration {
    Duration::from_millis(u64::try_from(LEASE_MS).unwrap())
}

/// Delegates to an in-memory queue; renew fails while `refuse` is set.
pub(crate) struct Flaky {
    pub(crate) inner: Arc<InMemQueue>,
    pub(crate) refuse: AtomicBool,
}

#[async_trait]
impl JobQueue for Flaky {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        self.inner.enqueue(run_id, due_ms).await
    }
    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        self.inner.claim_due(limit, lease_ms).await
    }
    async fn complete(&self, lease: &Lease) -> Result<(), CoreError> {
        self.inner.complete(lease).await
    }
    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError> {
        self.inner.fail(lease, error).await
    }
    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.inner.reschedule(lease, due_ms).await
    }
    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.inner.retry(lease, due_ms).await
    }
    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        self.inner.claim(run_id, lease_ms).await
    }
    fn renews(&self) -> bool {
        true
    }
    async fn renew(&self, lease: &Lease, lease_ms: i64) -> Result<(), CoreError> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(CoreError::Store("renew refused".into()));
        }
        self.inner.renew(lease, lease_ms).await
    }
}

/// Delegates to an in-memory queue and keeps the default `renew`, as a
/// third-party queue written before leases were renewed does.
pub(crate) struct NoRenew(pub(crate) Arc<InMemQueue>);

#[async_trait]
impl JobQueue for NoRenew {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        self.0.enqueue(run_id, due_ms).await
    }
    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        self.0.claim_due(limit, lease_ms).await
    }
    async fn complete(&self, lease: &Lease) -> Result<(), CoreError> {
        self.0.complete(lease).await
    }
    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError> {
        self.0.fail(lease, error).await
    }
    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.0.reschedule(lease, due_ms).await
    }
    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.0.retry(lease, due_ms).await
    }
    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        self.0.claim(run_id, lease_ms).await
    }
}

/// A kit step that runs past its lease length keeps the run's job: while
/// it runs with the queue clock past the first lease, no host worker or
/// edit takes the run, and once it ends its spend is in the report's
/// usage and in the ledger once, and the job is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kit_step_longer_than_its_lease_keeps_the_job_and_its_spend() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let built = shared.graph(gate.clone(), shared.queue.clone()).await;
    let stepping = tokio::spawn(async move { built.run_with("in").await });
    let id = entered(&gate).await;
    for _ in 0..3 {
        shared.clock.advance(LEASE_MS - 1);
        tokio::time::sleep(lease_wait()).await;
    }
    assert!(
        shared
            .queue
            .claim_due(10, LEASE_MS)
            .await
            .unwrap()
            .is_empty(),
        "a worker took a run a kit step held"
    );
    assert!(
        shared.queue.claim(id, LEASE_MS).await.unwrap().is_none(),
        "an edit took a run whose kit step outlasted one lease"
    );
    gate.open.notify_one();
    let report = stepping.await.unwrap().unwrap();
    assert_eq!(
        report.usage().cost_usd_micros,
        COST,
        "the run cap counts the step"
    );
    assert_eq!(shared.ledger.period_total("user-1").await.unwrap(), COST);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(shared.queue.job(id), None, "a kit run left a job behind");
}

/// A renew that fails while a kit step runs ends the run as a conflict
/// before the step is saved: the run stays at its first checkpoint, and
/// the step's spend is in the ledger once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_renew_mid_kit_step_saves_nothing_and_records_once() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let flaky = Arc::new(Flaky {
        inner: shared.queue.clone(),
        refuse: AtomicBool::new(false),
    });
    let built = shared.graph(gate.clone(), flaky.clone()).await;
    let stepping = tokio::spawn(async move { built.run_with("in").await });
    let id = entered(&gate).await;
    flaky.refuse.store(true, Ordering::SeqCst);
    tokio::time::sleep(lease_wait()).await;
    gate.open.notify_one();
    let ran = stepping.await.unwrap();
    assert!(
        matches!(&ran, Err(e) if e.to_string().contains("conflict")),
        "{ran:?}"
    );
    assert_eq!(shared.store.latest(id).await.unwrap().unwrap().step, 0);
    assert_eq!(shared.ledger.period_total("user-1").await.unwrap(), COST);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

/// Runs a kit step that loses its lease after the ledger refused the
/// step's spend `refusals` times. Output: the run's result and id.
async fn lost_while_refused(
    shared: &Shared,
    refusals: usize,
) -> (Result<GraphReport, KitError>, RunId) {
    let gate = Arc::new(Gate::default());
    let flaky = Arc::new(Flaky {
        inner: shared.queue.clone(),
        refuse: AtomicBool::new(false),
    });
    let built = shared.graph(gate.clone(), flaky.clone()).await;
    let stepping = tokio::spawn(async move { built.run_with("in").await });
    let id = entered(&gate).await;
    shared.ledger.refusals.store(refusals, Ordering::SeqCst);
    flaky.refuse.store(true, Ordering::SeqCst);
    tokio::time::sleep(lease_wait()).await;
    gate.open.notify_one();
    (stepping.await.unwrap(), id)
}

/// A kit step that loses its lease after the ledger refused its spend
/// settles that spend once the ledger takes it again, before the error
/// returns, and the error says the spend is in the ledger, not the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_kit_step_records_what_it_owed_once_the_ledger_recovers() {
    let shared = Shared::new();
    let (ran, id) = lost_while_refused(&shared, 1).await;
    let Err(KitError::LeaseLost {
        run_id, unsettled, ..
    }) = &ran
    else {
        panic!("{ran:?}");
    };
    assert_eq!((*run_id, unsettled.len()), (id, 0));
    let text = ran.unwrap_err().to_string();
    assert!(
        text.contains("in the ledger") && text.contains("conflict"),
        "{text}"
    );
    assert_eq!(shared.ledger.period_total("user-1").await.unwrap(), COST);
    assert_eq!(shared.store.latest(id).await.unwrap().unwrap().step, 0);
}

/// A kit step that loses its lease while the ledger still refuses its
/// spend names that spend, key, cost and op, in the error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_kit_step_names_what_the_ledger_still_refuses() {
    let shared = Shared::new();
    let (ran, id) = lost_while_refused(&shared, usize::MAX).await;
    let Err(KitError::LeaseLost {
        run_id, unsettled, ..
    }) = &ran
    else {
        panic!("{ran:?}");
    };
    assert_eq!((*run_id, unsettled.len()), (id, 1));
    assert_eq!(unsettled[0].entry.usage.cost_usd_micros, COST);
    assert!(
        unsettled[0].entry.op.is_some(),
        "a step's debt carries an op"
    );
    let text = ran.unwrap_err().to_string();
    for part in [
        "user-1",
        "700 micro-USD",
        "did not record",
        "database is locked",
    ] {
        assert!(text.contains(part), "{part} missing from: {text}");
    }
    assert_eq!(shared.ledger.period_total("user-1").await.unwrap(), 0);
}

/// A kit graph on a queue that cannot renew leases is refused before its
/// first step, with an error naming the queue type, and leaves no job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kit_graph_on_a_queue_that_cannot_renew_is_refused() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let built = shared
        .graph(gate.clone(), Arc::new(NoRenew(shared.queue.clone())))
        .await;
    let ran = built.run_with("in").await;
    assert!(
        matches!(&ran, Err(e) if e.to_string().contains("does not renew leases") && e.to_string().contains("NoRenew")),
        "{ran:?}"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0, "a step ran");
    assert!(
        shared
            .queue
            .claim_due(10, LEASE_MS)
            .await
            .unwrap()
            .is_empty()
    );
}

/// While a host worker holds a run's job, a kit graph on the same store
/// and queue neither edits nor steps it; once the worker ends its lease,
/// the edit lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kit_graph_is_refused_a_run_a_host_worker_holds() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let built = shared.graph(gate.clone(), shared.queue.clone()).await;
    let id = built.start("in").await.unwrap();
    shared.queue.enqueue(id, START_MS).await.unwrap();
    let worker = shared
        .queue
        .claim_due(1, LEASE_MS)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(worker.run_id, id);
    let edit = built.update_state(id, "a", json!("v")).await;
    assert!(held(&edit), "{edit:?}");
    let resumed = built.resume(id).await;
    assert!(held(&resumed), "{resumed:?}");
    let window = built.resume_for(id, Duration::from_secs(1)).await;
    assert!(
        matches!(window, Ok(Progress::Pending { run_id }) if run_id == id),
        "{window:?}"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        0,
        "a held run was stepped"
    );
    assert_eq!(shared.store.latest(id).await.unwrap().unwrap().step, 0);
    shared.queue.complete(&worker).await.unwrap();
    built.update_state(id, "a", json!("v")).await.unwrap();
    assert_eq!(shared.store.latest(id).await.unwrap().unwrap().step, 1);
}

/// While a kit graph steps a run, a host worker neither takes its job,
/// also when the host queued it first, nor edits it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_worker_is_refused_a_run_a_kit_graph_steps() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let built = shared.graph(gate.clone(), shared.queue.clone()).await;
    let id = built.start("in").await.unwrap();
    shared.queue.enqueue(id, START_MS).await.unwrap();
    let kit = built.clone();
    let stepping = tokio::spawn(async move { kit.resume(id).await });
    assert_eq!(entered(&gate).await, id);
    let runner = shared.runner(shared.queue.clone());
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(
        report.processed, 0,
        "a worker took a run a kit graph steps: {report:?}"
    );
    let edit = runner.update_state(id, "a", json!("v"), Some("a")).await;
    assert!(
        matches!(edit, Err(HostError::Busy(r)) if r == id),
        "{edit:?}"
    );
    gate.open.notify_one();
    stepping.await.unwrap().unwrap();
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert!(
        matches!(shared.queue.job(id), Some(JobState::Pending { .. })),
        "the host's queued job was not put back: {:?}",
        shared.queue.job(id)
    );
}

/// A kit lease left by a process that died, on a run no worker queued,
/// is never taken by a host worker once it expires; the next kit call
/// takes the run. On a run the host queued, the expired lease goes to a
/// worker as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_kit_lease_is_adopted_only_on_a_run_the_host_queued() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let built = shared.graph(gate.clone(), shared.queue.clone()).await;
    let kit_only = built.start("in").await.unwrap();
    let queued = built.start("in").await.unwrap();
    shared.queue.enqueue(queued, START_MS).await.unwrap();
    let (_dead, prior) = shared
        .queue
        .claim(kit_only, LEASE_MS)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prior, None);
    let (_dead, prior) = shared.queue.claim(queued, LEASE_MS).await.unwrap().unwrap();
    assert!(matches!(prior, Some(JobState::Pending { .. })));
    shared.clock.advance(LEASE_MS);
    let adopted = shared.queue.claim_due(10, LEASE_MS).await.unwrap();
    assert_eq!(
        adopted.iter().map(|l| l.run_id).collect::<Vec<_>>(),
        [queued],
        "only the host's queued run is adopted"
    );
    let kit = built.clone();
    let stepping = tokio::spawn(async move { kit.resume(kit_only).await });
    assert_eq!(entered(&gate).await, kit_only);
    gate.open.notify_one();
    stepping.await.unwrap().unwrap();
    assert_eq!(shared.queue.job(kit_only), None);
}

/// Delegates to an in-memory store; while `hold` is set, a save waits
/// for `open` after notifying `entered`, so a test acts mid save.
#[derive(Default)]
struct SlowSaves {
    inner: Arc<InMemCheckpoints>,
    hold: AtomicBool,
    entered: Notify,
    open: Notify,
}

#[async_trait]
impl CheckpointStore for SlowSaves {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        if self.hold.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.open.notified().await;
        }
        self.inner.save(cp).await
    }
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.latest(run_id).await
    }
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.inner.history(run_id).await
    }
    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.at(run_id, step).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.inner.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.inner.branch_writes(run_id, step).await
    }
    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.inner.drop_branch_writes(run_id, below).await
    }
}

/// An edit whose caller drops it mid save still lands and ends its lease
/// at once: the edit runs on a detached task, so the run is free for the
/// next call rather than held until the lease runs out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_kit_edit_lands_and_ends_its_lease() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let store = Arc::new(SlowSaves {
        inner: shared.store.clone(),
        ..Default::default()
    });
    let built = shared
        .graph_on(gate.clone(), shared.queue.clone(), store.clone())
        .await;
    let id = built.start("in").await.unwrap();
    store.hold.store(true, Ordering::SeqCst);
    let kit = built.clone();
    let editing = tokio::spawn(async move { kit.update_state(id, "a", json!("v")).await });
    tokio::time::timeout(Duration::from_secs(5), store.entered.notified())
        .await
        .expect("the edit reached its save");
    editing.abort();
    assert!(editing.await.unwrap_err().is_cancelled());
    store.hold.store(false, Ordering::SeqCst);
    store.open.notify_one();
    let freed = tokio::time::timeout(Duration::from_secs(5), async {
        while shared.queue.job(id).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        freed.is_ok(),
        "the dropped edit kept its lease: {:?}",
        shared.queue.job(id)
    );
    assert_eq!(shared.store.latest(id).await.unwrap().unwrap().step, 1);
    built.update_state(id, "a", json!("w")).await.unwrap();
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        0,
        "an edit stepped the run"
    );
}

/// A run whose kit process died holding its lease is refused, naming the
/// run and about how long until the lease ends, and taken once it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_a_dead_kit_process_held_is_refused_until_its_lease_ends() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let built = shared.graph(gate.clone(), shared.queue.clone()).await;
    let id = built.start("in").await.unwrap();
    let (_dead, prior) = shared.queue.claim(id, LEASE_MS).await.unwrap().unwrap();
    assert_eq!(prior, None);
    shared.clock.advance(LEASE_MS / 2);
    let refused = built.update_state(id, "a", json!("v")).await;
    let Err(KitError::Config { message, .. }) = &refused else {
        panic!("{refused:?}");
    };
    for part in [
        id.to_string().as_str(),
        "ends in about 1 s",
        "wait and retry",
    ] {
        assert!(message.contains(part), "{part} missing from: {message}");
    }
    shared.clock.advance(LEASE_MS / 2);
    built.update_state(id, "a", json!("v")).await.unwrap();
    assert_eq!(shared.store.latest(id).await.unwrap().unwrap().step, 1);
    assert_eq!(shared.queue.job(id), None);
}

/// Opens each shard in memory with a queue that cannot renew leases.
struct NoRenewShards(Arc<FixedClock>);

#[async_trait]
impl ShardOpener for NoRenewShards {
    async fn open(&self, name: &str) -> Result<Shard, CoreError> {
        Ok(Shard::from_parts(
            name,
            Arc::new(InMemCheckpoints::with_history()),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(NoRenew(Arc::new(InMemQueue::new(self.0.clone())))),
        ))
    }
}

/// A host worker on a lazy sharded store whose shard queues cannot renew
/// fails the job once, naming the queue, instead of leaving it leased.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lazy_store_over_queues_that_cannot_renew_fails_the_job_once() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let names = vec!["s0".to_string(), "s1".to_string()];
    let store = Arc::new(
        Sharded::open_lazy(
            names,
            Arc::new(NoRenewShards(clock.clone())),
            2,
            Router::Hash,
        )
        .await
        .unwrap(),
    );
    let run = RunId::new();
    store.enqueue(run, clock.now_ms()).await.unwrap();
    let agent = SimpleIo::new(ToolRegistry::new());
    let io = SimpleGraphIo::new(Arc::new(agent), PersonaLoader::new(Vec::new()));
    let runner = Runner::new(store.clone(), store.clone(), Arc::new(io));
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("does not renew leases") && e.contains("NoRenew")),
        "{report:?}"
    );
    clock.advance(10 * LEASE_MS);
    let again = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(
        again.processed, 0,
        "a failed job was taken again: {again:?}"
    );
    assert!(
        again.errors.is_empty(),
        "the failure was reported again: {again:?}"
    );
    let (_, prior) = store.claim(run, LEASE_MS).await.unwrap().unwrap();
    assert!(matches!(prior, Some(JobState::Failed { .. })), "{prior:?}");
}

/// A kit graph leases its run for 30 s unless it sets `lease_ms`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kit_graph_leases_for_30_s_by_default() {
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let built = shared
        .spec(gate.clone(), shared.queue.clone(), shared.store.clone())
        .build()
        .await
        .unwrap();
    let kit = built.clone();
    let running = tokio::spawn(async move { kit.run_with("in").await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    let id = gate.run.lock().unwrap().expect("the step knows its run");
    assert_eq!(shared.queue.lease_left_ms(id).await.unwrap(), Some(30_000));
    gate.open.notify_one();
    running.await.unwrap().unwrap();
}

/// A kit graph whose lease is under the 1000 ms floor is refused at build,
/// naming the floor, also for 0 and -1, which no longer panic; at the
/// floor it builds.
#[tokio::test]
async fn a_kit_graph_lease_under_the_floor_is_refused_at_build() {
    assert_eq!(troupekit::MIN_LEASE_MS, 1_000);
    let shared = Shared::new();
    let gate = Arc::new(Gate::default());
    let spec = || shared.spec(gate.clone(), shared.queue.clone(), shared.store.clone());
    for low in [999, 0, -1] {
        let refused = spec().lease_ms(low).build().await;
        let Err(KitError::Config { message, .. }) = &refused else {
            panic!("{:?}", refused.err());
        };
        assert!(
            message.contains(&low.to_string()) && message.contains("1000"),
            "{message}"
        );
    }
    assert!(spec().lease_ms(1_000).build().await.is_ok());
}
