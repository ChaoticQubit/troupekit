use crate::common::*;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use troupekit::{Agent, BuiltAgent, Graph, Storage};
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::{Checkpoint, CheckpointStore};
use troupekit_providers::{CompletionRequest, CompletionResponse, Delta, Model};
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
        self.inner.latest(run_id).await
    }
}

fn agent(name: &str, model: Arc<dyn Model>) -> Agent {
    Agent::new(name)
        .instructions("Echo the user.")
        .model("fake/m")
        .model_client(model)
}

async fn built_agent(model: Arc<Gated>, sink: Arc<RootEnd>, kept: Arc<Kept>) -> BuiltAgent {
    agent("solo", model)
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

async fn graph(model: Arc<Gated>, sink: Arc<RootEnd>, kept: Arc<Kept>) -> Graph {
    Graph::new("pipe")
        .agent("first", agent("first", model))
        .agent("second", agent("second", echo_model()))
        .edge("first", "second")
        .tracing(true)
        .trace_to(sink)
        .checkpoints(Storage::custom(kept))
}

async fn drop_mid_step(how: Caller, model: &Arc<Gated>, sink: Arc<RootEnd>, kept: Arc<Kept>) {
    let entered = model.entered.notified();
    match how {
        Caller::AgentRun => {
            let built = built_agent(model.clone(), sink, kept).await;
            let caller = tokio::spawn(async move { built.run("hi").await });
            entered.await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
        }
        Caller::AgentStream => {
            let built = built_agent(model.clone(), sink, kept).await;
            let stream = built.stream("hi").await.unwrap();
            entered.await;
            drop(stream);
        }
        Caller::GraphRun => {
            let built = graph(model.clone(), sink, kept).await;
            let built = built.build().await.unwrap();
            let caller = tokio::spawn(async move { built.run("hi").await });
            entered.await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
        }
        Caller::GraphStream => {
            let built = graph(model.clone(), sink, kept).await;
            let built = built.build().await.unwrap();
            let stream = built.stream("hi").await.unwrap();
            entered.await;
            drop(stream);
        }
        Caller::TeamRun => {
            let built = agent("lead", model.clone())
                .manages([agent("tech", echo_model())])
                .tracing(true)
                .trace_to(sink)
                .checkpoints(Storage::custom(kept))
                .build()
                .await
                .unwrap();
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
    drop_mid_step(how, &model, sink.clone(), kept.clone()).await;
    kept.full.store(disk_fills, Ordering::SeqCst);
    model.release.notify_one();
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
    assert_eq!(ends.len(), 1, "{how:?}: one root end");
    let after: Vec<&Value> = records[ends[0] + 1..]
        .iter()
        .filter(|r| ["start", "end", "event"].contains(&r["t"].as_str().unwrap()))
        .collect();
    assert!(after.is_empty(), "{how:?}: after the root end: {after:?}");
    (records[ends[0]].clone(), kept)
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
