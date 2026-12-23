use crate::common;

use common::{LINEAR, Stack, planner_model, saving_tools, stack_on};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use troupekit_agent::Limits;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore, ForkLink};
use troupekit_graph::GraphStatus;
use troupekit_graph::testing::FnTool;
use troupekit_host::{HostError, JobQueue, JobState, Processed, Runner, TickOptions};
use troupekit_tools::{ToolOutput, ToolRegistry};

const FORK: &str = r#"
name = "fork"
start = "seed"
[state]
goal = "string"
a = "string"
b = "string"
[[nodes]]
id = "seed"
kind = "tool"
tool = "seed"
[[nodes]]
id = "left"
kind = "tool"
tool = "fast"
writes = "a"
[[nodes]]
id = "right"
kind = "tool"
tool = "slow"
writes = "b"
[[nodes]]
id = "join"
kind = "join"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "seed"
to = "left"
[[edges]]
from = "seed"
to = "right"
[[edges]]
from = "left"
to = "join"
[[edges]]
from = "right"
to = "join"
[[edges]]
from = "join"
to = "done"
"#;

const ONE: TickOptions = TickOptions {
    max_jobs: 1,
    budget_ms: 250_000,
};

/// How long a step that must finish may take before a test calls it hung.
/// A full run with the log at debug level makes a 0.2 s tick take over 5 s.
const WAIT: Duration = Duration::from_secs(60);

type Keys = Arc<Mutex<Vec<String>>>;

/// Registers `seed`, `fast` (answers `A` at once) and `slow` (answers `B`,
/// first waiting on the notify `gate` returns, if any). `fast` and `slow`
/// log each call's idempotency key. Returns the registry and both logs.
fn fork_tools(
    gate: impl Fn() -> Option<Arc<Notify>> + Send + Sync + 'static,
) -> (ToolRegistry, Keys, Keys) {
    let (fast, slow) = (Keys::default(), Keys::default());
    let gate = Arc::new(gate);
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("seed", |_, _| async {
            Ok(ToolOutput::text("go"))
        }))
        .unwrap();
    let log = fast.clone();
    tools
        .register(FnTool::new("fast", move |_, ctx| {
            let log = log.clone();
            async move {
                log.lock().unwrap().push(ctx.idempotency_key.unwrap());
                Ok(ToolOutput::text("A"))
            }
        }))
        .unwrap();
    let log = slow.clone();
    tools
        .register(FnTool::new("slow", move |_, ctx| {
            let (log, gate) = (log.clone(), gate.clone());
            async move {
                log.lock().unwrap().push(ctx.idempotency_key.unwrap());
                if let Some(wait) = gate() {
                    wait.notified().await;
                }
                Ok(ToolOutput::text("B"))
            }
        }))
        .unwrap();
    (tools, fast, slow)
}

/// Returns a gate that holds the first `slow` call on `notify` and lets
/// every later call through.
fn first_call_waits_on(
    notify: Arc<Notify>,
) -> impl Fn() -> Option<Arc<Notify>> + Send + Sync + 'static {
    let first = AtomicBool::new(true);
    move || first.swap(false, Ordering::SeqCst).then(|| notify.clone())
}

/// Returns the node branch writes of step `step` of `id`, leaving out
/// the engine's event seq reserve, which is kept as a write of node `#seq`.
/// Lowest branch index first, as the store lists them.
async fn node_writes(s: &Stack, id: RunId, step: u64) -> Vec<BranchWrite> {
    let writes = s.checkpoints.branch_writes(id, step).await.unwrap();
    writes.into_iter().filter(|w| w.node() != "#seq").collect()
}

