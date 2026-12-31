use crate::common;

use common::{APPROVAL, LINEAR, planner_model, saving_tools, stack};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use troupekit_agent::EventSink;
use troupekit_core::error::CoreError;
use troupekit_core::event::{Event, EventBody, PauseReason};
use troupekit_core::ids::RunId;
use troupekit_graph::{GraphError, GraphOutcome, GraphStatus};
use troupekit_host::{
    EventLog, HostError, JobQueue, JobState, Lease, Processed, Runner, TickOptions, WorkOptions,
};

#[tokio::test]
async fn tick_runs_a_workflow_to_done() {
    let (tools, keys) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let id = s.start(LINEAR, "run 5k").await;
    assert_eq!(s.saved(id).await.steps(), 0);
    let report = s.runner().tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.processed, 3);
    assert_eq!((report.lost, report.errors.len()), (0, 0));
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let run = s.saved(id).await;
    assert_eq!(run.status(), &GraphStatus::Done);
    assert_eq!(run.steps(), 3);
    assert_eq!(run.state()["note"], json!("saved"));
    assert_eq!(keys.lock().unwrap().clone(), vec![format!("{id}:3:0")]);
    assert_eq!(
        s.runner()
            .tick(TickOptions::default())
            .await
            .unwrap()
            .processed,
        0
    );
}

#[tokio::test]
async fn tick_respects_max_jobs_and_budget() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let ids = [
        s.start(LINEAR, "a").await,
        s.start(LINEAR, "b").await,
        s.start(LINEAR, "c").await,
    ];
    let runner = s.runner();
    let none = TickOptions {
        budget_ms: 0,
        ..TickOptions::default()
    };
    assert_eq!(runner.tick(none).await.unwrap().processed, 0);
    let two = TickOptions {
        max_jobs: 2,
        ..TickOptions::default()
    };
    assert_eq!(runner.tick(two).await.unwrap().processed, 2);
    let stepped = {
        let mut n = 0;
        for id in ids {
            n += s.saved(id).await.steps();
        }
        n
    };
    assert_eq!(stepped, 2);
    let all = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(all.processed, 7);
    for id in ids {
        assert_eq!(s.queue.job(id), Some(JobState::Done));
    }
}

#[tokio::test]
async fn human_pause_completes_job_and_resume_requeues() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let id = s.start(APPROVAL, "g").await;
    let runner = s.runner();
    assert_eq!(
        runner.tick(TickOptions::default()).await.unwrap().processed,
        2
    );
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let run = s.saved(id).await;
    assert_eq!(
        run.status(),
        &GraphStatus::WaitingHuman {
            reason: PauseReason::Approval {
                node: "approve".into()
            }
        }
    );
    assert_eq!(run.pending_human()[0].node, "approve");
    assert_eq!(
        runner.tick(TickOptions::default()).await.unwrap().processed,
        0
    );
    let wrong = runner.resume(id, "approve", json!("yes")).await;
    assert!(matches!(
        wrong,
        Err(HostError::Graph(GraphError::Resume(_)))
    ));
    runner.resume(id, "approve", json!(true)).await.unwrap();
    assert!(matches!(s.queue.job(id), Some(JobState::Pending { .. })));
    let again = runner.resume(id, "approve", json!(true)).await;
    assert!(matches!(
        again,
        Err(HostError::Graph(GraphError::Resume(_)))
    ));
    assert_eq!(
        runner.tick(TickOptions::default()).await.unwrap().processed,
        1
    );
    assert_eq!(s.saved(id).await.status(), &GraphStatus::Done);
    assert_eq!(s.queue.job(id), Some(JobState::Done));
    let missing = runner.resume(RunId::new(), "approve", json!(true)).await;
    assert!(matches!(missing, Err(HostError::NoCheckpoint(_))));
}

#[tokio::test]
async fn retry_reschedules_with_not_before() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let id = s.start(LINEAR, "blocked").await;
    let runner = s.runner();
    assert_eq!(
        runner.tick(TickOptions::default()).await.unwrap().processed,
        1
    );
    assert_eq!(
        s.queue.job(id),
        Some(JobState::Pending { due_ms: 1_001_000 })
    );
    assert_eq!(
        runner.tick(TickOptions::default()).await.unwrap().processed,
        0
    );
    s.clock.advance(1_000);
    assert_eq!(
        runner.tick(TickOptions::default()).await.unwrap().processed,
        1
    );
    assert_eq!(
        s.queue.job(id),
        Some(JobState::Pending { due_ms: 1_003_000 })
    );
    assert_eq!(s.saved(id).await.steps(), 2);
}

#[tokio::test]
async fn failed_run_fails_the_job() {
    let (tools, _) = saving_tools(true);
    let s = stack(planner_model(), tools);
    let id = s.start(LINEAR, "g").await;
    let report = s.runner().tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.processed, 3);
    let Some(JobState::Failed { error }) = s.queue.job(id) else {
        panic!("the job fails");
    };
    assert!(error.contains("boom"), "{error}");
    assert!(matches!(
        s.saved(id).await.status(),
        GraphStatus::Failed { .. }
    ));
    let out = s.saved(id).await.step(s.io.as_ref()).await;
    assert!(matches!(out, GraphOutcome::Failed(_)));
}

#[tokio::test]
async fn events_dedupe_on_run_and_seq() {
    let log = EventLog::default();
    let (a, b) = (RunId::new(), RunId::new());
    let event = |run_id, seq, text: &str| Event {
        run_id,
        seq,
        at_ms: 0,
        body: EventBody::TextDelta { text: text.into() },
    };
    log.emit(event(a, 1, "one"));
    log.emit(event(a, 0, "zero"));
    log.emit(event(b, 0, "other"));
    log.emit(event(a, 1, "one again"));
    let got = log.events(a);
    assert_eq!(got.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![0, 1]);
    assert_eq!(got[1], event(a, 1, "one again"));
    assert_eq!(log.events(b).len(), 1);
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let id = s.start(LINEAR, "g").await;
    s.runner().tick(TickOptions::default()).await.unwrap();
    let events = s.events.events(id);
    assert_eq!(
        events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        (0..events.len() as u64).collect::<Vec<_>>()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_mode_stops_on_shutdown() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let id = s.start(LINEAR, "g").await;
    let runner = Arc::new(s.runner());
    let (tx, rx) = watch::channel(false);
    let worker = {
        let runner = runner.clone();
        let opts = WorkOptions {
            idle_ms: 10,
            ..WorkOptions::default()
        };
        tokio::spawn(async move { runner.work(opts, rx).await })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.queue.job(id) != Some(JobState::Done) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the worker finishes the run");
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("the worker stops on shutdown")
        .unwrap();
    assert_eq!(s.saved(id).await.status(), &GraphStatus::Done);
}

#[tokio::test]
async fn runner_process_emits_job_span() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let id = s.start(LINEAR, "run 5k").await;
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .sink(sink.clone())
        .build()
        .unwrap();
    let report = tracer
        .in_scope(s.runner().tick(TickOptions::default()))
        .await
        .unwrap();
    drop(tracer);
    assert_eq!(report.processed, 3);
    let records: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let starts = |name: &str| -> Vec<&serde_json::Value> {
        records
            .iter()
            .filter(|r| r["t"] == "start" && r["name"] == name)
            .collect()
    };
    let jobs = starts("graph.job");
    assert_eq!(jobs.len(), 3);
    assert!(
        jobs.iter()
            .all(|r| r["cat"] == "graphs" && r["fields"]["run"] == id.to_string().as_str())
    );
    let job_ids: Vec<&serde_json::Value> = jobs.iter().map(|r| &r["span"]).collect();
    let steps = starts("graph.step");
    assert_eq!(steps.len(), 3);
    assert!(steps.iter().all(|r| job_ids.contains(&&r["parent"])));
    let ends: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["t"] == "end" && job_ids.contains(&&r["span"]))
        .collect();
    assert!(ends.iter().all(|r| r["fields"]["outcome"] == "stepped"));
}

#[tokio::test]
async fn failed_job_span_records_the_error_kind_with_content_off() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    s.queue.enqueue(RunId::new(), 0).await.unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .sink(sink.clone())
        .build()
        .unwrap();
    let report = tracer
        .in_scope(s.runner().tick(TickOptions::default()))
        .await
        .unwrap();
    drop(tracer);
    assert_eq!(report.errors.len(), 1);
    let lines = sink.lines();
    let end = lines
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|r| r["t"] == "end" && r["ok"] == false)
        .expect("failed job end record");
    assert_eq!(end["fields"]["error_kind"], "no_checkpoint", "{end}");
}

#[tokio::test]
async fn trace_sink_takes_toml_traced_runs() {
    use troupekit_trace::{MemorySink, Trace, TraceSet, TraceSpec};
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
    let input = [("goal".to_string(), json!("run 5k"))]
        .into_iter()
        .collect();
    let mut run = troupekit_graph::GraphRun::new(
        wf,
        input,
        troupekit_agent::Limits::default(),
        s.io.as_ref(),
    )
    .await
    .unwrap();
    run.set_trace(TraceSpec::new(TraceSet::none().with(Trace::Graphs)));
    s.runner().enqueue(&run).await.unwrap();
    let sink = Arc::new(MemorySink::default());
    let runner = s.runner().with_trace_sink(sink.clone());
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.processed, 3);
    let lines = sink.lines();
    let count = |name: &str| {
        lines
            .iter()
            .filter(|l| {
                l.contains("\"t\":\"start\"") && l.contains(&format!("\"name\":\"{name}\""))
            })
            .count()
    };
    assert_eq!(count("graph.step"), 3, "{lines:?}");
    assert_eq!(count("model.call"), 0, "only the spec's categories");
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("\"t\":\"header\""))
            .count(),
        3
    );
}

