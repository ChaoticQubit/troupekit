use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit_agent::{Limits, MemorySource, PersonaLoader, SimpleIo, VecSink};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore};
use troupekit_graph::testing::{FnModel, GatedTool, text_reply};
use troupekit_graph::{GraphError, GraphOutcome, GraphRun, SimpleGraphIo, Stop, Workflow};
use troupekit_providers::Price;
use troupekit_tools::{ToolOutput, ToolRegistry};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

#[derive(Default)]
pub(crate) struct Store {
    cps: Mutex<Vec<Checkpoint>>,
    pub(crate) writes: Mutex<BTreeMap<(RunId, u64, u32), BranchWrite>>,
    whole_steps_only: bool,
    fail_writes: AtomicBool,
}

impl Store {
    fn whole_steps_only() -> Store {
        Store {
            whole_steps_only: true,
            ..Store::default()
        }
    }

    pub(crate) fn has(&self, run: RunId, step: u64, branch: u32) -> bool {
        self.writes
            .lock()
            .unwrap()
            .contains_key(&(run, step, branch))
    }

    fn put(&self, run: RunId, step: u64, write: BranchWrite) {
        self.writes
            .lock()
            .unwrap()
            .insert((run, step, write.branch()), write);
    }

    fn take(&self, run: RunId, step: u64, branch: u32) -> BranchWrite {
        self.writes
            .lock()
            .unwrap()
            .remove(&(run, step, branch))
            .unwrap()
    }
}

#[async_trait]
impl CheckpointStore for Store {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        let mut cps = self.cps.lock().unwrap();
        let last = cps
            .iter()
            .filter(|c| c.run_id == cp.run_id)
            .map(|c| c.step)
            .max();
        let expected = last.map_or(0, |s| s + 1);
        if cp.step != expected {
            return Err(CoreError::Conflict {
                expected,
                actual: cp.step,
            });
        }
        cps.push(cp);
        Ok(())
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let cps = self.cps.lock().unwrap();
        Ok(cps
            .iter()
            .filter(|c| c.run_id == run_id)
            .max_by_key(|c| c.step)
            .cloned())
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        if self.whole_steps_only {
            return Ok(false);
        }
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(CoreError::Store("disk full".into()));
        }
        let mut writes = self.writes.lock().unwrap();
        match writes.get(&(run_id, step, write.branch())) {
            Some(kept) if kept == &write => Ok(true),
            Some(_) => Err(CoreError::Conflict {
                expected: step,
                actual: step,
            }),
            None => {
                writes.insert((run_id, step, write.branch()), write);
                Ok(true)
            }
        }
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        let writes = self.writes.lock().unwrap();
        Ok(writes
            .iter()
            .filter(|((r, s, _), _)| *r == run_id && *s == step)
            .map(|(_, w)| w.clone())
            .collect())
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        let mut writes = self.writes.lock().unwrap();
        let before = writes.len();
        writes.retain(|(r, s, _), _| *r != run_id || *s >= below);
        Ok((before - writes.len()) as u64)
    }
}

const FAN: &str = "name = 'fan'\nstart = 's'\n[state]\nseed = 'string'\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'a'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

const AGENT_FAN: &str = "name = 'fan'\nstart = 's'\n[state]\nseed = 'string'\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nreads = ['seed']\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// Awaits `f` for at most 10 seconds. On timeout panics with `what` and
/// the state `report` describes, so a lost wake-up fails the test with a
/// reason instead of hanging it. Returns the output of `f`.
pub(crate) async fn bounded<F: Future>(
    what: &str,
    report: impl FnOnce() -> String,
    f: F,
) -> F::Output {
    match tokio::time::timeout(Duration::from_secs(10), f).await {
        Ok(out) => out,
        Err(_) => panic!("{what} did not finish in 10s: {}", report()),
    }
}

fn io(gates: &GatedTool, model: Arc<FnModel>) -> SimpleGraphIo {
    io_events(gates, model).0
}

fn io_events(gates: &GatedTool, model: Arc<FnModel>) -> (SimpleGraphIo, Arc<VecSink>) {
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("s", |_| ToolOutput::text("seeded")))
        .unwrap();
    let a_calls = Arc::new(AtomicUsize::new(0));
    tools
        .register(gates.tool("a", move |_| {
            let n = a_calls.fetch_add(1, Ordering::SeqCst) + 1;
            ToolOutput::text(format!("a{n}"))
        }))
        .unwrap();
    tools
        .register(gates.tool("b", |_| ToolOutput::text("b")))
        .unwrap();
    let sink = Arc::new(VecSink::default());
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.events = sink.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [(
            "writer.toml".to_string(),
            "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n".to_string(),
        )],
    ))]);
    (SimpleGraphIo::new(Arc::new(agent), personas), sink)
}

fn model() -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", |_| text_reply("written", 10)))
}

async fn started(text: &str, io: &SimpleGraphIo, store: &Store, gates: &GatedTool) -> GraphRun {
    let workflow = Workflow::parse("test/fan.toml", text).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), Limits::default(), io)
        .await
        .unwrap();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    assert_eq!(
        run.step_durable(io, store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    assert_eq!(run.steps(), 1);
    run
}

async fn crash_after_branch_a(
    text: &str,
    io: &SimpleGraphIo,
    store: &Store,
    gates: &GatedTool,
) -> RunId {
    let mut run = started(text, io, store, gates).await;
    let id = run.run_id();
    gates.open("a");
    let a_kept = async {
        while !store.has(id, 2, 0) {
            tokio::task::yield_now().await;
        }
    };
    let report = || {
        let marks: Vec<_> = store.writes.lock().unwrap().keys().copied().collect();
        format!("a finished: {:?}, marks: {marks:?}", gates.finished())
    };
    bounded("the first durable mark", report, async {
        tokio::select! {
            biased;
            out = run.step_durable(io, store) => panic!("the step must not finish while b waits: {out:?}"),
            () = a_kept => {}
        }
    })
    .await;
    assert!(!store.has(id, 2, 1), "b never finished");
    id
}

async fn drive(run: &mut GraphRun, io: &SimpleGraphIo, store: &Store) -> GraphOutcome {
    for _ in 0..30 {
        let out = run.step_durable(io, store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        if out != GraphOutcome::Continue {
            return out;
        }
    }
    panic!("run did not settle in 30 steps");
}

fn done(out: GraphOutcome) -> Map<String, Value> {
    let GraphOutcome::Done(state) = out else {
        panic!("run finishes: {out:?}");
    };
    state
}

#[tokio::test]
async fn finished_branch_is_written_before_siblings_finish() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let mut run = started(FAN, &io, &store, &gates).await;
    let id = run.run_id();
    let opener = async {
        gates.open("a");
        while !store.has(id, 2, 0) {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            gates.in_flight("b"),
            1,
            "b still runs when a's write is kept"
        );
        assert!(!store.has(id, 2, 1));
        gates.open("b");
    };
    let report = || format!("finished: {:?}", gates.finished());
    let (out, ()) = bounded("the early-save run", report, async {
        tokio::join!(drive(&mut run, &io, &store), opener)
    })
    .await;
    let state = done(out);
    assert_eq!((&state["x"], &state["y"]), (&json!("a1"), &json!("b")));
    assert!(store.has(id, 2, 1));
}

#[tokio::test]
async fn restore_applies_writes_and_reruns_only_unfinished_branches() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    assert_eq!(run.steps(), 1);
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(gates.calls("a").len(), 1, "a ran once");
    assert_eq!(gates.calls("b").len(), 2, "b ran again");
    assert_eq!((&state["x"], &state["y"]), (&json!("a1"), &json!("b")));
}

#[tokio::test]
async fn rerun_keeps_idempotency_keys_of_unfinished_branches() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    done(drive(&mut run, &io, &store).await);
    let keys = gates.calls("b");
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], Some(format!("{id}:2:1")));
    assert_eq!(keys[0], keys[1]);
}

#[tokio::test]
async fn crash_stop_and_retry_keep_the_unfinished_tool_key() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    for stop in [Stop::Cancelled, Stop::TimeLimit { limit_ms: 1 }] {
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        run.stop(stop).unwrap();
        store.save(run.checkpoint()).await.unwrap();
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        run.retry(None).unwrap();
        store.save(run.checkpoint()).await.unwrap();
    }
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    done(drive(&mut run, &io, &store).await);
    assert_eq!(gates.calls("a").len(), 1);
    let key = Some(format!("{id}:2:1"));
    assert_eq!(gates.calls("b"), [key.clone(), key]);
}

#[tokio::test]
async fn agent_branch_model_call_is_not_billed_twice() {
    let straight_model = model();
    let (store, gates) = (Store::default(), GatedTool::new());
    let io_straight = io(&gates, straight_model.clone());
    for name in ["a", "b"] {
        gates.open(name);
    }
    let mut run = started(AGENT_FAN, &io_straight, &store, &gates).await;
    let straight = done(drive(&mut run, &io_straight, &store).await);

    let crashed_model = model();
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, crashed_model.clone());
    let id = crash_after_branch_a(AGENT_FAN, &io, &store, &gates).await;
    let calls_at_crash = crashed_model.calls();
    assert!(
        calls_at_crash >= 1,
        "the agent called its model before the crash"
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        crashed_model.calls(),
        straight_model.calls(),
        "no model call repeats"
    );
    assert_eq!(state["x"], straight["x"]);
    assert_eq!(run.usage().input_tokens, 10 * straight_model.calls() as u64);
}

#[tokio::test]
async fn write_for_another_node_is_refused() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    store.put(
        id,
        2,
        BranchWrite::new(1, "zz", json!({"kind": "tool", "output": "forged"})),
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    let err = run.step_durable(&io, &store).await.unwrap_err();
    assert!(
        matches!(&err, GraphError::Checkpoint(m) if m.contains("node `zz`")),
        "{err}"
    );
    assert_eq!(
        gates.calls("a").len(),
        1,
        "no tool runs for a refused write"
    );
    assert_eq!(
        gates.calls("b").len(),
        1,
        "no tool runs for a refused write"
    );
}

#[tokio::test]
async fn writes_of_an_older_step_are_ignored() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let kept = store.take(id, 2, 0);
    store.put(id, 1, kept);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        2,
        "a write of step 1 never applies to step 2"
    );
    assert_eq!(state["x"], json!("a2"));
}

