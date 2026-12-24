use crate::common;

use async_trait::async_trait;
use common::planner_model;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{CheckpointStore, LeaseKeeper, MIN_LEASE_MS, UsageLedger};
use troupekit_graph::testing::FnTool;
use troupekit_graph::{GraphRun, Workflow};
use troupekit_host::{InMemQueue, JobQueue, JobState, Lease, Runner, TickOptions, TickReport};
use troupekit_tools::{ToolOutput, ToolRegistry};

pub(crate) const LEASE_MS: i64 = MIN_LEASE_MS as i64;

pub(crate) const COST: u64 = 700;

const ONE_TOOL: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

/// Holds the step's only tool until `open` is notified, so a test acts
/// while the step runs. `entered` is notified when the tool starts and
/// `calls` counts its calls; each call costs `COST`.
#[derive(Default)]
pub(crate) struct Gate {
    pub(crate) entered: Notify,
    pub(crate) open: Notify,
    pub(crate) calls: AtomicUsize,
}

/// Builds a stack whose one-tool graph waits on `gate`, recording spend
/// under key `user-1`, starts a run and enqueues it. Output: the stack,
/// the ledger and the run id.
pub(crate) async fn gated(
    gate: Arc<Gate>,
) -> (common::Stack, Arc<troupekit_agent::InMemoryLedger>, RunId) {
    let ledger = Arc::new(troupekit_agent::InMemoryLedger::default());
    let (s, id) = gated_on(gate, ledger.clone()).await;
    (s, ledger, id)
}

/// Builds the stack `gated` builds over `ledger`. Output: the stack and
/// the run id.
async fn gated_on(gate: Arc<Gate>, ledger: Arc<dyn UsageLedger>) -> (common::Stack, RunId) {
    let mut tools = ToolRegistry::new();
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: COST,
        ..Default::default()
    };
    tools
        .register(FnTool::new("t", move |_, _| {
            let gate = gate.clone();
            async move {
                gate.calls.fetch_add(1, Ordering::SeqCst);
                gate.entered.notify_one();
                gate.open.notified().await;
                Ok(ToolOutput::text("ok").with_usage(spend))
            }
        }))
        .unwrap();
    let s = common::stack_with_ledger(planner_model(), tools, ledger);
    let wf = Workflow::parse("test/wf.toml", ONE_TOOL).unwrap();
    let limits = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Default::default()
    };
    let input = [("x".to_string(), json!("in"))].into_iter().collect();
    let run = GraphRun::new(wf, input, limits, s.io.as_ref())
        .await
        .unwrap();
    s.runner().enqueue(&run).await.unwrap();
    (s, run.run_id())
}

/// Runs one tick of `runner` on its own task. Output: the task.
fn tick(runner: Runner) -> tokio::task::JoinHandle<TickReport> {
    tokio::spawn(async move { runner.tick(TickOptions::default()).await.unwrap() })
}

/// Delegates to an in-memory queue; renew fails while `refuse` is set, does
/// not answer while `hang` is set and takes `slow_ms` to answer. `asked`
/// counts the renews.
struct Flaky {
    inner: Arc<InMemQueue>,
    refuse: AtomicBool,
    hang: AtomicBool,
    slow_ms: u64,
    asked: AtomicUsize,
}

impl Flaky {
    fn over(inner: Arc<InMemQueue>) -> Arc<Flaky> {
        Flaky::slow(inner, 0)
    }

    fn slow(inner: Arc<InMemQueue>, slow_ms: u64) -> Arc<Flaky> {
        Arc::new(Flaky {
            slow_ms,
            inner,
            refuse: AtomicBool::new(false),
            hang: AtomicBool::new(false),
            asked: AtomicUsize::new(0),
        })
    }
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
        self.asked.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(self.slow_ms)).await;
        while self.hang.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if self.refuse.load(Ordering::SeqCst) {
            return Err(CoreError::Store("renew refused".into()));
        }
        self.inner.renew(lease, lease_ms).await
    }
}

/// Delegates to an in-memory queue and keeps the default `renew`, as a
/// third-party queue written before leases were renewed does.
struct NoRenew(Arc<InMemQueue>);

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