#[tokio::test]
async fn trace_sink_keeps_content_only_when_the_host_allows_it() {
    use troupekit_trace::{MemorySink, TraceSet, TraceSpec};
    for (host, kept) in [(false, false), (true, true)] {
        let (tools, _) = saving_tools(false);
        let s = stack(planner_model(), tools);
        let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
        let input = [("goal".to_string(), json!("run 5k"))]
            .into_iter()
            .collect();
        let mut run = troupekit_graph::GraphRun::new(
            wf,
            input,
            troupekit_agent::Limits::default(),
            s.io.as_ref(),
        )
        .await
        .unwrap();
        run.set_trace(TraceSpec::new(TraceSet::all()).with_content(true));
        s.runner().enqueue(&run).await.unwrap();
        let sink = Arc::new(MemorySink::default());
        let runner = s
            .runner()
            .with_trace_sink(sink.clone())
            .with_trace_content(host);
        runner.tick(TickOptions::default()).await.unwrap();
        let headers: Vec<String> = sink
            .lines()
            .into_iter()
            .filter(|l| l.contains("\"t\":\"header\""))
            .collect();
        assert!(!headers.is_empty());
        let expected = format!("\"content\":{kept}");
        assert!(headers.iter().all(|h| h.contains(&expected)), "{headers:?}");
    }
}

/// A ledger that refuses every record while `down` is set, as a SQLite
/// ledger does when another process holds the lock past its timeout.
#[derive(Default)]
struct Downable {
    inner: troupekit_agent::InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl troupekit_core::store::UsageLedger for Downable {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(troupekit_core::error::CoreError::Store(
                "database is locked".into(),
            ));
        }
        self.inner.record(key, usage).await
    }
}

/// A hosted graph whose agent's cost the ledger refuses past
/// `max_retries` fails, but its job stays queued while the cost is owed;
/// once the ledger is back, the next pickup records the cost and only then
/// fails the job.
#[tokio::test]
async fn a_failed_graph_that_owes_is_charged_before_its_job_fails() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let (tools, _) = saving_tools(false);
    let s = common::stack_with_ledger(planner_model(), tools, ledger.clone());
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let limits = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Default::default()
    };
    let run = troupekit_graph::GraphRun::new(wf, input, limits, s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    let runner = s.runner();
    runner.enqueue(&run).await.unwrap();
    for _ in 0..40 {
        if matches!(s.saved(id).await.status(), GraphStatus::Failed { .. }) {
            break;
        }
        runner.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(600_000);
    }
    let failed = s.saved(id).await;
    assert!(
        matches!(failed.status(), GraphStatus::Failed { .. }),
        "{:?}",
        failed.status()
    );
    assert!(failed.owes(), "the refused cost is still owed");
    assert!(
        matches!(s.queue.job(id), Some(JobState::Pending { .. })),
        "a graph that owes keeps its job: {:?}",
        s.queue.job(id)
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    s.clock.advance(600_000);
    runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        20,
        "10 in at 1 and 5 out at 2"
    );
    assert!(!s.saved(id).await.owes());
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { .. })),
        "{:?}",
        s.queue.job(id)
    );
}