#[tokio::test]
async fn store_without_branch_writes_falls_back_to_whole_steps() {
    let (store, gates) = (Store::whole_steps_only(), GatedTool::new());
    for name in ["s", "a", "b"] {
        gates.open(name);
    }
    let (plain_io, durable_io) = (io(&gates, model()), io(&gates, model()));
    let workflow = Workflow::parse("test/fan.toml", FAN).unwrap();
    let mut plain = GraphRun::new(workflow, Map::new(), Limits::default(), &plain_io)
        .await
        .unwrap();
    let mut durable = plain.clone();
    for _ in 0..30 {
        let a = plain.step(&plain_io).await;
        let b = durable.step_durable(&durable_io, &store).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(plain.checkpoint(), durable.checkpoint());
        if a != GraphOutcome::Continue {
            break;
        }
    }
    assert!(store.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn save_branch_error_finishes_the_step_and_returns_store_error() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let mut run = started(FAN, &io, &store, &gates).await;
    store.fail_writes.store(true, Ordering::SeqCst);
    gates.open("a");
    gates.open("b");
    let err = run.step_durable(&io, &store).await.unwrap_err();
    assert!(
        matches!(err, GraphError::Store(CoreError::Store(_))),
        "{err}"
    );
    let mut finished = gates.finished();
    finished.sort();
    assert_eq!(
        finished,
        vec!["a", "b", "s"],
        "every branch of the step finished"
    );
}

#[tokio::test]
async fn second_write_for_the_same_branch_conflicts() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let latest = store.latest(id).await.unwrap().unwrap();
    let mut wrong = GraphRun::from_checkpoint(&latest).unwrap();
    gates.open("b");
    let err = wrong.step_durable(&io, &store).await.unwrap_err();
    assert!(
        matches!(err, GraphError::Store(CoreError::Conflict { .. })),
        "{err}"
    );
    assert_eq!(
        gates.calls("a").len(),
        2,
        "reloading from the checkpoint re-ran a"
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(gates.calls("a").len(), 2, "restore applies a's kept write");
    assert_eq!(state["x"], json!("a1"), "the first durable result wins");
}

#[tokio::test]
async fn plain_step_drops_kept_writes() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    loop {
        let out = run.step(&io).await;
        if out != GraphOutcome::Continue {
            done(out);
            break;
        }
    }
    assert_eq!(
        gates.calls("a").len(),
        2,
        "plain step keeps the 0.1 behaviour"
    );
}

#[tokio::test]
async fn restored_step_never_reuses_an_emitted_seq() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let (io, sink) = io_events(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let seen = sink.events();
    let seen_max = seen
        .iter()
        .map(|e| e.seq)
        .max()
        .expect("the crashed step emitted events");
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    done(drive(&mut run, &io, &store).await);
    let after: Vec<u64> = sink.events()[seen.len()..].iter().map(|e| e.seq).collect();
    assert!(!after.is_empty());
    assert!(
        after.iter().all(|seq| *seq > seen_max),
        "events after restore {after:?} reuse a seq up to {seen_max}"
    );
}

#[tokio::test]
async fn second_restore_never_reuses_a_seq_of_the_first_restored_attempt() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let (io, sink) = io_events(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    let b_restarted = async {
        while gates.calls("b").len() < 2 {
            tokio::task::yield_now().await;
        }
    };
    let report = || format!("b calls: {}", gates.calls("b").len());
    bounded("the restored attempt", report, async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("b is still closed: {out:?}"),
            () = b_restarted => {}
        }
    })
    .await;
    drop(run);
    let seen = sink.events();
    let seen_max = seen.iter().map(|e| e.seq).max().unwrap();
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    done(drive(&mut run, &io, &store).await);
    let after: Vec<u64> = sink.events()[seen.len()..].iter().map(|e| e.seq).collect();
    assert!(!after.is_empty());
    assert!(
        after.iter().all(|seq| *seq > seen_max),
        "events after the second restore {after:?} reuse a seq up to {seen_max}"
    );
    assert_eq!(gates.calls("a").len(), 1, "a's kept write still applies");
}

#[tokio::test]
async fn seq_reservation_that_cannot_be_kept_runs_nothing() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    store.fail_writes.store(true, Ordering::SeqCst);
    gates.open("b");
    let err = run.step_durable(&io, &store).await.unwrap_err();
    assert!(
        matches!(err, GraphError::Store(CoreError::Store(_))),
        "{err}"
    );
    assert_eq!(
        gates.calls("b").len(),
        1,
        "no branch runs before the seq range is kept"
    );
}

#[tokio::test]
async fn whole_steps_store_keeps_the_0_1_seq_after_restore() {
    let (store, gates) = (Store::whole_steps_only(), GatedTool::new());
    for name in ["s", "a", "b"] {
        gates.open(name);
    }
    let (io, sink) = io_events(&gates, model());
    let mut run = started(FAN, &io, &store, &gates).await;
    let id = run.run_id();
    drop(run);
    let before = sink.events().len();
    let next = sink.events().iter().map(|e| e.seq).max().unwrap() + 1;
    run = GraphRun::restore(&store, id).await.unwrap();
    let out = run.step_durable(&io, &store).await.unwrap();
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    let after: Vec<u64> = sink.events()[before..].iter().map(|e| e.seq).collect();
    assert_eq!(
        after.first(),
        Some(&next),
        "an unkept reservation is not used: {after:?}"
    );
    assert_eq!(after, (next..next + after.len() as u64).collect::<Vec<_>>());
}

fn swap_run_ids(v: &mut serde_json::Value, to: &str) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if k == "run_id" && x.is_string() {
                    *x = json!(to);
                } else {
                    swap_run_ids(x, to);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| swap_run_ids(x, to)),
        _ => {}
    }
}

#[tokio::test]
async fn kept_agent_run_of_another_run_is_refused() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(AGENT_FAN, &io, &store, &gates).await;
    let kept = store.take(id, 2, 0);
    assert_eq!(kept.node(), "a", "branch 0 is the agent branch");
    let mut value = kept.write().clone();
    swap_run_ids(&mut value, &RunId::new().to_string());
    store.put(id, 2, BranchWrite::new(0, "a", value));
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    let err = run.step_durable(&io, &store).await.unwrap_err();
    assert!(
        matches!(&err, GraphError::Checkpoint(m) if m.contains("not this branch's agent run")),
        "{err}"
    );
}

struct WithFlows {
    inner: SimpleGraphIo,
    kid: &'static str,
}

#[async_trait]
impl troupekit_graph::GraphIo for WithFlows {
    fn agent(&self) -> &dyn troupekit_agent::AgentIo {
        self.inner.agent()
    }

    async fn persona(
        &self,
        name: &str,
    ) -> Result<troupekit_agent::Persona, troupekit_agent::AgentError> {
        self.inner.persona(name).await
    }

    fn conditions(&self) -> &troupekit_graph::Conditions {
        self.inner.conditions()
    }

    async fn flow(&self, name: &str) -> Result<troupekit_graph::Flow, GraphError> {
        assert_eq!(name, "kid");
        troupekit_graph::Flow::parse("test/kid.toml", self.kid)
            .map_err(|e| GraphError::Setup(e.to_string()))
    }
}

const SUB_FAN: &str = "name = 'fan'\nstart = 's'\n[state]\nseed = 'string'\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

const KID: &str = "name = 'kid'\nstart = 'k'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'k'\nkind = 'tool'\ntool = 'a'\nwrites = 'out'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k'\nto = 'e'\n";

#[tokio::test]
async fn child_progress_in_a_durable_step_is_kept_across_a_crash() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = WithFlows {
        inner: io(&gates, model()),
        kid: KID,
    };
    let flow = troupekit_graph::Flow::parse("test/fan.toml", SUB_FAN).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    gates.open("a");
    let kept = async {
        while !store.has(id, 2, 0) {
            tokio::task::yield_now().await;
        }
    };
    let report = || format!("a finished: {:?}", gates.finished());
    bounded("the child's durable mark", report, async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while b waits: {out:?}"),
            () = kept => {}
        }
    })
    .await;
    drop(run);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "the child's tool ran before the crash"
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    let mut out = GraphOutcome::Continue;
    for _ in 0..30 {
        out = run.step_durable(&io, &store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        if out != GraphOutcome::Continue {
            break;
        }
    }
    let GraphOutcome::Done(state) = out else {
        panic!("{out:?}");
    };
    assert_eq!(
        gates.calls("a").len(),
        1,
        "the child's tool does not re-run"
    );
    assert_eq!(state["x"], json!("a1"));
}

const SUB_LINE: &str = "name = 'line'\nstart = 's'\n[state]\nseed = 'string'\nx = 'string'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'f'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'f'\n[[edges]]\nfrom = 'f'\nto = 'e'\n";

const KID_FAN: &str = "name = 'kid'\nstart = 'p'\n[state]\nseed = 'string?'\nout = 'string?'\nother = 'string?'\n[[nodes]]\nid = 'p'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'ka'\nkind = 'tool'\ntool = 'a'\nwrites = 'out'\n[[nodes]]\nid = 'kb'\nkind = 'tool'\ntool = 'b'\nwrites = 'other'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'p'\nto = 'ka'\n[[edges]]\nfrom = 'p'\nto = 'kb'\n[[edges]]\nfrom = 'ka'\nto = 'j'\n[[edges]]\nfrom = 'kb'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// Runs SUB_LINE until its child, a KID_FAN, has kept branch `ka` of its
/// fan-out step while `kb` still waits, then drops the run as a crash
/// would. Returns the parent run id.
async fn crash_inside_child(io: &WithFlows, store: &Store, gates: &GatedTool) -> RunId {
    let flow = troupekit_graph::Flow::parse("test/line.toml", SUB_LINE).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    for _ in 0..4 {
        let out = run.step_durable(io, store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        assert_eq!(out, GraphOutcome::Continue);
        if gates.calls("s").len() == 2 {
            break;
        }
    }
    assert_eq!(
        gates.calls("s").len(),
        2,
        "the parent and the child seed ran"
    );
    gates.open("a");
    let child_kept = || {
        store
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|((run, _, _), w)| *run != id && w.node() == "ka")
    };
    let report = || format!("a finished: {:?}", gates.finished());
    bounded("the child branch's durable mark", report, async {
        tokio::select! {
            biased;
            out = run.step_durable(io, store) => panic!("the step must not finish while kb waits: {out:?}"),
            () = async {
                while !child_kept() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
    })
    .await;
    drop(run);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "the child's ka ran before the crash"
    );
    id
}

#[tokio::test]
async fn finished_branch_of_a_multi_branch_child_step_is_kept_across_a_crash() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = WithFlows {
        inner: io(&gates, model()),
        kid: KID_FAN,
    };
    let id = crash_inside_child(&io, &store, &gates).await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    let mut out = GraphOutcome::Continue;
    for _ in 0..30 {
        out = run.step_durable(&io, &store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        if out != GraphOutcome::Continue {
            break;
        }
    }
    let GraphOutcome::Done(state) = out else {
        panic!("{out:?}");
    };
    assert_eq!(
        gates.calls("a").len(),
        1,
        "the child's finished branch does not re-run"
    );
    assert_eq!(
        gates.calls("b").len(),
        2,
        "the child's cut branch runs again"
    );
    assert_eq!(state["x"], json!("a1"));
}

#[tokio::test]
async fn kept_write_refused_inside_a_child_step_has_an_escape() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = WithFlows {
        inner: io(&gates, model()),
        kid: KID_FAN,
    };
    let id = crash_inside_child(&io, &store, &gates).await;
    let (child, step, branch) = store
        .writes
        .lock()
        .unwrap()
        .iter()
        .find(|((run, _, _), w)| *run != id && w.node() == "ka")
        .map(|(key, _)| *key)
        .unwrap();
    let kept = store.take(child, step, branch);
    store.put(
        child,
        step,
        BranchWrite::new(branch, "zz", kept.write().clone()),
    );
    for attempt in 0..2 {
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        let err = run.step_durable(&io, &store).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Checkpoint(m) if m.contains("`zz`")),
            "attempt {attempt}: {err}"
        );
    }
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["f/zz".to_string()]);
    let mut run = restart(&store, &run).await;
    gates.open("b");
    let mut out = GraphOutcome::Continue;
    for _ in 0..30 {
        out = run.step_durable(&io, &store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        if out != GraphOutcome::Continue {
            break;
        }
    }
    let GraphOutcome::Done(state) = out else {
        panic!("{out:?}");
    };
    assert_eq!(
        gates.calls("a").len(),
        2,
        "the child's dropped result runs again"
    );
    assert!(state["x"].is_string(), "{state:?}");
}