/// Waits until the step in flight of `id` holds a branch write from node
/// `node`, failing after `WAIT`. Returns the node writes of that step.
async fn wait_for_write(s: &Stack, id: RunId, node: &str) -> Vec<BranchWrite> {
    tokio::time::timeout(WAIT, async {
        loop {
            let step = s.checkpoints.latest(id).await.unwrap().unwrap().step + 1;
            let writes = node_writes(s, id, step).await;
            if writes.iter().any(|w| w.node() == node) {
                return writes;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the finished branch is written while its sibling runs")
}

/// Waits until `keys` holds a call's key, failing after `WAIT`. A branch can
/// save its write before its sibling has made its call.
async fn wait_for_call(keys: &Keys) {
    tokio::time::timeout(WAIT, async {
        while keys.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the sibling branch makes its call");
}

/// Asserts that both branches of `FORK` reached the joined `state`.
fn assert_joined(state: &serde_json::Map<String, serde_json::Value>) {
    assert_eq!(state["a"], json!("A"));
    assert_eq!(state["b"], json!("B"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_writes_each_finished_branch() {
    let release = Arc::new(Notify::new());
    let (tools, fast, slow) = fork_tools(first_call_waits_on(release.clone()));
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let runner = Arc::new(s.runner());
    let worker = {
        let runner = runner.clone();
        tokio::spawn(async move { runner.tick(TickOptions::default()).await })
    };
    let writes = wait_for_write(&s, id, "left").await;
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].branch(), 0);
    wait_for_call(&slow).await;
    let held = s.checkpoints.latest(id).await.unwrap().unwrap().step;
    release.notify_one();
    let report = tokio::time::timeout(WAIT, worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_joined(done.state());
    assert!(
        s.checkpoints
            .branch_writes(id, held + 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        (fast.lock().unwrap().len(), slow.lock().unwrap().len()),
        (1, 1)
    );
}

#[tokio::test]
async fn process_after_crash_applies_pending_writes() {
    let (tools, fast, slow) = fork_tools(first_call_waits_on(Arc::new(Notify::new())));
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let crashed = s.runner().with_lease_ms(1_000);
    let hung = tokio::time::timeout(
        Duration::from_millis(200),
        crashed.tick(TickOptions::default()),
    )
    .await;
    assert!(hung.is_err(), "the fan-out step hangs in the slow tool");
    drop(crashed);
    let writes = wait_for_write(&s, id, "left").await;
    assert_eq!(writes.len(), 1, "{writes:?}");
    let fresh = s.runner();
    assert_eq!(
        fresh.tick(TickOptions::default()).await.unwrap().processed,
        0
    );
    s.clock.advance(1_000);
    let report = fresh.tick(TickOptions::default()).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_joined(done.state());
    assert_eq!(
        fast.lock().unwrap().len(),
        1,
        "the finished branch never runs again"
    );
    let slow = slow.lock().unwrap().clone();
    assert_eq!(slow.len(), 2);
    assert_eq!(slow[0], slow[1], "the re-run keeps its idempotency key");
}

#[tokio::test]
async fn budget_raise_after_crash_keeps_the_finished_branch() {
    let (tools, fast, slow) = fork_tools(first_call_waits_on(Arc::new(Notify::new())));
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let crashed = s.runner().with_lease_ms(1_000);
    let hung = tokio::time::timeout(
        Duration::from_millis(200),
        crashed.tick(TickOptions::default()),
    )
    .await;
    assert!(hung.is_err(), "the fan-out step hangs in the slow tool");
    drop(crashed);
    let writes = wait_for_write(&s, id, "left").await;
    assert_eq!(writes.len(), 1, "{writes:?}");
    let held = s.checkpoints.latest(id).await.unwrap().unwrap().step;
    let fresh = s.runner();
    s.clock.advance(1_000);
    fresh.raise_budget(id, Limits::default()).await.unwrap();
    assert_eq!(
        s.checkpoints.latest(id).await.unwrap().unwrap().step,
        held + 1
    );
    assert_eq!(
        node_writes(&s, id, held + 1).await,
        writes,
        "the bump keeps the carried write"
    );
    let report = fresh.tick(TickOptions::default()).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_joined(done.state());
    assert_eq!(
        fast.lock().unwrap().len(),
        1,
        "the finished branch never runs again"
    );
    assert_eq!(slow.lock().unwrap().len(), 2);
    for step in 0..=done.steps() + 1 {
        assert!(
            s.checkpoints
                .branch_writes(id, step)
                .await
                .unwrap()
                .is_empty(),
            "step {step}"
        );
    }
}

#[tokio::test]
async fn state_edit_after_crash_keeps_the_finished_branch() {
    let (tools, fast, slow) = fork_tools(first_call_waits_on(Arc::new(Notify::new())));
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let crashed = s.runner().with_lease_ms(1_000);
    let hung = tokio::time::timeout(
        Duration::from_millis(200),
        crashed.tick(TickOptions::default()),
    )
    .await;
    assert!(hung.is_err(), "the fan-out step hangs in the slow tool");
    drop(crashed);
    let writes = wait_for_write(&s, id, "left").await;
    assert_eq!(writes.len(), 1, "{writes:?}");
    let held = s.checkpoints.latest(id).await.unwrap().unwrap().step;
    let fresh = s.runner();
    let busy = fresh
        .update_state(id, "goal", json!("edited"), None)
        .await
        .unwrap_err();
    assert!(matches!(busy, HostError::Busy(r) if r == id), "{busy}");
    assert_eq!(
        s.checkpoints.latest(id).await.unwrap().unwrap().step,
        held,
        "a busy run is not touched"
    );
    assert_eq!(
        node_writes(&s, id, held + 1).await,
        writes,
        "the worker's kept write stays"
    );
    s.clock.advance(1_000);
    let refused = fresh
        .update_state(id, "a", json!("edited"), None)
        .await
        .unwrap_err();
    assert!(matches!(refused, HostError::Graph(_)), "{refused}");
    assert_eq!(
        s.checkpoints.latest(id).await.unwrap().unwrap().step,
        held,
        "a refused edit saves nothing"
    );
    assert!(
        matches!(s.queue.job(id), Some(JobState::Pending { .. })),
        "a refused edit leaves the job due"
    );
    fresh
        .update_state(id, "goal", json!("edited"), None)
        .await
        .unwrap();
    assert_eq!(
        s.checkpoints.latest(id).await.unwrap().unwrap().step,
        held + 1
    );
    assert_eq!(
        node_writes(&s, id, held + 1).await,
        writes,
        "the bump keeps the carried write"
    );
    let report = fresh.tick(TickOptions::default()).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_joined(done.state());
    assert_eq!(done.state()["goal"], json!("edited"));
    assert_eq!(
        fast.lock().unwrap().len(),
        1,
        "the finished branch never runs again"
    );
    assert_eq!(slow.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn drop_kept_reruns_the_finished_branch_and_finishes() {
    let (tools, fast, _slow) = fork_tools(first_call_waits_on(Arc::new(Notify::new())));
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let crashed = s.runner().with_lease_ms(1_000);
    let hung = tokio::time::timeout(
        Duration::from_millis(200),
        crashed.tick(TickOptions::default()),
    )
    .await;
    assert!(hung.is_err(), "the fan-out step hangs in the slow tool");
    drop(crashed);
    wait_for_write(&s, id, "left").await;
    let held = s.checkpoints.latest(id).await.unwrap().unwrap().step;
    let fresh = s.runner();
    assert!(
        matches!(fresh.drop_kept(id).await, Err(HostError::Busy(r)) if r == id),
        "the crashed worker's lease still holds the run"
    );
    assert_eq!(
        s.checkpoints.latest(id).await.unwrap().unwrap().step,
        held,
        "a busy run is not touched"
    );
    s.clock.advance(1_000);
    assert_eq!(fresh.drop_kept(id).await.unwrap(), vec!["left".to_string()]);
    assert_eq!(
        s.checkpoints.latest(id).await.unwrap().unwrap().step,
        held + 1
    );
    assert!(
        node_writes(&s, id, held + 1).await.is_empty(),
        "the dropped write is gone"
    );
    let report = fresh.tick(TickOptions::default()).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_joined(done.state());
    assert_eq!(
        fast.lock().unwrap().len(),
        2,
        "the dropped branch ran again"
    );
    assert!(
        fresh.drop_kept(id).await.unwrap().is_empty(),
        "a finished run drops nothing"
    );
    assert!(matches!(
        fresh.drop_kept(RunId::new()).await,
        Err(HostError::NoCheckpoint(_))
    ));
}

#[tokio::test]
async fn lost_lease_leaves_one_write_per_branch_and_loser_is_lost() {
    let release = Arc::new(Notify::new());
    let (tools, fast, slow) = fork_tools(first_call_waits_on(release.clone()));
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let stale = s.runner().with_lease_ms(1_000);
    let winner = s.runner().with_lease_ms(1_000);
    assert_eq!(stale.tick(ONE).await.unwrap().processed, 1);
    let lease = s.queue.claim_due(1, 1_000).await.unwrap().remove(0);
    let (lost, ()) = tokio::join!(stale.process(&lease), async {
        let writes = wait_for_write(&s, id, "left").await;
        assert_eq!(writes.len(), 1, "{writes:?}");
        s.clock.advance(1_000);
        let report = winner.tick(TickOptions::default()).await.unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(s.queue.job(id), Some(JobState::Done));
        release.notify_one();
    });
    assert_eq!(lost.unwrap(), Processed::Lost);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_joined(done.state());
    assert_eq!(
        fast.lock().unwrap().len(),
        1,
        "the winner applied the stale worker's write"
    );
    let slow = slow.lock().unwrap().clone();
    assert_eq!(slow.len(), 2);
    assert_eq!(
        slow[0], slow[1],
        "both attempts are the same call of the same step"
    );
    for step in 0..=done.steps() + 1 {
        assert!(
            s.checkpoints
                .branch_writes(id, step)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn fork_enqueues_a_new_run_from_any_step() {
    let (tools, keys) = saving_tools(false);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(LINEAR, "run 5k").await;
    let runner = s.runner();
    runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let before = s.checkpoints.history(id).await.unwrap();
    assert!(before.len() > 2, "{}", before.len());
    let child = runner.fork(id, 1).await.unwrap();
    assert_ne!(child, id);
    assert_eq!(s.checkpoints.latest(child).await.unwrap().unwrap().step, 0);
    assert_eq!(
        s.checkpoints.forks(id).await.unwrap(),
        vec![ForkLink::new(child, id, 1)]
    );
    assert!(matches!(s.queue.job(child), Some(JobState::Pending { .. })));
    runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(s.queue.job(child), Some(JobState::Done));
    let forked = s.saved(child).await;
    assert_eq!(forked.status(), &GraphStatus::Done);
    assert_eq!(forked.parent(), Some((id, 1)));
    assert_eq!(
        s.checkpoints.history(id).await.unwrap(),
        before,
        "the original never changes"
    );
    let keys = keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 2);
    assert_ne!(
        keys[0], keys[1],
        "the fork's tool call has its own idempotency key"
    );
    let missing = runner.fork(id, 99).await.unwrap_err();
    assert_eq!(missing, HostError::NoCheckpoint(id));
    let unknown = RunId::new();
    assert_eq!(
        runner.fork(unknown, 0).await.unwrap_err(),
        HostError::NoCheckpoint(unknown)
    );
}

/// Wraps an in-memory store and fails the `save_branch` of nodes `left`
/// and `right` with the given error, a full disk or a write above a size
/// cap. Every other call, the engine's own seq reserve included, goes to
/// the wrapped store. Used to prove how a failed branch write is queued.
struct FailingBranches(Arc<InMemCheckpoints>, CoreError);

#[async_trait::async_trait]
impl CheckpointStore for FailingBranches {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.0.save(cp).await
    }
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.0.latest(run_id).await
    }
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.0.history(run_id).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        if matches!(write.node(), "left" | "right") {
            return Err(self.1.clone());
        }
        self.0.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.0.branch_writes(run_id, step).await
    }
}

/// Wraps an in-memory store and refuses the engine's `#seq` reserve with a
/// conflict, as a store does when another host restored the same step
/// first. Every other call goes to the wrapped store.
struct SeqTaken(Arc<InMemCheckpoints>);

#[async_trait::async_trait]
impl CheckpointStore for SeqTaken {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.0.save(cp).await
    }
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.0.latest(run_id).await
    }
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.0.history(run_id).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        if write.node() == "#seq" {
            return Err(CoreError::Conflict {
                expected: step,
                actual: step,
            });
        }
        self.0.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.0.branch_writes(run_id, step).await
    }
}

#[tokio::test]
async fn a_seq_reserve_another_host_took_loses_the_lease_and_never_fails_the_job() {
    let (tools, fast, _slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let before = s.checkpoints.history(id).await.unwrap();
    let taken = Runner::new(
        s.queue.clone(),
        Arc::new(SeqTaken(s.checkpoints.clone())),
        s.io.clone(),
    );
    let report = taken.tick(TickOptions::default()).await.unwrap();
    assert_eq!((report.lost, report.errors.len()), (1, 0), "{report:?}");
    assert!(
        !matches!(s.queue.job(id), Some(JobState::Failed { .. })),
        "{:?}",
        s.queue.job(id)
    );
    assert!(
        fast.lock().unwrap().is_empty(),
        "no branch ran before the reserve was kept"
    );
    assert_eq!(
        s.checkpoints.history(id).await.unwrap(),
        before,
        "nothing was saved"
    );
}

#[tokio::test]
async fn branch_write_above_a_cap_fails_the_job_instead_of_looping() {
    let (tools, fast, _slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let too_large =
        CoreError::TooLarge("branch write is 9 bytes, above max_branch_write_bytes 1".into());
    let failing = Runner::new(
        s.queue.clone(),
        Arc::new(FailingBranches(s.checkpoints.clone(), too_large)),
        s.io.clone(),
    );
    let report = failing.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].contains("max_branch_write_bytes"),
        "{:?}",
        report.errors
    );
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { .. })),
        "{:?}",
        s.queue.job(id)
    );
    s.clock.advance(10_000);
    let report = failing.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.processed, 0, "a failed job is never claimed again");
    assert_eq!(fast.lock().unwrap().len(), 1, "the step's work ran once");
}

#[tokio::test]
async fn a_branch_write_that_keeps_failing_fails_the_job_after_five_paid_tries() {
    let (tools, fast, _slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let failing = Runner::new(
        s.queue.clone(),
        Arc::new(FailingBranches(
            s.checkpoints.clone(),
            CoreError::Store("disk full".into()),
        )),
        s.io.clone(),
    );
    for _ in 0..20 {
        failing.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(1_000);
    }
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { error }) if error.contains("disk full")),
        "{:?}",
        s.queue.job(id)
    );
    assert_eq!(
        fast.lock().unwrap().len(),
        5,
        "each paid try ran the branch once, then the job failed"
    );
}

#[tokio::test]
async fn the_paid_try_count_holds_across_runners() {
    let (tools, fast, _slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let store = Arc::new(FailingBranches(
        s.checkpoints.clone(),
        CoreError::Store("disk full".into()),
    ));
    for _ in 0..20 {
        let fresh = Runner::new(s.queue.clone(), store.clone(), s.io.clone());
        fresh.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(1_000);
    }
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { error }) if error.contains("disk full")),
        "a worker restart does not reset the count: {:?}",
        s.queue.job(id)
    );
    assert_eq!(
        fast.lock().unwrap().len(),
        5,
        "five paid tries in all, then the job failed"
    );
}

