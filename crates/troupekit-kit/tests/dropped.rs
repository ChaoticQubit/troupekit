use crate::common::*;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use troupekit::{Agent, BuiltAgent, BuiltGraph, Graph, Progress, Storage};
use troupekit_agent::{AgentRun, InMemoryLedger, Limits, PeriodLimit, UsageLedger};
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::{Checkpoint, CheckpointStore, Hold, next_ledger_id};
use troupekit_graph::GraphRun;
use troupekit_providers::{CompletionRequest, CompletionResponse, Delta, Model, Price};
use troupekit_trace::{MemorySink, TraceSink};

struct Gated {
    entered: Notify,
    release: Notify,
    gate_open: AtomicBool,
    fails: Option<ProviderErrorKind>,
}

impl Gated {
    fn new(fails: Option<ProviderErrorKind>) -> Arc<Gated> {
        Arc::new(Gated {
            entered: Notify::new(),
            release: Notify::new(),
            gate_open: AtomicBool::new(false),
            fails,
        })
    }
}

#[async_trait::async_trait]
impl Model for Gated {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if !self.gate_open.swap(true, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        match self.fails {
            Some(kind) => Err(ProviderError::new(kind, "refused")),
            None => echo_model().complete(req).await,
        }
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[derive(Default)]
struct RootEnd {
    lines: MemorySink,
    root: Mutex<Option<Value>>,
    ended: Notify,
}

impl TraceSink for RootEnd {
    fn write(&self, line: &str) {
        self.lines.write(line);
        let record: Value = serde_json::from_str(line).unwrap();
        let mut root = self.root.lock().unwrap();
        if record["t"] == "start" && record["parent"] == 0 && is_run(&record) {
            *root = Some(record["span"].clone());
        } else if record["t"] == "end" && root.as_ref() == Some(&record["span"]) {
            self.ended.notify_one();
        }
    }
}

fn is_run(record: &Value) -> bool {
    record["name"] == "agent.run" || record["name"] == "graph.run"
}

#[derive(Default)]
struct Kept {
    inner: InMemCheckpoints,
    full: AtomicBool,
    gate: Gate,
    caller: Mutex<Option<tokio::task::Id>>,
}

#[derive(Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    async fn pass(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

#[async_trait::async_trait]
impl CheckpointStore for Kept {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        if self.full.load(Ordering::SeqCst) {
            return Err(CoreError::InvalidMessage("disk full".into()));
        }
        self.inner.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let detached = self
            .caller
            .lock()
            .unwrap()
            .take_if(|caller| tokio::task::try_id() != Some(*caller));
        if detached.is_some() {
            self.gate.pass().await;
        }
        self.inner.latest(run_id).await
    }
}

struct Bank {
    inner: InMemoryLedger,
    id: u64,
    down: AtomicBool,
    slow: AtomicBool,
    gate: Gate,
}

impl Bank {
    fn new(down: bool) -> Arc<Bank> {
        Arc::new(Bank {
            inner: InMemoryLedger::default(),
            id: next_ledger_id(),
            down: AtomicBool::new(down),
            slow: AtomicBool::new(false),
            gate: Gate::default(),
        })
    }