#[tokio::test]
async fn kept_write_whose_slot_is_gone_is_traced_and_refused() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let mut run = started(HUMAN_FAN, &io, &store, &gates).await;
    let id = run.run_id();
    gates.open("a");
    run.step_durable(&io, &store).await.unwrap();
    let kept = store.take(id, 2, 0);
    assert_eq!(kept.node(), "a");
    let mut write = kept.write().clone();
    write["nth"] = json!(5);
    store.put(id, 2, BranchWrite::new(0, "a", write));
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .sink(sink.clone())
        .build()
        .unwrap();
    let err = tracer
        .in_scope(run.step_durable(&io, &store))
        .await
        .unwrap_err();
    drop(tracer);
    assert!(
        matches!(&err, GraphError::Checkpoint(m) if m.contains("`a`") && m.contains("no branch")),
        "{err}"
    );
    assert_eq!(gates.calls("a").len(), 1, "a refused step calls no tool");
    let dropped: Vec<Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|r| r["name"] == "graph.kept_dropped")
        .collect();
    assert_eq!(dropped.len(), 1, "one kept write had no live slot");
    assert_eq!(dropped[0]["cat"], "graphs");
    assert_eq!(dropped[0]["fields"]["node"], "a");
    assert_eq!(dropped[0]["fields"]["nth"], 5);
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["a".to_string()]);
    let mut run = restart(&store, &run).await;
    run.step_durable(&io, &store).await.unwrap();
    assert_eq!(
        gates.calls("a").len(),
        2,
        "a whose kept slot is gone runs again after the escape"
    );
}

fn spent(write: &mut Value, input_tokens: u64, cost_usd_micros: u64) {
    let finished = match write.get_mut("finished") {
        Some(f) => f,
        None => write,
    };
    finished["usage"] = json!({
        "input_tokens": input_tokens,
        "output_tokens": 0,
        "cost_usd_micros": cost_usd_micros,
    });
}

#[tokio::test]
async fn dropped_kept_results_keep_their_usage() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let mut run = started(HUMAN_FAN, &io, &store, &gates).await;
    let id = run.run_id();
    gates.open("a");
    run.step_durable(&io, &store).await.unwrap();
    let kept = store.take(id, 2, 0);
    assert_eq!(kept.node(), "a");
    let mut write = kept.write().clone();
    write["nth"] = json!(5);
    spent(&mut write, 40, 7_000);
    store.put(id, 2, BranchWrite::new(0, "a", write));
    let before = GraphRun::restore(&store, id).await.unwrap().usage();
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["a".to_string()]);
    assert_eq!(run.usage().cost_usd_micros, before.cost_usd_micros + 7_000);
    assert_eq!(run.usage().input_tokens, before.input_tokens + 40);
    let run = restart(&store, &run).await;
    assert_eq!(
        run.usage().cost_usd_micros,
        before.cost_usd_micros + 7_000,
        "the saved run keeps it"
    );
}

#[tokio::test]
async fn a_dropped_agent_result_counts_each_model_call_once() {
    let model = model();
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model.clone());
    let id = crash_after_branch_a(AGENT_FAN, &io, &store, &gates).await;
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["a".to_string()]);
    let mut run = restart(&store, &run).await;
    gates.open("b");
    done(drive(&mut run, &io, &store).await);
    let calls = u64::try_from(model.calls()).unwrap();
    assert_eq!(
        run.usage().input_tokens,
        10 * calls,
        "the dropped call and its re-run are each counted once"
    );
}

#[tokio::test]
async fn dropped_kept_results_of_a_child_keep_their_usage() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = WithFlows {
        inner: io(&gates, model()),
        kid: KID_FAN,
    };
    let id = crash_inside_child(&io, &store, &gates).await;
    let (child, step, branch) = store
        .writes
        .lock()
        .unwrap()
        .iter()
        .find(|((run, _, _), w)| *run != id && w.node() == "ka")
        .map(|(key, _)| *key)
        .unwrap();
    let kept = store.take(child, step, branch);
    let mut write = kept.write().clone();
    spent(&mut write, 40, 7_000);
    store.put(child, step, BranchWrite::new(branch, "zz", write));
    let before = GraphRun::restore(&store, id).await.unwrap().usage();
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["f/zz".to_string()]);
    assert_eq!(run.usage().cost_usd_micros, before.cost_usd_micros + 7_000);
    assert_eq!(run.usage().input_tokens, before.input_tokens + 40);
}

async fn restart(store: &Store, run: &GraphRun) -> GraphRun {
    store.save(run.checkpoint()).await.unwrap();
    GraphRun::restore(store, run.run_id()).await.unwrap()
}

async fn kept_once(change: impl FnOnce(&mut GraphRun)) {
    kept_once_loaded(true, change).await;
}

async fn kept_once_loaded(restored: bool, change: impl FnOnce(&mut GraphRun)) {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let id = crash_after_branch_a(FAN, &io, &store, &gates).await;
    let mut run = if restored {
        GraphRun::restore(&store, id).await.unwrap()
    } else {
        GraphRun::from_checkpoint(&store.latest(id).await.unwrap().unwrap()).unwrap()
    };
    change(&mut run);
    let mut run = restart(&store, &run).await;
    if run.stopped().is_some() {
        assert!(matches!(
            run.step_durable(&io, &store).await.unwrap(),
            GraphOutcome::Failed(_)
        ));
        run.retry(None).unwrap();
        run = restart(&store, &run).await;
    }
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept result is applied, not re-run"
    );
    assert_eq!(state["x"], json!("a1"));
}

#[tokio::test]
async fn kept_write_survives_edit_save_and_restart() {
    kept_once(|run| run.update_state("seed", json!("edited"), None).unwrap()).await;
}

#[tokio::test]
async fn kept_write_survives_an_edit_on_a_run_loaded_without_restore() {
    kept_once_loaded(false, |run| {
        run.update_state("seed", json!("edited"), None).unwrap()
    })
    .await;
}

#[tokio::test]
async fn kept_write_survives_a_budget_raise_on_a_run_loaded_without_restore() {
    kept_once_loaded(false, |run| run.raise_budget(Limits::default()).unwrap()).await;
}

#[tokio::test]
async fn kept_write_survives_budget_raise_save_and_restart() {
    kept_once(|run| run.raise_budget(Limits::default()).unwrap()).await;
}

#[tokio::test]
async fn kept_write_survives_stop_save_restart_and_retry() {
    kept_once(|run| run.stop(Stop::Cancelled).unwrap()).await;
}

const HUMAN_FAN: &str = "name = 'ask'\nstart = 's'\n[state]\nseed = 'string'\nx = 'string'\ny = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'a'\nwrites = 'x'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'question'\nwrites = 'y'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'h'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'h'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

#[tokio::test]
async fn kept_write_survives_human_answer_save_and_restart() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let mut run = started(HUMAN_FAN, &io, &store, &gates).await;
    let id = run.run_id();
    gates.open("a");
    run.step_durable(&io, &store).await.unwrap();
    assert!(
        store.has(id, 2, 0),
        "a's result is kept; the step's checkpoint is never saved"
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.resume("h", json!("yes")).unwrap();
    let mut run = restart(&store, &run).await;
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept result is applied, not re-run"
    );
    assert_eq!(state["x"], json!("a1"));
    assert_eq!(state["y"], json!("yes"));
}

#[tokio::test]
async fn edit_of_a_key_a_kept_result_writes_is_refused() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let mut run = started(HUMAN_FAN, &io, &store, &gates).await;
    let id = run.run_id();
    gates.open("a");
    run.step_durable(&io, &store).await.unwrap();
    assert!(store.has(id, 2, 0), "a's result is kept");
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    let steps = run.steps();
    let err = run.update_state("x", json!("edited"), None).unwrap_err();
    assert!(
        matches!(&err, GraphError::Resume(m) if m.contains("node `a`") && m.contains("kept result")),
        "{err}"
    );
    assert_eq!(run.steps(), steps, "a refused edit changes nothing");
    run.update_state("seed", json!("edited"), None).unwrap();
}

#[tokio::test]
async fn kept_write_refused_on_every_restore_has_an_escape() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let mut run = started(HUMAN_FAN, &io, &store, &gates).await;
    let id = run.run_id();
    gates.open("a");
    run.step_durable(&io, &store).await.unwrap();
    let kept = store.take(id, 2, 0);
    assert_eq!(kept.node(), "a");
    store.put(id, 2, BranchWrite::new(0, "h", kept.write().clone()));
    for attempt in 0..2 {
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        let err = run.step_durable(&io, &store).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Checkpoint(m) if m.contains("`h`")),
            "attempt {attempt}: {err}"
        );
    }
    let (mut run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["h".to_string()]);
    assert_eq!(run.steps(), 2, "the step moves past the dropped writes");
    assert!(run.kept_writes_from() > 2);
    store.save(run.checkpoint()).await.unwrap();
    run.resume("h", json!("yes")).unwrap();
    let mut run = restart(&store, &run).await;
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(gates.calls("a").len(), 2, "a dropped result runs again");
    assert_eq!(state["y"], json!("yes"));
    let (_, none) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert!(none.is_empty(), "a finished run drops nothing");
}

const HUMAN_FIRST: &str = "name = 'first'\nstart = 's'\n[state]\nseed = 'string'\nok = 'bool'\nx = 'string'\ny = 'string'\nc = 'string?'\nd = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nwrites = 'ok'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'a'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n[[nodes]]\nid = 'c'\nkind = 'tool'\ntool = 's'\nwrites = 'c'\n[[nodes]]\nid = 'd'\nkind = 'tool'\ntool = 's'\nwrites = 'd'\n[[nodes]]\nid = 'jh'\nkind = 'join'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'h'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'h'\nto = 'c'\n[[edges]]\nfrom = 'h'\nto = 'd'\n[[edges]]\nfrom = 'c'\nto = 'jh'\n[[edges]]\nfrom = 'd'\nto = 'jh'\n[[edges]]\nfrom = 'jh'\nto = 'j'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

#[tokio::test]
async fn kept_write_survives_a_human_fan_out_before_it() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model());
    let flow = troupekit_graph::Flow::parse("test/first.toml", HUMAN_FIRST).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    gates.open("a");
    let kept = async {
        while !store.has(id, 2, 1) {
            tokio::task::yield_now().await;
        }
    };
    let report = || format!("a finished: {:?}", gates.finished());
    bounded("a's durable mark", report, async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while b waits: {out:?}"),
            () = kept => {}
        }
    })
    .await;
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.resume("h", json!(true)).unwrap();
    let mut run = restart(&store, &run).await;
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept result is applied, not re-run"
    );
    assert_eq!(state["x"], json!("a1"));
    assert_eq!(state["c"], json!("seeded"));
}

const HUMAN_SUB: &str = "name = 'gate'\nstart = 'h'\n[state]\nok = 'bool'\nx = 'string?'\nnote = 'string?'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nwrites = 'ok'\n[[nodes]]\nid = 'f'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'h'\nto = 'f'\n[[edges]]\nfrom = 'f'\nto = 'e'\n";