/// A step that runs past its lease length keeps the job: while it runs
/// with the queue clock past the first lease, no worker or edit can take
/// the run, and once it ends its spend is in the saved run and in the
/// ledger once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_longer_than_its_lease_keeps_the_job_and_its_spend() {
    let gate = Arc::new(Gate::default());
    let (s, ledger, id) = gated(gate.clone()).await;
    let stepping = tick(s.runner().with_lease_ms(LEASE_MS));
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    for _ in 0..3 {
        s.clock.advance(LEASE_MS - 1);
        tokio::time::sleep(Duration::from_millis(u64::try_from(LEASE_MS).unwrap())).await;
    }
    assert!(
        s.queue.claim_due(10, LEASE_MS).await.unwrap().is_empty(),
        "a worker took a run whose step outlasted one lease"
    );
    assert!(
        s.queue.claim(id, LEASE_MS).await.unwrap().is_none(),
        "an edit took a run whose step outlasted one lease"
    );
    gate.open.notify_one();
    let report = stepping.await.unwrap();
    assert_eq!((report.processed, report.lost), (1, 0), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    let saved = s.saved(id).await;
    assert_eq!(
        saved.steps(),
        1,
        "the tool step enters the end node and ends the run"
    );
    assert_eq!(
        s.queue.job(id),
        Some(JobState::Done),
        "the run ended in its one step"
    );
    assert_eq!(
        saved.usage().cost_usd_micros,
        COST,
        "the run cap counts the step"
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

/// Renews that fail until the lease's time is over while the step runs end it as lost before its
/// result is saved: the run stays at its last step, and the spend the
/// step made is in the ledger once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_renew_mid_step_loses_the_step_unsaved_and_records_once() {
    let gate = Arc::new(Gate::default());
    let (s, ledger, id) = gated(gate.clone()).await;
    let flaky = Flaky::over(s.queue.clone());
    let runner =
        Runner::new(flaky.clone(), s.checkpoints.clone(), s.io.clone()).with_lease_ms(LEASE_MS);
    let stepping = tick(runner);
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    flaky.refuse.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(u64::try_from(LEASE_MS).unwrap())).await;
    gate.open.notify_one();
    let report = stepping.await.unwrap();
    assert_eq!((report.processed, report.lost), (1, 1), "{report:?}");
    assert_eq!(s.saved(id).await.steps(), 0, "the lost step was saved");
    let latest = s.checkpoints.latest(id).await.unwrap().unwrap();
    assert_eq!(latest.step, 0);
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

const OUTAGE_LEASE_MS: i64 = 3_000;

/// A store that refuses renews for half a lease, or answers them only when
/// that is over, keeps the lease: the step is saved, its one call is paid once and no second
/// worker takes the job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outage_shorter_than_the_lease_keeps_it_and_pays_once() {
    for hang in [false, true] {
        let gate = Arc::new(Gate::default());
        let (s, ledger, id) = gated(gate.clone()).await;
        let flaky = Flaky::over(s.queue.clone());
        let runner = Runner::new(flaky.clone(), s.checkpoints.clone(), s.io.clone())
            .with_lease_ms(OUTAGE_LEASE_MS);
        let stepping = tick(runner);
        tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("the step started");
        let down = if hang { &flaky.hang } else { &flaky.refuse };
        down.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        down.store(false, Ordering::SeqCst);
        gate.open.notify_one();
        let report = stepping.await.unwrap();
        assert_eq!((report.processed, report.lost), (1, 0), "{hang} {report:?}");
        s.clock.advance(OUTAGE_LEASE_MS + 1);
        let other = s.runner().tick(TickOptions::default()).await.unwrap();
        assert_eq!(other.processed, 0, "{hang} a second worker took the job");
        assert_eq!(gate.calls.load(Ordering::SeqCst), 1, "{hang}");
        assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
        assert_eq!(s.queue.job(id), Some(JobState::Done), "{hang}");
    }
}