/// A hosted graph that ends `Done` while its tool's spend is owed, on a
/// ledger still down, keeps its job queued on the owed backoff; once the
/// ledger is back, the next pickup records the spend once and only then
/// completes the job.
#[tokio::test]
async fn a_done_graph_that_owes_keeps_its_job_until_it_records() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut tools = troupekit_tools::ToolRegistry::new();
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    tools
        .register(troupekit_graph::testing::FnTool::new("t", move |_, _| async move {
            Ok(troupekit_tools::ToolOutput::text("ok").with_usage(spend))
        }))
        .unwrap();
    let s = common::stack_with_ledger(planner_model(), tools, ledger.clone());
    let text = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", text).unwrap();
    let limits = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Default::default()
    };
    let run = troupekit_graph::GraphRun::new(wf, Default::default(), limits, s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    let runner = s.runner();
    runner.enqueue(&run).await.unwrap();
    for _ in 0..10 {
        if s.saved(id).await.status() == &GraphStatus::Done {
            break;
        }
        runner.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(600_000);
    }
    let done = s.saved(id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert!(done.owes(), "the refused spend is still owed");
    assert!(
        matches!(s.queue.job(id), Some(JobState::Pending { .. })),
        "a done graph that owes keeps its job: {:?}",
        s.queue.job(id)
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    s.clock.advance(600_000);
    runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    assert!(!s.saved(id).await.owes());
    assert!(
        matches!(s.queue.job(id), Some(JobState::Done)),
        "{:?}",
        s.queue.job(id)
    );
}

/// A checkpoint store whose every save fails with a backend error, as a
/// locked or full disk does; reads and branch writes go to `inner`.
struct FailingSaves(Arc<troupekit_core::inmem::InMemCheckpoints>);

#[async_trait::async_trait]
impl troupekit_core::store::CheckpointStore for FailingSaves {
    async fn save(
        &self,
        _cp: troupekit_core::store::Checkpoint,
    ) -> Result<(), troupekit_core::error::CoreError> {
        Err(troupekit_core::error::CoreError::Store("disk full".into()))
    }
    async fn latest(
        &self,
        run_id: RunId,
    ) -> Result<Option<troupekit_core::store::Checkpoint>, troupekit_core::error::CoreError> {
        self.0.latest(run_id).await
    }
    async fn history(
        &self,
        run_id: RunId,
    ) -> Result<Vec<troupekit_core::store::Checkpoint>, troupekit_core::error::CoreError> {
        self.0.history(run_id).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: troupekit_core::store::BranchWrite,
    ) -> Result<bool, troupekit_core::error::CoreError> {
        self.0.save_branch(run_id, step, write).await
    }
    async fn branch_writes(
        &self,
        run_id: RunId,
        step: u64,
    ) -> Result<Vec<troupekit_core::store::BranchWrite>, troupekit_core::error::CoreError> {
        self.0.branch_writes(run_id, step).await
    }
}

fn owing_limits() -> troupekit_agent::Limits {
    troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Default::default()
    }
}

/// A run whose checkpoint owes a cost the ledger keeps refusing keeps its
/// job past `PAID_STORE_FAILURES_MAX` failed saves, each worker starting
/// fresh: a failed job would never record the cost.
#[tokio::test]
async fn an_owing_graph_whose_saves_fail_keeps_its_job() {
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let (tools, _) = saving_tools(false);
    let s = common::stack_with_ledger(planner_model(), tools, ledger.clone());
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let run = troupekit_graph::GraphRun::new(wf, input, owing_limits(), s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    let runner = s.runner();
    runner.enqueue(&run).await.unwrap();
    for _ in 0..10 {
        if s.saved(id).await.owes() {
            break;
        }
        runner.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(600_000);
    }
    let owing = s.saved(id).await;
    assert!(owing.owes(), "the refused cost is owed");
    assert!(
        !matches!(
            owing.status(),
            GraphStatus::Failed { .. } | GraphStatus::Done
        ),
        "the run is still in progress: {:?}",
        owing.status()
    );
    let store = Arc::new(FailingSaves(s.checkpoints.clone()));
    for _ in 0..12 {
        let fresh = troupekit_host::Runner::new(s.queue.clone(), store.clone(), s.io.clone());
        fresh.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(600_000);
    }
    assert!(
        matches!(s.queue.job(id), Some(JobState::Pending { .. })),
        "the owed cost keeps its job: {:?}",
        s.queue.job(id)
    );
    assert!(s.saved(id).await.owes());
}

const ONE_TOOL: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

/// Starts a one-tool graph whose tool spends 700 micro-dollars under
/// `user-1` on a ledger that refuses every record, and enqueues it.
/// Output: the stack and the run id.
async fn owing_done_graph() -> (common::Stack, RunId) {
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut tools = troupekit_tools::ToolRegistry::new();
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    tools
        .register(troupekit_graph::testing::FnTool::new("t", move |_, _| async move {
            Ok(troupekit_tools::ToolOutput::text("ok").with_usage(spend))
        }))
        .unwrap();
    let s = common::stack_with_ledger(planner_model(), tools, ledger);
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", ONE_TOOL).unwrap();
    let run = troupekit_graph::GraphRun::new(wf, Default::default(), owing_limits(), s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    s.runner().enqueue(&run).await.unwrap();
    (s, id)
}

/// Ticks `id` with a runner from `runner` until its job leaves Pending,
/// advancing the clock past every owed backoff, at most 400 times.
/// Output: the job's error once it failed; panics otherwise.
async fn tick_until_failed(
    s: &common::Stack,
    id: RunId,
    runner: impl Fn() -> Arc<troupekit_host::Runner>,
) -> String {
    for _ in 0..400 {
        if !matches!(s.queue.job(id), Some(JobState::Pending { .. })) {
            break;
        }
        runner().tick(TickOptions::default()).await.unwrap();
        s.clock.advance(600_000);
    }
    match s.queue.job(id) {
        Some(JobState::Failed { error }) => error,
        other => panic!("an owing job fails after about a day of tries: {other:?}"),
    }
}

/// A done graph whose ledger refuses its 700 for good fails its job after
/// about a day of owed tries, naming the run, the key and the amount, and
/// keeps the debt in the run: a job is never retried without end.
#[tokio::test]
async fn an_owing_done_graph_fails_its_job_naming_the_debt_after_a_day() {
    let (s, id) = owing_done_graph().await;
    let runner = Arc::new(s.runner());
    let error = tick_until_failed(&s, id, || runner.clone()).await;
    assert!(error.contains(&id.to_string()), "{error}");
    assert!(error.contains("user-1 700 micro-USD"), "{error}");
    assert!(error.contains("total 700 micro-USD"), "{error}");
    let run = s.saved(id).await;
    assert_eq!(run.status(), &GraphStatus::Done);
    assert!(run.owes(), "the debt stays in the run");
    assert!(run.owed_tries() >= 295, "{}", run.owed_tries());
}

/// The owed try count is in the checkpoint, so a fresh worker per tick
/// still fails the job at the bound.
#[tokio::test]
async fn an_owing_done_graph_fails_at_the_bound_with_a_fresh_runner_per_tick() {
    let (s, id) = owing_done_graph().await;
    let error = tick_until_failed(&s, id, || Arc::new(s.runner())).await;
    assert!(error.contains(&id.to_string()), "{error}");
    assert!(error.contains("user-1 700 micro-USD"), "{error}");
    assert!(s.saved(id).await.owes());
}

/// A run whose checkpoint owes a cost the ledger keeps refusing and whose
/// saves keep failing fails its job after about a day of owed tries past
/// `PAID_STORE_FAILURES_MAX`, each worker starting fresh, naming the debt.
#[tokio::test]
async fn an_owing_graph_whose_saves_keep_failing_fails_naming_the_debt_after_a_day() {
    for refuse_first in [0, 1] {
        let ledger = Arc::new(Downable::default());
        ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
        let (tools, _) = saving_tools(false);
        let s = common::stack_with_ledger(planner_model(), tools, ledger.clone());
        let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
        let input = [("goal".to_string(), json!("g"))].into_iter().collect();
        let run = troupekit_graph::GraphRun::new(wf, input, owing_limits(), s.io.as_ref())
            .await
            .unwrap();
        let id = run.run_id();
        let runner = s.runner();
        runner.enqueue(&run).await.unwrap();
        for _ in 0..10 {
            if s.saved(id).await.owes() {
                break;
            }
            runner.tick(TickOptions::default()).await.unwrap();
            s.clock.advance(600_000);
        }
        let owing = s.saved(id).await;
        assert!(owing.owes(), "the refused cost is owed");
        let store = Arc::new(FailingSaves(s.checkpoints.clone()));
        let queue = refusing(&s, refuse_first, false);
        let error = tick_until_failed(&s, id, || {
            Arc::new(troupekit_host::Runner::new(
                queue.clone(),
                store.clone(),
                s.io.clone(),
            ))
        })
        .await;
        let prefix = format!(
            "{}; run {id} still owes after 295 owing steps: user-1 ",
            unsaved_after(299)
        );
        let texts = queue.texts.lock().unwrap().clone();
        assert!(texts[0].starts_with(&prefix), "{texts:?}");
        assert!(texts[0].ends_with(" micro-USD"), "{texts:?}");
        assert_eq!(texts.len(), refuse_first + 1, "{texts:?}");
        let want = match refuse_first {
            0 => &texts[0],
            _ => "paid tries in a row could not be saved",
        };
        assert_eq!(error, want);
        assert!(s.saved(id).await.owes(), "the debt stays in the run");
    }
}

/// A plain run that owes nothing and whose saves keep failing fails its
/// job after `PAID_STORE_FAILURES_MAX` paid tries, each on a fresh worker:
/// a single-node step counts as paid work and the count is durable.
#[tokio::test]
async fn a_linear_graph_whose_saves_fail_fails_after_five_paid_tries() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let run = troupekit_graph::GraphRun::new(wf, input, Default::default(), s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    s.runner().enqueue(&run).await.unwrap();
    let store = Arc::new(FailingSaves(s.checkpoints.clone()));
    let queue = refusing(&s, 0, false);
    let mut reported = Vec::new();
    for _ in 0..20 {
        let fresh = troupekit_host::Runner::new(queue.clone(), store.clone(), s.io.clone());
        reported.extend(fresh.tick(TickOptions::default()).await.unwrap().errors);
        s.clock.advance(1_000);
    }
    let want = unsaved_after(5);
    assert!(
        matches!(s.queue.job(id), Some(JobState::Failed { error }) if *error == want),
        "{:?}",
        s.queue.job(id)
    );
    assert_eq!(*queue.texts.lock().unwrap(), [want]);
    assert_eq!(reported, vec![disk_full(); 5]);
}

fn disk_full() -> String {
    troupekit_core::error::CoreError::Store("disk full".into()).to_string()
}

/// The text a job fails with when `tries` paid tries could not be saved.
fn unsaved_after(tries: u32) -> String {
    format!(
        "{} ({tries} paid tries in a row could not be saved)",
        disk_full()
    )
}

/// A paid run whose saves keep failing and whose queue refuses the failure
/// text once fails with the fixed text; refusing both reports both texts.
#[tokio::test]
async fn a_refused_paid_failure_text_falls_back_to_the_fixed_text() {
    for refuse_all in [false, true] {
        let (tools, _) = saving_tools(false);
        let s = stack(planner_model(), tools);
        let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
        let input = [("goal".to_string(), json!("g"))].into_iter().collect();
        let run = troupekit_graph::GraphRun::new(wf, input, Default::default(), s.io.as_ref())
            .await
            .unwrap();
        let id = run.run_id();
        s.runner().enqueue(&run).await.unwrap();
        let store = Arc::new(FailingSaves(s.checkpoints.clone()));
        let queue = refusing(&s, 1, refuse_all);
        let runner = troupekit_host::Runner::new(queue.clone(), store, s.io.clone());
        let mut reported = Vec::new();
        for _ in 0..5 {
            reported.extend(runner.tick(TickOptions::default()).await.unwrap().errors);
            s.clock.advance(1_000);
        }
        let fixed = "paid tries in a row could not be saved";
        assert_eq!(
            *queue.texts.lock().unwrap(),
            [unsaved_after(5), fixed.to_string()]
        );
        let last = reported.last().expect("the fifth try reports");
        if refuse_all {
            assert!(last.contains(&unsaved_after(5)), "{last}");
            assert!(last.contains("the job could not be failed"), "{last}");
            assert!(last.contains("nor with the fixed text"), "{last}");
        } else {
            assert_eq!(*last, disk_full());
            assert!(
                matches!(s.queue.job(id), Some(JobState::Failed { error }) if error == fixed),
                "{:?}",
                s.queue.job(id)
            );
        }
    }
}

/// A failed graph that owes a cost the ledger keeps refusing is picked up
/// again after a wait that doubles per owing step. The step that ended it
/// counts as one, so the pickup after it is due in two seconds and each
/// pickup that still owes waits 4, 8, 16 seconds: a ledger that stays down
/// costs one lease per backoff, not per second.
#[tokio::test]
async fn a_failed_graph_that_owes_backs_off_while_the_ledger_is_down() {
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let (tools, _) = saving_tools(false);
    let s = common::stack_with_ledger(planner_model(), tools, ledger.clone());
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let limits = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Default::default()
    };
    let run = troupekit_graph::GraphRun::new(wf, input, limits, s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    let runner = s.runner();
    runner.enqueue(&run).await.unwrap();
    for _ in 0..40 {
        if matches!(s.saved(id).await.status(), GraphStatus::Failed { .. }) {
            break;
        }
        runner.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(600_000);
    }
    assert!(matches!(
        s.saved(id).await.status(),
        GraphStatus::Failed { .. }
    ));
    let mut waits = Vec::new();
    for _ in 0..4 {
        use troupekit_core::clock::Clock;
        let Some(JobState::Pending { due_ms }) = s.queue.job(id) else {
            panic!("a graph that owes keeps its job: {:?}", s.queue.job(id));
        };
        let now = s.clock.now_ms();
        if due_ms > now {
            s.clock.advance(due_ms - now);
        }
        let picked_at = s.clock.now_ms();
        assert_eq!(
            runner.tick(TickOptions::default()).await.unwrap().processed,
            1
        );
        let Some(JobState::Pending { due_ms }) = s.queue.job(id) else {
            panic!("the job stays queued while the ledger is down");
        };
        waits.push(due_ms - picked_at);
    }
    assert_eq!(
        waits,
        [4_000, 8_000, 16_000, 32_000],
        "each owing step doubles the wait, the ending step counted as the first"
    );
    assert!(s.saved(id).await.owes());
}

/// A caller that drops `process` while the step's call is in flight does
/// not cancel the step: once the call ends the checkpoint holds the step
/// and the ledger its spend.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_process_future_still_saves_the_step_and_its_spend() {
    use crate::lease::{COST, Gate, gated};
    use std::sync::atomic::Ordering;
    use troupekit_core::store::UsageLedger;
    let gate = Arc::new(Gate::default());
    let (s, ledger, id) = gated(gate.clone()).await;
    let runner = s.runner();
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    let caller = tokio::spawn(async move { runner.process(&lease).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    caller.abort();
    let _ = caller.await;
    gate.open.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.queue.job(id) != Some(JobState::Done) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the step finished after its caller dropped");
    let saved = s.saved(id).await;
    assert_eq!(saved.steps(), 1);
    assert_eq!(saved.usage().cost_usd_micros, COST);
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

/// A step still running after its caller dropped keeps its lease: a
/// second worker's claim finds nothing, so no second paid call starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_step_outliving_its_caller_is_not_leased_again() {
    use crate::lease::{Gate, LEASE_MS, gated};
    use std::sync::atomic::Ordering;
    let gate = Arc::new(Gate::default());
    let (s, _ledger, id) = gated(gate.clone()).await;
    let runner = s.runner().with_lease_ms(LEASE_MS);
    let lease = s.queue.claim_due(1, LEASE_MS).await.unwrap().remove(0);
    let caller = tokio::spawn(async move { runner.process(&lease).await });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    caller.abort();
    let _ = caller.await;
    for _ in 0..3 {
        s.clock.advance(LEASE_MS - 1);
        tokio::time::sleep(Duration::from_millis(u64::try_from(LEASE_MS).unwrap())).await;
    }
    assert!(
        s.queue.claim_due(10, LEASE_MS).await.unwrap().is_empty(),
        "a second worker leased a job whose step still runs"
    );
    assert!(s.queue.claim(id, LEASE_MS).await.unwrap().is_none());
    gate.open.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.queue.job(id) != Some(JobState::Done) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the step finished");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

/// A caller that times out `process`, then calls it again with the same
/// lease or a clone while the first step's paid call still runs, starts no
/// second call: both get `Lost`, one call is paid and the ledger holds it
/// once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_process_on_a_lease_whose_step_still_runs_makes_no_second_call() {
    use crate::lease::{COST, Gate, gated};
    use std::sync::atomic::Ordering;
    use troupekit_core::store::UsageLedger;
    use troupekit_host::Processed;
    let gate = Arc::new(Gate::default());
    let (s, ledger, id) = gated(gate.clone()).await;
    let runner = s.runner();
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    let first = tokio::time::timeout(Duration::from_millis(50), runner.process(&lease)).await;
    assert!(first.is_err(), "the gated step is still running");
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    let again = tokio::time::timeout(Duration::from_secs(5), runner.process(&lease))
        .await
        .expect("a second process on a running run returns at once");
    assert_eq!(again.unwrap(), Processed::Lost);
    let cloned = lease.clone();
    let third = tokio::time::timeout(Duration::from_secs(5), runner.clone().process(&cloned))
        .await
        .expect("a clone's process on a running run returns at once");
    assert_eq!(third.unwrap(), Processed::Lost);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    gate.open.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.queue.job(id) != Some(JobState::Done) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the step finished");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
    assert_eq!(s.saved(id).await.usage().cost_usd_micros, COST);
}

/// Two runners built apart over the same io, given the same lease while
/// the first's paid call runs, start no second call: the second gets
/// `Lost`, one call is paid and the ledger holds it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_runners_given_the_same_lease_make_one_paid_call() {
    use crate::lease::{COST, Gate, gated};
    use std::sync::atomic::Ordering;
    use troupekit_core::store::UsageLedger;
    use troupekit_host::{Processed, Runner};
    let gate = Arc::new(Gate::default());
    let (s, ledger, id) = gated(gate.clone()).await;
    let first = s.runner();
    let second = Runner::new(s.queue.clone(), s.checkpoints.clone(), s.io.clone());
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    let running = tokio::time::timeout(Duration::from_millis(50), first.process(&lease)).await;
    assert!(running.is_err(), "the gated step is still running");
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the step started");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    let other = tokio::time::timeout(Duration::from_secs(5), second.process(&lease))
        .await
        .expect("a second runner on a running lease returns at once");
    assert_eq!(other.unwrap(), Processed::Lost);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    gate.open.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.queue.job(id) != Some(JobState::Done) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the step finished");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
}

const ASKS: &str = "name = 'asks'\nstart = 'h'\n[state]\ntopic = 'string'\nsummary = 'string?'\napproved = 'bool'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nwrites = 'approved'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'h'\nto = 'e'\n";

const TWINS: &str = "name = 'twins'\nstart = 's'\n[state]\ntopic = 'string'\nseed = 'string?'\ny1 = 'string?'\ny2 = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 'save_plan'\nreads = ['topic']\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'flow'\nflow = 'asks'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'y1'\n[[nodes]]\nid = 'b'\nkind = 'flow'\nflow = 'asks'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'y2'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

struct WithAsks(Arc<troupekit_graph::SimpleGraphIo>);

#[async_trait::async_trait]
impl troupekit_graph::GraphIo for WithAsks {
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

    async fn flow(&self, name: &str) -> Result<troupekit_graph::Flow, GraphError> {
        assert_eq!(name, "asks");
        troupekit_graph::Flow::parse("test/asks.toml", ASKS)
            .map_err(|e| GraphError::Setup(e.to_string()))
    }
}

fn step(node: &str) -> troupekit_graph::ChildStep {
    troupekit_graph::ChildStep {
        node: node.into(),
        item: None,
    }
}

#[tokio::test]
async fn resume_at_answers_the_child_that_asked() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let io = Arc::new(WithAsks(s.io.clone()));
    let runner = troupekit_host::Runner::new(s.queue.clone(), s.checkpoints.clone(), io.clone());
    let flow = troupekit_graph::Flow::parse("test/twins.toml", TWINS).unwrap();
    let input = [("topic".to_string(), json!("t"))].into_iter().collect();
    let run =
        troupekit_graph::GraphRun::start(flow, input, troupekit_agent::Limits::default(), &*io)
            .await
            .unwrap();
    let id = run.run_id();
    runner.enqueue(&run).await.unwrap();
    runner.tick(TickOptions::default()).await.unwrap();
    let paths: Vec<_> = s
        .saved(id)
        .await
        .pending_human()
        .into_iter()
        .map(|a| a.path)
        .collect();
    assert_eq!(paths, vec![vec![step("a")], vec![step("b")]]);

    let bare = runner.resume(id, "h", json!(true)).await;
    assert!(matches!(bare, Err(HostError::Graph(GraphError::Resume(_)))));
    assert_eq!(s.saved(id).await.pending_human().len(), 2);

    runner
        .resume_at(id, &[step("b")], "h", json!(true))
        .await
        .unwrap();
    let left = s.saved(id).await.pending_human();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].path, vec![step("a")]);
    let wrong = runner.resume_at(id, &[step("b")], "h", json!(true)).await;
    assert!(matches!(
        wrong,
        Err(HostError::Graph(GraphError::Resume(_)))
    ));

    runner
        .resume_at(id, &[step("a")], "h", json!(true))
        .await
        .unwrap();
    for _ in 0..5 {
        runner.tick(TickOptions::default()).await.unwrap();
    }
    assert_eq!(s.saved(id).await.status(), &GraphStatus::Done);
}