#[tokio::test]
async fn branch_write_error_reschedules_without_saving() {
    let (tools, fast, slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let id = s.start(FORK, "g").await;
    let failing = Runner::new(
        s.queue.clone(),
        Arc::new(FailingBranches(
            s.checkpoints.clone(),
            CoreError::Store("disk full".into()),
        )),
        s.io.clone(),
    );
    let report = failing.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].contains("disk full"),
        "{:?}",
        report.errors
    );
    assert_eq!(
        s.queue.job(id),
        Some(JobState::Pending { due_ms: 1_001_000 })
    );
    let saved = s.saved(id).await;
    assert_ne!(
        saved.state().get("a"),
        Some(&json!("A")),
        "no checkpoint holds the failed step"
    );
    assert_ne!(saved.state().get("b"), Some(&json!("B")));
    let ran = (fast.lock().unwrap().len(), slow.lock().unwrap().len());
    assert_eq!(
        ran.0, 1,
        "the fan-out step ran and its first branch write failed"
    );
    assert!(ran.1 <= 1, "{ran:?}");
    s.clock.advance(1_000);
    let report = s.runner().tick(TickOptions::default()).await.unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_joined(done.state());
    assert_eq!(
        fast.lock().unwrap().len(),
        ran.0 + 1,
        "a branch whose write failed runs again"
    );
}

