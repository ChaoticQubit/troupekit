use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use troupekit_agent::{
    AgentError, AgentIo, InMemoryLedger, Limits, MemorySource, PeriodLimit, Persona, PersonaLoader,
    SimpleIo,
};
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::{CheckpointStore, Hold, UsageLedger};
use troupekit_graph::testing::{FnModel, FnTool};
use troupekit_graph::{
    Conditions, Flow, GraphError, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo,
};
use troupekit_providers::Price;
use troupekit_tools::{ToolError, ToolOutput, ToolRegistry};

const KEY: &str = "user:u";
const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};
const WRITER: &str = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";

struct Io(SimpleGraphIo);

#[async_trait]
impl GraphIo for Io {
    fn agent(&self) -> &dyn AgentIo {
        self.0.agent()
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.0.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.0.conditions()
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        let text = match name {
            "outer" => single(name, "broken"),
            "broken" => single(name, "bad"),
            "shaky" => single(name, "shake"),
            "payer" => single(name, "pay"),
            "asks" => single(name, "ask"),
            _ => return Err(GraphError::Setup(format!("no flow `{name}`"))),
        };
        Flow::parse(&format!("test/{name}.toml"), &text)
            .map_err(|e| GraphError::Setup(e.to_string()))
    }
}

struct Rig {
    io: Io,
    calls: [Arc<AtomicUsize>; 4],
}

impl Rig {
    fn calls(&self) -> [usize; 4] {
        std::array::from_fn(|i| self.calls[i].load(SeqCst))
    }
}

const PAY: usize = 0;
const FLAKY: usize = 1;
const SHAKE: usize = 2;
const BAD: usize = 3;

fn paid() -> ToolOutput {
    ToolOutput::text("ran").with_usage(Usage {
        cost_usd_micros: 700,
        ..Usage::default()
    })
}

fn rig(ledger: Arc<dyn UsageLedger>) -> Rig {
    let calls: [Arc<AtomicUsize>; 4] = Default::default();
    let mut tools = ToolRegistry::new();
    for (at, name) in [
        (PAY, "pay"),
        (FLAKY, "flaky"),
        (SHAKE, "shake"),
        (BAD, "bad"),
    ] {
        let count = calls[at].clone();
        tools
            .register(FnTool::new(name, move |_, _| {
                let first = count.fetch_add(1, SeqCst) == 0;
                async move {
                    match at {
                        BAD => Err(ToolError::InvalidArgs("never works".into())),
                        FLAKY | SHAKE if first => Err(ToolError::Failed("busy".into())),
                        _ => Ok(paid()),
                    }
                }
            }))
            .unwrap();
    }
    let model = Arc::new(FnModel::new("fake/m", |_| {
        Err(ProviderError::new(ProviderErrorKind::Auth, "bad key"))
    }));
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.ledger = ledger;
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), WRITER.to_string())],
    ))]);
    Rig {
        io: Io(SimpleGraphIo::new(Arc::new(agent), personas)),
        calls,
    }
}

fn node(id: &str, kind: &str) -> String {
    let body = match kind {
        "agent" => "kind = 'agent'\npersona = 'writer'\nprompt = 'Write.'".to_string(),
        "ask" => "kind = 'human'\nask = 'question'".to_string(),
        "pay" | "flaky" | "shake" | "bad" => format!("kind = 'tool'\ntool = '{kind}'"),
        flow => format!("kind = 'flow'\nflow = '{flow}'\nreads = ['topic']\nreturns = 'summary'"),
    };
    format!("[[nodes]]\nid = '{id}'\n{body}\nwrites = '{id}'\n")
}

fn single(name: &str, kind: &str) -> String {
    format!(
        "name = '{name}'\nstart = 'summary'\n[state]\ntopic = 'string'\nsummary = 'string?'\n{}[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'summary'\nto = 'e'\n",
        node("summary", kind)
    )
}