fn exploding_model() -> troupekit_graph::testing::FnModel {
    use troupekit_core::message::Role;
    troupekit_graph::testing::FnModel::new("fake/m", |req| {
        let goal = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .map(|m| m.text_content())
            .unwrap_or_default();
        assert!(!goal.contains("explode"), "model exploded on purpose");
        troupekit_graph::testing::text_reply(r#"{"steps": ["warm up", "run"]}"#, 10)
    })
}

#[tokio::test]
async fn tick_fails_a_job_whose_step_panics_and_runs_the_rest() {
    let (tools, _) = saving_tools(false);
    let s = stack(exploding_model(), tools);
    let bad = s.start(LINEAR, "explode").await;
    let good = s.start(LINEAR, "fine").await;
    let runner = s.runner();
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.errors.len(), 1);
    assert!(report.errors[0].contains("model exploded on purpose"));
    match s.queue.job(bad) {
        Some(JobState::Failed { error }) => {
            assert!(error.contains("panicked"), "{error}");
            assert!(error.contains("model exploded on purpose"), "{error}");
        }
        other => panic!("the poisoned job should be failed, got {other:?}"),
    }
    assert_eq!(s.queue.job(good), Some(JobState::Done));
    s.clock.advance(600_000);
    let again = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(again.processed, 0);
    assert!(matches!(s.queue.job(bad), Some(JobState::Failed { .. })));
}

#[tokio::test]
async fn work_survives_a_job_whose_step_panics() {
    let (tools, _) = saving_tools(false);
    let s = stack(exploding_model(), tools);
    let bad = s.start(LINEAR, "explode").await;
    let good = s.start(LINEAR, "fine").await;
    let runner = Arc::new(s.runner());
    let (tx, rx) = watch::channel(false);
    let worker = {
        let runner = runner.clone();
        let opts = WorkOptions {
            idle_ms: 10,
            ..WorkOptions::default()
        };
        tokio::spawn(async move { runner.work(opts, rx).await })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.queue.job(good) != Some(JobState::Done)
            || !matches!(s.queue.job(bad), Some(JobState::Failed { .. }))
        {
            assert!(!worker.is_finished(), "the worker loop died");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the worker finishes the healthy job and fails the poisoned one");
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("the worker stops on shutdown")
        .unwrap();
}

#[tokio::test]
async fn a_panicking_step_leaves_its_held_bound_counted_against_the_cap() {
    use troupekit_agent::budget::reserved_in_process;
    let ledger = Arc::new(troupekit_agent::InMemoryLedger::default());
    let (tools, _) = saving_tools(false);
    let s = common::stack_with_ledger(exploding_model(), tools, ledger.clone());
    let limits = || troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Default::default()
    };
    let runner = s.runner();
    let mut ids = Vec::new();
    for goal in ["explode", "fine"] {
        let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
        let input = [("goal".to_string(), json!(goal))].into_iter().collect();
        let run = troupekit_graph::GraphRun::new(wf, input, limits(), s.io.as_ref())
            .await
            .unwrap();
        runner.enqueue(&run).await.unwrap();
        ids.push(run.run_id());
    }
    runner.tick(TickOptions::default()).await.unwrap();
    assert!(matches!(s.queue.job(ids[0]), Some(JobState::Failed { .. })));
    assert_eq!(s.queue.job(ids[1]), Some(JobState::Done));
    assert!(
        reserved_in_process(ledger.as_ref(), "user-1") > 0,
        "the panicked step's bound stays counted"
    );
}

/// A caller that drops `process` after the step started does not stop the
/// panic from failing the job: the job ends Failed with the panic text, not
/// leased and claimed again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_process_future_still_fails_a_job_whose_step_panics() {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = std::sync::Mutex::new(entered_tx);
    let go_rx = std::sync::Mutex::new(go_rx);
    let model = troupekit_graph::testing::FnModel::new("fake/m", move |_req| {
        entered_tx.lock().unwrap().send(()).unwrap();
        go_rx.lock().unwrap().recv().unwrap();
        panic!("the step panicked after its caller left");
    });
    let (tools, _) = saving_tools(false);
    let s = stack(model, tools);
    let id = s.start(LINEAR, "fine").await;
    let runner = s.runner();
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    let caller = tokio::spawn(async move { runner.process(&lease).await });
    tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap()),
    )
    .await
    .expect("the step started")
    .unwrap();
    caller.abort();
    let _ = caller.await;
    go_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(s.queue.job(id), Some(JobState::Failed { .. })) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the panicked job was failed after its caller dropped");
    match s.queue.job(id) {
        Some(JobState::Failed { error }) => {
            assert!(error.contains("the step panicked"), "{error}");
            assert!(error.contains("after its caller left"), "{error}");
        }
        other => panic!("the job should be failed, got {other:?}"),
    }
}

fn panicking_model(
    message: &'static str,
    calls: Arc<std::sync::atomic::AtomicUsize>,
) -> troupekit_graph::testing::FnModel {
    troupekit_graph::testing::FnModel::new("fake/m", move |_req| {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        panic!("{message}");
    })
}

struct FailsRefused {
    inner: Arc<troupekit_host::InMemQueue>,
    refuse_first: usize,
    refuse_all: bool,
    texts: std::sync::Mutex<Vec<String>>,
    gate: Option<Arc<FailGate>>,
}