/// Runs a human answer into a subflow, whose child `io` makes at the
/// start of the next step, and crashes after that step kept its writes but
/// before its checkpoint was saved. With `keep_parent` false the parent's
/// own write is lost too, with `keep_child` false the child's. Returns the
/// run id and the child run id.
async fn crash_after_an_answer(
    io: &WithFlows,
    store: &Store,
    gates: &GatedTool,
    keep_parent: bool,
    keep_child: bool,
) -> (RunId, RunId) {
    let flow = troupekit_graph::Flow::parse("test/gate.toml", HUMAN_SUB).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    let out = run.step_durable(io, store).await.unwrap();
    assert!(matches!(out, GraphOutcome::Waiting(_)), "{out:?}");
    store.save(run.checkpoint()).await.unwrap();
    run.resume("h", json!(true)).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("a");
    let out = run.step_durable(io, store).await.unwrap();
    assert!(
        matches!(out, GraphOutcome::Continue | GraphOutcome::Done(_)),
        "{out:?}"
    );
    let step = run.steps();
    drop(run);
    let child = store
        .writes
        .lock()
        .unwrap()
        .keys()
        .find(|(r, s, _)| *r != id && *s == 1)
        .map(|(r, _, _)| *r)
        .expect("the child kept its first step's write");
    let mut writes = store.writes.lock().unwrap();
    if !keep_parent {
        writes.retain(|(r, s, _), w| *r != id || *s != step || w.node() == "#child");
    }
    if !keep_child {
        writes.retain(|(r, _, _), _| *r != child);
    }
    drop(writes);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "the child's tool ran before the crash"
    );
    (id, child)
}

/// Steps restored run `run` with `io` until it stops, saving each step.
/// Returns the final outcome.
async fn finish(run: &mut GraphRun, io: &WithFlows, store: &Store) -> GraphOutcome {
    for _ in 0..30 {
        let out = run.step_durable(io, store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        if out != GraphOutcome::Continue {
            return out;
        }
    }
    panic!("run did not settle in 30 steps");
}

/// Crashes as `crash_after_an_answer` does, then restores the run, with a
/// state edit first when `edit`, and finishes it. Returns the final state
/// and how often the child's tool ran.
async fn child_after_an_answer(keep_parent: bool, edit: bool) -> (Map<String, Value>, usize) {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = WithFlows {
        inner: io(&gates, model()),
        kid: KID,
    };
    let (id, _) = crash_after_an_answer(&io, &store, &gates, keep_parent, true).await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    if edit {
        run.update_state("note", json!("edited"), None).unwrap();
        store.save(run.checkpoint()).await.unwrap();
    }
    let out = finish(&mut run, &io, &store).await;
    (done(out), gates.calls("a").len())
}

#[tokio::test]
async fn child_made_in_a_re_run_step_keeps_its_finished_branch() {
    let (state, calls) = child_after_an_answer(false, false).await;
    assert_eq!(calls, 1, "the new child applies its kept write");
    assert_eq!(state["x"], json!("a1"));
}

#[tokio::test]
async fn step_bump_before_the_re_run_keeps_the_kept_child_result() {
    let (state, calls) = child_after_an_answer(true, true).await;
    assert_eq!(calls, 1, "the kept child result matches the re-made child");
    assert_eq!(state["x"], json!("a1"));
    assert_eq!(state["note"], json!("edited"));
}

#[tokio::test]
async fn step_bump_before_the_re_run_keeps_the_child_s_own_write() {
    let (state, calls) = child_after_an_answer(false, true).await;
    assert_eq!(
        calls, 1,
        "the re-made child keeps its id and reads its write"
    );
    assert_eq!(state["x"], json!("a1"));
    assert_eq!(state["note"], json!("edited"));
}

#[tokio::test]
async fn saved_parent_settles_every_child_write() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = WithFlows {
        inner: io(&gates, model()),
        kid: KID_FAN,
    };
    let flow = troupekit_graph::Flow::parse("test/line.toml", SUB_LINE).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    for tool in ["s", "a", "b"] {
        gates.open(tool);
    }
    let mut child_writes = 0;
    let mut live_child_steps = 0;
    let mut out = GraphOutcome::Continue;
    for _ in 0..30 {
        out = run.step_durable(&io, &store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        child_writes += store
            .writes
            .lock()
            .unwrap()
            .keys()
            .filter(|(r, _, _)| *r != id)
            .count();
        let children = run.child_writes();
        live_child_steps += children
            .iter()
            .filter(|(_, below)| *below != i64::MAX.unsigned_abs())
            .count();
        store
            .drop_branch_writes(id, run.kept_writes_from())
            .await
            .unwrap();
        for (child, below) in children {
            assert!(
                below <= i64::MAX.unsigned_abs(),
                "every store takes the bound"
            );
            store.drop_branch_writes(child, below).await.unwrap();
        }
        let left: Vec<_> = store.writes.lock().unwrap().keys().copied().collect();
        assert!(
            left.is_empty(),
            "the saved parent settles every write: {left:?}"
        );
        if out != GraphOutcome::Continue {
            break;
        }
    }
    let state = done(out);
    assert_eq!(state["x"], json!("a1"));
    assert!(
        child_writes >= 3,
        "the child kept a write per branch: {child_writes}"
    );
    assert!(
        live_child_steps >= 2,
        "the child lived across parent steps: {live_child_steps}"
    );
}

const KID_CHANGED: &str = "name = 'kid'\nstart = 'k'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'k'\nkind = 'tool'\ntool = 'b'\nwrites = 'out'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k'\nto = 'e'\n";

/// Crashes a human answer into a subflow, changes the child's flow, and
/// checks that two retries each fail naming the child run, the node and
/// the changed flow while no tool runs; then that the run finishes with
/// the flow reverted (`revert`) or after its kept writes are dropped.
/// Returns the final state and the tool calls of the old and new flow.
async fn changed_child_flow(
    keep_parent: bool,
    keep_child: bool,
    revert: bool,
) -> (Map<String, Value>, usize, usize) {
    let (store, gates) = (Store::default(), GatedTool::new());
    let old = WithFlows {
        inner: io(&gates, model()),
        kid: KID,
    };
    let new = WithFlows {
        inner: io(&gates, model()),
        kid: KID_CHANGED,
    };
    gates.open("b");
    let (id, child) = crash_after_an_answer(&old, &store, &gates, keep_parent, keep_child).await;
    for attempt in 0..2 {
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        let err = run.step_durable(&new, &store).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Checkpoint(m) if m.contains(&child.to_string()) && m.contains("`f`") && m.contains("flow changed")),
            "attempt {attempt}: {err}"
        );
        assert_eq!(
            gates.calls("a").len(),
            1,
            "attempt {attempt}: the old tool never runs again"
        );
        assert!(
            gates.calls("b").is_empty(),
            "attempt {attempt}: the new flow never runs"
        );
    }
    let out = if revert {
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        finish(&mut run, &old, &store).await
    } else {
        let (mut run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
        let expected: Vec<String> = match (keep_parent, keep_child) {
            (true, _) => vec!["f".into()],
            (false, true) => vec!["f/k".into()],
            (false, false) => Vec::new(),
        };
        assert_eq!(dropped, expected);
        store.save(run.checkpoint()).await.unwrap();
        for (c, below) in run.child_writes() {
            store.drop_branch_writes(c, below).await.unwrap();
        }
        let orphans: Vec<_> = store
            .writes
            .lock()
            .unwrap()
            .keys()
            .filter(|(r, _, _)| *r == child)
            .copied()
            .collect();
        assert!(
            orphans.is_empty(),
            "the dropped attempt's child leaves no writes: {orphans:?}"
        );
        finish(&mut run, &new, &store).await
    };
    (done(out), gates.calls("a").len(), gates.calls("b").len())
}

#[tokio::test]
async fn changed_child_flow_fails_the_retry_until_reverted() {
    for (keep_parent, keep_child) in [(false, true), (true, true), (true, false)] {
        let (state, old, new) = changed_child_flow(keep_parent, keep_child, true).await;
        let case = format!("parent kept {keep_parent}, child kept {keep_child}");
        assert_eq!((old, new), (1, 0), "{case}: nothing runs twice");
        assert_eq!(state["x"], json!("a1"), "{case}");
    }
}

#[tokio::test]
async fn changed_child_flow_runs_again_once_its_kept_writes_are_dropped() {
    for (keep_parent, keep_child) in [(false, true), (true, true), (true, false)] {
        let (state, old, new) = changed_child_flow(keep_parent, keep_child, false).await;
        let case = format!("parent kept {keep_parent}, child kept {keep_child}");
        assert_eq!(
            (old, new),
            (1, 1),
            "{case}: the operator's drop runs the new flow once"
        );
        assert_eq!(state["x"], json!("b"), "{case}");
    }
}

const AGENT_START: &str = "name = 'solo'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

#[tokio::test]
async fn agent_made_in_the_crashed_step_restores_without_a_second_call() {
    let model = model();
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model.clone());
    let workflow = Workflow::parse("test/solo.toml", AGENT_START).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let id = run.run_id();
    run.step_durable(&io, &store).await.unwrap();
    assert!(store.has(id, 1, 0), "the agent's finished write is kept");
    let calls = model.calls();
    assert!(calls >= 1, "the agent called its model before the crash");
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert_eq!(model.calls(), calls, "the restore pays no model call again");
}

#[tokio::test]
async fn kept_agent_write_survives_a_load_time_tighten() {
    let model = model();
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model.clone());
    let id = crash_after_branch_a(AGENT_FAN, &io, &store, &gates).await;
    let calls = model.calls();
    assert!(calls >= 1, "the agent called its model before the crash");
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.tighten(&Limits {
        run: Some(900_000),
        ..Limits::default()
    });
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert_eq!(model.calls(), calls, "the reload pays no model call again");
}

/// A ledger that refuses every record while `down` is set.
#[derive(Default)]
struct Downable {
    inner: troupekit_agent::InMemoryLedger,
    down: AtomicBool,
    records: AtomicUsize,
    refuse: Mutex<Vec<usize>>,
    log: Mutex<Vec<(usize, String, u64, bool)>>,
}

