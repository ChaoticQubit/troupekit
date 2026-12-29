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
use troupekit_core::store::{Checkpoint, CheckpointStore, Hold, UsageLedger};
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
            "hosted" => single(name, "agent"),
            "nest" => single(name, "hosted"),
            _ => return Err(GraphError::Setup(format!("no flow `{name}`"))),
        };
        Flow::parse(&format!("test/{name}.toml"), &text)
            .map_err(|e| GraphError::Setup(e.to_string()))
    }
}

struct Rig {
    io: Io,
    calls: [Arc<AtomicUsize>; 4],
    flaky_keys: Arc<Mutex<Vec<String>>>,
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
    rig_with(ledger, ProviderErrorKind::Auth)
}

fn rig_with(ledger: Arc<dyn UsageLedger>, model_error: ProviderErrorKind) -> Rig {
    let flaky_keys: Arc<Mutex<Vec<String>>> = Default::default();
    let calls: [Arc<AtomicUsize>; 4] = Default::default();
    let mut tools = ToolRegistry::new();
    for (at, name) in [
        (PAY, "pay"),
        (FLAKY, "flaky"),
        (SHAKE, "shake"),
        (BAD, "bad"),
    ] {
        let count = calls[at].clone();
        let keys = flaky_keys.clone();
        tools
            .register(FnTool::new(name, move |_, ctx| {
                if at == FLAKY {
                    keys.lock().unwrap().extend(ctx.idempotency_key.clone());
                }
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
    let model = Arc::new(FnModel::new("fake/m", move |_| {
        Err(ProviderError::new(model_error, "bad key"))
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
        flaky_keys,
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
    records_down: AtomicBool,
}

impl Cash {
    fn record_up(&self) -> Result<(), CoreError> {
        match self.records_down.load(SeqCst) {
            true => Err(CoreError::Store("record is down".into())),
            false => Ok(()),
        }
    }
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
        self.record_up()?;
        self.inner.record(key, usage).await
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.record_up()?;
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

type Seen = Arc<Mutex<Vec<(&'static str, String, Value)>>>;

/// Records every call of its tools. `read` echoes its arguments in its
/// error and fails its first `fails` calls.
struct Probe {
    io: Io,
    seen: Seen,
}

impl Probe {
    fn of(&self, tool: &str) -> Vec<(String, Value)> {
        let seen = self.seen.lock().unwrap();
        let of_tool = seen.iter().filter(|(name, ..)| *name == tool);
        of_tool.map(|(_, k, a)| (k.clone(), a.clone())).collect()
    }
}

fn probe(fails: usize) -> Probe {
    let seen: Seen = Default::default();
    let mut tools = ToolRegistry::new();
    for name in ["seed", "set", "read", "see", "again", "shake"] {
        let log = seen.clone();
        tools
            .register(FnTool::new(name, move |args, ctx| {
                let mut log = log.lock().unwrap();
                let before = log.iter().filter(|(n, ..)| *n == name).count();
                let key = ctx.idempotency_key.clone().unwrap();
                log.push((name, key, args.clone()));
                let out = match name {
                    "seed" => Ok(ToolOutput::text("first-value")),
                    "set" => Ok(ToolOutput::text("later-value")),
                    "read" if before < fails => Err(ToolError::Failed(format!("busy {args}"))),
                    "shake" if before == 0 => Err(ToolError::Failed("busy".into())),
                    "again" => Ok(ToolOutput::text(if before == 0 { "true" } else { "false" })),
                    _ => Ok(ToolOutput::text("ran")),
                };
                async move { out }
            }))
            .unwrap();
    }
    let personas = PersonaLoader::new(vec![]);
    let agent = Arc::new(SimpleIo::new(tools));
    Probe {
        io: Io(SimpleGraphIo::new(agent, personas)),
        seen,
    }
}

fn step_toml(id: &str, tool: &str, reads: &str, writes: &str) -> String {
    format!(
        "[[nodes]]\nid = '{id}'\nkind = 'tool'\ntool = '{tool}'\nreads = [{reads}]\nwrites = '{writes}'\n"
    )
}

fn edge(from: &str, to: &str) -> String {
    format!("[[edges]]\nfrom = '{from}'\nto = '{to}'\n")
}

/// A fan-out of the flaky `read` of `x` (node `a`) and node `b`, which
/// overwrites `x`, then `see`, which reads `x` after the join.
fn args_flow(reader_first: bool, head: &str, b: &str) -> String {
    let (first, second) = if reader_first { ("a", "b") } else { ("b", "a") };
    let nodes = [
        step_toml("s", "seed", "", "x"),
        step_toml("a", "read", "'x'", "a"),
        b.to_string(),
        "[[nodes]]\nid = 'j'\nkind = 'join'\n".to_string(),
        step_toml("c", "see", "'x'", "c"),
        "[[nodes]]\nid = 'e'\nkind = 'end'\n".to_string(),
    ];
    let edges = [
        edge("s", first),
        edge("s", second),
        edge("a", "j"),
        edge("b", "j"),
        edge("j", "c"),
        edge("c", "e"),
    ];
    format!(
        "name = 'args'\nstart = 's'\n{head}[state]\nx = 'string?'\na = 'string?'\nc = 'string?'\nneed = 'string'\n{}{}",
        nodes.concat(),
        edges.concat()
    )
}

fn setter() -> String {
    step_toml("b", "set", "", "x")
}

async fn begun(probe: &Probe, toml: &str) -> GraphRun {
    begun_with(probe, toml, Map::new()).await
}

async fn begun_with(probe: &Probe, toml: &str, input: Map<String, Value>) -> GraphRun {
    let flow = Flow::parse("test/args.toml", toml).unwrap();
    let mut run = GraphRun::start(flow, input, Limits::default(), &probe.io)
        .await
        .unwrap();
    assert_eq!(run.step(&probe.io).await, GraphOutcome::Continue);
    run
}

fn failure_text(out: GraphOutcome) -> String {
    match out {
        GraphOutcome::Failed(error) => error,
        other => panic!("{other:?}"),
    }
}

fn assert_same_calls(calls: &[(String, Value)], x: &Value, what: &str) {
    assert!(calls.len() > 1, "{what}: {calls:?}");
    for (key, args) in calls {
        assert_eq!((key, args), (&calls[0].0, &json!({ "x": x })), "{what}");
    }
}

#[tokio::test]
async fn a_retried_tool_keeps_its_arguments_when_a_sibling_writes_what_it_reads() {
    for reader_first in [true, false] {
        for reload in [false, true] {
            let probe = probe(1);
            let mut run = begun(&probe, &args_flow(reader_first, "", &setter())).await;
            failure_text(run.step(&probe.io).await);
            if reload {
                run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
            }
            run.retry(None).unwrap();
            if reload {
                run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
            }
            assert_done(&drive_on(&mut run, &probe).await);
            let what = format!("reader first {reader_first}, reload {reload}");
            assert_same_calls(&probe.of("read"), &json!("first-value"), &what);
            assert_eq!(probe.of("see")[0].1, json!({"x": "later-value"}), "{what}");
        }
    }
}

#[tokio::test]
async fn a_retried_tool_keeps_its_arguments_with_a_store() {
    for reader_first in [true, false] {
        let probe = probe(1);
        let store = InMemCheckpoints::with_history();
        let flow = Flow::parse("test/args.toml", &args_flow(reader_first, "", &setter())).unwrap();
        let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &probe.io)
            .await
            .unwrap();
        store.save(run.checkpoint()).await.unwrap();
        for _ in 0..2 {
            run.step_durable(&probe.io, &store).await.unwrap();
            store.save(run.checkpoint()).await.unwrap();
        }
        let mut run = GraphRun::restore(&store, run.run_id()).await.unwrap();
        run.retry(None).unwrap();
        store.save(run.checkpoint()).await.unwrap();
        let mut last = GraphOutcome::Continue;
        for _ in 0..5 {
            last = run.step_durable(&probe.io, &store).await.unwrap();
            store.save(run.checkpoint()).await.unwrap();
            if last != GraphOutcome::Continue {
                break;
            }
        }
        assert_done(&last);
        assert_same_calls(&probe.of("read"), &json!("first-value"), "store");
    }
}

async fn drive_on(run: &mut GraphRun, probe: &Probe) -> GraphOutcome {
    loop {
        match run.step(&probe.io).await {
            GraphOutcome::Continue => {}
            out => return out,
        }
    }
}

#[tokio::test]
async fn a_retried_tool_keeps_its_first_arguments_after_a_state_edit() {
    let probe = probe(1);
    let mut run = begun(&probe, &args_flow(true, "", &setter())).await;
    failure_text(run.step(&probe.io).await);
    run.retry(None).unwrap();
    run.update_state("x", json!("edited"), None).unwrap();
    assert_done(&drive_on(&mut run, &probe).await);
    assert_same_calls(&probe.of("read"), &json!("first-value"), "edit");
    assert_eq!(probe.of("see")[0].1, json!({"x": "edited"}));
}

const LOOP: &str =
    "name = 'loop'\nstart = 'a'\n[state]\nx = 'string?'\na = 'string?'\nagain = 'bool'\n";

#[tokio::test]
async fn two_retries_keep_the_first_call_and_a_later_visit_starts_fresh() {
    let probe = probe(2);
    let toml = format!(
        "{LOOP}{}{}{}[[nodes]]\nid = 'r'\nkind = 'router'\ncondition = 'flag(again)'\n[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}{}{}when = 'true'\n{}when = 'false'\n",
        step_toml("a", "read", "'x'", "a"),
        step_toml("b", "set", "", "x"),
        step_toml("c", "again", "", "again"),
        edge("a", "b"),
        edge("b", "c"),
        edge("c", "r"),
        edge("r", "a"),
        edge("r", "e"),
    );
    let flow = Flow::parse("test/loop.toml", &toml).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &probe.io)
        .await
        .unwrap();
    for _ in 0..2 {
        failure_text(run.step(&probe.io).await);
        run.retry(None).unwrap();
    }
    assert_done(&drive_on(&mut run, &probe).await);
    let calls = probe.of("read");
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_same_calls(&calls[..3], &Value::Null, "first visit");
    assert_ne!(calls[3].0, calls[0].0);
    assert_eq!(calls[3].1, json!({"x": "later-value"}));
}

#[tokio::test]
async fn a_tool_keeps_its_key_when_a_child_fails_retryably_beside_it() {
    for (a, b) in [("read", "shaky"), ("shaky", "read")] {
        let probe = probe(1);
        let body = |id: &str, kind: &str| match kind {
            "read" => step_toml(id, "read", "", id),
            flow => format!(
                "[[nodes]]\nid = '{id}'\nkind = 'flow'\nflow = '{flow}'\nreads = ['topic']\nreturns = 'summary'\nwrites = '{id}'\n"
            ),
        };
        let toml = format!(
            "name = 'beside'\nstart = 's'\n[state]\ntopic = 'string?'\ns = 'string?'\na = 'string?'\nb = 'string?'\n{}{}{}[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}{}{}{}",
            step_toml("s", "seed", "", "s"),
            body("a", a),
            body("b", b),
            edge("s", "a"),
            edge("s", "b"),
            edge("a", "j"),
            edge("b", "j"),
            edge("j", "e"),
        );
        let mut run = begun(&probe, &toml).await;
        failure_text(run.step(&probe.io).await);
        run.retry(None).unwrap();
        assert_done(&drive_on(&mut run, &probe).await);
        let calls = probe.of("read");
        assert_eq!(calls.len(), 2, "{a} {b}");
        assert_eq!(calls[0].0, calls[1].0, "{a} {b}");
    }
}

#[tokio::test]
async fn a_tool_keeps_its_key_when_the_failed_run_settles_its_debt_first() {
    let cash = Arc::new(Cash::default());
    let rig = rig(cash.clone());
    let mut run = forked(&rig, "flaky", "pay").await;
    cash.records_down.store(true, SeqCst);
    assert!(matches!(run.step(&rig.io).await, GraphOutcome::Failed(_)));
    cash.records_down.store(false, SeqCst);
    assert!(run.owes(), "the refused spend is owed");
    let failed_at = run.checkpoint().step;
    run.step(&rig.io).await;
    assert!(run.checkpoint().step > failed_at, "settling takes a step");
    run.retry(None).unwrap();
    assert_done(&finish(&mut run, &rig).await);
    let keys = rig.flaky_keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], keys[1]);
}

#[tokio::test]
async fn a_tool_failed_for_good_wins_over_a_retryable_one() {
    for (a, b, dead) in [("flaky", "bad", "b"), ("bad", "flaky", "a")] {
        let rig = rig(Arc::new(InMemoryLedger::default()));
        let mut run = forked(&rig, a, b).await;
        let error = failure_text(run.step(&rig.io).await);
        assert!(error.starts_with(&format!("node `{dead}`: ")), "{error}");
        assert_refuses_retry(&mut run);
        assert_eq!(rig.calls()[BAD], 1, "{a} {b}");
    }
}

#[tokio::test]
async fn an_any_join_ends_on_a_dead_branch_with_or_without_a_flaky_sibling() {
    let mut ends = Vec::new();
    for sibling in ["pay", "flaky"] {
        let rig = rig(Arc::new(InMemoryLedger::default()));
        let toml = fan(sibling, "bad").replace("kind = 'join'", "kind = 'join'\nmode = 'any'");
        let flow = Flow::parse("test/any.toml", &toml).unwrap();
        let mut input = Map::new();
        input.insert("topic".into(), json!("rust"));
        let mut run = GraphRun::start(flow, input, Limits::default(), &rig.io)
            .await
            .unwrap();
        assert_eq!(run.step(&rig.io).await, GraphOutcome::Continue);
        ends.push((failure_text(run.step(&rig.io).await), run.retryable()));
    }
    assert_eq!(ends[0], ends[1]);
    assert!(!ends[0].1);
}

#[tokio::test]
async fn the_failure_code_and_the_error_name_the_same_branch() {
    for reader_first in [true, false] {
        let probe = probe(1);
        let missing = step_toml("b", "set", "'need'", "c");
        let mut run = begun(&probe, &args_flow(reader_first, "", &missing)).await;
        let error = failure_text(run.step(&probe.io).await);
        assert!(error.starts_with("node `b`: "), "{error}");
        assert_eq!(run.failure_code(), "missing_input");
        assert!(!run.retryable());
    }
}

const HIDDEN: &str = "untracked = ['x']\n";

#[tokio::test]
async fn a_retry_in_one_process_reuses_untracked_arguments_it_never_saves() {
    for reader_first in [true, false] {
        let probe = probe(2);
        let mut run = begun(&probe, &args_flow(reader_first, HIDDEN, &setter())).await;
        for _ in 0..2 {
            let error = failure_text(run.step(&probe.io).await);
            assert!(!error.contains("first-value"), "{error}");
            let saved = run.checkpoint().state.to_string();
            assert!(!saved.contains("first-value"), "{saved}");
            run.retry(None).unwrap();
        }
        assert_done(&drive_on(&mut run, &probe).await);
        assert_eq!(probe.of("read").len(), 3);
        assert_same_calls(&probe.of("read"), &json!("first-value"), "hidden");
    }
}

#[tokio::test]
async fn a_reloaded_retry_that_lost_an_untracked_value_fails_for_good() {
    for reader_first in [true, false] {
        let probe = probe(1);
        let mut run = begun(&probe, &args_flow(reader_first, HIDDEN, &setter())).await;
        failure_text(run.step(&probe.io).await);
        let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
        run.retry(None).unwrap();
        let error = failure_text(drive_on(&mut run, &probe).await);
        assert!(error.starts_with("node `a`: "), "{error}");
        assert!(error.contains("untracked value"), "{error}");
        assert!(!run.retryable());
        assert_eq!(probe.of("read").len(), 1);
    }
}

#[tokio::test]
async fn sqlite_counts_one_charge_when_a_stopped_call_lost_its_reply() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("charges.db");
    let store = Arc::new(
        troupekit_store_sqlite::SqliteStore::open(&db)
            .await
            .unwrap(),
    );
    let ledger = store.clone();
    let charged = Arc::new(tokio::sync::Notify::new());
    let notify = charged.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = attempts.clone();
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("pay", move |args, ctx| {
            assert_eq!(args, json!({"topic":"cost"}));
            let ledger = ledger.clone();
            let first = calls.fetch_add(1, SeqCst) == 0;
            let notify = notify.clone();
            async move {
                let key = ctx.idempotency_key.unwrap();
                ledger.record_once(KEY, paid().usage, &key).await.unwrap();
                if first {
                    notify.notify_one();
                    std::future::pending::<()>().await;
                }
                Ok(paid())
            }
        }))
        .unwrap();
    let io = SimpleGraphIo::new(Arc::new(SimpleIo::new(tools)), PersonaLoader::new(vec![]));
    let source =
        single("payment", "pay").replace("tool = 'pay'", "tool = 'pay'\nreads = ['topic']");
    let flow = Flow::parse("pay.toml", &source).unwrap();
    let input = json!({"topic":"cost"}).as_object().unwrap().clone();
    let mut run = GraphRun::start(flow, input, Limits::default(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    tokio::select! {
        out = run.step_durable(&io, store.as_ref()) => panic!("charge must still be pending: {out:?}"),
        () = charged.notified() => {}
        () = tokio::time::sleep(std::time::Duration::from_secs(10)) => panic!("charge never landed"),
    }
    drop(run);
    assert_eq!(store.period_total(KEY).await.unwrap(), 700);
    let mut run = GraphRun::restore(store.as_ref(), id).await.unwrap();
    run.stop(troupekit_graph::Stop::Cancelled).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let mut run = GraphRun::restore(store.as_ref(), id).await.unwrap();
    run.retry(None).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let mut run = GraphRun::restore(store.as_ref(), id).await.unwrap();
    run.update_state("topic", json!("edited"), None).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let mut run = GraphRun::restore(store.as_ref(), id).await.unwrap();
    assert_done(&run.step_durable(&io, store.as_ref()).await.unwrap());
    assert_eq!(run.state()["topic"], "edited");
    assert_eq!(attempts.load(SeqCst), 2);
    assert_eq!(store.period_total(KEY).await.unwrap(), 700);
}

#[tokio::test]
async fn stopped_approval_shows_the_value_that_the_next_tool_uses() {
    let probe = probe(0);
    let source = format!(
        "name = 'pay'\nstart = 'h'\n[state]\nx = 'string'\nok = 'bool'\ny = 'string'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nreads = ['x']\nwrites = 'ok'\n{}[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}",
        step_toml("pay", "see", "'x'", "y"),
        edge("h", "pay"),
        edge("pay", "e"),
    );
    let flow = Flow::parse("test/approval.toml", &source).unwrap();
    let input = json!({"x":"original"}).as_object().unwrap().clone();
    let mut run = GraphRun::start(flow, input, Limits::default(), &probe.io)
        .await
        .unwrap();
    run.stop(troupekit_graph::Stop::Cancelled).unwrap();
    let mut run = reload_and_retry(&run.checkpoint());
    run.update_state("x", json!("edited"), None).unwrap();
    assert!(matches!(
        drive_on(&mut run, &probe).await,
        GraphOutcome::Waiting(_)
    ));
    assert_eq!(run.pending_human()[0].data["x"], json!("edited"));
    run.update_state("x", json!("latest"), None).unwrap();
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    let seen = run.pending_human()[0].data.clone();
    assert_eq!(seen["x"], json!("latest"));
    run.resume("h", json!(true)).unwrap();
    assert_done(&drive_on(&mut run, &probe).await);
    assert_eq!(args_of(&probe, "see"), [Value::Object(seen)]);
}

fn parallel_human(approval: bool, mapped: bool) -> String {
    let (ask, writes) = if approval {
        ("approval", "ok")
    } else {
        ("question", "x")
    };
    let after = if mapped {
        format!(
            "[[nodes]]\nid = 'after'\nkind = 'map'\nover = 'xs'\nitem = 'item'\nbody = 'w'\nwrites = 'out'\n{}",
            step_toml("w", "see", "'item', 'x'", "y")
        )
    } else {
        step_toml("after", "see", "'x'", "y")
    };
    let nodes = [
        step_toml("s", "seed", "", "seed"),
        format!(
            "[[nodes]]\nid = 'h'\nkind = 'human'\nask = '{ask}'\nreads = ['x']\nwrites = '{writes}'\n"
        ),
        after,
        step_toml("b", "read", "'x'", "b"),
        "[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n".to_string(),
    ];
    let edges = [
        edge("s", "h"),
        edge("s", "b"),
        edge("h", "after"),
        edge("after", "j"),
        edge("b", "j"),
        edge("j", "e"),
    ];
    format!(
        "name = 'parallel'\nstart = 's'\n[state]\nseed = 'string?'\nx = 'string'\nxs = 'list?'\nitem = 'string?'\nout = 'list?'\ny = 'string?'\nb = 'string?'\nok = 'bool'\n{}{}",
        nodes.concat(),
        edges.concat()
    )
}

#[tokio::test]
async fn a_waiting_approval_resumes_with_the_edit_while_a_sibling_retries() {
    let probe = probe(0);
    let input = json!({"x":"original"}).as_object().unwrap().clone();
    let mut run = begun_with(&probe, &parallel_human(true, false), input).await;
    assert_eq!(run.pending_human()[0].node, "h");
    run.stop(troupekit_graph::Stop::Cancelled).unwrap();
    let mut run = reload_and_retry(&run.checkpoint());
    run.update_state("x", json!("edited"), None).unwrap();
    assert_eq!(run.pending_human()[0].data["x"], "edited");
    run.resume("h", json!(true)).unwrap();
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert_done(&drive_on(&mut run, &probe).await);
    assert_eq!(args_of(&probe, "see"), [json!({"x":"edited"})]);
    assert_eq!(args_of(&probe, "read"), [json!({"x":"original"})]);
    assert_ne!(probe.of("read")[0].0, probe.of("see")[0].0);
}

#[tokio::test]
async fn a_deferred_human_answer_requires_the_interrupted_step_and_its_value() {
    let probe = probe(0);
    let input = json!({"x":"original"}).as_object().unwrap().clone();
    let mut run = begun_with(&probe, &parallel_human(true, false), input).await;
    run.stop(troupekit_graph::Stop::Cancelled).unwrap();
    run.retry(None).unwrap();
    run.resume("h", json!(true)).unwrap();
    let cp = run.checkpoint();
    let mut bad = cp.clone();
    bad.state.as_object_mut().unwrap().remove("stopped_step");
    assert_refused(
        &bad,
        "interrupted step",
        "a deferred answer without a replay",
    );
    let mut bad = cp.clone();
    bad.state["state"].as_object_mut().unwrap().remove("ok");
    bad.state.as_object_mut().unwrap().remove("stopped_inputs");
    assert_refused(&bad, "answer", "a deferred approval without a value");
    let mut fork = GraphRun::fork(&cp).unwrap();
    assert_done(&drive_on(&mut fork, &probe).await);
    assert_eq!(args_of(&probe, "see"), [json!({"x":"original"})]);
}

#[tokio::test]
async fn sqlite_replays_the_interrupted_sibling_before_dispatching_post_answer_work() {
    for (edit, mapped) in [(true, false), (false, false), (true, true), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            troupekit_store_sqlite::SqliteStore::open(dir.path().join("sibling.db"))
                .await
                .unwrap(),
        );
        let mut tools = ToolRegistry::new();
        let seen: Seen = Default::default();
        let charged = Arc::new(tokio::sync::Notify::new());
        for name in ["seed", "read", "see"] {
            let log = seen.clone();
            let notify = charged.clone();
            let ledger = store.clone();
            tools
                .register(FnTool::new(name, move |args, ctx| {
                    let key = ctx.idempotency_key.clone().unwrap();
                    let mut log = log.lock().unwrap();
                    let first = !log.iter().any(|(other, ..)| *other == name);
                    log.push((name, key.clone(), args));
                    let notify = notify.clone();
                    let ledger = ledger.clone();
                    async move {
                        if name == "read" {
                            ledger.record_once(KEY, paid().usage, &key).await.unwrap();
                            if first {
                                notify.notify_one();
                                std::future::pending::<()>().await;
                            }
                            return Ok(paid());
                        }
                        Ok(ToolOutput::text("done"))
                    }
                }))
                .unwrap();
        }
        let probe = Probe {
            io: Io(SimpleGraphIo::new(
                Arc::new(SimpleIo::new(tools)),
                PersonaLoader::new(vec![]),
            )),
            seen,
        };
        let input = json!({"x":"original","xs":["one","two"]})
            .as_object()
            .unwrap()
            .clone();
        let flow = Flow::parse("test/parallel.toml", &parallel_human(false, mapped)).unwrap();
        let mut run = GraphRun::start(flow, input, Limits::default(), &probe.io)
            .await
            .unwrap();
        let id = run.run_id();
        store.save(run.checkpoint()).await.unwrap();
        assert_eq!(
            run.step_durable(&probe.io, store.as_ref()).await.unwrap(),
            GraphOutcome::Continue
        );
        store.save(run.checkpoint()).await.unwrap();
        assert_eq!(run.pending_human()[0].node, "h");
        tokio::select! {
            out = run.step_durable(&probe.io, store.as_ref()) => panic!("charge must still be pending: {out:?}"),
            () = charged.notified() => {}
            () = tokio::time::sleep(std::time::Duration::from_secs(10)) => panic!("charge never landed"),
        }
        drop(run);
        let mut run = GraphRun::restore(store.as_ref(), id).await.unwrap();
        run.stop(troupekit_graph::Stop::Cancelled).unwrap();
        store.save(run.checkpoint()).await.unwrap();
        run.retry(None).unwrap();
        store.save(run.checkpoint()).await.unwrap();
        if edit {
            run.update_state("x", json!("edited"), None).unwrap();
            store.save(run.checkpoint()).await.unwrap();
        }
        run.resume("h", json!("answer")).unwrap();
        assert!(run.pending_human().is_empty());
        assert_eq!(run.state()["x"], "answer");
        store.save(run.checkpoint()).await.unwrap();
        let mut run = GraphRun::restore(store.as_ref(), id).await.unwrap();
        loop {
            let result = run.step_durable(&probe.io, store.as_ref()).await.unwrap();
            store.save(run.checkpoint()).await.unwrap();
            if !matches!(result, GraphOutcome::Continue) {
                assert_done(&result);
                break;
            }
        }
        let calls = probe.of("read");
        assert_eq!(calls.len(), 2);
        assert_same_calls(&calls, &json!("original"), "interrupted sibling");
        assert_eq!(store.period_total(KEY).await.unwrap(), 700);
        let after = probe.of("see");
        assert_eq!(after.len(), if mapped { 2 } else { 1 });
        for (key, args) in after {
            assert_ne!(key, calls[0].0);
            assert_eq!(args["x"], "answer");
        }
    }
}

#[tokio::test]
async fn stopped_empty_map_replaces_only_the_input_it_writes() {
    let mut probe = probe(0);
    let routed = Arc::new(Mutex::new(Vec::new()));
    let seen = routed.clone();
    probe
        .io
        .0
        .conditions
        .register(
            "pick",
            Arc::new(move |state, _| {
                seen.lock()
                    .unwrap()
                    .push((state["out"].clone(), state["z"].clone()));
                Ok("go".to_string())
            }),
        )
        .unwrap();
    let source = format!(
        "name = 'mapped'\nstart = 'm'\n[state]\nxs = 'list'\nx = 'string?'\ny = 'string?'\nz = 'string'\nout = 'list?'\n[[nodes]]\nid = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'x'\nbody = 'w'\nwrites = 'out'\n{}[[nodes]]\nid = 'r'\nkind = 'router'\ncondition = 'pick()'\n{}[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}when = 'go'\n{}",
        step_toml("w", "read", "'x'", "y"),
        step_toml("after", "see", "'out', 'z'", "y"),
        edge("m", "r"),
        edge("r", "after"),
        edge("after", "e"),
    );
    let flow = Flow::parse("test/empty-map.toml", &source).unwrap();
    let input = json!({"xs":[],"out":["old"],"z":"original"})
        .as_object()
        .unwrap()
        .clone();
    let mut run = GraphRun::start(flow, input, Limits::default(), &probe.io)
        .await
        .unwrap();
    run.stop(troupekit_graph::Stop::Cancelled).unwrap();
    let mut run = reload_and_retry(&run.checkpoint());
    run.update_state("out", json!(["edited"]), None).unwrap();
    run.update_state("z", json!("edited"), None).unwrap();
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert_done(&drive_on(&mut run, &probe).await);
    assert_eq!(run.state()["out"], json!([]));
    assert_eq!(run.state()["z"], json!("edited"));
    assert_eq!(*routed.lock().unwrap(), [(json!([]), json!("original"))]);
    assert_eq!(args_of(&probe, "see"), [json!({"out":[],"z":"original"})]);
}

#[tokio::test]
async fn stopped_map_uses_original_items_and_reads_until_the_next_step() {
    let probe = probe(0);
    let source = format!(
        "name = 'mapped'\nstart = 'm'\n[state]\nxs = 'list'\nx = 'string?'\ny = 'string?'\nz = 'string?'\nout = 'list?'\n[[nodes]]\nid = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'x'\nbody = 'w'\nwrites = 'out'\n{}{}[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}",
        step_toml("w", "read", "'x', 'z'", "y"),
        step_toml("after", "see", "'xs', 'z'", "y"),
        edge("m", "after"),
        edge("after", "e"),
    );
    let flow = Flow::parse("test/edited-map.toml", &source).unwrap();
    let input = json!({"xs": ["first"]}).as_object().unwrap().clone();
    let mut run = GraphRun::start(flow, input, Limits::default(), &probe.io)
        .await
        .unwrap();
    let before = run.checkpoint();
    assert_eq!(run.step(&probe.io).await, GraphOutcome::Continue);
    let mut run = GraphRun::from_checkpoint(&before).unwrap();
    run.stop(troupekit_graph::Stop::Cancelled).unwrap();
    let mut run = reload_and_retry(&run.checkpoint());
    run.update_state("xs", json!(["changed"]), None).unwrap();
    run.update_state("z", json!("added"), None).unwrap();
    run.update_state("xs", json!(["latest"]), None).unwrap();
    let saved = run.checkpoint();
    let mut run = GraphRun::from_checkpoint(&saved).unwrap();
    assert_done(&drive_on(&mut run, &probe).await);
    let calls = probe.of("read");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[1].1, json!({"x":"first","z":null}));
    assert_eq!(
        args_of(&probe, "see"),
        [json!({"xs":["latest"],"z":"added"})]
    );
    let mut fork = GraphRun::fork(&saved).unwrap();
    assert_done(&drive_on(&mut fork, &probe).await);
    assert_eq!(
        args_of(&probe, "read")[2],
        json!({"x":"latest","z":"added"})
    );
    let mut bad = saved;
    bad.state["stopped_inputs"]["xs"] = json!({"present":"not a list"});
    assert_refused(&bad, "invalid stopped input", "wrong original list type");
}

#[tokio::test]
async fn crash_never_repeats_a_tool_with_null_in_place_of_a_lost_value() {
    for stop in [false, true] {
        let probe = probe(1);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replay.db");
        let store = troupekit_store_sqlite::SqliteStore::open(&path)
            .await
            .unwrap();
        let flow = Flow::parse("test/args.toml", &args_flow(true, HIDDEN, &setter())).unwrap();
        let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &probe.io)
            .await
            .unwrap();
        let id = run.run_id();
        store.save(run.checkpoint()).await.unwrap();
        assert_eq!(
            run.step_durable(&probe.io, &store).await.unwrap(),
            GraphOutcome::Continue
        );
        store.save(run.checkpoint()).await.unwrap();
        failure_text(run.step_durable(&probe.io, &store).await.unwrap());
        drop(run);
        drop(store);
        let store = troupekit_store_sqlite::SqliteStore::open(&path)
            .await
            .unwrap();
        assert_eq!(args_of(&probe, "read"), [json!({"x":"first-value"})]);
        for row in store.branch_writes(id, 2).await.unwrap() {
            assert!(!row.write().to_string().contains("first-value"));
        }
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        if stop {
            run.stop(troupekit_graph::Stop::Cancelled).unwrap();
            store.save(run.checkpoint()).await.unwrap();
            run = GraphRun::restore(&store, id).await.unwrap();
            run.retry(None).unwrap();
            store.save(run.checkpoint()).await.unwrap();
            run.update_state("need", json!("edited"), None).unwrap();
            assert!(run.update_state("x", json!("secret"), None).is_err());
            assert!(!run.checkpoint().state.to_string().contains("first-value"));
            store.save(run.checkpoint()).await.unwrap();
            run = GraphRun::restore(&store, id).await.unwrap();
        }
        let outcome = run.step_durable(&probe.io, &store).await.unwrap();
        assert_eq!(args_of(&probe, "read"), [json!({"x":"first-value"})]);
        let error = failure_text(outcome);
        assert!(error.contains("untracked value"), "{error}");
        assert!(!run.retryable());
    }
}

#[tokio::test]
async fn a_kept_result_wins_even_when_its_untracked_input_is_gone() {
    let probe = probe(0);
    let store = InMemCheckpoints::with_history();
    let flow = Flow::parse("test/args.toml", &args_flow(false, HIDDEN, &setter())).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &probe.io)
        .await
        .unwrap();
    let id = run.run_id();
    for _ in 0..2 {
        store.save(run.checkpoint()).await.unwrap();
        assert_eq!(
            run.step_durable(&probe.io, &store).await.unwrap(),
            GraphOutcome::Continue
        );
    }
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    assert_eq!(
        run.step_durable(&probe.io, &store).await.unwrap(),
        GraphOutcome::Continue
    );
    assert_done(&drive_on(&mut run, &probe).await);
    assert_eq!(args_of(&probe, "read"), [json!({"x":"first-value"})]);
    assert_eq!(args_of(&probe, "see"), [json!({"x":"later-value"})]);
}

#[tokio::test]
async fn a_store_without_branch_writes_refuses_the_unsaved_call_before_dispatch() {
    let probe = probe(0);
    let store = InMemCheckpoints::default();
    let mut run = begun(&probe, &args_flow(true, HIDDEN, &setter())).await;
    let error = run.step_durable(&probe.io, &store).await.unwrap_err();
    assert!(matches!(error, GraphError::Checkpoint(ref why) if why.contains("branch writes")));
    assert!(!run.ran_work());
    assert!(probe.of("read").is_empty());
    assert!(probe.of("set").is_empty());
}

#[tokio::test]
async fn a_stopped_checkpoint_cannot_assign_a_future_tool_key() {
    let probe = probe(0);
    let mut run = begun(&probe, &args_flow(true, "", &setter())).await;
    run.stop(troupekit_graph::Stop::Cancelled).unwrap();
    let mut cp = run.checkpoint();
    for step in [0, cp.step + 1] {
        cp.state["stopped_step"] = json!(step);
        assert_refused(&cp, "stopped step", "out-of-range original call step");
    }
}

#[tokio::test]
async fn a_fork_of_a_failed_run_calls_anew() {
    let probe = probe(1);
    let mut run = begun(&probe, &args_flow(true, HIDDEN, &setter())).await;
    failure_text(run.step(&probe.io).await);
    let mut cp = run.checkpoint();
    for branch in cp.state["branches"].as_array_mut().unwrap() {
        branch.as_object_mut().unwrap().remove("call");
    }
    let mut fork = GraphRun::fork(&cp).unwrap();
    fork.retry(None).unwrap();
    assert_done(&drive_on(&mut fork, &probe).await);
    let calls = probe.of("read");
    assert_ne!(calls[0].0, calls[1].0);
}

#[tokio::test]
async fn an_older_checkpoint_keeps_the_key_with_or_without_a_saved_pin() {
    for pinned in [true, false] {
        let probe = probe(1);
        let mut run = begun(&probe, &args_flow(true, "", &setter())).await;
        failure_text(run.step(&probe.io).await);
        let mut cp = run.checkpoint();
        for branch in cp.state["branches"].as_array_mut().unwrap() {
            let branch = branch.as_object_mut().unwrap();
            match branch.get_mut("call") {
                Some(call) if pinned => {
                    call.as_object_mut().unwrap().remove("args");
                }
                _ => {
                    branch.remove("call");
                }
            }
        }
        let mut run = GraphRun::from_checkpoint(&cp).unwrap();
        run.retry(None).unwrap();
        assert_done(&drive_on(&mut run, &probe).await);
        let calls = probe.of("read");
        assert_eq!(calls[0].0, calls[1].0, "pinned {pinned}");
    }
}

#[tokio::test]
async fn a_nested_host_failure_of_an_older_run_stays_a_host_failure() {
    let rig = rig_with(Arc::new(InMemoryLedger::default()), ProviderErrorKind::Host);
    let mut run = queued_by_an_older_retry(&rig, "payer", "nest").await;
    let mut cp = run.checkpoint();
    let child: &mut Value = &mut cp.state["branches"][1]["at"]["run"];
    child["status"] = json!({"status": "queued"});
    child.as_object_mut().unwrap().remove("failure");
    run = GraphRun::from_checkpoint(&cp).unwrap();
    failure_text(run.step(&rig.io).await);
    assert!(run.host_failed());
}

/// `s` fans out to `g` then `d`, and to the twice failing `a`.
fn late_tool_flow(late_first: bool) -> String {
    let (first, second) = if late_first { ("g", "a") } else { ("a", "g") };
    let nodes = [
        step_toml("s", "seed", "", "s"),
        step_toml("a", "read", "", "a"),
        step_toml("g", "see", "", "g"),
        step_toml("d", "shake", "", "d"),
        "[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n".to_string(),
    ];
    let edges = [
        edge("s", first),
        edge("s", second),
        edge("g", "d"),
        edge("a", "j"),
        edge("d", "j"),
        edge("j", "e"),
    ];
    format!(
        "name = 'late'\nstart = 's'\n[state]\ns = 'string?'\na = 'string?'\ng = 'string?'\nd = 'string?'\n{}{}",
        nodes.concat(),
        edges.concat()
    )
}

#[tokio::test]
async fn an_older_run_with_one_pin_keeps_the_key_of_every_failed_tool() {
    for late_first in [true, false] {
        let probe = probe(2);
        let mut run = begun(&probe, &late_tool_flow(late_first)).await;
        failure_text(run.step(&probe.io).await);
        run.retry(None).unwrap();
        failure_text(run.step(&probe.io).await);
        assert_eq!((probe.of("read").len(), probe.of("shake").len()), (2, 1));
        let mut cp = run.checkpoint();
        for branch in cp.state["branches"].as_array_mut().unwrap() {
            let branch = branch.as_object_mut().unwrap();
            if branch["node"] == "a" {
                branch["call"].as_object_mut().unwrap().remove("args");
            } else {
                branch.remove("call");
            }
        }
        let mut run = GraphRun::from_checkpoint(&cp).unwrap();
        run.retry(None).unwrap();
        assert_done(&drive_on(&mut run, &probe).await);
        for (tool, count) in [("read", 3), ("shake", 2)] {
            let calls = probe.of(tool);
            assert_eq!(calls.len(), count, "{tool} {late_first}");
            for (key, _) in &calls {
                assert_eq!(key, &calls[0].0, "{tool} {late_first}");
            }
        }
    }
}
#[tokio::test]
async fn a_reloaded_retry_repeats_a_call_whose_untracked_value_was_never_set() {
    let probe = probe(1);
    let toml = format!(
        "name = 'unset'\nstart = 's'\n{HIDDEN}[state]\nx = 'string?'\ns = 'string?'\na = 'string?'\n{}{}[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}",
        step_toml("s", "seed", "", "s"),
        step_toml("a", "read", "'x'", "a"),
        edge("s", "a"),
        edge("a", "e"),
    );
    let mut run = begun(&probe, &toml).await;
    failure_text(run.step(&probe.io).await);
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    run.retry(None).unwrap();
    assert_done(&drive_on(&mut run, &probe).await);
    assert_eq!(probe.of("read").len(), 2);
    assert_same_calls(&probe.of("read"), &Value::Null, "never set");
}
/// A run failed at the tool node `a`, or at the body `w` of a map.
async fn failed_at_a_tool(mapped: bool) -> Checkpoint {
    let probe = probe(1);
    let (toml, input) = if mapped {
        let toml = format!(
            "name = 'mapped'\nstart = 'm'\n[state]\nxs = 'list'\nx = 'string?'\ny = 'string?'\nout = 'list?'\n[[nodes]]\nid = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'x'\nbody = 'w'\nwrites = 'out'\n{}[[nodes]]\nid = 'e'\nkind = 'end'\n{}",
            step_toml("w", "read", "'x'", "y"),
            edge("m", "e"),
        );
        (toml, json!({"xs": ["one"]}))
    } else {
        (args_flow(true, "", &setter()), json!({}))
    };
    let flow = Flow::parse("test/failed.toml", &toml).unwrap();
    let input = input.as_object().unwrap().clone();
    let mut run = GraphRun::start(flow, input, Limits::default(), &probe.io)
        .await
        .unwrap();
    while run.step(&probe.io).await == GraphOutcome::Continue {}
    assert!(run.retryable());
    run.checkpoint()
}

fn failed_branch(cp: &mut Checkpoint) -> &mut Value {
    let branches = cp.state["branches"].as_array_mut().unwrap();
    branches
        .iter_mut()
        .find(|b| b.get("call").is_some())
        .unwrap()
}

fn assert_refused(cp: &Checkpoint, why: &str, what: &str) {
    match GraphRun::from_checkpoint(cp) {
        Err(GraphError::Checkpoint(error)) => assert!(error.contains(why), "{what}: {error}"),
        other => panic!("{what}: {other:?}"),
    }
}

#[tokio::test]
async fn a_checkpoint_with_arguments_its_node_does_not_read_is_refused() {
    for mapped in [false, true] {
        let cp = failed_at_a_tool(mapped).await;
        GraphRun::from_checkpoint(&cp).unwrap();
        for args in [
            json!({"x": "v", "to": "other"}),
            json!({}),
            json!({"to": "v"}),
        ] {
            let mut edited = cp.clone();
            failed_branch(&mut edited)["call"]["args"] = args.clone();
            let what = format!("mapped {mapped}: {args}");
            assert_refused(&edited, "other arguments than the node reads", &what);
        }
    }
}

#[tokio::test]
async fn a_checkpoint_of_a_tool_failure_without_a_tool_branch_is_refused() {
    for saved_failure in [true, false] {
        let mut cp = failed_at_a_tool(false).await;
        failed_branch(&mut cp)["at"] = json!({"at": "left"});
        if !saved_failure {
            cp.state.as_object_mut().unwrap().remove("failure").unwrap();
        }
        let what = format!("saved failure {saved_failure}");
        assert_refused(&cp, "no branch is at a tool", &what);
    }
}

/// A tool that has not run when its sibling `k` fails: the body `w` of a map
/// outside its window, or the deferred `d`.
#[derive(Clone, Copy, Debug)]
enum Waiting {
    MapItem,
    Deferred,
}

/// `k`, which reads `reads` and fails once, beside `l`, both before an `any`
/// join, and beside a tool that reads the never set untracked `y`.
async fn waiting_run(probe: &Probe, waiting: Waiting, reads: &str) -> GraphRun {
    let (nodes, lead, tail) = match waiting {
        Waiting::MapItem => (
            format!(
                "{}[[nodes]]\nid = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'i'\nbody = 'w'\nwrites = 'm'\nconcurrency = 1\n{}",
                step_toml("h", "set", "", "h"),
                step_toml("w", "see", "'i', 'y'", "w")
            ),
            "h",
            "m",
        ),
        Waiting::Deferred => (
            step_toml("d", "see", "'y'", "d") + "defer = true\n",
            "d",
            "d",
        ),
    };
    let shared = [
        step_toml("s", "seed", "", "x"),
        step_toml("g", "set", "", "g"),
        step_toml("k", "read", reads, "a"),
        step_toml("l", "set", "", "b"),
        "[[nodes]]\nid = 'q'\nkind = 'join'\nmode = 'any'\n".to_string(),
        "[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n".to_string(),
    ];
    let mut edges = vec![
        edge("s", "g"),
        edge("s", lead),
        edge("g", "k"),
        edge("g", "l"),
        edge("k", "q"),
        edge("l", "q"),
        edge("q", "j"),
        edge(tail, "j"),
        edge("j", "e"),
    ];
    if lead != tail {
        edges.push(edge(lead, tail));
    }
    let toml = format!(
        "name = 'waiting'\nstart = 's'\nuntracked = ['x', 'y']\n[state]\nx = 'string?'\ny = 'string?'\nxs = 'list?'\ni = 'string?'\na = 'string?'\nb = 'string?'\ng = 'string?'\nh = 'string?'\nm = 'list?'\nw = 'string?'\nd = 'string?'\n{}{nodes}{}",
        shared.concat(),
        edges.concat()
    );
    let input = json!({"xs": ["0", "1"]}).as_object().unwrap().clone();
    let mut run = begun_with(probe, &toml, input).await;
    assert_eq!(run.step(&probe.io).await, GraphOutcome::Continue);
    failure_text(run.step(&probe.io).await);
    run
}

fn reload_and_retry(cp: &Checkpoint) -> GraphRun {
    let mut run = GraphRun::from_checkpoint(cp).unwrap();
    run.retry(None).unwrap();
    run
}

fn args_of(probe: &Probe, tool: &str) -> Vec<Value> {
    probe.of(tool).into_iter().map(|(_, args)| args).collect()
}

#[tokio::test]
async fn a_reloaded_retry_calls_a_tool_that_had_not_run_with_its_unset_untracked_key() {
    for waiting in [Waiting::MapItem, Waiting::Deferred] {
        let probe = probe(1);
        let run = waiting_run(&probe, waiting, "'x'").await;
        let mut run = reload_and_retry(&run.checkpoint());
        assert_done(&drive_on(&mut run, &probe).await);
        let expected = match waiting {
            Waiting::MapItem => vec![json!({"i": "0", "y": null}), json!({"i": "1", "y": null})],
            Waiting::Deferred => vec![json!({"y": null})],
        };
        assert_eq!(args_of(&probe, "see"), expected, "{waiting:?}");
        assert_eq!(probe.of("read").len(), 1, "{waiting:?}");
    }
}

#[tokio::test]
async fn an_older_checkpoint_calls_a_deferred_tool_with_its_unset_untracked_key() {
    let probe = probe(1);
    let nodes = [
        step_toml("s", "seed", "", "s"),
        step_toml("a", "read", "", "a"),
        step_toml("d", "see", "'x'", "d") + "defer = true\n",
        "[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n".to_string(),
    ];
    let edges = [
        edge("s", "a"),
        edge("s", "d"),
        edge("a", "j"),
        edge("d", "j"),
        edge("j", "e"),
    ];
    let toml = format!(
        "name = 'older'\nstart = 's'\n{HIDDEN}[state]\nx = 'string?'\ns = 'string?'\na = 'string?'\nd = 'string?'\n{}{}",
        nodes.concat(),
        edges.concat()
    );
    let mut run = begun(&probe, &toml).await;
    failure_text(run.step(&probe.io).await);
    let mut cp = run.checkpoint();
    let call = failed_branch(&mut cp)["call"].as_object_mut().unwrap();
    call.remove("args").unwrap();
    let mut run = reload_and_retry(&cp);
    assert_done(&drive_on(&mut run, &probe).await);
    assert_eq!(args_of(&probe, "see"), vec![json!({"x": null})]);
}

#[tokio::test]
async fn an_unmarked_checkpoint_repeats_a_call_whose_untracked_value_was_never_set() {
    let probe = probe(1);
    let toml = format!(
        "name = 'unmarked'\nstart = 's'\n{HIDDEN}[state]\nx = 'string?'\ns = 'string?'\na = 'string?'\n{}{}[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}",
        step_toml("s", "seed", "", "s"),
        step_toml("a", "read", "'x'", "a"),
        edge("s", "a"),
        edge("a", "e"),
    );
    let mut run = begun(&probe, &toml).await;
    failure_text(run.step(&probe.io).await);
    let mut cp = run.checkpoint();
    let call = failed_branch(&mut cp)["call"].as_object_mut().unwrap();
    call.remove("args").unwrap();
    let mut run = reload_and_retry(&cp);
    assert_done(&drive_on(&mut run, &probe).await);
    assert_eq!(probe.of("read").len(), 2);
    assert_same_calls(&probe.of("read"), &Value::Null, "unmarked");
}

/// The saved pin of every branch of `cp`.
fn saved_calls(cp: &Checkpoint) -> Vec<Option<Value>> {
    let branches = cp.state["branches"].as_array().unwrap();
    branches.iter().map(|b| b.get("call").cloned()).collect()
}

#[tokio::test]
async fn a_reload_and_retry_leave_every_saved_call_unchanged() {
    for waiting in [Waiting::MapItem, Waiting::Deferred] {
        for (reads, held) in [("'x'", true), ("'y'", false), ("", false)] {
            let what = format!("{waiting:?} reads [{reads}]");
            let probe = probe(1);
            let cp = waiting_run(&probe, waiting, reads).await.checkpoint();
            let again = reload_and_retry(&cp).checkpoint();
            assert_eq!(saved_calls(&again), saved_calls(&cp), "{what}");
            let pins: Vec<Value> = saved_calls(&cp).into_iter().flatten().collect();
            assert_eq!(pins.len(), 1, "{what}: {pins:?}");
            assert_eq!(pins[0].get("args").is_none(), held, "{what}: {pins:?}");
            let marked = pins[0].get("unsaved") == Some(&Value::Bool(true));
            assert_eq!(marked, held, "{what}: {pins:?}");
            assert!(!cp.state.to_string().contains("first-value"), "{what}");
        }
    }
}

#[tokio::test]
async fn a_reloaded_retry_repeats_a_map_item_under_an_untracked_key() {
    let probe = probe(1);
    let toml = format!(
        "name = 'hidden-item'\nstart = 's'\nuntracked = ['i']\n[state]\nxs = 'list'\ns = 'string?'\ni = 'string?'\ny = 'string?'\nout = 'list?'\n{}[[nodes]]\nid = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'i'\nbody = 'w'\nwrites = 'out'\n{}[[nodes]]\nid = 'e'\nkind = 'end'\n{}{}",
        step_toml("s", "seed", "", "s"),
        step_toml("w", "read", "'i'", "y"),
        edge("s", "m"),
        edge("m", "e"),
    );
    let input = json!({"xs": ["one"]}).as_object().unwrap().clone();
    let mut run = begun_with(&probe, &toml, input).await;
    while run.step(&probe.io).await == GraphOutcome::Continue {}
    assert!(run.retryable());
    let mut run = reload_and_retry(&run.checkpoint());
    assert_done(&drive_on(&mut run, &probe).await);
    let calls = probe.of("read");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[0].1["i"], "one");
}