struct FailGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    first: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl JobQueue for FailsRefused {
    async fn enqueue(
        &self,
        run_id: RunId,
        due_ms: i64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.enqueue(run_id, due_ms).await
    }
    async fn claim_due(
        &self,
        limit: usize,
        lease_ms: i64,
    ) -> Result<Vec<troupekit_host::Lease>, troupekit_core::error::CoreError> {
        self.inner.claim_due(limit, lease_ms).await
    }
    async fn complete(
        &self,
        lease: &troupekit_host::Lease,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.complete(lease).await
    }
    async fn fail(
        &self,
        lease: &troupekit_host::Lease,
        error: &str,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if let Some(gate) = self
            .gate
            .as_ref()
            .filter(|g| !g.first.swap(true, std::sync::atomic::Ordering::SeqCst))
        {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        let seen = {
            let mut texts = self.texts.lock().unwrap();
            texts.push(error.to_string());
            texts.len()
        };
        if self.refuse_all || seen <= self.refuse_first {
            return Err(troupekit_core::error::CoreError::Store(
                "fail refused".into(),
            ));
        }
        self.inner.fail(lease, error).await
    }
    async fn reschedule(
        &self,
        lease: &troupekit_host::Lease,
        due_ms: i64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.reschedule(lease, due_ms).await
    }
    async fn retry(
        &self,
        lease: &troupekit_host::Lease,
        due_ms: i64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.retry(lease, due_ms).await
    }
    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(troupekit_host::Lease, Option<JobState>)>, troupekit_core::error::CoreError>
    {
        self.inner.claim(run_id, lease_ms).await
    }
    fn renews(&self) -> bool {
        self.inner.renews()
    }
    async fn renew(
        &self,
        lease: &troupekit_host::Lease,
        lease_ms: i64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.renew(lease, lease_ms).await
    }
}

fn refusing(s: &common::Stack, refuse_first: usize, refuse_all: bool) -> Arc<FailsRefused> {
    Arc::new(FailsRefused {
        inner: s.queue.clone(),
        refuse_first,
        refuse_all,
        texts: std::sync::Mutex::new(Vec::new()),
        gate: None,
    })
}

fn runner_on(s: &common::Stack, queue: Arc<FailsRefused>) -> troupekit_host::Runner {
    troupekit_host::Runner::new(queue, s.checkpoints.clone(), s.io.clone())
}

#[tokio::test]
async fn a_panic_message_with_control_characters_fails_the_job_clean() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tools, _) = saving_tools(false);
    let s = stack(panicking_model("bad\0byte\x07 and\nline", calls), tools);
    let id = s.start(LINEAR, "go").await;
    s.runner().tick(TickOptions::default()).await.unwrap();
    match s.queue.job(id) {
        Some(JobState::Failed { error }) => {
            assert!(error.contains("badbyte and"), "{error}");
            assert!(!error.chars().any(char::is_control), "{error:?}");
        }
        other => panic!("the job should be failed, got {other:?}"),
    }
}

#[tokio::test]
async fn a_refused_panic_fail_falls_back_to_a_fixed_text() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tools, _) = saving_tools(false);
    let s = stack(panicking_model("boom", calls), tools);
    let id = s.start(LINEAR, "go").await;
    let queue = refusing(&s, 1, false);
    let report = runner_on(&s, queue.clone())
        .tick(TickOptions::default())
        .await
        .unwrap();
    assert_eq!(report.errors.len(), 1);
    let texts = queue.texts.lock().unwrap().clone();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].contains("boom"), "{texts:?}");
    assert_eq!(texts[1], "the step panicked");
    assert_eq!(
        s.queue.job(id),
        Some(JobState::Failed {
            error: "the step panicked".into()
        })
    );
}

#[tokio::test]
async fn a_job_whose_fail_is_always_refused_is_not_run_unboundedly() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tools, _) = saving_tools(false);
    let s = stack(panicking_model("boom", calls.clone()), tools);
    s.start(LINEAR, "go").await;
    let queue = refusing(&s, 0, true);
    let runner = runner_on(&s, queue);
    let mut errors = 0;
    for _ in 0..20 {
        let report = runner.tick(TickOptions::default()).await.unwrap();
        errors += report.errors.len();
        s.clock.advance(600_000);
    }
    let ran = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert!(errors >= 1);
    assert!((1..=5).contains(&ran), "the step ran {ran} times");
}

async fn owing_panicking_stack(
    calls: Arc<std::sync::atomic::AtomicUsize>,
) -> (common::Stack, RunId) {
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut tools = troupekit_tools::ToolRegistry::new();
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    tools
        .register(troupekit_graph::testing::FnTool::new("t", move |_, _| async move {
            Ok(troupekit_tools::ToolOutput::text("ok").with_usage(spend))
        }))
        .unwrap();
    tools
        .register(troupekit_graph::testing::FnTool::new("p", move |_, _| {
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                panic!("tool exploded on purpose");
                #[allow(unreachable_code)]
                Ok(troupekit_tools::ToolOutput::text("ok"))
            }
        }))
        .unwrap();
    let s = common::stack_with_ledger(planner_model(), tools, ledger);
    let text = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'p'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'b'\nto = 'e'\n";
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", text).unwrap();
    let limits = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Default::default()
    };
    let run = troupekit_graph::GraphRun::new(wf, Default::default(), limits, s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    s.runner().enqueue(&run).await.unwrap();
    (s, id)
}

#[tokio::test]
async fn an_owing_run_that_keeps_panicking_and_whose_fail_is_refused_is_bounded() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (s, id) = owing_panicking_stack(calls.clone()).await;
    let queue = refusing(&s, 0, true);
    let runner = runner_on(&s, queue.clone());
    let mut last = String::new();
    let mut at_cap = 0;
    for round in 0..420 {
        let report = runner.tick(TickOptions::default()).await.unwrap();
        if let Some(e) = report.errors.last() {
            last = e.clone();
        }
        s.clock.advance(600_000);
        if round == 380 {
            at_cap = calls.load(std::sync::atomic::Ordering::SeqCst);
        }
    }
    let ran = calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(ran, at_cap, "the owing run is still stepped after the cap");
    assert!(ran <= 305, "the step ran {ran} times");
    assert!(last.contains("still owes"), "{last}");
    assert!(last.contains("user-1"), "{last}");
    assert!(
        matches!(s.queue.job(id), Some(JobState::Leased { .. })),
        "{:?}",
        s.queue.job(id)
    );
}

#[tokio::test]
async fn an_owing_run_that_keeps_panicking_ends_failed_naming_the_debt() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (s, id) = owing_panicking_stack(calls.clone()).await;
    let runner = s.runner();
    for _ in 0..420 {
        if matches!(s.queue.job(id), Some(JobState::Failed { .. })) {
            break;
        }
        runner.tick(TickOptions::default()).await.unwrap();
        s.clock.advance(600_000);
    }
    eprintln!(
        "calls {} job {:?}",
        calls.load(std::sync::atomic::Ordering::SeqCst),
        s.queue.job(id)
    );
    match s.queue.job(id) {
        Some(JobState::Failed { error }) => {
            assert!(error.contains("still owes"), "{error}");
            assert!(error.contains("user-1"), "{error}");
        }
        other => panic!("the owing run should be failed, got {other:?}"),
    }
}

/// A kept agent write whose unrecorded entry has no hold and an over-long op
/// makes naming the debt panic outside the step; the job still ends failed,
/// `tick` returns and a healthy job in the same loop finishes.
#[tokio::test]
async fn panic_while_naming_the_debt_fails_the_job_and_spares_the_loop() {
    use troupekit_core::store::{BranchWrite, CheckpointStore};
    let s = common::stack_on(
        planner_model(),
        saving_tools(false).0,
        troupekit_core::inmem::InMemCheckpoints::with_history(),
    );
    let text = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'save_plan'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", text).unwrap();
    let run =
        troupekit_graph::GraphRun::new(wf, Default::default(), Default::default(), s.io.as_ref())
            .await
            .unwrap();
    let id = run.run_id();
    s.runner().enqueue(&run).await.unwrap();
    let cp = s.checkpoints.latest(id).await.unwrap().unwrap();
    let usage = json!({"input_tokens": 1, "output_tokens": 1, "cost_usd_micros": 20});
    let state = json!({
        "format": 1, "run_id": "0190a5b2-7c3d-7e4f-8a1b-2c3d4e5f6a7b",
        "spec": {"persona": "coach", "model": "fake/m", "system": "s", "tools": [], "evals": [], "output": null, "max_turns": 8, "max_tokens": 1024},
        "limits": {"call": null, "run": 5000, "scope": null, "user": null},
        "messages": [], "state": {"state": "check", "answer": "Done."},
        "model_calls": 1, "repaired": false, "usage": usage, "seq": 6, "steps": 1,
        "unrecorded": [["user:1", usage, null, 1, "x".repeat(513)]]
    });
    let write =
        json!({"kind": "agent", "run": state, "outcome": {"outcome": "done", "output": "x"}});
    s.checkpoints
        .save_branch(id, cp.step + 1, BranchWrite::new(0, "a", write))
        .await
        .unwrap();
    let healthy = s.start(LINEAR, "healthy").await;
    let runner = s.runner();
    let report = tokio::spawn(async move { runner.tick(TickOptions::default()).await })
        .await
        .expect("tick must not panic")
        .unwrap();
    assert!(!report.errors.is_empty());
    assert!(matches!(s.queue.job(id), Some(JobState::Failed { .. })));
    assert_eq!(s.queue.job(healthy), Some(JobState::Done));
}