const NEST: &str = "name = 'nest'\nstart = 'seed'\n[state]\ngoal = 'string'\na = 'string?'\n[[nodes]]\nid = 'seed'\nkind = 'tool'\ntool = 'seed'\n[[nodes]]\nid = 'f'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'a'\n[[nodes]]\nid = 'done'\nkind = 'end'\n[[edges]]\nfrom = 'seed'\nto = 'f'\n[[edges]]\nfrom = 'f'\nto = 'done'\n";

const KID: &str = "name = 'kid'\nstart = 'k1'\n[state]\nout = 'string?'\nother = 'string?'\n[[nodes]]\nid = 'k1'\nkind = 'tool'\ntool = 'fast'\nwrites = 'other'\n[[nodes]]\nid = 'k2'\nkind = 'tool'\ntool = 'fast'\nwrites = 'out'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k1'\nto = 'k2'\n[[edges]]\nfrom = 'k2'\nto = 'e'\n";

/// Serves the stack's graph io and, for the subflow `kid`, the flow text
/// it holds.
struct WithKid(Arc<troupekit_graph::SimpleGraphIo>, &'static str);

#[async_trait::async_trait]
impl troupekit_graph::GraphIo for WithKid {
    fn agent(&self) -> &dyn troupekit_agent::AgentIo {
        self.0.agent()
    }

    async fn persona(
        &self,
        name: &str,
    ) -> Result<troupekit_agent::Persona, troupekit_agent::AgentError> {
        self.0.persona(name).await
    }

    fn conditions(&self) -> &troupekit_graph::Conditions {
        self.0.conditions()
    }

    async fn flow(&self, name: &str) -> Result<troupekit_graph::Flow, troupekit_graph::GraphError> {
        assert_eq!(name, "kid");
        troupekit_graph::Flow::parse("test/kid.toml", self.1)
            .map_err(|e| troupekit_graph::GraphError::Setup(e.to_string()))
    }
}

/// Wraps an in-memory store and records the run and step of every kept
/// branch write, so a test can check each one is dropped later. Every
/// call goes to the wrapped store.
struct Recording(Arc<InMemCheckpoints>, Mutex<Vec<(RunId, u64)>>);

#[async_trait::async_trait]
impl CheckpointStore for Recording {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.0.save(cp).await
    }
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.0.latest(run_id).await
    }
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.0.history(run_id).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.1.lock().unwrap().push((run_id, step));
        self.0.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.0.branch_writes(run_id, step).await
    }
    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.0.drop_branch_writes(run_id, below).await
    }
}