fn fan(a: &str, b: &str) -> String {
    format!(
        "name = 'both'\nstart = 's'\n[state]\ntopic = 'string'\ns = 'string?'\na = 'string?'\nb = 'string?'\n{}{}{}[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n",
        node("s", "pay"),
        node("a", a),
        node("b", b)
    )
}

async fn started(rig: &Rig, a: &str, b: &str) -> GraphRun {
    let flow = Flow::parse("test/both.toml", &fan(a, b)).unwrap();
    let mut input = Map::new();
    input.insert("topic".into(), json!("rust"));
    let limits = Limits {
        user: Some(PeriodLimit {
            key: KEY.into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    GraphRun::start(flow, input, limits, &rig.io).await.unwrap()
}

async fn forked(rig: &Rig, a: &str, b: &str) -> GraphRun {
    let mut run = started(rig, a, b).await;
    assert_eq!(run.step(&rig.io).await, GraphOutcome::Continue);
    run
}

async fn finish(run: &mut GraphRun, rig: &Rig) -> GraphOutcome {
    loop {
        match run.step(&rig.io).await {
            GraphOutcome::Continue => {}
            out => return out,
        }
    }
}

fn assert_done(out: &GraphOutcome) {
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
}

fn assert_refuses_retry(run: &mut GraphRun) {
    assert!(
        !run.retryable(),
        "{:?} {}",
        run.status(),
        serde_json::to_value(run.checkpoint().state).unwrap()
    );
    assert!(run.retry(None).is_err());
    let restored = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert!(!restored.retryable());
}

const DEAD: [(&str, &str); 6] = [
    ("flaky", "broken"),
    ("broken", "flaky"),
    ("flaky", "outer"),
    ("shaky", "broken"),
    ("flaky", "agent"),
    ("agent", "flaky"),
];

#[tokio::test]
async fn a_run_with_a_branch_failed_for_good_is_not_retried() {
    for (a, b) in DEAD {
        let rig = rig(Arc::new(InMemoryLedger::default()));
        let mut run = forked(&rig, a, b).await;
        let out = run.step(&rig.io).await;
        assert!(matches!(out, GraphOutcome::Failed(_)), "{a} {b}: {out:?}");
        assert_refuses_retry(&mut run);
    }
}

#[tokio::test]
async fn a_durable_run_with_a_child_failed_for_good_is_not_retried() {
    for (a, b) in DEAD {
        let rig = rig(Arc::new(InMemoryLedger::default()));
        let store = InMemCheckpoints::with_history();
        let mut run = started(&rig, a, b).await;
        store.save(run.checkpoint()).await.unwrap();
        let first = run.step_durable(&rig.io, &store).await;
        assert_eq!(first, Ok(GraphOutcome::Continue));
        store.save(run.checkpoint()).await.unwrap();
        let out = run.step_durable(&rig.io, &store).await.unwrap();
        assert!(matches!(out, GraphOutcome::Failed(_)), "{a} {b}: {out:?}");
        store.save(run.checkpoint()).await.unwrap();
        let mut back = GraphRun::restore(&store, run.run_id()).await.unwrap();
        assert_refuses_retry(&mut back);
    }
}

#[tokio::test]
async fn a_retry_runs_a_child_that_failed_beside_a_failed_tool() {
    for (a, b) in [("flaky", "shaky"), ("shaky", "flaky")] {
        let rig = rig(Arc::new(InMemoryLedger::default()));
        let mut run = forked(&rig, a, b).await;
        assert!(matches!(run.step(&rig.io).await, GraphOutcome::Failed(_)));
        run.retry(None).unwrap();
        assert_done(&finish(&mut run, &rig).await);
        assert_eq!(rig.calls(), [1, 2, 2, 0], "{a} {b}");
    }
}

#[tokio::test]
async fn a_retry_never_runs_a_sibling_that_finished_after_the_failure() {
    let cases = [
        ("flaky", "payer"),
        ("flaky", "pay"),
        ("shaky", "payer"),
        ("shaky", "pay"),
    ];
    for (a, b) in cases {
        let ledger = Arc::new(InMemoryLedger::default());
        let rig = rig(ledger.clone());
        let mut run = forked(&rig, a, b).await;
        assert!(matches!(run.step(&rig.io).await, GraphOutcome::Failed(_)));
        assert_eq!(rig.calls()[PAY], 2, "{a} {b}: the sibling ran in that step");
        run.retry(None).unwrap();
        assert_done(&finish(&mut run, &rig).await);
        assert_eq!(rig.calls()[PAY], 2, "{a} {b}");
        assert_eq!(run.usage().cost_usd_micros, 2_100, "{a} {b}");
        assert_eq!(ledger.usage(KEY).cost_usd_micros, 2_100, "{a} {b}");
    }
}

#[tokio::test]
async fn a_retry_beside_a_waiting_child_keeps_waiting() {
    for (a, b) in [("flaky", "asks"), ("asks", "flaky")] {
        let rig = rig(Arc::new(InMemoryLedger::default()));
        let mut run = forked(&rig, a, b).await;
        assert!(matches!(run.step(&rig.io).await, GraphOutcome::Failed(_)));
        run.retry(None).unwrap();
        let out = finish(&mut run, &rig).await;
        assert!(matches!(out, GraphOutcome::Waiting(_)), "{a} {b}: {out:?}");
    }
}

/// Returns the checkpoint a version that accepted `retry` saved: queued, one
/// step on, with no failure and every child run as the failed step left it.
async fn queued_by_an_older_retry(rig: &Rig, a: &str, b: &str) -> GraphRun {
    let mut run = forked(rig, a, b).await;
    assert!(matches!(run.step(&rig.io).await, GraphOutcome::Failed(_)));
    let mut cp = run.checkpoint();
    cp.step += 1;
    cp.state["steps"] = json!(cp.step);
    cp.state["status"] = json!({"status": "queued"});
    cp.state.as_object_mut().unwrap().remove("failure");
    GraphRun::from_checkpoint(&cp).unwrap()
}

#[tokio::test]
async fn an_older_queued_run_with_a_failed_child_fails_before_it_calls_anything() {
    for (b, retryable) in [("broken", false), ("outer", false), ("shaky", true)] {
        let rig = rig(Arc::new(InMemoryLedger::default()));
        let mut run = queued_by_an_older_retry(&rig, "flaky", b).await;
        let calls = rig.calls();
        let mut durable = run.clone();
        let store = InMemCheckpoints::with_history();
        let out = run.step(&rig.io).await;
        assert!(
            matches!(&out, GraphOutcome::Failed(e) if e.starts_with("node `b`: subflow: ")),
            "{b}: {out:?}"
        );
        assert_eq!(durable.step_durable(&rig.io, &store).await, Ok(out));
        assert_eq!(rig.calls(), calls, "{b}");
        assert_eq!(run.retryable(), retryable, "{b}");
        if retryable {
            run.retry(None).unwrap();
            assert_done(&finish(&mut run, &rig).await);
        }
    }
}

#[tokio::test]
async fn an_older_run_with_a_child_left_finished_applies_it() {
    let rig = rig(Arc::new(InMemoryLedger::default()));
    let run = forked(&rig, "flaky", "payer").await;
    let mut cp = run.checkpoint();
    let child: &mut Value = &mut cp.state["branches"][1]["at"]["run"];
    child["status"] = json!({"status": "done"});
    child["state"]["summary"] = json!("kept");
    let mut run = GraphRun::from_checkpoint(&cp).unwrap();
    assert!(matches!(run.step(&rig.io).await, GraphOutcome::Failed(_)));
    run.retry(None).unwrap();
    let GraphOutcome::Done(state) = finish(&mut run, &rig).await else {
        panic!("the run finishes");
    };
    assert_eq!(state["b"], json!("kept"));
}

/// An in-memory ledger that keeps holds, fails its period total read while
/// `reads_down`, and fails one hold after `holds_before_failure` others.
#[derive(Default)]
struct Cash {
    inner: InMemoryLedger,
    reads_down: AtomicBool,
    holds_before_failure: Mutex<Option<usize>>,
    taken: AtomicUsize,
    live: Mutex<BTreeSet<u64>>,
}

impl Cash {
    fn fail_the_hold_after(&self, others: usize) {
        *self.holds_before_failure.lock().unwrap() = Some(others);
    }

    fn total(&self) -> u64 {
        self.inner.usage(KEY).cost_usd_micros
    }

    fn assert_nothing_held(&self) {
        assert!(self.live.lock().unwrap().is_empty());
        let reserved = troupekit_agent::budget::reserved_in_process(self, KEY);
        assert_eq!(reserved, 0);
    }
}

#[async_trait]
impl UsageLedger for Cash {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    fn keeps_holds(&self) -> bool {
        true
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        match self.reads_down.load(SeqCst) {
            true => Err(CoreError::Store("read is down".into())),
            false => self.inner.period_total(key).await,
        }
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.inner.record(key, usage).await
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.inner.record_once(key, usage, op).await
    }

    async fn hold(&self, _: &[(&str, u64)], _: u64) -> Result<Hold, CoreError> {
        let mut left = self.holds_before_failure.lock().unwrap();
        match *left {
            Some(0) => {
                *left = None;
                return Err(CoreError::Store("hold is down".into()));
            }
            Some(n) => *left = Some(n - 1),
            None => {}
        }
        let id = self.taken.fetch_add(1, SeqCst) as u64 + 1;
        self.live.lock().unwrap().insert(id);
        Ok(Hold::Held(id))
    }

    async fn held(&self, _: &str) -> Result<u64, CoreError> {
        Ok(0)
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.live.lock().unwrap().remove(&id);
        Ok(())
    }
}

fn assert_ledger_failure(out: &GraphOutcome, what: &str) {
    let text = format!("usage ledger: store error: {what} is down");
    assert!(
        matches!(out, GraphOutcome::Failed(e) if e.ends_with(&text)),
        "{out:?}"
    );
}

#[tokio::test]
async fn a_child_hold_that_fails_is_retried_and_each_tool_pays_once() {
    for (a, b) in [("payer", "pay"), ("pay", "payer")] {
        let cash = Arc::new(Cash::default());
        let rig = rig(cash.clone());
        let mut run = forked(&rig, a, b).await;
        cash.fail_the_hold_after(1);
        assert_ledger_failure(&run.step(&rig.io).await, "hold");
        assert_eq!(
            rig.calls()[PAY],
            2,
            "{a} {b}: the sibling paid in that step"
        );
        assert_eq!((cash.total(), run.usage().cost_usd_micros), (1_400, 1_400));
        cash.assert_nothing_held();
        let mut restored = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
        assert!(run.retryable() && restored.retryable(), "{a} {b}");
        restored.retry(None).unwrap();
        assert_done(&finish(&mut restored, &rig).await);
        assert_eq!(rig.calls()[PAY], 3, "{a} {b}");
        assert_eq!(
            (cash.total(), restored.usage().cost_usd_micros),
            (2_100, 2_100)
        );
        cash.assert_nothing_held();
    }
}

#[tokio::test]
async fn a_step_that_fails_on_a_ledger_read_is_retried() {
    let cash = Arc::new(Cash::default());
    let rig = rig(cash.clone());
    let mut run = forked(&rig, "pay", "payer").await;
    cash.reads_down.store(true, SeqCst);
    assert_ledger_failure(&run.step(&rig.io).await, "read");
    cash.reads_down.store(false, SeqCst);
    run.retry(None).unwrap();
    assert_done(&finish(&mut run, &rig).await);
    assert_eq!(rig.calls()[PAY], 3);
    assert_eq!(cash.total(), 2_100);
    cash.assert_nothing_held();
}