impl Downable {
    /// Counts one record attempt of `usage` under `key` and logs its
    /// number, key, cost and whether it was refused. Output: the store
    /// error for a refused attempt, else Ok.
    fn attempt(&self, key: &str, usage: troupekit_core::event::Usage) -> Result<(), CoreError> {
        let n = self.records.fetch_add(1, Ordering::SeqCst) + 1;
        let refused = self.down.load(Ordering::SeqCst) || self.refuse.lock().unwrap().contains(&n);
        self.log
            .lock()
            .unwrap()
            .push((n, key.to_string(), usage.cost_usd_micros, refused));
        if refused {
            return Err(CoreError::Store("database is locked".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for Downable {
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
        self.attempt(key, usage)?;
        self.inner.record(key, usage).await
    }

    async fn record_once(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
        op: &str,
    ) -> Result<(), CoreError> {
        self.attempt(key, usage)?;
        self.inner.record_once(key, usage, op).await
    }
}

const OWING_FAN: &str = "name = 'owing'\nstart = 's'\n[state]\nseed = 'string'\nmore = 'string'\nmore2 = 'string'\nx = 'string'\ny = 'string'\nz = 'string'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'g'\nkind = 'agent'\npersona = 'writer'\nreads = ['seed']\nwrites = 'x'\n[[nodes]]\nid = 'p'\nkind = 'tool'\ntool = 's'\nwrites = 'more'\n[[nodes]]\nid = 'q'\nkind = 'tool'\ntool = 's'\nwrites = 'more2'\n[[nodes]]\nid = 'bn'\nkind = 'tool'\ntool = 'a'\nwrites = 'y'\n[[nodes]]\nid = 'dn'\nkind = 'tool'\ntool = 'b'\nwrites = 'z'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'g'\n[[edges]]\nfrom = 's'\nto = 'p'\n[[edges]]\nfrom = 's'\nto = 'q'\n[[edges]]\nfrom = 'p'\nto = 'bn'\n[[edges]]\nfrom = 'q'\nto = 'dn'\n[[edges]]\nfrom = 'g'\nto = 'j'\n[[edges]]\nfrom = 'bn'\nto = 'j'\n[[edges]]\nfrom = 'dn'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// A stopped run whose agent still owes, picked up on a down ledger,
/// takes a settle-only step: that step keeps the kept result of the step
/// it stopped in, so the host's save does not drop it and the retry
/// applies it instead of running its tool again.
#[tokio::test]
async fn a_settle_only_step_keeps_the_kept_results_of_a_stopped_run() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("s", |_| ToolOutput::text("seeded")))
        .unwrap();
    tools
        .register(gates.tool("a", |_| ToolOutput::text("a1")))
        .unwrap();
    tools
        .register(gates.tool("b", |_| ToolOutput::text("b")))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [(
            "writer.toml".to_string(),
            "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n".to_string(),
        )],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/owing.toml", OWING_FAN).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    ledger.down.store(true, Ordering::SeqCst);
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    assert_eq!(run.steps(), 2);
    assert!(run.owes(), "the agent's cost is refused");
    gates.open("a");
    let bn_kept = || {
        store
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|((r, step, _), w)| *r == id && *step == 3 && w.node() == "bn")
    };
    let kept = async {
        while !bn_kept() {
            tokio::task::yield_now().await;
        }
    };
    bounded("bn's kept write", || format!("a finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while dn waits: {out:?}"),
            () = kept => {}
        }
    })
    .await;
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.stop(Stop::Cancelled).unwrap();
    let mut run = restart(&store, &run).await;
    assert!(run.owes());
    assert!(matches!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Failed(_)
    ));
    assert!(run.owes(), "the ledger is still down");
    store.save(run.checkpoint()).await.unwrap();
    store
        .drop_branch_writes(id, run.kept_writes_from())
        .await
        .unwrap();
    assert!(bn_kept(), "the settle-only step keeps bn's result");
    ledger.down.store(false, Ordering::SeqCst);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.retry(None).unwrap();
    let mut run = restart(&store, &run).await;
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "bn's kept result is applied, not re-run"
    );
    assert_eq!(state["y"], json!("a1"));
    assert!(!run.owes());
}

/// Runs `FAN` with a ledger that refuses tool `a`'s 700 micros, keeps
/// `a`'s result and crashes the step while `b` waits, before the step's
/// checkpoint. Output: the store, the gates, the ledger, the io and the
/// run id, ready for `restore`.
async fn crash_after_refused_a() -> (Store, GatedTool, Arc<Downable>, SimpleGraphIo, RunId) {
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("s", |_| ToolOutput::text("seeded")))
        .unwrap();
    tools
        .register(gates.tool("a", move |_| ToolOutput::text("a1").with_usage(spend)))
        .unwrap();
    tools
        .register(gates.tool("b", |_| ToolOutput::text("b")))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        Vec::<(String, String)>::new(),
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/fan.toml", FAN).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    ledger.down.store(true, Ordering::SeqCst);
    gates.open("a");
    let a_kept = async {
        while !store.has(id, 2, 0) {
            tokio::task::yield_now().await;
        }
    };
    bounded("a's kept write", || format!("finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while b waits: {out:?}"),
            () = a_kept => {}
        }
    })
    .await;
    drop(run);
    (store, gates, ledger, io, id)
}

/// An agent that settles its refused cost and finishes in a step cut by a
/// crash has a kept write that recorded the cost. The stopped run's
/// settle-only steps leave that cost alone: the ledger total does not
/// move, and the retry still applies the kept result.
#[tokio::test]
async fn a_settle_only_step_never_records_what_a_kept_agent_recorded() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let model = model();
    let mut tools = ToolRegistry::new();
    for name in ["s", "a", "b"] {
        tools
            .register(gates.tool(name, move |_| ToolOutput::text(name)))
            .unwrap();
    }
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [(
            "writer.toml".to_string(),
            "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n".to_string(),
        )],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/owing.toml", OWING_FAN).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    ledger.down.store(true, Ordering::SeqCst);
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    assert!(run.owes(), "the agent's cost is refused");
    ledger.down.store(false, Ordering::SeqCst);
    let g_kept = || {
        store
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|((r, step, _), w)| *r == id && *step == 3 && w.node() == "g")
    };
    let kept = async {
        while !g_kept() {
            tokio::task::yield_now().await;
        }
    };
    bounded("g's kept write", || format!("finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while bn and dn wait: {out:?}"),
            () = kept => {}
        }
    })
    .await;
    drop(run);
    let paid = troupekit_core::store::UsageLedger::period_total(&ledger.inner, "user-1")
        .await
        .unwrap();
    assert!(paid > 0, "g's kept step recorded its cost");
    let calls = model.calls();
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.stop(Stop::Cancelled).unwrap();
    let mut run = restart(&store, &run).await;
    assert!(
        !run.owes(),
        "g's kept write already recorded what its restored run lists"
    );
    for down in [true, true, false] {
        ledger.down.store(down, Ordering::SeqCst);
        let before = run.steps();
        assert!(matches!(
            run.step_durable(&io, &store).await.unwrap(),
            GraphOutcome::Failed(_)
        ));
        if run.steps() != before {
            store.save(run.checkpoint()).await.unwrap();
            store
                .drop_branch_writes(id, run.kept_writes_from())
                .await
                .unwrap();
        }
    }
    assert_eq!(
        troupekit_core::store::UsageLedger::period_total(&ledger.inner, "user-1")
            .await
            .unwrap(),
        paid,
        "the cost is recorded once"
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.retry(None).unwrap();
    let mut run = restart(&store, &run).await;
    gates.open("a");
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert_eq!(
        model.calls(),
        calls,
        "g's kept result is applied, not re-run"
    );
    assert_eq!(
        troupekit_core::store::UsageLedger::period_total(&ledger.inner, "user-1")
            .await
            .unwrap(),
        paid
    );
    assert!(!run.owes());
}
/// A model whose first call pauses its turn, so the agent's next step is
/// a model call again, whose second call asks for tool `t` and whose third
/// answers. Call `n` is the request's count of assistant messages and
/// reports `grow * n` more output tokens than the first.
fn paused_then_tool_model(grow: u64) -> Arc<FnModel> {
    use troupekit_core::message::{ContentPart, Message, Role};
    Arc::new(FnModel::new("fake/m", move |req| {
        let n = req
            .messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .count();
        let usage = troupekit_core::event::Usage {
            input_tokens: 10,
            output_tokens: 5 + grow * n as u64,
            cost_usd_micros: 0,
            ..troupekit_core::event::Usage::default()
        };
        let (parts, stop) = match n {
            0 => (
                vec![ContentPart::Text {
                    text: "Searching.".into(),
                }],
                troupekit_providers::StopReason::PauseTurn,
            ),
            1 => (
                vec![ContentPart::ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    arguments: json!({}),
                }],
                troupekit_providers::StopReason::ToolUse,
            ),
            _ => (
                vec![ContentPart::Text {
                    text: "written".into(),
                }],
                troupekit_providers::StopReason::EndTurn,
            ),
        };
        Ok(troupekit_providers::CompletionResponse {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            usage,
            stop,
        })
    }))
}

/// An agent whose paused-turn step N cost X is refused, and whose cut
/// step N+1 records X and makes a call whose cost Y is refused, keeps a
/// write that owes Y. The stopped run's settle-only steps record Y, never
/// X again, survive two down-ledger tries, and the retry applies the kept
/// run: every model call is recorded once.
#[tokio::test]
async fn a_kept_agent_write_that_owes_its_own_cost_is_settled_once() {
    use troupekit_core::store::UsageLedger;
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let model = paused_then_tool_model(0);
    let mut tools = ToolRegistry::new();
    for name in ["s", "a", "b", "t"] {
        tools
            .register(gates.tool(name, move |_| ToolOutput::text(name)))
            .unwrap();
    }
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [(
            "writer.toml".to_string(),
            "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n".to_string(),
        )],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/owing.toml", OWING_FAN).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    gates.open("t");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    let first = ledger.records.load(Ordering::SeqCst);
    *ledger.refuse.lock().unwrap() = vec![first + 1, first + 3];
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    assert!(run.owes(), "X is refused");
    assert_eq!(ledger.inner.period_total("user-1").await.unwrap(), 0);
    let g_kept = || {
        store
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|((r, step, _), w)| *r == id && *step == 3 && w.node() == "g")
    };
    let kept = async {
        while !g_kept() {
            tokio::task::yield_now().await;
        }
    };
    bounded("g's kept write", || format!("finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while bn and dn wait: {out:?}"),
            () = kept => {}
        }
    })
    .await;
    drop(run);
    let each = ledger.inner.period_total("user-1").await.unwrap();
    assert!(each > 0, "the cut step recorded X and had Y refused");
    let calls = model.calls();
    assert_eq!(
        calls,
        2,
        "the cut step made the agent's second call: user-1 recorded {each}, attempts (n, key, cost, refused) {:?}, refused {:?}, finished {:?}",
        ledger.log.lock().unwrap(),
        ledger.refuse.lock().unwrap(),
        gates.finished()
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.stop(Stop::Cancelled).unwrap();
    let mut run = restart(&store, &run).await;
    assert!(run.owes(), "the kept run owes Y");
    for down in [true, true, false] {
        ledger.down.store(down, Ordering::SeqCst);
        let before = run.steps();
        assert!(matches!(
            run.step_durable(&io, &store).await.unwrap(),
            GraphOutcome::Failed(_)
        ));
        if run.steps() != before {
            store.save(run.checkpoint()).await.unwrap();
            store
                .drop_branch_writes(id, run.kept_writes_from())
                .await
                .unwrap();
        }
    }
    assert!(!run.owes());
    assert_eq!(
        ledger.inner.period_total("user-1").await.unwrap(),
        2 * each,
        "X and Y once each"
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.retry(None).unwrap();
    let mut run = restart(&store, &run).await;
    gates.open("a");
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert_eq!(
        model.calls(),
        calls + 1,
        "g's kept run is applied; only its last call is new"
    );
    assert!(!run.owes());
    assert_eq!(
        ledger.inner.period_total("user-1").await.unwrap(),
        3 * each,
        "each of the three calls is recorded once"
    );
}
/// Runs `OWING_FAN` with a model whose first call pauses its turn until
/// the cut step: step 2's agent cost X is refused, step 3 records X and
/// has its own call's cost Y refused, keeps `g`'s write and crashes while
/// `bn` and `dn` wait. Output: the store, gates, ledger, io and run id.
async fn crash_after_owing_kept_agent(
    model: Arc<FnModel>,
) -> (Store, GatedTool, Arc<Downable>, SimpleGraphIo, RunId) {
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let mut tools = ToolRegistry::new();
    for name in ["s", "a", "b", "t"] {
        tools
            .register(gates.tool(name, move |_| ToolOutput::text(name)))
            .unwrap();
    }
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [(
            "writer.toml".to_string(),
            "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n".to_string(),
        )],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/owing.toml", OWING_FAN).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    gates.open("t");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    let first = ledger.records.load(Ordering::SeqCst);
    *ledger.refuse.lock().unwrap() = vec![first + 1, first + 3];
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    assert!(run.owes(), "X is refused");
    let g_kept = || {
        store
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|((r, step, _), w)| *r == id && *step == 3 && w.node() == "g")
    };
    let kept = async {
        while !g_kept() {
            tokio::task::yield_now().await;
        }
    };
    bounded("g's kept write", || format!("finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while bn and dn wait: {out:?}"),
            () = kept => {}
        }
    })
    .await;
    drop(run);
    (store, gates, ledger, io, id)
}