#[tokio::test]
async fn finished_subflow_leaves_no_branch_writes() {
    let (tools, fast, _slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let store = Arc::new(Recording(s.checkpoints.clone(), Mutex::default()));
    let io = Arc::new(WithKid(s.io.clone(), KID));
    let runner = Runner::new(s.queue.clone(), store.clone(), io.clone());
    let flow = troupekit_graph::Flow::parse("test/nest.toml", NEST).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let run = troupekit_graph::GraphRun::start(flow, input, Limits::default(), io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    runner.enqueue(&run).await.unwrap();
    let report = tokio::time::timeout(WAIT, runner.tick(TickOptions::default()))
        .await
        .unwrap()
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    assert_eq!(s.saved(id).await.state()["a"], json!("A"));
    assert_eq!(fast.lock().unwrap().len(), 2, "both child steps ran once");
    let written = store.1.lock().unwrap().clone();
    assert!(
        written.iter().any(|(run, _)| *run != id),
        "the child kept its own writes: {written:?}"
    );
    for (run, step) in written {
        let left = s.checkpoints.branch_writes(run, step).await.unwrap();
        assert!(left.is_empty(), "run {run} step {step} keeps {left:?}");
    }
}

#[tokio::test]
async fn drop_kept_moves_a_queued_subflow_run_on_without_parent_results() {
    let (tools, fast, _slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let io = Arc::new(WithKid(s.io.clone(), KID));
    let runner = Runner::new(s.queue.clone(), s.checkpoints.clone(), io.clone());
    let flow = troupekit_graph::Flow::parse("test/nest.toml", NEST).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let run = troupekit_graph::GraphRun::start(flow, input, Limits::default(), io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    runner.enqueue(&run).await.unwrap();
    assert!(
        runner.drop_kept(id).await.unwrap().is_empty(),
        "the run kept no parent result"
    );
    let step = s.checkpoints.latest(id).await.unwrap().unwrap().step;
    assert_eq!(
        step, 1,
        "the run moves on, so the children it makes next get new ids"
    );
    let report = tokio::time::timeout(WAIT, runner.tick(TickOptions::default()))
        .await
        .unwrap()
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    assert_eq!(s.saved(id).await.state()["a"], json!("A"));
    assert_eq!(fast.lock().unwrap().len(), 2);
}

const GATE_NEST: &str = "name = 'gate'\nstart = 'h'\n[state]\ngoal = 'string'\nok = 'bool'\na = 'string?'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nwrites = 'ok'\n[[nodes]]\nid = 'f'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'a'\n[[nodes]]\nid = 'done'\nkind = 'end'\n[[edges]]\nfrom = 'h'\nto = 'f'\n[[edges]]\nfrom = 'f'\nto = 'done'\n";

const KID_CHANGED: &str = "name = 'kid'\nstart = 'k1'\n[state]\nout = 'string?'\nother = 'string?'\n[[nodes]]\nid = 'k1'\nkind = 'tool'\ntool = 'slow'\nwrites = 'other'\n[[nodes]]\nid = 'k2'\nkind = 'tool'\ntool = 'fast'\nwrites = 'out'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k1'\nto = 'k2'\n[[edges]]\nfrom = 'k2'\nto = 'e'\n";

/// Runs `GATE_NEST` over `io` to its approval, answers it, and crashes
/// after the next step, which makes the child and runs its first tool,
/// kept its writes but before its checkpoint was saved. Returns the run
/// id and the step that crashed.
async fn crash_in_a_new_child(s: &Stack, io: &WithKid) -> (RunId, u64) {
    let store: &dyn CheckpointStore = s.checkpoints.as_ref();
    let flow = troupekit_graph::Flow::parse("test/gate.toml", GATE_NEST).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let mut run = troupekit_graph::GraphRun::start(flow, input, Limits::default(), io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    let out = run.step_durable(io, store).await.unwrap();
    assert!(
        matches!(out, troupekit_graph::GraphOutcome::Waiting(_)),
        "{out:?}"
    );
    store.save(run.checkpoint()).await.unwrap();
    run.resume("h", json!(true)).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let out = run.step_durable(io, store).await.unwrap();
    assert_eq!(
        out,
        troupekit_graph::GraphOutcome::Continue,
        "the child is mid-flow"
    );
    (id, run.steps())
}

#[tokio::test]
async fn enqueue_after_the_child_flow_is_restored_resumes_the_failed_job() {
    let (tools, fast, slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let old = Arc::new(WithKid(s.io.clone(), KID));
    let changed = Arc::new(WithKid(s.io.clone(), KID_CHANGED));
    let (id, _) = crash_in_a_new_child(&s, &old).await;
    assert_eq!(
        fast.lock().unwrap().len(),
        1,
        "the child's first tool ran before the crash"
    );
    let failing = Runner::new(s.queue.clone(), s.checkpoints.clone(), changed);
    failing.enqueue(&s.saved(id).await).await.unwrap();
    let report = tokio::time::timeout(WAIT, failing.tick(TickOptions::default()))
        .await
        .unwrap()
        .unwrap();
    assert!(
        report.errors.iter().any(|e| e.contains("flow changed")),
        "{:?}",
        report.errors
    );
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { .. })),
        "{:?}",
        s.queue.job(id)
    );
    let again = tokio::time::timeout(WAIT, failing.tick(TickOptions::default()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        again.processed, 0,
        "a failed job is never retried on its own"
    );
    assert!(
        slow.lock().unwrap().is_empty(),
        "the changed flow never runs"
    );
    let runner = Runner::new(s.queue.clone(), s.checkpoints.clone(), old.clone());
    runner.enqueue(&s.saved(id).await).await.unwrap();
    let report = tokio::time::timeout(WAIT, runner.tick(TickOptions::default()))
        .await
        .unwrap()
        .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    assert_eq!(s.saved(id).await.state()["a"], json!("A"));
    assert_eq!(
        fast.lock().unwrap().len(),
        2,
        "only the child's unfinished tool runs after the restore"
    );
    assert!(slow.lock().unwrap().is_empty());
}

#[tokio::test]
async fn another_child_in_the_kept_attempt_fails_the_job_once() {
    let (tools, fast, _slow) = fork_tools(|| None);
    let s = stack_on(planner_model(), tools, InMemCheckpoints::with_history());
    let io = Arc::new(WithKid(s.io.clone(), KID));
    let (id, step) = crash_in_a_new_child(&s, &io).await;
    let store: &dyn CheckpointStore = s.checkpoints.as_ref();
    let slot = 1_u32 << 31;
    let made = store.branch_writes(id, step).await.unwrap();
    assert!(
        made.iter()
            .any(|w| w.node() == "#child" && w.branch() == slot),
        "the step kept its child: {made:?}"
    );
    store.drop_branch_writes(id, step + 1).await.unwrap();
    let other = BranchWrite::new(slot, "#child", json!({"node": "g", "nth": 0}));
    assert!(
        store.save_branch(id, step, other).await.unwrap(),
        "the kept attempt routed elsewhere"
    );
    let runner = Runner::new(s.queue.clone(), s.checkpoints.clone(), io.clone());
    runner.enqueue(&s.saved(id).await).await.unwrap();
    let report = tokio::time::timeout(WAIT, runner.tick(TickOptions::default()))
        .await
        .unwrap()
        .unwrap();
    let child = RunId::derived(id, "f:child:0").to_string();
    assert_eq!(report.lost, 0, "never a quiet lost-lease retry");
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].contains(&child) && report.errors[0].contains("`f`"),
        "{:?}",
        report.errors
    );
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { .. })),
        "{:?}",
        s.queue.job(id)
    );
    s.clock.advance(10_000);
    let again = tokio::time::timeout(WAIT, runner.tick(TickOptions::default()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.processed, 0, "a failed job is never claimed again");
    assert_eq!(fast.lock().unwrap().len(), 1, "no tool runs again");
}