/// Ticks a runner over `flaky` until the job is done, at most 5 claims,
/// running `during` while each step is held. Output: the paid tool calls and
/// the job's state.
async fn paid_until_done<F: Future<Output = ()> + Send + 'static>(
    lease_ms: i64,
    slow_ms: u64,
    during: impl Fn() -> F + Send + 'static,
) -> (usize, Option<JobState>) {
    let gate = Arc::new(Gate::default());
    let (s, _ledger, id) = gated(gate.clone()).await;
    let flaky = Flaky::slow(s.queue.clone(), slow_ms);
    let runner = Runner::new(flaky, s.checkpoints.clone(), s.io.clone()).with_lease_ms(lease_ms);
    let held = gate.clone();
    let opener = tokio::spawn(async move {
        loop {
            held.entered.notified().await;
            during().await;
            held.open.notify_one();
        }
    });
    for _ in 0..5 {
        runner.tick(TickOptions::default()).await.unwrap();
        if s.queue.job(id) == Some(JobState::Done) {
            break;
        }
        s.clock.advance(lease_ms + 1);
    }
    opener.abort();
    (gate.calls.load(Ordering::SeqCst), s.queue.job(id))
}

/// A step that blocks a current-thread runtime past nine tenths of the
/// lease, so no renew runs meanwhile, is paid once.
#[tokio::test]
async fn a_step_that_blocks_the_runtime_past_the_local_end_is_paid_once() {
    let block = || async { std::thread::sleep(Duration::from_millis(1_100)) };
    let paid = paid_until_done(LEASE_MS, 0, block).await;
    assert_eq!(paid, (1, Some(JobState::Done)));
}

/// A store whose renew takes 30% of the lease keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_renew_that_takes_three_tenths_of_the_lease_keeps_it() {
    let step = || tokio::time::sleep(Duration::from_millis(3_600));
    let paid = paid_until_done(OUTAGE_LEASE_MS, 900, step).await;
    assert_eq!(paid, (1, Some(JobState::Done)));
}

/// Starts a keeper on a fresh claimed job over `flaky`. Output: the keeper.
async fn kept(s: &common::Stack, flaky: Arc<Flaky>) -> LeaseKeeper {
    let lease = s.queue.claim_due(1, OUTAGE_LEASE_MS).await.unwrap();
    let lease = lease.into_iter().next().expect("one due job");
    LeaseKeeper::start(flaky, lease, OUTAGE_LEASE_MS)
        .await
        .unwrap()
}

/// An outage that does not end gives the lease up after most of it, and
/// before its end, whether the store refuses renews or never answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outage_longer_than_the_lease_gives_it_up_before_its_end() {
    for hang in [false, true] {
        let (s, _ledger, _id) = gated(Arc::new(Gate::default())).await;
        let flaky = Flaky::over(s.queue.clone());
        let started = Instant::now();
        let keeper = kept(&s, flaky.clone()).await;
        let down = if hang { &flaky.hang } else { &flaky.refuse };
        down.store(true, Ordering::SeqCst);
        let checked = tokio::time::timeout(Duration::from_secs(10), keeper.check()).await;
        let held = started.elapsed();
        let checked = checked.expect("check outlived the lease");
        assert!(matches!(checked, Err(CoreError::Conflict { .. })), "{hang}");
        assert!(held >= Duration::from_millis(2_000), "{hang} {held:?}");
        assert!(held < Duration::from_millis(3_000), "{hang} {held:?}");
    }
}

/// A store that answers that another holder has the job ends the keeper on
/// that one renew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_the_store_calls_lost_is_given_up_at_once() {
    let (s, _ledger, id) = gated(Arc::new(Gate::default())).await;
    let flaky = Flaky::over(s.queue.clone());
    let keeper = kept(&s, flaky.clone()).await;
    s.clock.advance(OUTAGE_LEASE_MS + 1);
    let other = s.queue.claim(id, OUTAGE_LEASE_MS).await.unwrap();
    assert!(other.is_some(), "the second holder");
    let before = flaky.asked.load(Ordering::SeqCst);
    let checked = keeper.check().await;
    assert!(matches!(checked, Err(CoreError::Conflict { .. })));
    assert_eq!(flaky.asked.load(Ordering::SeqCst), before + 1);
}

/// A queue that cannot renew leases is refused before the step: the job
/// is not stepped, it ends failed with an error naming the queue type,
/// and the error is reported once, since no later tick takes the job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_that_cannot_renew_fails_its_job_before_the_step() {
    let gate = Arc::new(Gate::default());
    let (s, ledger, id) = gated(gate.clone()).await;
    let runner = Runner::new(
        Arc::new(NoRenew(s.queue.clone())),
        s.checkpoints.clone(),
        s.io.clone(),
    );
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.processed, 1, "{report:?}");
    let named = |e: &str| e.contains("does not renew leases") && e.contains("NoRenew");
    assert!(report.errors.iter().any(|e| named(e)), "{report:?}");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0, "a step ran");
    assert_eq!(s.saved(id).await.steps(), 0);
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { ref error }) if named(error)),
        "the refused job did not fail naming the queue: {:?}",
        s.queue.job(id)
    );
    s.clock.advance(300_000);
    let again = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(
        again.processed, 0,
        "a failed job was taken again: {again:?}"
    );
    assert!(again.errors.is_empty(), "{again:?}");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0, "a step ran");
}