    async fn write(&self) -> Result<(), CoreError> {
        if self.slow.swap(false, Ordering::SeqCst) {
            self.gate.pass().await;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(CoreError::Store("database is locked".into()));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl UsageLedger for Bank {
    fn instance_id(&self) -> Option<u64> {
        Some(self.id)
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.write().await?;
        self.inner.record(key, usage).await
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        self.write().await?;
        self.inner.record_held(key, usage, hold).await
    }

    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.inner.release(id).await
    }

    async fn hold_debt(&self, keys: &[&str], amount: u64) -> Result<Option<u64>, CoreError> {
        self.inner.hold_debt(keys, amount).await
    }
}

fn user_cap() -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    }
}

fn agent(name: &str, model: Arc<dyn Model>) -> Agent {
    Agent::new(name)
        .instructions("Echo the user.")
        .model("fake/m")
        .model_client(model)
        .price(Price {
            input_usd_micros_per_mtok: 1_000_000,
            ..Price::FREE
        })
}

fn billed(agent: Agent, bank: Option<Arc<Bank>>) -> Agent {
    match bank {
        Some(bank) => agent.ledger(bank).limits(user_cap()),
        None => agent,
    }
}

async fn built_agent(
    model: Arc<Gated>,
    sink: Arc<RootEnd>,
    kept: Arc<Kept>,
    bank: Option<Arc<Bank>>,
) -> BuiltAgent {
    billed(agent("solo", model), bank)
        .tracing(true)
        .trace_to(sink)
        .checkpoints(Storage::custom(kept))
        .build()
        .await
        .unwrap()
}

async fn built_team(
    model: Arc<Gated>,
    sink: Arc<RootEnd>,
    kept: Arc<Kept>,
    bank: Option<Arc<Bank>>,
) -> BuiltAgent {
    billed(agent("lead", model), bank)
        .manages([agent("tech", echo_model())])
        .tracing(true)
        .trace_to(sink)
        .checkpoints(Storage::custom(kept))
        .build()
        .await
        .unwrap()
}

#[derive(Clone, Copy, Debug)]
enum Caller {
    AgentRun,
    AgentStream,
    GraphRun,
    GraphStream,
    TeamRun,
}

const CALLERS: [Caller; 5] = [
    Caller::AgentRun,
    Caller::AgentStream,
    Caller::GraphRun,
    Caller::GraphStream,
    Caller::TeamRun,
];

async fn built_graph(
    model: Arc<Gated>,
    sink: Arc<RootEnd>,
    kept: Arc<Kept>,
    bank: Option<Arc<Bank>>,
) -> BuiltGraph {
    let graph = Graph::new("pipe")
        .agent("first", agent("first", model))
        .agent("second", agent("second", echo_model()))
        .edge("first", "second")
        .tracing(true)
        .trace_to(sink)
        .checkpoints(Storage::custom(kept));
    let graph = match bank {
        Some(bank) => graph.ledger(bank).limits(user_cap()),
        None => graph,
    };
    graph.build().await.unwrap()
}

async fn drop_mid_step(
    how: Caller,
    model: &Arc<Gated>,
    sink: Arc<RootEnd>,
    kept: Arc<Kept>,
    bank: Option<Arc<Bank>>,
) {
    let entered = model.entered.notified();
    match how {
        Caller::AgentRun => {
            let built = built_agent(model.clone(), sink, kept, bank).await;
            let caller = tokio::spawn(async move { built.run("hi").await });
            entered.await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
        }
        Caller::AgentStream => {
            let built = built_agent(model.clone(), sink, kept, bank).await;
            let stream = built.stream("hi").await.unwrap();
            entered.await;
            drop(stream);
        }
        Caller::GraphRun => {
            let built = built_graph(model.clone(), sink, kept, bank).await;
            let caller = tokio::spawn(async move { built.run("hi").await });
            entered.await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
        }
        Caller::GraphStream => {
            let built = built_graph(model.clone(), sink, kept, bank).await;
            let stream = built.stream("hi").await.unwrap();
            entered.await;
            drop(stream);
        }
        Caller::TeamRun => {
            let built = built_team(model.clone(), sink, kept, bank).await;
            let caller = tokio::spawn(async move { built.run("hi").await });
            entered.await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
        }
    }
}

async fn root_end(
    how: Caller,
    fails: Option<ProviderErrorKind>,
    disk_fills: bool,
) -> (Value, Arc<Kept>) {
    let model = Gated::new(fails);
    let sink = Arc::new(RootEnd::default());
    let kept = Arc::new(Kept::default());
    drop_mid_step(how, &model, sink.clone(), kept.clone(), None).await;
    kept.full.store(disk_fills, Ordering::SeqCst);
    model.release.notify_one();
    (one_end(&format!("{how:?}"), &sink).await, kept)
}

async fn one_end(label: &str, sink: &RootEnd) -> Value {
    tokio::time::timeout(Duration::from_secs(10), sink.ended.notified())
        .await
        .expect("the root span ends");
    let records: Vec<Value> = sink
        .lines
        .lines()
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let root = sink.root.lock().unwrap().clone().expect("a root span");
    let ends: Vec<usize> = (0..records.len())
        .filter(|&i| records[i]["t"] == "end" && records[i]["span"] == root)
        .collect();
    assert_eq!(ends.len(), 1, "{label}: one root end");
    let after: Vec<&Value> = records[ends[0] + 1..]
        .iter()
        .filter(|r| ["start", "end", "event"].contains(&r["t"].as_str().unwrap()))
        .collect();
    assert!(after.is_empty(), "{label}: after the root end: {after:?}");
    records[ends[0]].clone()
}

async fn assert_saved(how: Caller, end: &Value, kept: &Kept) {
    let run_id = end["fields"]["run_id"].as_str().expect("a run id");
    let run_id: RunId = serde_json::from_value(run_id.into()).unwrap();
    let saved = kept.latest(run_id).await.unwrap();
    assert!(saved.is_some(), "{how:?}: the run is saved");
}

#[tokio::test]
async fn a_dropped_run_whose_step_finishes_is_not_logged_as_failed() {
    for how in CALLERS {
        let (end, kept) = root_end(how, None, false).await;
        assert_eq!(end["ok"], true, "{how:?}: {end}");
        assert_ne!(end["level"], "error", "{how:?}: {end}");
        assert_eq!(end["fields"]["reason"], "cancelled", "{how:?}: {end}");
        assert_saved(how, &end, &kept).await;
    }
}

#[tokio::test]
async fn a_step_that_fails_after_the_drop_is_logged_as_failed() {
    for how in CALLERS {
        for kind in [ProviderErrorKind::BadRequest, ProviderErrorKind::Server] {
            let (end, kept) = root_end(how, Some(kind), false).await;
            assert_eq!(end["ok"], false, "{how:?} {kind:?}: {end}");
            assert_eq!(end["fields"]["reason"], "failed", "{how:?} {kind:?}: {end}");
            assert_saved(how, &end, &kept).await;
        }
    }
}

#[tokio::test]
async fn a_save_that_fails_after_the_drop_is_logged_with_its_reason() {
    for how in CALLERS {
        let (end, kept) = root_end(how, None, true).await;
        assert_eq!(end["ok"], false, "{how:?}: {end}");
        let reason = end["fields"]["reason"].as_str().expect("a reason");
        assert!(!["cancelled", "paused"].contains(&reason), "{how:?}: {end}");
        assert_saved(how, &end, &kept).await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Host {
    Solo,
    Pipe,
    Lead,
}

#[derive(Clone, Copy, Debug)]
enum Again {
    Resume,
    Window,
}

const AGAIN: [(Host, Again); 5] = [
    (Host::Solo, Again::Resume),
    (Host::Solo, Again::Window),
    (Host::Pipe, Again::Resume),
    (Host::Pipe, Again::Window),
    (Host::Lead, Again::Resume),
];

async fn run_again(
    (host, how): (Host, Again),
    run_id: RunId,
    model: Arc<Gated>,
    sink: Arc<RootEnd>,
    kept: Arc<Kept>,
    bank: Arc<Bank>,
) -> tokio::task::JoinHandle<()> {
    let bank = Some(bank);
    let window = Duration::from_secs(60);
    match host {
        Host::Solo | Host::Lead => {
            let built = match host {
                Host::Solo => built_agent(model, sink, kept, bank).await,
                _ => built_team(model, sink, kept, bank).await,
            };
            tokio::spawn(async move {
                match how {
                    Again::Resume => drop(built.resume(run_id).await),
                    Again::Window => drop(built.resume_for(run_id, window).await),
                }
            })
        }
        Host::Pipe => {
            let built = built_graph(model, sink, kept, bank).await;
            tokio::spawn(async move {
                match how {
                    Again::Resume => drop(built.resume(run_id).await),
                    Again::Window => drop(built.resume_for(run_id, window).await),
                }
            })
        }
    }
}

async fn abort(caller: tokio::task::JoinHandle<()>) {
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
}

fn run_id(end: &Value) -> RunId {
    let run_id = end["fields"]["run_id"].as_str().expect("a run id");
    serde_json::from_value(run_id.into()).unwrap()
}

async fn owes(host: Host, run_id: RunId, kept: &Kept) -> bool {
    match host {
        Host::Solo => {
            let saved = kept.latest(run_id).await.unwrap().expect("a saved run");
            AgentRun::from_checkpoint(&saved).unwrap().owes()
        }
        Host::Pipe | Host::Lead => GraphRun::restore(kept, run_id).await.unwrap().owes(),
    }
}

fn assert_owing(label: &str, end: &Value) {
    assert_eq!(end["ok"], false, "{label}: {end}");
    assert_eq!(end["fields"]["reason"], "owes", "{label}: {end}");
}

async fn owing_run(host: Host, bank: &Arc<Bank>) -> (RunId, Arc<Kept>) {
    let how = match host {
        Host::Solo => Caller::AgentRun,
        Host::Pipe => Caller::GraphRun,
        Host::Lead => Caller::TeamRun,
    };
    let model = Gated::new(None);
    let sink = Arc::new(RootEnd::default());
    let kept = Arc::new(Kept::default());
    drop_mid_step(how, &model, sink.clone(), kept.clone(), Some(bank.clone())).await;
    model.release.notify_one();
    let run_id = run_id(&one_end(&format!("{how:?}"), &sink).await);
    assert!(owes(host, run_id, &kept).await, "{how:?}: the run owes");
    (run_id, kept)
}

#[tokio::test]
async fn a_dropped_run_that_owes_is_logged_as_failed() {
    for how in CALLERS {
        let host = match how {
            Caller::AgentRun | Caller::AgentStream => Host::Solo,
            Caller::GraphRun | Caller::GraphStream => Host::Pipe,
            Caller::TeamRun => Host::Lead,
        };
        let model = Gated::new(None);
        let sink = Arc::new(RootEnd::default());
        let kept = Arc::new(Kept::default());
        let bank = Some(Bank::new(true));
        drop_mid_step(how, &model, sink.clone(), kept.clone(), bank).await;
        model.release.notify_one();
        let label = format!("{how:?}");
        let end = one_end(&label, &sink).await;
        assert!(owes(host, run_id(&end), &kept).await, "{label}: owes");
        assert_owing(&label, &end);
    }
}

#[tokio::test]
async fn a_resumed_run_that_comes_to_owe_after_the_drop_is_logged_as_failed() {
    for again in &AGAIN[..4] {
        let model = Gated::new(None);
        let sink = Arc::new(RootEnd::default());
        let kept = Arc::new(Kept::default());
        let bank = Bank::new(true);
        let silent = Arc::new(RootEnd::default());
        let held = Some(bank.clone());
        let run_id = match again.0 {
            Host::Pipe => built_graph(model.clone(), silent, kept.clone(), held)
                .await
                .start("hi")
                .await
                .unwrap(),
            _ => built_agent(model.clone(), silent, kept.clone(), held)
                .await
                .start("hi")
                .await
                .unwrap(),
        };
        let entered = model.entered.notified();
        let parts = (model.clone(), sink.clone(), kept.clone());
        let caller = run_again(*again, run_id, parts.0, parts.1, parts.2, bank).await;
        entered.await;
        abort(caller).await;
        model.release.notify_one();
        let label = format!("{again:?}");
        let end = one_end(&label, &sink).await;
        assert!(owes(again.0, run_id, &kept).await, "{label}: owes");
        assert_owing(&label, &end);
    }
}

#[tokio::test]
async fn an_owing_run_dropped_before_its_first_step_is_logged_as_failed() {
    for again in AGAIN {
        let bank = Bank::new(true);
        let (run_id, kept) = owing_run(again.0, &bank).await;
        let model = Gated::new(None);
        let sink = Arc::new(RootEnd::default());
        let parts = (model.clone(), sink.clone(), kept.clone());
        let caller = run_again(again, run_id, parts.0, parts.1, parts.2, bank).await;
        *kept.caller.lock().unwrap() = Some(caller.id());
        kept.gate.entered.notified().await;
        abort(caller).await;
        kept.gate.release.notify_one();
        let label = format!("{again:?}");
        let end = one_end(&label, &sink).await;
        assert!(!model.gate_open.load(Ordering::SeqCst), "{label}: stepped");
        assert!(owes(again.0, run_id, &kept).await, "{label}: owes");
        assert_owing(&label, &end);
    }
}

#[tokio::test]
async fn a_dropped_run_that_paid_its_debt_is_not_logged_as_failed() {
    for again in AGAIN {
        let bank = Bank::new(true);
        let (run_id, kept) = owing_run(again.0, &bank).await;
        bank.down.store(false, Ordering::SeqCst);
        bank.slow.store(true, Ordering::SeqCst);
        let model = Gated::new(None);
        model.gate_open.store(true, Ordering::SeqCst);
        let sink = Arc::new(RootEnd::default());
        let parts = (model, sink.clone(), kept.clone());
        let caller = run_again(again, run_id, parts.0, parts.1, parts.2, bank.clone()).await;
        bank.gate.entered.notified().await;
        abort(caller).await;
        bank.gate.release.notify_one();
        let label = format!("{again:?}");
        let end = one_end(&label, &sink).await;
        assert!(!owes(again.0, run_id, &kept).await, "{label}: paid");
        assert_eq!(end["ok"], true, "{label}: {end}");
        assert_eq!(end["fields"]["reason"], "cancelled", "{label}: {end}");
    }
}

async fn started(host: Host, kept: Arc<Kept>, bank: Arc<Bank>) -> RunId {
    let model = Gated::new(None);
    let silent = Arc::new(RootEnd::default());
    let bank = Some(bank);
    match host {
        Host::Pipe => {
            let built = built_graph(model, silent, kept, bank).await;
            built.start("hi").await.unwrap()
        }
        Host::Solo | Host::Lead => {
            let built = built_agent(model, silent, kept, bank).await;
            built.start("hi").await.unwrap()
        }
    }
}

async fn drop_at_first_poll<F: Future>(window: F) {
    let mut window = std::pin::pin!(window);
    tokio::select! {
        biased;
        _ = &mut window => panic!("the window ended at its first poll"),
        () = std::future::ready(()) => {}
    }
}

async fn dropped_window_end(
    host: Host,
    run_id: RunId,
    budget: Duration,
    kept: Arc<Kept>,
    bank: Arc<Bank>,
) -> Value {
    let model = Gated::new(None);
    let sink = Arc::new(RootEnd::default());
    let bank = Some(bank);
    match host {
        Host::Pipe => {
            let built = built_graph(model, sink.clone(), kept, bank).await;
            drop_at_first_poll(built.resume_for(run_id, budget)).await;
        }
        Host::Solo | Host::Lead => {
            let built = built_agent(model, sink.clone(), kept, bank).await;
            drop_at_first_poll(built.resume_for(run_id, budget)).await;
        }
    }
    one_end(&format!("{host:?}"), &sink).await
}

#[tokio::test]
async fn a_dropped_short_window_of_an_owing_run_is_logged_as_failed() {
    for host in [Host::Solo, Host::Pipe] {
        let bank = Bank::new(true);
        let (run_id, kept) = owing_run(host, &bank).await;
        let end = dropped_window_end(host, run_id, Duration::ZERO, kept.clone(), bank).await;
        assert!(owes(host, run_id, &kept).await, "{host:?}: owes");
        assert_owing(&format!("{host:?}"), &end);
    }
}

#[tokio::test]
async fn a_dropped_window_after_one_that_came_to_owe_is_logged_as_failed() {
    let bank = Bank::new(true);
    let kept = Arc::new(Kept::default());
    let run_id = started(Host::Solo, kept.clone(), bank.clone()).await;
    let model = Gated::new(None);
    model.gate_open.store(true, Ordering::SeqCst);
    let silent = Arc::new(RootEnd::default());
    let built = built_agent(model, silent, kept.clone(), Some(bank.clone())).await;
    let window = Duration::from_millis(200);
    let first = built.resume_for(run_id, window).await.unwrap();
    assert!(matches!(first, Progress::Pending { .. }), "{first:?}");
    assert!(owes(Host::Solo, run_id, &kept).await, "owes");
    let end = dropped_window_end(Host::Solo, run_id, window, kept, bank).await;
    assert_owing("second window", &end);
}

#[tokio::test]
async fn a_dropped_short_window_of_a_run_that_owes_nothing_is_not_logged_as_failed() {
    for host in [Host::Solo, Host::Pipe] {
        let bank = Bank::new(false);
        let kept = Arc::new(Kept::default());
        let run_id = started(host, kept.clone(), bank.clone()).await;
        let end = dropped_window_end(host, run_id, Duration::ZERO, kept, bank).await;
        assert_eq!(end["ok"], true, "{host:?}: {end}");
        assert_eq!(end["fields"]["reason"], "cancelled", "{host:?}: {end}");
    }
}