/// Dropping a kept agent write that owes its own cost Y keeps Y owed, and
/// the re-run of the restored run, whose step-2 cost X the kept step
/// already recorded, never records X again: the ledger ends equal to the
/// run's usage, every paid call once.
#[tokio::test]
async fn dropping_a_kept_agent_write_keeps_its_debt_and_never_records_the_restored_debt_again() {
    use troupekit_core::store::UsageLedger;
    let model = paused_then_tool_model(1_000);
    let (store, gates, ledger, io, id) = crash_after_owing_kept_agent(model.clone()).await;
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert!(dropped.contains(&"g".to_string()), "{dropped:?}");
    assert!(
        run.owes(),
        "the dropped write's Y is owed: dropped {dropped:?}, debts {:?}, owed_tries {}, steps {}, user-1 recorded {}, attempts (n, key, cost, refused) {:?}, refused {:?}",
        run.debts(),
        run.owed_tries(),
        run.steps(),
        ledger.inner.period_total("user-1").await.unwrap(),
        ledger.log.lock().unwrap(),
        ledger.refuse.lock().unwrap()
    );
    let mut run = restart(&store, &run).await;
    gates.open("a");
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert_eq!(
        model.calls(),
        4,
        "the dropped step's call runs again, then the answer"
    );
    assert!(!run.owes());
    assert_eq!(
        ledger.inner.period_total("user-1").await.unwrap(),
        run.usage().cost_usd_micros,
        "every paid call is recorded once"
    );
}
const SPEND_FAN: &str = "name = 'fan'\nstart = 's'\n[state]\nseed = 'string'\nx = 'string'\ny1 = 'string'\ny2 = 'string'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'x'\n[[nodes]]\nid = 'b1'\nkind = 'tool'\ntool = 'b1'\nwrites = 'y1'\n[[nodes]]\nid = 'b2'\nkind = 'tool'\ntool = 'b2'\nwrites = 'y2'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b1'\n[[edges]]\nfrom = 'b1'\nto = 'b2'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b2'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

const SPEND_KID: &str = "name = 'kid'\nstart = 'k1'\n[state]\no1 = 'string?'\nout = 'string?'\no3 = 'string?'\n[[nodes]]\nid = 'k1'\nkind = 'tool'\ntool = 'x'\nwrites = 'o1'\n[[nodes]]\nid = 'k2'\nkind = 'tool'\ntool = 'y'\nwrites = 'out'\n[[nodes]]\nid = 'k3'\nkind = 'tool'\ntool = 's'\nwrites = 'o3'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k1'\nto = 'k2'\n[[edges]]\nfrom = 'k2'\nto = 'k3'\n[[edges]]\nfrom = 'k3'\nto = 'e'\n";

/// Dropping a kept child flow step that owes its own cost Y keeps Y owed,
/// and the restored child, whose step-1 cost X the kept step already
/// recorded, never records X again: the child's step 1 spends X (700)
/// with the ledger down, its step 2 records X and has Y (50) refused, is
/// kept as a `Continue` child write, since `k3` is still ahead, and
/// crashes while `b2` waits. After
/// `restore_dropping_kept` the ledger ends equal to the run's usage,
/// X + 2Y; before the Flow arm kept the debt it ended at 2X + 2Y.
#[tokio::test]
async fn dropping_a_kept_child_flow_step_keeps_its_debt_and_never_records_the_restored_debt_again()
{
    use troupekit_core::store::UsageLedger;
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let cost = |micros| troupekit_core::event::Usage {
        cost_usd_micros: micros,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    for (name, micros) in [("s", 0), ("x", 700), ("y", 50), ("b1", 0), ("b2", 0)] {
        tools
            .register(gates.tool(name, move |_| {
                ToolOutput::text(name).with_usage(cost(micros))
            }))
            .unwrap();
    }
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        Vec::<(String, String)>::new(),
    ))]);
    let io = WithFlows {
        inner: SimpleGraphIo::new(Arc::new(agent), personas),
        kid: SPEND_KID,
    };
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let flow = troupekit_graph::Flow::parse("test/fan.toml", SPEND_FAN).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    for name in ["s", "x", "y", "b1"] {
        gates.open(name);
    }
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    ledger.down.store(true, Ordering::SeqCst);
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    ledger.down.store(false, Ordering::SeqCst);
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        0,
        "X is refused"
    );
    let first = ledger.records.load(Ordering::SeqCst);
    *ledger.refuse.lock().unwrap() = vec![first + 1, first + 3];
    let a_kept = || {
        store
            .writes
            .lock()
            .unwrap()
            .iter()
            .any(|((r, step, _), w)| *r == id && *step == 3 && w.node() == "a")
    };
    let kept = async {
        while !a_kept() {
            tokio::task::yield_now().await;
        }
    };
    bounded("a's kept write", || format!("finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while b2 waits: {out:?}"),
            () = kept => {}
        }
    })
    .await;
    drop(run);
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "the kept step recorded X, Y is refused"
    );
    *ledger.refuse.lock().unwrap() = Vec::new();
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert!(dropped.contains(&"a".to_string()), "{dropped:?}");
    assert!(run.owes(), "the dropped write's Y is owed");
    let mut run = restart(&store, &run).await;
    gates.open("b2");
    let mut out = GraphOutcome::Continue;
    for _ in 0..30 {
        out = run.step_durable(&io, &store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        if out != GraphOutcome::Continue {
            break;
        }
    }
    let state = done(out);
    assert_eq!(state["x"], json!("y"));
    assert!(!run.owes());
    assert_eq!(
        gates.calls("x").len(),
        1,
        "the child's step 1 never runs again"
    );
    assert_eq!(
        gates.calls("y").len(),
        2,
        "the dropped child step runs again"
    );
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        run.usage().cost_usd_micros,
        "every paid call recorded once"
    );
    assert_eq!(run.usage().cost_usd_micros, 800, "X + 2Y");
}

/// A tool whose spend the ledger refuses, cut by a crash after its kept
/// write and before the step's checkpoint, is not run again on restore:
/// the kept write carries the refused spend, so the restored run owes it
/// and records it once when the ledger is back.
#[tokio::test]
async fn a_kept_tool_write_carries_the_spend_its_ledger_refused() {
    use troupekit_core::store::UsageLedger;
    let (store, gates, ledger, io, id) = crash_after_refused_a().await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    gates.open("b");
    assert!(
        matches!(
            run.step_durable(&io, &store).await.unwrap(),
            GraphOutcome::Done(_)
        ),
        "the step that ends the run returns Done while it still owes"
    );
    store.save(run.checkpoint()).await.unwrap();
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept result is applied, not run again"
    );
    assert!(run.owes(), "the kept write's refused spend is owed");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger.down.store(false, Ordering::SeqCst);
    done(drive(&mut run, &io, &store).await);
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
}
const ONE_SPEND: &str = "name = 'one'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'a'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

/// A tool whose record is refused and then taken by the step-end retry,
/// in a step whose checkpoint is never saved, is applied again from its
/// kept write on resume: the kept debt names its record-once op, so the
/// second record adds nothing and the 700 counts once.
#[tokio::test]
async fn a_kept_tool_debt_recorded_before_a_lost_save_counts_once() {
    use troupekit_core::store::UsageLedger;
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("a", move |_| ToolOutput::text("a1").with_usage(spend)))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        Vec::<(String, String)>::new(),
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/one.toml", ONE_SPEND).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    let first = ledger.records.load(Ordering::SeqCst);
    *ledger.refuse.lock().unwrap() = vec![first + 1];
    gates.open("a");
    let _lost = run.step_durable(&io, &store).await.unwrap();
    assert!(!run.owes(), "the step-end retry took the refused 700");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept result is applied, not run again"
    );
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once, not 1,400"
    );
}
/// Two hosts that restore one step at once reserve the same seq range;
/// the per-restore token makes their `#seq` writes differ, so the second
/// gets a conflict before any branch runs and records nothing, and a
/// fresh restore applies the first host's kept write: 700 counts once.
#[tokio::test]
async fn a_second_restore_of_one_step_conflicts_and_records_nothing() {
    use troupekit_core::store::UsageLedger;
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(Downable::default());
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("a", move |_| ToolOutput::text("a1").with_usage(spend)))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        Vec::<(String, String)>::new(),
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/one.toml", ONE_SPEND).unwrap();
    let run = GraphRun::new(workflow, Map::new(), limits, &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    drop(run);
    let mut first = GraphRun::restore(&store, id).await.unwrap();
    let mut second = GraphRun::restore(&store, id).await.unwrap();
    gates.open("a");
    let _lost = first.step_durable(&io, &store).await.unwrap();
    drop(first);
    let err = second.step_durable(&io, &store).await.unwrap_err();
    assert!(
        matches!(err, GraphError::Store(CoreError::Conflict { .. })),
        "{err}"
    );
    assert_eq!(gates.calls("a").len(), 1, "the second host ran nothing");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    drop(second);
    let mut retry = GraphRun::restore(&store, id).await.unwrap();
    done(drive(&mut retry, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "the retry applies the kept write"
    );
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
}
/// A run restored with a refused tool spend in its next step's kept write
/// and then stopped owes that spend: the settle-only step moves it out of
/// the kept write once, a run loaded without `restore` keeps that move
/// across its step, and the retried step applies the kept result without
/// recording the spend again.
#[tokio::test]
async fn a_stopped_run_records_the_spend_a_pending_kept_tool_write_owes_once() {
    use troupekit_core::store::UsageLedger;
    let (store, gates, ledger, io, id) = crash_after_refused_a().await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.stop(Stop::Cancelled).unwrap();
    let mut run = restart(&store, &run).await;
    assert!(
        run.owes(),
        "the stopped run owes the kept write's refused spend"
    );
    assert!(matches!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Failed(_)
    ));
    assert!(run.owes(), "the ledger is still down");
    store.save(run.checkpoint()).await.unwrap();
    let mut loaded = GraphRun::from_checkpoint(&store.latest(id).await.unwrap().unwrap()).unwrap();
    assert!(loaded.owes(), "the moved spend is in the checkpoint");
    assert!(matches!(
        loaded.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Failed(_)
    ));
    store.save(loaded.checkpoint()).await.unwrap();
    drop(loaded);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    assert!(run.owes());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger.down.store(false, Ordering::SeqCst);
    assert!(matches!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Failed(_)
    ));
    assert!(!run.owes());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    let mut run = restart(&store, &run).await;
    assert!(!run.owes(), "the kept write's spend was taken");
    run.retry(None).unwrap();
    let mut run = restart(&store, &run).await;
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept result is applied, not run again"
    );
    assert_eq!(state["x"], json!("a1"));
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
}
/// A checkpoint whose taken owed slots name one with no kept write, as
/// when the store lost that write, still steps: the missing slot is
/// skipped, the taken tool result applies without its moved debt, and
/// the spend is recorded once.
#[tokio::test]
async fn a_taken_owed_slot_with_no_kept_write_still_steps() {
    use troupekit_core::store::UsageLedger;
    let (store, gates, ledger, io, id) = crash_after_refused_a().await;
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.stop(Stop::Cancelled).unwrap();
    let mut run = restart(&store, &run).await;
    assert!(matches!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Failed(_)
    ));
    assert!(run.owes());
    let mut cp = run.checkpoint();
    let taken = cp.state["owed_taken"]
        .as_array_mut()
        .expect("a's slot is taken");
    assert_eq!(taken.len(), 1);
    taken.push(json!({"node": "b", "item": null, "nth": 0}));
    store.save(cp).await.unwrap();
    ledger.down.store(false, Ordering::SeqCst);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    assert!(matches!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Failed(_)
    ));
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    store.save(run.checkpoint()).await.unwrap();
    run.retry(None).unwrap();
    let mut run = restart(&store, &run).await;
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept result is applied, not run again"
    );
    assert_eq!(state["x"], json!("a1"));
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
}