/// An in-memory ledger that refuses its next `refusals` records.
#[derive(Default)]
struct Shaky {
    inner: troupekit_agent::InMemoryLedger,
    refusals: AtomicUsize,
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

    async fn record(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
    ) -> Result<(), CoreError> {
        self.refuse()?;
        self.inner.record(key, usage).await
    }

    async fn record_once(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
        op: &str,
    ) -> Result<(), CoreError> {
        self.refuse()?;
        self.inner.record_once(key, usage, op).await
    }
}

/// Steps a job that loses its lease after the ledger refused the step's
/// spend `refusals` times. Output: the tick report and the ledger.
async fn lost_while_refused(refusals: usize) -> (TickReport, Arc<Shaky>) {
    let gate = Arc::new(Gate::default());
    let ledger = Arc::new(Shaky::default());
    let (s, _id) = gated_on(gate.clone(), ledger.clone()).await;
    let flaky = Flaky::over(s.queue.clone());
    let runner =
        Runner::new(flaky.clone(), s.checkpoints.clone(), s.io.clone()).with_lease_ms(LEASE_MS);
    let stepping = tick(runner);
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    ledger.refusals.store(refusals, Ordering::SeqCst);
    flaky.refuse.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(u64::try_from(LEASE_MS).unwrap())).await;
    gate.open.notify_one();
    (stepping.await.unwrap(), ledger)
}

/// A step that loses its lease after the ledger refused its spend settles
/// that spend once the ledger takes it again, and the job is counted lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_step_records_what_it_owed_once_the_ledger_recovers() {
    let (report, ledger) = lost_while_refused(1).await;
    assert_eq!((report.processed, report.lost), (1, 1), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
}

/// A step that loses its lease while the ledger still refuses its spend
/// reports that spend, key, cost and op, in the tick's errors once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_step_names_what_the_ledger_still_refuses() {
    let (report, ledger) = lost_while_refused(usize::MAX).await;
    assert_eq!(report.errors.len(), 1, "{report:?}");
    for part in [
        "user-1",
        "700 micro-USD",
        "did not record",
        "database is locked",
    ] {
        assert!(
            report.errors[0].contains(part),
            "{part} missing: {report:?}"
        );
    }
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
}

/// A runner whose lease is under the 1000 ms floor is refused, naming the
/// floor, by tick, by a held edit and by process, before any of them
/// claims; the job stays pending and no step runs. At the floor it steps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_under_the_floor_is_refused_before_any_claim() {
    let gate = Arc::new(Gate::default());
    let (s, _ledger, id) = gated(gate.clone()).await;
    let low =
        || Runner::new(s.queue.clone(), s.checkpoints.clone(), s.io.clone()).with_lease_ms(999);
    let names = |e: &troupekit_host::HostError| {
        let text = e.to_string();
        text.contains("999") && text.contains("1000")
    };
    let ticked = low().tick(TickOptions::default()).await;
    assert!(matches!(&ticked, Err(e) if names(e)), "{ticked:?}");
    let raised = low()
        .raise_budget(id, troupekit_agent::Limits::default())
        .await;
    assert!(matches!(&raised, Err(e) if names(e)), "{raised:?}");
    assert!(
        matches!(s.queue.job(id), Some(JobState::Pending { .. })),
        "a refused runner claimed the job: {:?}",
        s.queue.job(id)
    );
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().pop().unwrap();
    let processed = low().process(&lease).await;
    assert!(matches!(&processed, Err(e) if names(e)), "{processed:?}");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0, "a step ran");
    s.clock.advance(60_000);
    let at_floor =
        Runner::new(s.queue.clone(), s.checkpoints.clone(), s.io.clone()).with_lease_ms(1_000);
    let running = tick(at_floor);
    gate.entered.notified().await;
    gate.open.notify_one();
    assert_eq!(running.await.unwrap().processed, 1);
}
