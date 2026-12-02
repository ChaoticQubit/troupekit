use async_trait::async_trait;
use serde_json::{json, Map};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use troupekit_agent::{InMemoryLedger, Limits, MemorySource, PeriodLimit, PersonaLoader, SimpleIo};
use troupekit_core::error::CoreError;
use troupekit_core::event::{PauseReason, Usage};
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::UsageLedger;
use troupekit_graph::testing::{text_reply, FnModel, FnTool};
use troupekit_graph::{GraphOutcome, GraphRun, SimpleGraphIo, Workflow};
use troupekit_providers::{CompletionResponse, Price, StopReason};
use troupekit_tools::{ToolOutput, ToolRegistry};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
};

const TOOL_FLOW: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

const AGENT_FLOW: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

/// A ledger whose records number `fail_at` to `fail_last`, counted from
/// 1, fail with a store error; every other record reaches the in-memory
/// totals.
struct FailsOnce {
    inner: InMemoryLedger,
    fail_at: usize,
    fail_last: usize,
    seen: AtomicUsize,
}

impl FailsOnce {
    fn new(fail_at: usize) -> Arc<FailsOnce> {
        FailsOnce::span(fail_at, fail_at)
    }

    fn span(fail_at: usize, fail_last: usize) -> Arc<FailsOnce> {
        assert!(fail_at <= fail_last);
        Arc::new(FailsOnce {
            inner: InMemoryLedger::default(),
            fail_at,
            fail_last,
            seen: AtomicUsize::new(0),
        })
    }

    fn cost(&self, key: &str) -> u64 {
        self.inner.usage(key).cost_usd_micros
    }
}

#[async_trait]
impl UsageLedger for FailsOnce {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        if (self.fail_at..=self.fail_last).contains(&n) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }
}

/// A model that asks for tool `t` until a tool result is in the request,
/// then answers, so an agent branch stays in flight between its calls.
fn calls_then_answers() -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", |req| {
        let answered = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        if answered {
            return text_reply("done", 10);
        }
        Ok(CompletionResponse {
            message: Message {
                role: Role::Assistant,
                parts: vec![ContentPart::ToolCall {
                    id: "c1".into(),
                    name: "t".into(),
                    arguments: json!({}),
                }],
            },
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cost_usd_micros: 0,
            },
            stop: StopReason::ToolUse,
        })
    }))
}

fn io(
    model: Arc<FnModel>,
    tools: ToolRegistry,
    ledger: Arc<dyn UsageLedger>,
    writer: &str,
) -> SimpleGraphIo {
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.ledger = ledger;
    let text = format!(
        "name = 'writer'\ndisplay_name = 'P'\nrole = 'Works.'\ngoal = 'Done.'\n\
         instructions = 'Do it.'\nmodel = 'fake/m'\n{writer}"
    );
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), text)],
    ))]);
    SimpleGraphIo::new(Arc::new(agent), personas)
}

fn period(key: &str) -> Option<PeriodLimit> {
    Some(PeriodLimit {
        key: key.into(),
        max_usd_micros: 1_000_000,
    })
}

async fn drive(run: &mut GraphRun, io: &SimpleGraphIo) -> GraphOutcome {
    for _ in 0..100 {
        let out = run.step(io).await;
        if out != GraphOutcome::Continue {
            return out;
        }
    }
    panic!("the run did not stop in 100 steps");
}

async fn first_call(run: &mut GraphRun, io: &SimpleGraphIo, model: &FnModel) {
    for _ in 0..10 {
        assert_eq!(run.step(io).await, GraphOutcome::Continue);
        if model.calls() == 1 {
            return;
        }
    }
    panic!("the agent never made its first call");
}

/// A tool's spend the ledger refuses is owed, and the step that ends the
/// run `Done` records it before it returns, so a host that completes a
/// done job leaves nothing outside the ledger.
#[tokio::test]
async fn tool_node_spend_the_ledger_refuses_is_recorded_before_the_run_ends() {
    let ledger = FailsOnce::new(1);
    let mut tools = ToolRegistry::new();
    let spend = Usage {
        cost_usd_micros: 700,
        ..Usage::default()
    };
    tools
        .register(FnTool::new("t", move |_, _| async move {
            Ok(ToolOutput::text("ok").with_usage(spend))
        }))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = Limits {
        scope: period("goal:1"),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", TOOL_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(
        matches!(out, GraphOutcome::Done(_)),
        "a ledger failure failed a tool that ran and paid: {out:?}"
    );
    assert!(!run.owes(), "the ending step records the refused spend");
    assert_eq!(ledger.cost("goal:1"), 700);
    run.step(&io).await;
    assert_eq!(
        ledger.cost("goal:1"),
        700,
        "the owed spend is recorded once"
    );
}