/// While a panicked step's job is still being failed, a second `process` with
/// the same lease does not run the step again: the claim is held until the
/// job is failed, not freed when the step task unwinds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicked_steps_claim_is_held_until_its_job_is_failed() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tools, _) = saving_tools(false);
    let s = stack(panicking_model("boom", calls.clone()), tools);
    let id = s.start(LINEAR, "go").await;
    let gate = Arc::new(FailGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        first: std::sync::atomic::AtomicBool::new(false),
    });
    let queue = Arc::new(FailsRefused {
        inner: s.queue.clone(),
        refuse_first: 0,
        refuse_all: false,
        texts: std::sync::Mutex::new(Vec::new()),
        gate: Some(gate.clone()),
    });
    let runner = runner_on(&s, queue);
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    let first = {
        let runner = runner.clone();
        let lease = lease.clone();
        tokio::spawn(async move { runner.process(&lease).await })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("the panicked job reached its fail");
    let second = tokio::time::timeout(Duration::from_secs(5), runner.process(&lease))
        .await
        .expect("the second process returned");
    let ran = calls.load(std::sync::atomic::Ordering::SeqCst);
    gate.release.notify_one();
    let first = first.await.unwrap();
    assert!(
        matches!(second, Ok(troupekit_host::Processed::Lost)),
        "{second:?}"
    );
    assert_eq!(ran, 1, "the paid step ran again while its job was failing");
    assert!(first.is_err(), "{first:?}");
    assert!(matches!(s.queue.job(id), Some(JobState::Failed { .. })));
}

#[tokio::test]
async fn a_scope_that_only_logs_still_feeds_the_host_trace_sink() {
    use troupekit_trace::{LogLevel, MemorySink, TraceSet, TraceSpec, Tracer};
    const LOG_CHILD: &str = "TROUPEKIT_TEST_LOG_CHILD";
    let Some(dir) = std::env::var_os(LOG_CHILD).map(std::path::PathBuf::from) else {
        let dir = std::env::temp_dir().join(format!("troupekit-host-log-{}", std::process::id()));
        let logs = dir.join("log");
        std::fs::create_dir_all(&logs).unwrap();
        let name = "runner::a_scope_that_only_logs_still_feeds_the_host_trace_sink";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(LOG_CHILD, &dir)
            .env("TROUPEKIT_LOG_DIR", &logs)
            .env_remove("TROUPEKIT_LOG")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "child failed: {stderr}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
        let file = std::fs::read_to_string(dir.join("trace.jsonl")).unwrap();
        let log: String = std::fs::read_dir(&logs)
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(file.contains("\"name\":\"graph.step\""), "{file}");
        assert!(!log.contains("\"name\":\"graph.step\""), "{log}");
        return;
    };
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
    let input = [("goal".to_string(), json!("run 5k"))]
        .into_iter()
        .collect();
    let mut run = troupekit_graph::GraphRun::new(
        wf,
        input,
        troupekit_agent::Limits::default(),
        s.io.as_ref(),
    )
    .await
    .unwrap();
    run.set_trace(TraceSpec::new(TraceSet::all()));
    s.runner().enqueue(&run).await.unwrap();
    let sink = Arc::new(MemorySink::default());
    let runner = s.runner().with_trace_sink(sink.clone());
    let log = Tracer::builder().log(LogLevel::Warn).build().unwrap();
    log.in_scope(runner.tick(TickOptions::default()))
        .await
        .unwrap();
    std::fs::write(dir.join("trace.jsonl"), sink.lines().join("\n")).unwrap();
}

const LOG_CHILD: &str = "TROUPEKIT_TEST_LOG_CHILD";

/// The folder of this process when it is the child of `in_logging_child`.
fn log_child() -> Option<std::path::PathBuf> {
    std::env::var_os(LOG_CHILD).map(std::path::PathBuf::from)
}

/// Runs test `name` again in a process with `TROUPEKIT_LOG` set to `level`,
/// unset for `None`, and returns its folder, the log in `logs` below it.
fn in_logging_child(name: &str, level: Option<&str>) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "troupekit-host-log-{}-{}-{}",
        std::process::id(),
        name.replace("::", "-"),
        level.unwrap_or("unset")
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(LOG_CHILD, &dir)
        .env("TROUPEKIT_LOG_DIR", dir.join("logs"))
        .current_dir(&dir);
    match level {
        Some(level) => child.env("TROUPEKIT_LOG", level),
        None => child.env_remove("TROUPEKIT_LOG"),
    };
    let out = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "child failed: {stdout}{stderr}");
    assert!(stdout.contains("1 passed"), "{stdout}");
    dir
}