struct Nested {
    inner: SimpleGraphIo,
}

#[async_trait]
impl troupekit_graph::GraphIo for Nested {
    fn agent(&self) -> &dyn troupekit_agent::AgentIo {
        self.inner.agent()
    }

    async fn persona(
        &self,
        name: &str,
    ) -> Result<troupekit_agent::Persona, troupekit_agent::AgentError> {
        self.inner.persona(name).await
    }

    fn conditions(&self) -> &troupekit_graph::Conditions {
        self.inner.conditions()
    }

    async fn flow(&self, name: &str) -> Result<troupekit_graph::Flow, GraphError> {
        let text = match name {
            "kid" => KID_NESTS,
            "grandkid" => GRANDKID,
            _ => panic!("no flow `{name}`"),
        };
        troupekit_graph::Flow::parse(&format!("test/{name}.toml"), text)
            .map_err(|e| GraphError::Setup(e.to_string()))
    }
}

const KID_NESTS: &str = "name = 'kid'\nstart = 'p'\n[state]\nseed = 'string?'\nmore = 'string?'\nout = 'string?'\nother = 'string?'\n[[nodes]]\nid = 'p'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'gk'\nkind = 'flow'\nflow = 'grandkid'\nreturns = 'out'\nwrites = 'out'\n[[nodes]]\nid = 'q'\nkind = 'tool'\ntool = 's'\nwrites = 'more'\n[[nodes]]\nid = 'kb'\nkind = 'tool'\ntool = 'b'\nwrites = 'other'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'p'\nto = 'gk'\n[[edges]]\nfrom = 'p'\nto = 'q'\n[[edges]]\nfrom = 'q'\nto = 'kb'\n[[edges]]\nfrom = 'gk'\nto = 'j'\n[[edges]]\nfrom = 'kb'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

const GRANDKID: &str = "name = 'grandkid'\nstart = 'ga'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'ga'\nkind = 'agent'\npersona = 'judged'\nprompt = 'Write.'\nwrites = 'out'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'ga'\nto = 'e'\n";

/// Dropping the kept results of a step cut two subflows deep counts the
/// grandchild's dropped judge call once: the grandchild's own dropped
/// result is counted before the child's kept copy of the grandchild, so
/// the child counts only what the grandchild does not already hold.
#[tokio::test]
async fn dropped_kept_results_two_subflows_deep_count_each_call_once() {
    let (store, gates) = (Store::default(), GatedTool::new());
    let model = Arc::new(FnModel::new("fake/m", |_| text_reply("{\"score\": 9}", 10)));
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("s", |_| ToolOutput::text("seeded")))
        .unwrap();
    tools
        .register(gates.tool("b", |_| ToolOutput::text("b")))
        .unwrap();
    let agent = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [(
            "judged.toml".to_string(),
            "name = 'judged'\ndisplay_name = 'J'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\nevals = [\"judge('Short', 5)\"]\n".to_string(),
        )],
    ))]);
    let io = Nested {
        inner: SimpleGraphIo::new(Arc::new(agent), personas),
    };
    let flow = troupekit_graph::Flow::parse("test/line.toml", SUB_LINE).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    for _ in 0..6 {
        let out = run.step_durable(&io, &store).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        assert_eq!(out, GraphOutcome::Continue);
        if gates.calls("s").len() == 3 {
            break;
        }
    }
    assert_eq!(
        gates.calls("s").len(),
        3,
        "the parent seed and the child's p and q ran"
    );
    assert_eq!(model.calls(), 1, "the grandchild's agent answered");
    let gk_kept = || {
        store
            .writes
            .lock()
            .unwrap()
            .values()
            .any(|w| w.node() == "gk")
    };
    bounded("the grandchild's kept result", || format!("finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while kb waits: {out:?}"),
            () = async {
                while !gk_kept() {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
    })
    .await;
    drop(run);
    assert_eq!(model.calls(), 2, "the judge call ran in the cut step");
    let before = GraphRun::restore(&store, id).await.unwrap().usage();
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert!(dropped.contains(&"f/gk".to_string()), "{dropped:?}");
    assert_eq!(
        run.usage().input_tokens,
        before.input_tokens + 10,
        "the dropped judge call counts once"
    );
}

/// An agent made in the step that crashed keeps its id across a budget
/// raise between the restore and the next step, which moves the step on:
/// the kept write still matches and no model call is paid again.
#[tokio::test]
async fn agent_made_in_the_crashed_step_survives_a_budget_raise_before_the_re_run() {
    let model = model();
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model.clone());
    let workflow = Workflow::parse("test/solo.toml", AGENT_START).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let id = run.run_id();
    run.step_durable(&io, &store).await.unwrap();
    assert!(store.has(id, 1, 0), "the agent's finished write is kept");
    let calls = model.calls();
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.raise_budget(Limits::default()).unwrap();
    let mut run = restart(&store, &run).await;
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert_eq!(model.calls(), calls, "the restore pays no model call again");
}

fn run_ids(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                match x.as_str() {
                    Some(id) if k == "run_id" => out.push(id.to_string()),
                    _ => run_ids(x, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| run_ids(x, out)),
        _ => {}
    }
}

/// After `restore_dropping_kept` the re-run agent gets a new id, never the
/// id of the agent whose kept result was dropped.
#[tokio::test]
async fn a_re_run_after_dropping_kept_makes_a_new_agent_id() {
    let model = model();
    let (store, gates) = (Store::default(), GatedTool::new());
    let io = io(&gates, model.clone());
    let workflow = Workflow::parse("test/solo.toml", AGENT_START).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let id = run.run_id();
    run.step_durable(&io, &store).await.unwrap();
    assert!(store.has(id, 1, 0), "the agent's finished write is kept");
    drop(run);
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["a".to_string()]);
    let mut run = restart(&store, &run).await;
    run.step_durable(&io, &store).await.unwrap();
    assert!(store.has(id, 2, 0), "the re-run agent's write is kept");
    let mut first = Vec::new();
    run_ids(store.take(id, 1, 0).write(), &mut first);
    let mut again = Vec::new();
    run_ids(store.take(id, 2, 0).write(), &mut again);
    let graph = id.to_string();
    first.retain(|r| *r != graph);
    again.retain(|r| *r != graph);
    assert!(
        !first.is_empty() && !again.is_empty(),
        "{first:?} {again:?}"
    );
    assert!(
        first.iter().all(|r| !again.contains(r)),
        "the re-run agent reuses the dropped agent's id: {first:?} {again:?}"
    );
}
/// A ledger that refuses the next `refuse` records and, while `taken` is
/// set, crosses every hold, as when another run of the same user holds
/// the room.
#[derive(Default)]
struct RoomTaker {
    inner: troupekit_agent::InMemoryLedger,
    refuse: AtomicUsize,
    taken: AtomicBool,
}

/// Takes one refusal from `left` when any remain, with a compare-exchange
/// loop that runs on every toolchain from the 1.85 MSRV on. Input: the
/// count. Output: true when a refusal was taken, so the record fails.
fn take_refusal(left: &AtomicUsize) -> bool {
    let mut n = left.load(Ordering::SeqCst);
    loop {
        if n == 0 {
            return false;
        }
        match left.compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(seen) => n = seen,
        }
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for RoomTaker {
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
        let refused = take_refusal(&self.refuse);
        if refused {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, CoreError> {
        if self.taken.load(Ordering::SeqCst) {
            return Ok(troupekit_core::store::Hold::Crossed(0));
        }
        self.inner.hold(caps, amount).await
    }
}

/// Runs `FAN` with `a` paying 700 under `user-1`: step 2's `a` keeps its
/// write with its record refused and the run crashes while `b` waits.
/// The restored step then pauses on `b`'s crossed hold and is saved.
/// Output: the store, the gates, the ledger, the io, the limits and the
/// paused run.
async fn pause_a_restored_step_on_a_crossed_hold() -> (
    Store,
    GatedTool,
    Arc<RoomTaker>,
    SimpleGraphIo,
    Limits,
    GraphRun,
) {
    use troupekit_core::store::UsageLedger;
    let (store, gates) = (Store::default(), GatedTool::new());
    let ledger = Arc::new(RoomTaker::default());
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("s", |_| ToolOutput::text("seeded")))
        .unwrap();
    tools
        .register(gates.tool("a", move |_| ToolOutput::text("a1").with_usage(spend)))
        .unwrap();
    tools
        .register(gates.tool("b", |_| ToolOutput::text("b")))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        Vec::<(String, String)>::new(),
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let workflow = Workflow::parse("test/fan.toml", FAN).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), limits.clone(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("s");
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    ledger.refuse.store(1, Ordering::SeqCst);
    gates.open("a");
    let a_kept = async {
        while !store.has(id, 2, 0) {
            tokio::task::yield_now().await;
        }
    };
    bounded("a's kept write", || format!("finished: {:?}", gates.finished()), async {
        tokio::select! {
            biased;
            out = run.step_durable(&io, &store) => panic!("the step must not finish while b waits: {out:?}"),
            () = a_kept => {}
        }
    })
    .await;
    drop(run);
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        0,
        "a's record is refused"
    );
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    ledger.taken.store(true, Ordering::SeqCst);
    let out = run.step_durable(&io, &store).await.unwrap();
    assert!(matches!(out, GraphOutcome::Waiting(_)), "{out:?}");
    assert!(
        matches!(
            run.status(),
            troupekit_graph::GraphStatus::WaitingBudget { .. }
        ),
        "{:?}",
        run.status()
    );
    assert!(
        run.kept_writes_from() <= 2,
        "the host keeps a's write: {}",
        run.kept_writes_from()
    );
    store.save(run.checkpoint()).await.unwrap();
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "the pause records the refused spend of a's carried write"
    );
    ledger.taken.store(false, Ordering::SeqCst);
    (store, gates, ledger, io, limits, run)
}