const THREE_TOOLS: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\ny = 'string'\nz = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'u'\nwrites = 'y'\n[[nodes]]\nid = 'c'\nkind = 'tool'\ntool = 'u'\nwrites = 'z'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'b'\nto = 'c'\n[[edges]]\nfrom = 'c'\nto = 'e'\n";

/// A running graph retries its owed tool spend at the end of each step,
/// not only once it ends: refused at step 1 and on step 1's retry, the
/// spend is recorded by the time step 2 returns, and the end of the run
/// records nothing more.
#[tokio::test]
async fn owed_tool_spend_is_retried_at_the_next_step_of_a_running_graph() {
    let ledger = FailsOnce::span(1, 2);
    let mut tools = ToolRegistry::new();
    let spend = Usage {
        cost_usd_micros: 700,
        ..Usage::default()
    };
    tools
        .register(FnTool::new("t", move |_, _| async move {
            Ok(ToolOutput::text("ok").with_usage(spend))
        }))
        .unwrap();
    tools
        .register(FnTool::new("u", |_, _| async {
            Ok(ToolOutput::text("free"))
        }))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = Limits {
        scope: period("goal:1"),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", THREE_TOOLS).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    assert_eq!(run.step(&io).await, GraphOutcome::Continue);
    assert!(run.owes(), "step 1's spend is refused");
    assert_eq!(ledger.cost("goal:1"), 0);
    assert_eq!(run.step(&io).await, GraphOutcome::Continue);
    assert!(!run.owes(), "step 2 retried the owed spend");
    assert_eq!(ledger.cost("goal:1"), 700);
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert_eq!(ledger.cost("goal:1"), 700, "recorded once");
}
#[tokio::test]
async fn raise_budget_with_a_new_key_moves_a_running_agent_branch_to_it() {
    let ledger = Arc::new(InMemoryLedger::default());
    let model = calls_then_answers();
    let io = io(model.clone(), ToolRegistry::new(), ledger.clone(), "");
    let day = |key: &str| Limits {
        scope: period(key),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", AGENT_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), day("day:1"), &io)
        .await
        .unwrap();
    first_call(&mut run, &io, &model).await;
    let before = ledger.usage("day:1").cost_usd_micros;
    assert!(before > 0);
    run.raise_budget(day("day:2")).unwrap();
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert_eq!(
        ledger.usage("day:1").cost_usd_micros,
        before,
        "spend after the raise stayed on the old key"
    );
    assert_eq!(
        ledger.usage("day:2").cost_usd_micros,
        run.usage().cost_usd_micros - before
    );
}

#[tokio::test]
async fn a_restored_agent_branch_takes_the_personas_current_caps() {
    let ledger: Arc<dyn UsageLedger> = Arc::new(InMemoryLedger::default());
    let model = calls_then_answers();
    let before = io(model.clone(), ToolRegistry::new(), ledger.clone(), "");
    let flow = Workflow::parse("test/wf.toml", AGENT_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), Limits::default(), &before)
        .await
        .unwrap();
    first_call(&mut run, &before, &model).await;
    let cp = run.checkpoint();
    let lowered = io(
        model.clone(),
        ToolRegistry::new(),
        ledger,
        "[budget]\nrun_usd = 0.00001",
    );
    let mut restored = GraphRun::from_checkpoint(&cp).unwrap();
    let out = drive(&mut restored, &lowered).await;
    assert_eq!(
        out,
        GraphOutcome::Waiting(PauseReason::Budget {
            limit: "run".into()
        }),
        "the branch kept the persona caps saved before the budget was lowered"
    );
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn tool_node_records_only_what_a_tool_hands_over_as_owed() {
    let ledger = Arc::new(InMemoryLedger::default());
    let spend = Usage {
        cost_usd_micros: 700,
        ..Usage::default()
    };
    let owed = Usage {
        cost_usd_micros: 300,
        ..Usage::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |_, _| async move {
            Ok(ToolOutput::text("ok")
                .with_usage(spend)
                .with_recorded_keys(vec!["goal:1".into()])
                .with_owed(vec![("goal:1".into(), owed, None)]))
        }))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = Limits {
        scope: period("goal:1"),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", TOOL_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert_eq!(
        ledger.usage("goal:1").cost_usd_micros,
        300,
        "the tool recorded the rest itself"
    );
    assert_eq!(run.usage().cost_usd_micros, 700);
}

/// A ledger with store holds, refusing every record while `down` is set.
/// Holds behave as the SQLite store's: `record_held` ends the key's hold
/// and counts at most once per key, and a released hold keeps what it
/// recorded.
#[derive(Default)]
struct Holding {
    inner: InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
    next: std::sync::atomic::AtomicU64,
    holds: std::sync::Mutex<std::collections::HashMap<u64, (u64, Vec<String>, bool)>>,
}

impl Holding {
    fn usage_of(&self, key: &str) -> u64 {
        self.inner.usage(key).cost_usd_micros
    }
}

#[async_trait]
impl UsageLedger for Holding {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, CoreError> {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let keys = caps.iter().map(|(k, _)| k.to_string()).collect();
        self.holds.lock().unwrap().insert(id, (amount, keys, false));
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        let holds = self.holds.lock().unwrap();
        let live = holds
            .values()
            .filter(|(_, keys, ended)| !ended && keys.iter().any(|k| k == key));
        Ok(live.map(|(amount, _, _)| amount).sum())
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        if let Some(h) = self.holds.lock().unwrap().get_mut(&id) {
            h.2 = true;
        }
        Ok(())
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(CoreError::Store("database is locked".into()));
        }
        if let Some((_, keys, _)) = self.holds.lock().unwrap().get_mut(&hold) {
            let Some(at) = keys.iter().position(|k| k == key) else {
                return Ok(());
            };
            keys.remove(at);
        }
        self.inner.record(key, usage).await
    }
}

