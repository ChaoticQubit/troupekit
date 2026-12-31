use async_trait::async_trait;
use serde_json::{Map, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use troupekit::Troupe;
use troupekit::agent::{
    InMemoryLedger, Limits, MemorySource, PeriodLimit, PersonaLoader, SimpleIo,
};
use troupekit::core::clock::FixedClock;
use troupekit::core::error::CoreError;
use troupekit::core::event::Usage;
use troupekit::core::ids::RunId;
use troupekit::core::inmem::InMemCheckpoints;
use troupekit::core::message::{ContentPart, Message, Role};
use troupekit::core::store::{BranchWrite, Checkpoint, CheckpointStore, UsageLedger};
use troupekit::graph::testing::{FnModel, text_reply};
use troupekit::graph::{Flow, GraphRun, GraphStatus, SimpleGraphIo};
use troupekit::host::TickOptions;
use troupekit::providers::{CompletionResponse, Price, StopReason};
use troupekit::tools::ToolRegistry;

const LEADER_PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

const MEMBER_PRICE: Price = Price {
    input_usd_micros_per_mtok: 7_000_000,
    output_usd_micros_per_mtok: 3_000_000,
    ..LEADER_PRICE
};

const WRITER: &str = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";

const HELPER: &str = "name = 'helper'\ndisplay_name = 'H'\nrole = 'Helps.'\ngoal = 'Answer.'\ninstructions = 'Help.'\nmodel = 'fake/h'\n";

const FLOW: &str = "name = 'ov'\nstart = 'a'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'out'\ndelegates = ['helper']\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

/// The usage of a reply that asks for one tool call.
fn call_usage() -> Usage {
    Usage {
        input_tokens: 10,
        output_tokens: 5,
        ..Usage::default()
    }
}

/// A reply asking for tool `name` with `arguments`, using `call_usage`.
fn tool_call(name: &str, arguments: serde_json::Value) -> CompletionResponse {
    CompletionResponse {
        message: Message {
            role: Role::Assistant,
            parts: vec![ContentPart::ToolCall {
                id: "c1".into(),
                name: name.into(),
                arguments,
            }],
        },
        usage: call_usage(),
        stop: StopReason::ToolUse,
    }
}

/// Whether `req` already holds a tool result.
fn answered(req: &troupekit::providers::CompletionRequest) -> bool {
    req.messages
        .iter()
        .flat_map(|m| &m.parts)
        .any(|p| matches!(p, ContentPart::ToolResult { .. }))
}

/// A ledger that refuses every plain `record` of `refused` micro-USD, a
/// member's first reply, and the first `record_once` of it per op and key,
/// and counts each `record_once` of that amount it adds, so a test sees
/// how many of those replies reached the ledger.
/// It keeps no store holds, so the member's debt is hold-less.
struct RefusesFirstReply {
    inner: InMemoryLedger,
    refused: u64,
    refused_ops: Mutex<HashSet<(String, String)>>,
    counted: AtomicUsize,
}

#[async_trait]
impl UsageLedger for RefusesFirstReply {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if usage.cost_usd_micros == self.refused {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        let first = usage.cost_usd_micros == self.refused
            && self
                .refused_ops
                .lock()
                .unwrap()
                .insert((op.to_string(), key.to_string()));
        if first {
            return Err(CoreError::Store("database is locked".into()));
        }
        let before = self.inner.period_total(key).await?;
        self.inner.record_once(key, usage, op).await?;
        let after = self.inner.period_total(key).await?;
        if usage.cost_usd_micros == self.refused && after > before {
            self.counted.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// A checkpoint store that refuses, once, the kept write of agent node
/// `a` at graph step 2, the step whose tool call runs the member, so that
/// step is never saved and the runner steps it again.
struct LosesStepTwo {
    inner: InMemCheckpoints,
    armed: AtomicBool,
}

#[async_trait]
impl CheckpointStore for LosesStepTwo {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.inner.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.latest(run_id).await
    }

    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.inner.history(run_id).await
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        if step == 2 && write.node() == "a" && self.armed.swap(false, Ordering::SeqCst) {
            return Err(CoreError::Store("disk I/O error".into()));
        }
        self.inner.save_branch(run_id, step, write).await
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.inner.branch_writes(run_id, step).await
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.inner.drop_branch_writes(run_id, below).await
    }
}

/// R4B-1 through `Troupe::runner` with a `SimpleGraphIo`, which gives
/// members no store. A graph agent node delegates to a hold-less member
/// whose first reply is refused and then recorded by its record-once op.
/// The step's save is lost and the runner steps it again, so the member
/// runs twice: both runs' first replies count.
#[tokio::test]
async fn a_replayed_store_less_member_call_counts_both_real_replies() {
    let refused = MEMBER_PRICE.cost_usd_micros(&call_usage());
    let leader_call = LEADER_PRICE.cost_usd_micros(&call_usage());
    assert!(
        refused > 0 && refused != leader_call,
        "the member's reply is told apart"
    );
    let clock = Arc::new(FixedClock::new(1_000_000));
    let ledger = Arc::new(RefusesFirstReply {
        inner: InMemoryLedger::default(),
        refused,
        refused_ops: Mutex::new(HashSet::new()),
        counted: AtomicUsize::new(0),
    });
    let store = Arc::new(LosesStepTwo {
        inner: InMemCheckpoints::default(),
        armed: AtomicBool::new(true),
    });
    let troupe = Troupe::builder()
        .checkpoints(store.clone())
        .ledger(ledger.clone())
        .clock(clock.clone())
        .build()
        .await
        .unwrap();
    let leader = Arc::new(FnModel::new("fake/m", |req| {
        if answered(req) {
            return text_reply("written", 10);
        }
        Ok(tool_call(
            "delegate_work",
            json!({"coworker": "helper", "task": "say hi"}),
        ))
    }));
    let member = Arc::new(FnModel::new("fake/h", |req| {
        if answered(req) {
            return text_reply("member says hi", 30);
        }
        Ok(tool_call("nope", json!({})))
    }));
    let mut agent = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", leader, LEADER_PRICE)
        .with_model("fake/h", member.clone(), MEMBER_PRICE);
    agent.ledger = ledger.clone();
    agent.clock = clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), WRITER.to_string()),
            ("helper.toml".to_string(), HELPER.to_string()),
        ],
    ))]);
    let io = Arc::new(SimpleGraphIo::new(Arc::new(agent), personas));
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "user:1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let flow = Flow::parse("test/ov.toml", FLOW).unwrap();
    let run = GraphRun::start(flow, Map::new(), limits, io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    let runner = troupe.runner(io.clone());
    runner.enqueue(&run).await.unwrap();
    let mut done = false;
    for _ in 0..30 {
        runner.tick(TickOptions::default()).await.unwrap();
        let cp = troupe.checkpoints().latest(id).await.unwrap().unwrap();
        let saved = GraphRun::from_checkpoint(&cp).unwrap();
        if saved.status() == &GraphStatus::Done && !saved.owes() {
            done = true;
            break;
        }
        clock.advance(2_000);
    }
    assert!(done, "the run never finished");
    assert!(
        !store.armed.load(Ordering::SeqCst),
        "the step-2 save was never lost"
    );
    assert_eq!(member.calls(), 4, "the member ran once per try of step 2");
    assert_eq!(
        ledger.counted.load(Ordering::SeqCst),
        2,
        "the replayed member's refused reply was dropped as a repeat"
    );
}