/// A restored step that pauses on a crossed tool hold carries its kept
/// writes: resumed from a fresh restore of the paused checkpoint, `a` is
/// not called again and its refused 700 is recorded once, also across a
/// second restore, which must not move the taken debt again.
#[tokio::test]
async fn a_crossed_hold_pause_keeps_the_restored_step_s_writes_across_a_fresh_restore() {
    use troupekit_core::store::UsageLedger;
    let (store, gates, ledger, io, limits, paused) =
        pause_a_restored_step_on_a_crossed_hold().await;
    let id = paused.run_id();
    drop(paused);
    drop(GraphRun::restore(&store, id).await.unwrap());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.raise_budget(limits).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("a1"));
    assert_eq!(state["y"], json!("b"));
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept write is applied, not paid again"
    );
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
    assert_eq!(run.usage().cost_usd_micros, 700);
}

/// The same pause resumed in process with `raise_budget` applies the
/// carried writes too.
#[tokio::test]
async fn a_crossed_hold_pause_keeps_the_restored_step_s_writes_in_process() {
    use troupekit_core::store::UsageLedger;
    let (store, gates, ledger, io, limits, mut run) =
        pause_a_restored_step_on_a_crossed_hold().await;
    run.raise_budget(limits).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    gates.open("b");
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("a1"));
    assert_eq!(
        gates.calls("a").len(),
        1,
        "a's kept write is applied, not paid again"
    );
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
    assert_eq!(run.usage().cost_usd_micros, 700);
}

/// A ledger without store holds that refuses the record attempts numbered
/// in `refuse`, counted from 1 over `record` and `record_once`, and takes
/// each `record_once` op and key once, as the stores do.
struct RefusesAt {
    inner: troupekit_agent::InMemoryLedger,
    refuse: Vec<usize>,
    seen: AtomicUsize,
}

impl RefusesAt {
    fn new(refuse: &[usize]) -> Arc<RefusesAt> {
        Arc::new(RefusesAt {
            inner: troupekit_agent::InMemoryLedger::default(),
            refuse: refuse.to_vec(),
            seen: AtomicUsize::new(0),
        })
    }

    fn refused(&self) -> bool {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        self.refuse.contains(&n)
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for RefusesAt {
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
        if self.refused() {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn record_once(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
        op: &str,
    ) -> Result<(), CoreError> {
        if self.refused() {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record_once(key, usage, op).await
    }
}

/// Graph limits with one user cap, `user:1`, far above any row's spend.
fn user_limits() -> Limits {
    Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    }
}

/// An io whose `writer` persona calls tool `pay` once, which reports 30
/// micro-dollars, then answers; each model call costs 20. Tool `t` is free.
/// Records on `ledger`. Output: the io.
fn paying_io(ledger: Arc<RefusesAt>) -> SimpleGraphIo {
    use troupekit_core::message::{ContentPart, Message, Role};
    let model = Arc::new(FnModel::new("fake/m", |req| {
        let answered = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        if answered {
            return text_reply("written", 10);
        }
        Ok(troupekit_providers::CompletionResponse {
            message: Message {
                role: Role::Assistant,
                parts: vec![ContentPart::ToolCall {
                    id: "c1".into(),
                    name: "pay".into(),
                    arguments: json!({}),
                }],
            },
            usage: troupekit_core::event::Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
            stop: troupekit_providers::StopReason::ToolUse,
        })
    }));
    let mut tools = ToolRegistry::new();
    tools
        .register(troupekit_graph::testing::FnTool::new("pay", |_, _| async {
            let spend = troupekit_core::event::Usage {
                cost_usd_micros: 30,
                ..Default::default()
            };
            Ok(ToolOutput::text("paid").with_usage(spend))
        }))
        .unwrap();
    tools
        .register(troupekit_graph::testing::FnTool::new("t", |_, _| async {
            Ok(ToolOutput::text("fast"))
        }))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.ledger = ledger;
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [(
            "writer.toml".to_string(),
            "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\ntools = ['pay']\n".to_string(),
        )],
    ))]);
    SimpleGraphIo::new(Arc::new(agent), personas)
}

/// Runs `AGENT_START` on `paying_io` to graph step 1 (the agent's paid
/// model call, recorded) and saves it, then runs step 2, whose `pay`
/// spend the ledger refuses, so the kept agent result owes 30, and drops
/// the run unsaved. Output: the store, the io, the ledger and the run id.
async fn kept_agent_owing_then_crashed(
    refuse: &[usize],
) -> (Store, SimpleGraphIo, Arc<RefusesAt>, RunId) {
    let ledger = RefusesAt::new(refuse);
    let io = paying_io(ledger.clone());
    let store = Store::default();
    let workflow = Workflow::parse("test/solo.toml", AGENT_START).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), user_limits(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    assert!(store.has(id, 2, 0), "the owing agent's step is kept");
    drop(run);
    (store, io, ledger, id)
}

/// The agent run of the only branch in a graph checkpoint `state`.
fn branch_agent(state: &Value) -> &Value {
    &state["branches"][0]["at"]
}

/// A dropped kept agent result owes the 30 of its `pay` call at its step
/// 2, index 0, and the graph takes that debt with the agent's op. The
/// live agent re-runs the step under a new id: its own refused 30, owed
/// at its step 2, index 0 too, still counts, so both spends count.
#[tokio::test]
async fn a_re_run_entry_and_its_dropped_twin_s_entry_on_one_key_both_count() {
    use troupekit_core::store::UsageLedger;
    let (store, io, ledger, id) = kept_agent_owing_then_crashed(&[2, 3]).await;
    let (run, dropped) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(dropped, vec!["a".to_string()]);
    let mut run = restart(&store, &run).await;
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        20 + 30 + 30 + 20,
        "the re-run's spend was taken as its dropped twin's"
    );
}

/// The live agent that re-runs a dropped step under a new id keeps every
/// cap it ran under: its limits, its usage, which the run cap counts, and
/// the branch's call and run caps and share, as `restore_dropping_kept`
/// leaves them for any other branch.
#[tokio::test]
async fn a_re_run_agent_under_a_new_id_keeps_its_caps_and_usage() {
    let (store, _io, _ledger, id) = kept_agent_owing_then_crashed(&[2]).await;
    let before = store.latest(id).await.unwrap().unwrap().state;
    let (run, _) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    let after = run.checkpoint().state;
    let (was, now) = (branch_agent(&before), branch_agent(&after));
    assert_ne!(
        was["run"]["run_id"], now["run"]["run_id"],
        "the re-run has a new id"
    );
    for cap in ["call_cap", "run_cap", "share"] {
        assert_eq!(was[cap], now[cap], "{cap} changed");
    }
    for field in [
        "limits",
        "usage",
        "messages",
        "spec",
        "state",
        "model_calls",
    ] {
        assert_eq!(was["run"][field], now["run"][field], "{field} changed");
    }
}

/// An agent node whose model call the ledger refuses, then its retry, ends
/// the run Failed owing 20; the ending step leaves that debt to the next.
/// A settle-only step records it and its save is lost; the step run again
/// from the saved run takes the same op, so the 20 counts once.
#[tokio::test]
async fn a_graph_settle_whose_save_was_lost_counts_the_agent_debt_once() {
    use troupekit_core::store::UsageLedger;
    let ledger = RefusesAt::new(&[1, 2]);
    let io = paying_io(ledger.clone());
    let store = Store::default();
    let flow = format!("max_retries = 0\n{AGENT_START}");
    let workflow = Workflow::parse("test/solo.toml", &flow).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), user_limits(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    let out = drive(&mut run, &io, &store).await;
    assert!(matches!(out, GraphOutcome::Failed(_)), "{out:?}");
    assert!(run.owes());
    let _ = run.step_durable(&io, &store).await.unwrap();
    assert!(!run.owes());
    assert_eq!(ledger.period_total("user:1").await.unwrap(), 20);
    let mut again = GraphRun::restore(&store, id).await.unwrap();
    assert!(again.owes());
    let _ = again.step_durable(&io, &store).await.unwrap();
    assert!(!again.owes());
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        20,
        "the repeated settle counted the agent's debt again"
    );
}

/// An agent node's model call and its retry are refused, so graph step 2
/// fails while the agent owes 20 at its saved step 1. The ending step
/// leaves agent debt to the next step, so when its save is lost nothing is
/// recorded, and the step run again from step 1 records the 20 once.
#[tokio::test]
async fn a_lost_ending_step_never_records_the_agent_debt_its_rerun_records() {
    use troupekit_core::store::UsageLedger;
    let ledger = RefusesAt::new(&[1, 2]);
    let io = paying_io(ledger.clone());
    let store = Store::default();
    let flow = format!("max_retries = 0\n{AGENT_START}");
    let workflow = Workflow::parse("test/solo.toml", &flow).unwrap();
    let mut run = GraphRun::new(workflow, Map::new(), user_limits(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    let out = run.step_durable(&io, &store).await.unwrap();
    assert!(matches!(out, GraphOutcome::Failed(_)), "{out:?}");
    assert!(run.owes());
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        0,
        "the ending step recorded agent debt before its save"
    );
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    assert_eq!(
        run.step_durable(&io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        20 + 30,
        "the refused 20 counted twice or not at all"
    );
    store.save(run.checkpoint()).await.unwrap();
    let state = done(drive(&mut run, &io, &store).await);
    assert_eq!(state["x"], json!("written"));
    assert!(!run.owes());
    assert_eq!(ledger.period_total("user:1").await.unwrap(), 20 + 30 + 20);
}

const LOSER_RACE: &str = "name = 'race'\nstart = 'a'\n[state]\nseed = 'string?'\nb1 = 'string?'\nb2 = 'string?'\nsummary = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'seed'\n[[nodes]]\nid = 'b1'\nkind = 'tool'\ntool = 't'\nwrites = 'b1'\n[[nodes]]\nid = 'b2'\nkind = 'tool'\ntool = 't'\nwrites = 'b2'\n[[nodes]]\nid = 'c'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'summary'\n[[nodes]]\nid = 'j'\nkind = 'join'\nmode = 'any'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b1'\n[[edges]]\nfrom = 'b1'\nto = 'b2'\n[[edges]]\nfrom = 'a'\nto = 'c'\n[[edges]]\nfrom = 'b2'\nto = 'j'\n[[edges]]\nfrom = 'c'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// On a hold-less ledger, an any-join's losing agent `c` owes its refused
/// 20 at its saved step 1; in graph step 3 its settle is refused again and
/// the join closes, taking that debt. The step's save is lost. The step run
/// again records the 20 once under `c`'s step-1 op, as the taken debt was
/// left to the next step and not recorded under a second op.
#[tokio::test]
async fn an_any_join_losers_hold_less_debt_counts_once_after_a_lost_save() {
    use troupekit_core::store::UsageLedger;
    let ledger = RefusesAt::new(&[1, 2]);
    let io = paying_io(ledger.clone());
    let store = Store::default();
    let flow = troupekit_graph::Flow::parse("test/race.toml", LOSER_RACE).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), user_limits(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            run.step_durable(&io, &store).await.unwrap(),
            GraphOutcome::Continue
        );
        store.save(run.checkpoint()).await.unwrap();
    }
    run.step_durable(&io, &store).await.unwrap();
    assert!(run.owes(), "the close dropped the loser's refused 20");
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        0,
        "the step that took the loser's debt recorded it before its save"
    );
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.step_durable(&io, &store).await.unwrap();
    for _ in 0..20 {
        store.save(run.checkpoint()).await.unwrap();
        if !run.owes() {
            break;
        }
        run.step_durable(&io, &store).await.unwrap();
    }
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        20 + 30,
        "the loser's 20 counted twice or not at all"
    );
}