/// A tool hands the graph a debt on `goal:1` under its store hold on
/// `goal:1` and `user:1`, and the ledger refuses it. The graph keeps the
/// hold id with the debt, so a settle retried from a checkpoint taken
/// before the write counts it once and the tool's hold on `user:1` stays.
#[tokio::test]
async fn a_graph_settle_retried_after_the_write_counts_a_handed_debt_once() {
    let ledger = Arc::new(Holding::default());
    let owed = Usage {
        cost_usd_micros: 300,
        ..Usage::default()
    };
    let l = ledger.clone();
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |_, _| {
            let l = l.clone();
            async move {
                let caps = [("goal:1", 1_000_000), ("user:1", 1_000_000)];
                let troupekit_core::store::Hold::Held(id) = l.hold(&caps, 100).await.unwrap() else {
                    panic!("the hold fits");
                };
                l.down.store(true, Ordering::SeqCst);
                Ok(ToolOutput::text("ok")
                    .with_usage(owed)
                    .with_recorded_keys(vec!["goal:1".into()])
                    .with_owed(vec![("goal:1".into(), owed, Some(id))]))
            }
        }))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = Limits {
        scope: period("goal:1"),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", TOOL_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    for _ in 0..10 {
        if run.owes() {
            break;
        }
        run.step(&io).await;
    }
    assert!(run.owes(), "the refused handed debt stays owed");
    let cut = run.checkpoint();
    ledger.down.store(false, Ordering::SeqCst);
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert!(!run.owes());
    assert_eq!(ledger.usage_of("goal:1"), 300);
    assert_eq!(ledger.held("user:1").await.unwrap(), 100, "the graph released the tool's hold");
    let mut retried = GraphRun::from_checkpoint(&cut).unwrap();
    assert!(matches!(drive(&mut retried, &io).await, GraphOutcome::Done(_)));
    assert!(!retried.owes());
    assert_eq!(
        ledger.usage_of("goal:1"),
        300,
        "a settle retried after the ledger wrote counted the handed debt twice"
    );
}

impl Holding {
    /// Ends every hold as its expiry would: the rows stay, holding
    /// nothing, and still remember the keys they recorded.
    fn expire_all(&self) {
        for h in self.holds.lock().unwrap().values_mut() {
            h.2 = true;
        }
    }
}