/// The text of every log file below the child folder `dir`.
fn log_text(dir: &std::path::Path) -> String {
    std::fs::read_dir(dir.join("logs"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect()
}

fn records(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// The traces in `log`, each checked to be the host runner's, to start with
/// its only header and to end with its only footer.
fn runner_traces(log: &str) -> Vec<Vec<serde_json::Value>> {
    let lines: Vec<_> = records(log)
        .into_iter()
        .filter(|l| l["name"] != "troupekit-log")
        .collect();
    let traces: Vec<Vec<_>> = lines
        .iter()
        .filter(|l| l["t"] == "header")
        .map(|header| {
            assert_eq!(header["name"], "host-runner", "{log}");
            let trace: Vec<_> = lines
                .iter()
                .filter(|l| l["trace"] == header["trace"])
                .cloned()
                .collect();
            let count = |kind: &str| trace.iter().filter(|l| l["t"] == kind).count();
            assert_eq!((count("header"), count("footer")), (1, 1), "{log}");
            assert_eq!(trace.first().unwrap()["t"], "header", "{log}");
            assert_eq!(trace.last().unwrap()["t"], "footer", "{log}");
            trace
        })
        .collect();
    let grouped: usize = traces.iter().map(Vec::len).sum();
    assert_eq!(grouped, lines.len(), "a record outside every trace: {log}");
    traces
}

/// Each `graph.job` of `trace` as its run id and its end record.
fn job_spans(trace: &[serde_json::Value]) -> Vec<(String, serde_json::Value)> {
    trace
        .iter()
        .filter(|l| l["t"] == "start" && l["name"] == "graph.job")
        .map(|start| {
            let end = trace
                .iter()
                .find(|l| l["t"] == "end" && l["span"] == start["span"])
                .expect("a job span ends");
            let run = start["fields"]["run"].as_str().expect("a run id");
            (run.to_owned(), end.clone())
        })
        .collect()
}

async fn linear_run(
    io: &dyn troupekit_graph::GraphIo,
    spec: troupekit_trace::TraceSpec,
) -> troupekit_graph::GraphRun {
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", LINEAR).unwrap();
    let input = [("goal".to_string(), json!("run 5k"))]
        .into_iter()
        .collect();
    let limits = troupekit_agent::Limits::default();
    let mut run = troupekit_graph::GraphRun::new(wf, input, limits, io)
        .await
        .unwrap();
    run.set_trace(spec);
    run
}

#[tokio::test]
async fn a_runner_logs_each_job_in_its_own_trace() {
    use troupekit_trace::{MemorySink, TraceSet, TraceSpec};
    let Some(dir) = log_child() else {
        let name = "runner::a_runner_logs_each_job_in_its_own_trace";
        std::fs::remove_dir_all(in_logging_child(name, Some("info"))).unwrap();
        return;
    };
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let sink = Arc::new(MemorySink::default());
    let runner = s.runner().with_trace_sink(sink.clone());
    let mut ids = Vec::new();
    for _ in 0..2 {
        let run = linear_run(s.io.as_ref(), TraceSpec::new(TraceSet::all())).await;
        ids.push(run.run_id().to_string());
        runner.enqueue(&run).await.unwrap();
    }
    for lease in s.queue.claim_due(2, 60_000).await.unwrap() {
        runner.process(&lease).await.unwrap();
    }
    let log = log_text(&dir);
    let traces = runner_traces(&log);
    assert_eq!(traces.len(), 2, "{log}");
    let mut logged_ids = Vec::new();
    for trace in &traces {
        let jobs = job_spans(trace);
        assert_eq!(jobs.len(), 1, "{log}");
        let (run, end) = &jobs[0];
        logged_ids.push(run.clone());
        let steps = trace
            .iter()
            .filter(|l| l["t"] == "start" && l["name"] == "graph.step")
            .map(|step| &step["parent"])
            .collect::<Vec<_>>();
        assert_eq!(steps, [&end["span"]], "{log}");
    }
    ids.sort();
    logged_ids.sort();
    assert_eq!(logged_ids, ids, "{log}");
    let sunk = sink.lines();
    assert!(sunk.iter().any(|l| l.contains("graph.step")), "{sunk:?}");
}

#[tokio::test]
async fn jobs_that_fail_or_are_lost_are_logged_without_their_error_text() {
    const PLANTED: &str = "planted-job-secret";
    let Some(dir) = log_child() else {
        let name = "runner::jobs_that_fail_or_are_lost_are_logged_without_their_error_text";
        for level in ["info", "error"] {
            std::fs::remove_dir_all(in_logging_child(name, Some(level))).unwrap();
        }
        return;
    };
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let runner = s.runner();
    let missing = RunId::new();
    s.queue.enqueue(missing, 0).await.unwrap();
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!((report.processed, report.errors.len()), (1, 1));
    let refused = s.start(LINEAR, "run 5k").await;
    let refusing = runner
        .clone()
        .ledger_for(|_| async { Err(troupekit_core::error::CoreError::NotFound(PLANTED.into())) });
    let report = refusing.tick(TickOptions::default()).await.unwrap();
    assert!(report.errors[0].contains(PLANTED), "{report:?}");
    let lost = s.start(LINEAR, "run 5k").await;
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    s.queue.complete(&lease).await.unwrap();
    assert_eq!(runner.process(&lease).await.unwrap(), Processed::Lost);
    drop((runner, refusing));
    let log = log_text(&dir);
    assert!(!log.contains(PLANTED), "{log}");
    let traces = runner_traces(&log);
    let jobs = job_spans(&traces.concat());
    let info = std::env::var("TROUPEKIT_LOG").unwrap() == "info";
    let logged = if info { 3 } else { 2 };
    assert_eq!((traces.len(), jobs.len()), (logged, logged), "{log}");
    let end = |id: RunId| {
        let found = jobs.iter().find(|(run, _)| *run == id.to_string());
        found.expect("every job has a span").1.clone()
    };
    for (failed, why) in [(missing, "no_checkpoint"), (refused, "not_found")] {
        assert_eq!(end(failed)["level"], "error", "{log}");
        assert_eq!(end(failed)["err"], "job failed", "{log}");
        assert_eq!(end(failed)["fields"]["reason"], why, "{log}");
    }
    if info {
        assert_eq!(end(lost)["fields"]["outcome"], "lost", "{log}");
    }
}

#[tokio::test]
async fn a_runner_with_the_log_unset_writes_its_log_at_info() {
    let Some(_) = log_child() else {
        let name = "runner::a_runner_with_the_log_unset_writes_its_log_at_info";
        let dir = in_logging_child(name, None);
        let log = log_text(&dir);
        assert!(log.contains("\"level\":\"info\""), "{log}");
        assert!(!log.contains("\"level\":\"debug\""), "{log}");
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    s.start(LINEAR, "run 5k").await;
    let report = s.runner().tick(TickOptions::default()).await.unwrap();
    assert_eq!((report.processed, report.errors.len()), (3, 0));
}

/// `lines` without what differs between two processes: times, timing fields
/// and the trace id are dropped, and span ids, which count up process wide, and run ids
/// become the order in which they first appear.
fn comparable(mut lines: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut spans = vec![json!(0)];
    let mut runs = Vec::new();
    let ordinal = |seen: &mut Vec<serde_json::Value>, value: &mut serde_json::Value| {
        let at = seen.iter().position(|v| v == value).unwrap_or_else(|| {
            seen.push(value.clone());
            seen.len() - 1
        });
        *value = json!(at);
    };
    for line in &mut lines {
        let line = line.as_object_mut().unwrap();
        for volatile in ["trace", "ts_us", "dur_us", "started_us"] {
            line.remove(volatile);
        }
        for key in ["parent", "span"] {
            if let Some(id) = line.get_mut(key) {
                ordinal(&mut spans, id);
            }
        }
        if let Some(fields) = line.get_mut("fields").and_then(|f| f.as_object_mut()) {
            fields.retain(|key, _| !key.ends_with("_us"));
            if let Some(run) = fields.get_mut("run") {
                ordinal(&mut runs, run);
            }
        }
    }
    lines
}

#[tokio::test]
async fn a_job_writes_the_same_trace_file_with_the_log_on_and_off() {
    use troupekit_trace::{TraceSet, TraceSpec};
    let Some(dir) = log_child() else {
        let name = "runner::a_job_writes_the_same_trace_file_with_the_log_on_and_off";
        let [off, on] = ["off", "info"].map(|level| {
            let dir = in_logging_child(name, Some(level));
            let text = std::fs::read_to_string(dir.join("trace.jsonl")).unwrap();
            let id = std::fs::read_to_string(dir.join("run-id")).unwrap();
            let lines = comparable(records(&text.replace(&id, "RUN")));
            assert_eq!(log_text(&dir).contains("graph.job"), level == "info");
            std::fs::remove_dir_all(dir).unwrap();
            lines
        });
        assert!(off.iter().any(|l| l["name"] == "graph.step"), "{off:?}");
        assert_eq!(off, on);
        return;
    };
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let spec = TraceSpec::new(TraceSet::all()).with_file("trace.jsonl");
    let run = linear_run(s.io.as_ref(), spec).await;
    std::fs::write(dir.join("run-id"), run.run_id().to_string()).unwrap();
    let runner = s.runner();
    runner.enqueue(&run).await.unwrap();
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!((report.processed, report.errors.len()), (3, 0));
}

fn failing_model() -> troupekit_graph::testing::FnModel {
    use troupekit_core::error::{ProviderError, ProviderErrorKind};
    use troupekit_core::message::Role;
    troupekit_graph::testing::FnModel::new("fake/m", |req| {
        let asked = req.messages.iter().rev().find(|m| m.role == Role::User);
        let asked = asked.map(|m| m.text_content()).unwrap_or_default();
        assert!(!asked.contains("explode"), "planted-panic");
        if asked.contains("locked out") {
            return Err(ProviderError::new(
                ProviderErrorKind::Auth,
                "planted-model-error",
            ));
        }
        troupekit_graph::testing::text_reply(r#"{"steps": ["warm up", "run"]}"#, 10)
    })
}

fn planted_tools() -> troupekit_tools::ToolRegistry {
    let mut tools = troupekit_tools::ToolRegistry::new();
    let tool = troupekit_graph::testing::FnTool::new("save_plan", |_, _| async {
        Ok::<_, troupekit_tools::ToolError>(troupekit_tools::ToolOutput::error(
            "planted-tool-error",
        ))
    });
    tools.register(tool).unwrap();
    tools
}

#[tokio::test]
async fn a_failed_job_says_why_in_the_log_without_its_error_text() {
    let Some(dir) = log_child() else {
        let name = "runner::a_failed_job_says_why_in_the_log_without_its_error_text";
        std::fs::remove_dir_all(in_logging_child(name, Some("error"))).unwrap();
        return;
    };
    let s = stack(failing_model(), planted_tools());
    let runner = s.runner();
    let model = s.start(LINEAR, "planted prompt, locked out").await;
    let tool = s.start(LINEAR, "planted prompt").await;
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!((report.processed, report.errors.len()), (4, 0));
    let stored = s.start(LINEAR, "planted prompt").await;
    let broken = runner.clone().ledger_for(|_| async {
        Err(troupekit_core::error::CoreError::Store(
            "planted-store-error".into(),
        ))
    });
    broken.tick(TickOptions::default()).await.unwrap();
    let capped = s.start(LINEAR, "planted prompt").await;
    for _ in 0..5 {
        assert_eq!(s.queue.claim_due(1, 1).await.unwrap()[0].run_id, capped);
        s.clock.advance(2);
    }
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    assert!(runner.process(&lease).await.is_err());
    s.start(LINEAR, "planted prompt, explode").await;
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    drop((runner, broken));
    let log = log_text(&dir);
    assert!(!log.contains("planted"), "{log}");
    let jobs = job_spans(&records(&log));
    let why = |id: RunId| {
        let failed = jobs
            .iter()
            .filter(|(run, end)| *run == id.to_string() && end["level"] == "error");
        let why: Vec<_> = failed
            .map(|(_, end)| end["fields"]["reason"].clone())
            .collect();
        why
    };
    assert_eq!(why(model), [json!("auth")], "{log}");
    assert_eq!(why(tool), [json!("tool_error")], "{log}");
    assert_eq!(why(stored), [json!("store")], "{log}");
    assert_eq!(why(capped), [json!("claim_cap")], "{log}");
    let mut steps = reasons(&log, "graph.step");
    steps.sort();
    assert_eq!(steps, ["auth", "tool_error"], "{log}");
    assert_eq!(reasons(&log, "tool.call"), ["tool_error"], "{log}");
    let panics: Vec<_> = records(&log)
        .into_iter()
        .filter(|r| r["name"] == "graph.job_panicked")
        .map(|r| (r["level"].clone(), r["fields"]["reason"].clone()))
        .collect();
    assert_eq!(panics, [(json!("error"), json!("panic"))], "{log}");
}

/// The reason of each `name` span of `log` that ended at level error.
fn reasons(log: &str, name: &str) -> Vec<String> {
    let records = records(log);
    records
        .iter()
        .filter(|start| start["t"] == "start" && start["name"] == name)
        .filter_map(|start| {
            records
                .iter()
                .find(|end| end["t"] == "end" && end["span"] == start["span"])
        })
        .filter(|end| end["level"] == "error")
        .map(|end| {
            end["fields"]["reason"]
                .as_str()
                .unwrap_or("none")
                .to_owned()
        })
        .collect()
}

/// Each failed `graph.job` in `sink` as the reason it was given.
fn failed_job_reasons(sink: &troupekit_trace::MemorySink) -> Vec<String> {
    let lines = records(&sink.lines().join("\n"));
    let jobs = lines
        .iter()
        .filter(|l| l["t"] == "start" && l["name"] == "graph.job");
    jobs.filter_map(|start| {
        let end = lines
            .iter()
            .find(|l| l["t"] == "end" && l["trace"] == start["trace"] && l["span"] == start["span"])
            .expect("a job span ends");
        (end["err"] == "job failed").then(|| end["fields"]["reason"].as_str().unwrap().to_owned())
    })
    .collect()
}

/// One tick under a tracer that writes to `sink`, then a clock step past
/// every owed backoff.
async fn traced_tick(s: &common::Stack, sink: &Arc<troupekit_trace::MemorySink>) {
    let tracer = troupekit_trace::Tracer::builder()
        .categories(troupekit_trace::TraceSet::all())
        .sink(sink.clone())
        .build()
        .unwrap();
    tracer
        .in_scope(s.runner().tick(TickOptions::default()))
        .await
        .unwrap();
    s.clock.advance(600_000);
}

/// Enqueues a linear graph of at most `max_steps` steps whose agent's cost
/// the ledger refuses, and ticks it until the run failed.
async fn failed_owing_graph(
    max_steps: u32,
    sink: &Arc<troupekit_trace::MemorySink>,
) -> (common::Stack, Arc<Downable>, RunId) {
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let (tools, _) = saving_tools(false);
    let s = common::stack_with_ledger(planner_model(), tools, ledger.clone());
    let text = format!("max_steps = {max_steps}{LINEAR}");
    let wf = troupekit_graph::Workflow::parse("test/wf.toml", &text).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let run = troupekit_graph::GraphRun::new(wf, input, owing_limits(), s.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    s.runner().enqueue(&run).await.unwrap();
    for _ in 0..40 {
        if matches!(s.saved(id).await.status(), GraphStatus::Failed { .. }) {
            break;
        }
        traced_tick(&s, sink).await;
    }
    assert!(s.saved(id).await.owes(), "the refused cost is owed");
    (s, ledger, id)
}

/// A failed run that keeps owing is logged failed by the claim that failed
/// it, then only by the claim that uses up its tries.
#[tokio::test]
async fn a_failed_graph_that_owes_is_logged_when_it_fails_and_when_its_tries_are_used_up() {
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let (s, _, id) = failed_owing_graph(200, &sink).await;
    for _ in 0..400 {
        if !matches!(s.queue.job(id), Some(JobState::Pending { .. })) {
            break;
        }
        traced_tick(&s, &sink).await;
    }
    assert!(matches!(s.queue.job(id), Some(JobState::Failed { .. })));
    let saved = s.saved(id).await;
    assert!(saved.steps() > 200, "claims added steps");
    assert_ne!(saved.failure_code(), "unrecorded_spend");
    assert_eq!(
        failed_job_reasons(&sink),
        [saved.failure_code(), "unrecorded_spend"]
    );
}

/// The claims that record an owed cost add steps past `max_steps`, which
/// does not change why the run failed.
#[tokio::test]
async fn a_failed_graph_keeps_its_reason_past_max_steps_once_its_debt_is_recorded() {
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let (s, ledger, id) = failed_owing_graph(10, &sink).await;
    for _ in 0..12 {
        traced_tick(&s, &sink).await;
    }
    assert!(s.saved(id).await.steps() > 10, "claims added steps");
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    traced_tick(&s, &sink).await;
    assert!(matches!(s.queue.job(id), Some(JobState::Failed { .. })));
    assert_eq!(
        failed_job_reasons(&sink),
        ["retries_exhausted", "retries_exhausted"],
        "once by the claim that failed the run, once by the one that failed the job"
    );
}

/// The level and reason of each `graph.job_panicked` record of `text`.
fn panic_records(text: &str) -> Vec<(serde_json::Value, serde_json::Value)> {
    let records = records(text).into_iter();
    let panics = records.filter(|r| r["name"] == "graph.job_panicked");
    panics
        .map(|r| (r["level"].clone(), r["fields"]["reason"].clone()))
        .collect()
}

fn memory_tracer() -> (troupekit_trace::Tracer, Arc<troupekit_trace::MemorySink>) {
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .categories(troupekit_trace::TraceSet::all())
        .sink(sink.clone())
        .build()
        .unwrap();
    (tracer, sink)
}

#[tokio::test]
async fn a_panicked_job_is_recorded_as_failed_in_the_callers_scope() {
    let (tools, _) = saving_tools(false);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s = stack(panicking_model("boom", calls), tools);
    s.start(LINEAR, "run 5k").await;
    let (tracer, sink) = memory_tracer();
    let report = tracer
        .in_scope(s.runner().tick(TickOptions::default()))
        .await
        .unwrap();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert_eq!(failed_job_reasons(&sink), ["panic"]);
    let text = sink.lines().join("\n");
    assert_eq!(panic_records(&text), [(json!("error"), json!("panic"))]);
}

#[tokio::test]
async fn a_panicked_job_is_logged_as_failed_without_a_callers_scope() {
    let Some(dir) = log_child() else {
        let name = "runner::a_panicked_job_is_logged_as_failed_without_a_callers_scope";
        std::fs::remove_dir_all(in_logging_child(name, Some("error"))).unwrap();
        return;
    };
    let (tools, _) = saving_tools(false);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s = stack(panicking_model("boom", calls), tools);
    s.start(LINEAR, "run 5k").await;
    let runner = s.runner();
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.errors.len(), 1, "{report:?}");
    drop(runner);
    let log = log_text(&dir);
    let jobs = job_spans(&records(&log));
    let ends: Vec<_> = jobs
        .iter()
        .map(|(_, end)| (end["level"].clone(), end["fields"]["reason"].clone()))
        .collect();
    assert_eq!(ends, [(json!("error"), json!("panic"))], "{log}");
    assert_eq!(panic_records(&log), [(json!("error"), json!("panic"))]);
}

/// A runtime shutdown drops the step task, so its job did not succeed.
#[test]
fn a_job_cancelled_by_a_runtime_shutdown_is_recorded_as_failed() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut tools = troupekit_tools::ToolRegistry::new();
    let signal = entered.clone();
    tools
        .register(troupekit_graph::testing::FnTool::new("t", move |_, _| {
            let signal = signal.clone();
            async move {
                signal.notify_one();
                std::future::pending().await
            }
        }))
        .unwrap();
    let s = stack(planner_model(), tools);
    let (tracer, sink) = memory_tracer();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let wf = troupekit_graph::Workflow::parse("test/wf.toml", ONE_TOOL).unwrap();
        let limits = troupekit_agent::Limits::default();
        let run = troupekit_graph::GraphRun::new(wf, Default::default(), limits, s.io.as_ref());
        s.runner().enqueue(&run.await.unwrap()).await.unwrap();
        let runner = s.runner();
        let tick = async move { runner.tick(TickOptions::default()).await };
        let _ticking = tokio::spawn(tracer.in_scope(tick));
        entered.notified().await;
    });
    drop(runtime);
    assert_eq!(failed_job_reasons(&sink), ["cancelled"]);
}

/// A queue that claims nothing. Each claim takes the next step of its
/// script, which moves the clock on and names the error to answer with; a
/// spent script shuts the worker down.
struct Scripted {
    clock: Arc<troupekit_core::clock::FixedClock>,
    script: std::sync::Mutex<std::collections::VecDeque<(i64, &'static str)>>,
    shutdown: watch::Sender<bool>,
}

#[async_trait::async_trait]
impl JobQueue for Scripted {
    async fn enqueue(&self, _: RunId, _: i64) -> Result<(), CoreError> {
        Ok(())
    }
    async fn claim_due(&self, _: usize, _: i64) -> Result<Vec<Lease>, CoreError> {
        let Some((advance, error)) = self.script.lock().unwrap().pop_front() else {
            self.shutdown.send(true).unwrap();
            return Ok(Vec::new());
        };
        self.clock.advance(advance);
        match error {
            "store" => Err(CoreError::Store("planted-queue-text".into())),
            "not_found" => Err(CoreError::NotFound("planted-queue-text".into())),
            _ => Ok(Vec::new()),
        }
    }
    async fn complete(&self, _: &Lease) -> Result<(), CoreError> {
        Ok(())
    }
    async fn fail(&self, _: &Lease, _: &str) -> Result<(), CoreError> {
        Ok(())
    }
    async fn retry(&self, _: &Lease, _: i64) -> Result<(), CoreError> {
        Ok(())
    }
    async fn reschedule(&self, _: &Lease, _: i64) -> Result<(), CoreError> {
        Ok(())
    }
    async fn claim(
        &self,
        _: RunId,
        _: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        Ok(None)
    }
}

/// Runs `work` outside any trace scope over a queue that answers as
/// `script`, until the script is spent.
async fn work_through(script: Vec<(i64, &'static str)>) {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    let (shutdown, stopped) = watch::channel(false);
    let queue = Scripted {
        clock: s.clock.clone(),
        script: std::sync::Mutex::new(script.into()),
        shutdown,
    };
    let runner = Runner::new(Arc::new(queue), s.checkpoints.clone(), s.io.clone());
    let opts = WorkOptions {
        tick: TickOptions::default(),
        idle_ms: 0,
    };
    runner.work(opts, stopped).await;
}

#[tokio::test]
async fn an_idle_worker_over_a_healthy_queue_writes_no_log_file() {
    let Some(_) = log_child() else {
        let name = "runner::an_idle_worker_over_a_healthy_queue_writes_no_log_file";
        let dir = in_logging_child(name, Some("debug"));
        assert!(!dir.join("logs").exists(), "{}", log_text(&dir));
        std::fs::remove_dir_all(dir).unwrap();
        return;
    };
    work_through(vec![(1_000, ""); 500]).await;
}

#[tokio::test]
async fn a_queue_that_stays_down_is_logged_at_a_bounded_rate() {
    let Some(_) = log_child() else {
        let name = "runner::a_queue_that_stays_down_is_logged_at_a_bounded_rate";
        let dir = in_logging_child(name, Some("info"));
        let log = log_text(&dir);
        std::fs::remove_dir_all(dir).unwrap();
        assert!(!log.contains("planted"), "{log}");
        let said: Vec<_> = records(&log)
            .into_iter()
            .filter(|l| !["header", "footer"].contains(&l["t"].as_str().unwrap()))
            .map(|l| {
                (
                    l["name"].clone(),
                    l["level"].clone(),
                    l["fields"]["reason"].clone(),
                )
            })
            .collect();
        let failed = |why: &str| (json!("queue.claim_failed"), json!("error"), json!(why));
        let recovered = (json!("queue.claim_recovered"), json!("warn"), json!(null));
        let expected = [
            failed("store"),
            failed("store"),
            failed("not_found"),
            recovered.clone(),
            failed("store"),
            recovered,
        ];
        assert_eq!(said, expected, "{log}");
        return;
    };
    let mut script = vec![(1_000, "store"); 290];
    script.push((10_000, "store"));
    script.extend(vec![(1_000, "store"); 100]);
    script.extend(vec![(1_000, "not_found"); 50]);
    script.extend(vec![(1_000, ""); 50]);
    for _ in 0..50 {
        script.extend([(100, "not_found"), (100, "")]);
    }
    script.push((300_000, "store"));
    script.push((1_000, ""));
    work_through(script).await;
}

#[tokio::test]
async fn a_failed_job_keeps_error_text_out_of_the_trace_with_content_off() {
    let (tools, _) = saving_tools(false);
    let s = stack(planner_model(), tools);
    s.queue.enqueue(RunId::new(), 0).await.unwrap();
    let lease = s.queue.claim_due(1, 60_000).await.unwrap().remove(0);
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .sink(sink.clone())
        .build()
        .unwrap();
    let error = tracer
        .in_scope(async { s.runner().process(&lease).await.unwrap_err().to_string() })
        .await;
    drop(tracer);
    let records: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let failed: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["t"] == "end" && r["ok"] == false)
        .collect();
    assert_eq!(failed.len(), 1, "{records:?}");
    assert_eq!(failed[0]["err"], "job failed");
    assert_eq!(failed[0]["fields"]["error"]["bytes"], error.len());
    assert!(
        sink.lines().iter().all(|l| !l.contains(&error)),
        "the job error text reached a trace with content off"
    );
}