/// A graph whose tool node asks a stored member on a holding ledger. The
/// member's own record is refused, so it hands its 20 micros to the node
/// with its hold id and saves. `keep_down` leaves the ledger refusing
/// after the member returns, so the node's own record fails too.
struct GraphRerun {
    ledger: Arc<Holding>,
    io: SimpleGraphIo,
    keep_down: Arc<std::sync::atomic::AtomicBool>,
    start: troupekit_core::store::Checkpoint,
}

impl GraphRerun {
    async fn new() -> GraphRerun {
        let ledger = Arc::new(Holding::default());
        let model = Arc::new(FnModel::new("fake/m", |_| text_reply("member answer", 10)));
        let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
        member_io.ledger = ledger.clone();
        let persona = troupekit_agent::Persona::parse(
            "test/helper.toml",
            "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
             instructions = 'Answer it.'\nmodel = 'fake/m'\n",
        )
        .unwrap();
        let store = Arc::new(troupekit_core::inmem::InMemCheckpoints::default());
        let member = Arc::new(
            troupekit_agent::AgentTool::new(
                "inner",
                "Asks the helper.",
                persona,
                Arc::new(member_io),
                troupekit_agent::DelegateSettings::default().with_store(store),
            )
            .unwrap(),
        );
        let keep_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (l, keep) = (ledger.clone(), keep_down.clone());
        let mut tools = ToolRegistry::new();
        tools
            .register(FnTool::new("t", move |_, ctx| {
                let (member, l, keep) = (member.clone(), l.clone(), keep.clone());
                async move {
                    l.down.store(true, Ordering::SeqCst);
                    let out = troupekit_tools::Tool::call(member.as_ref(), json!({"task": "Go"}), &ctx).await;
                    l.down.store(keep.load(Ordering::SeqCst), Ordering::SeqCst);
                    out
                }
            }))
            .unwrap();
        let io = io(calls_then_answers(), tools, ledger.clone(), "");
        let limits = Limits {
            scope: period("goal:1"),
            ..Limits::default()
        };
        let flow = Workflow::parse("test/wf.toml", TOOL_FLOW).unwrap();
        let run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
        let start = run.checkpoint();
        GraphRerun {
            ledger,
            io,
            keep_down,
            start,
        }
    }

    /// Drives the graph from its saved start and drops it unsaved, as a
    /// crash before its step's save does. Output: none.
    async fn crash_after_run(&self) {
        let mut run = GraphRun::from_checkpoint(&self.start).unwrap();
        let _ = drive(&mut run, &self.io).await;
    }
}

/// The tool node records the member's handed debt and the graph crashes
/// before saving. Its rerun restores the same done member, which hands
/// the debt again with its hold id, and it counts once, before and after
/// the hold ends.
#[tokio::test]
async fn a_graph_rerun_after_its_node_recorded_counts_a_handed_debt_once() {
    let r = GraphRerun::new().await;
    r.crash_after_run().await;
    assert_eq!(r.ledger.usage_of("goal:1"), 20);
    r.crash_after_run().await;
    assert_eq!(r.ledger.usage_of("goal:1"), 20, "the rerun counted the debt twice");
    r.ledger.expire_all();
    r.crash_after_run().await;
    assert_eq!(r.ledger.usage_of("goal:1"), 20, "a rerun after the hold ended counted it twice");
}

/// The tool node's record of the member's handed debt is refused and the
/// graph crashes before saving. The rerun restores the done member, which
/// must hand the debt again or it is lost; it counts once though the hold
/// already ended.
#[tokio::test]
async fn a_graph_rerun_after_its_node_was_refused_counts_a_handed_debt_once() {
    let r = GraphRerun::new().await;
    r.keep_down.store(true, Ordering::SeqCst);
    r.crash_after_run().await;
    assert_eq!(r.ledger.usage_of("goal:1"), 0);
    r.keep_down.store(false, Ordering::SeqCst);
    r.ledger.down.store(false, Ordering::SeqCst);
    r.ledger.expire_all();
    r.crash_after_run().await;
    assert_eq!(r.ledger.usage_of("goal:1"), 20, "the handed debt was lost with the graph's step");
    r.crash_after_run().await;
    assert_eq!(r.ledger.usage_of("goal:1"), 20, "a second rerun counted the debt twice");
}
