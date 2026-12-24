use async_trait::async_trait;
use serde_json::{Map, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_agent::{InMemoryLedger, Limits, MemorySource, PeriodLimit, PersonaLoader, SimpleIo};
use troupekit_core::error::CoreError;
use troupekit_core::event::{PauseReason, Usage};
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::UsageLedger;
use troupekit_graph::testing::{FnModel, FnTool, text_reply};
use troupekit_graph::{GraphOutcome, GraphRun, SimpleGraphIo, Workflow};
use troupekit_providers::{CompletionResponse, Price, StopReason};
use troupekit_tools::{OwedEntry, ToolOutput, ToolRegistry};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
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
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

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
                ..Default::default()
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

/// A tool node's own spend the in-process ledger refuses keeps the room
/// the node was held under until the spend is recorded, so another run of
/// the same user cannot be admitted into it meanwhile; once recorded, the
/// hold ends and only the spend counts.
#[tokio::test]
async fn a_tool_node_keeps_its_room_held_while_its_own_spend_is_owed() {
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
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = Limits {
        user: period("user:u"),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", TOOL_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits.clone(), &io)
        .await
        .unwrap();
    assert!(
        matches!(run.step(&io).await, GraphOutcome::Done(_)),
        "the step that ends the run returns Done while it still owes"
    );
    assert!(run.owes(), "the refused spend is owed after the step");
    assert_eq!(ledger.cost("user:u"), 0);
    let room = troupekit_agent::budget::period_room(&limits, ledger.as_ref())
        .await
        .unwrap();
    assert!(
        room.is_some_and(|r| r < 1_000_000 - 700),
        "the node's room was freed while its spend is owed: {room:?}"
    );
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert!(!run.owes());
    assert_eq!(
        ledger.cost("user:u"),
        700,
        "the owed spend is recorded once"
    );
    let room = troupekit_agent::budget::period_room(&limits, ledger.as_ref())
        .await
        .unwrap();
    assert_eq!(
        room,
        Some(1_000_000 - 700),
        "a hold outlived the recorded spend"
    );
}

fn paid_tool(calls: Arc<AtomicUsize>) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    let spend = Usage {
        cost_usd_micros: 700,
        ..Usage::default()
    };
    tools
        .register(FnTool::new("t", move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move { Ok(ToolOutput::text("ok").with_usage(spend)) }
        }))
        .unwrap();
    tools
}

async fn tool_node_at(cap: u64, used: u64) -> (GraphOutcome, usize, u64) {
    let ledger = Arc::new(InMemoryLedger::default());
    if used > 0 {
        ledger
            .record(
                "user:u",
                Usage {
                    cost_usd_micros: used,
                    ..Usage::default()
                },
            )
            .await
            .unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let io = io(
        calls_then_answers(),
        paid_tool(calls.clone()),
        ledger.clone(),
        "",
    );
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: cap,
        }),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", TOOL_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    (
        out,
        calls.load(Ordering::SeqCst),
        ledger.period_total("user:u").await.unwrap(),
    )
}

/// A paid tool node whose user period cap is already spent is refused with
/// a budget pause before the tool runs, so the ledger stays at the cap.
#[tokio::test]
async fn a_paid_tool_node_is_refused_when_its_period_cap_is_spent() {
    let (out, ran, total) = tool_node_at(700, 700).await;
    assert!(
        matches!(out, GraphOutcome::Waiting(PauseReason::Budget { ref limit }) if limit == "user"),
        "a spent cap admitted the paid tool: {out:?}"
    );
    assert_eq!(ran, 0, "the tool ran at a spent cap");
    assert_eq!(total, 700, "the ledger passed the cap");
}

/// A paid tool node under a period cap with room still runs and records.
#[tokio::test]
async fn a_paid_tool_node_runs_when_its_period_cap_has_room() {
    let (out, ran, total) = tool_node_at(1_400, 700).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    assert_eq!(ran, 1);
    assert_eq!(total, 1_400);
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
                .with_owed(vec![OwedEntry::new("goal:1", owed, None, None)]))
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

/// One hold of `Holding`: its amount, the keys it still holds, and
/// whether it ended.
type HoldRow = (u64, Vec<String>, bool);

/// A ledger with store holds, refusing every record while `down` is set.
/// Holds behave as the SQLite store's: `record_held` ends the key's hold
/// and counts at most once per key, and a released hold keeps what it
/// recorded.
#[derive(Default)]
struct Holding {
    inner: InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
    next: std::sync::atomic::AtomicU64,
    holds: std::sync::Mutex<std::collections::HashMap<u64, HoldRow>>,
}

impl Holding {
    fn usage_of(&self, key: &str) -> u64 {
        self.inner.usage(key).cost_usd_micros
    }
}

#[async_trait]
impl UsageLedger for Holding {
    fn records_held_once(&self) -> bool {
        true
    }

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
                let troupekit_core::store::Hold::Held(id) = l.hold(&caps, 100).await.unwrap()
                else {
                    panic!("the hold fits");
                };
                l.down.store(true, Ordering::SeqCst);
                Ok(ToolOutput::text("ok")
                    .with_usage(owed)
                    .with_recorded_keys(vec!["goal:1".into()])
                    .with_owed(vec![OwedEntry::new("goal:1", owed, Some(id), None)]))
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
    assert_eq!(
        ledger.held("user:1").await.unwrap(),
        100,
        "the graph released the tool's hold"
    );
    let mut retried = GraphRun::from_checkpoint(&cut).unwrap();
    assert!(matches!(
        drive(&mut retried, &io).await,
        GraphOutcome::Done(_)
    ));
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
                    let out =
                        troupekit_tools::Tool::call(member.as_ref(), json!({"task": "Go"}), &ctx)
                            .await;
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
    assert_eq!(
        r.ledger.usage_of("goal:1"),
        20,
        "the rerun counted the debt twice"
    );
    r.ledger.expire_all();
    r.crash_after_run().await;
    assert_eq!(
        r.ledger.usage_of("goal:1"),
        20,
        "a rerun after the hold ended counted it twice"
    );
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
    assert_eq!(
        r.ledger.usage_of("goal:1"),
        20,
        "the handed debt was lost with the graph's step"
    );
    r.crash_after_run().await;
    assert_eq!(
        r.ledger.usage_of("goal:1"),
        20,
        "a second rerun counted the debt twice"
    );
}

const FAN: &str = "name = 'fan'\nstart = 's'\n[state]\nseed = 'string'\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'a'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// The user cap of the fan rows: one member's worst case fits under it
/// alone, two do not.
const FAN_CAP: u64 = 30_000;

/// A delegate tool around a member on `ledger` whose one reply costs 20
/// micros and whose worst case is above 20,000. Output: the tool and the
/// member's model, which counts its calls.
fn big_member(ledger: Arc<FailsOnce>) -> (Arc<troupekit_agent::AgentTool>, Arc<FnModel>) {
    let model = Arc::new(FnModel::new("fake/m", |_| text_reply("member answer", 10)));
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model.clone(), PRICE);
    io.ledger = ledger;
    let persona = troupekit_agent::Persona::parse(
        "test/big.toml",
        "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
         instructions = 'Answer it.'\nmodel = 'fake/m'\nmax_tokens = 10000\n",
    )
    .unwrap();
    let tool = troupekit_agent::AgentTool::new(
        "inner",
        "Asks a helper.",
        persona,
        Arc::new(io),
        troupekit_agent::DelegateSettings::default(),
    )
    .unwrap();
    (Arc::new(tool), model)
}

/// Asks `member` on behalf of the calling node. Output: the member's reply.
async fn ask(
    member: &troupekit_agent::AgentTool,
    ctx: &troupekit_tools::ToolContext,
) -> Result<ToolOutput, troupekit_tools::ToolError> {
    troupekit_tools::Tool::call(member, json!({"task": "Go"}), ctx).await
}

/// A tool node tool that runs a member agent, which admits its own spend,
/// so the node holds no room share of its own (`needs_held_room` false),
/// as an `AgentTool` or a `TypedTool::without_held_room` reports.
struct RunsAMember(Arc<dyn troupekit_tools::Tool>);

#[async_trait]
impl troupekit_tools::Tool for RunsAMember {
    fn spec(&self) -> &troupekit_core::tool::ToolSpec {
        self.0.spec()
    }

    async fn call(
        &self,
        args: serde_json::Value,
        ctx: &troupekit_tools::ToolContext,
    ) -> Result<ToolOutput, troupekit_tools::ToolError> {
        self.0.call(args, ctx).await
    }

    fn needs_held_room(&self) -> bool {
        false
    }
}

/// A fan graph on a ledger without store holds, under a 30,000 user cap:
/// tool nodes `a` and `b` each ask a big member in one step, and `b` starts
/// only after `a`'s member returned. The ledger refuses records `1..=last`:
/// A's call record and its next step's retry of it are 1 and 2, so with
/// `last` 2 A hands its debt over and with 3 the graph's record is refused.
struct Fan {
    ledger: Arc<FailsOnce>,
    io: SimpleGraphIo,
    b_model: Arc<FnModel>,
}

impl Fan {
    fn new(last: usize) -> Fan {
        let ledger = FailsOnce::span(1, last);
        let (a, _) = big_member(ledger.clone());
        let (b, b_model) = big_member(ledger.clone());
        let a_done = Arc::new(tokio::sync::Notify::new());
        let signal = a_done.clone();
        let mut tools = ToolRegistry::new();
        tools
            .register(FnTool::new("s", |_, _| async {
                Ok(ToolOutput::text("seed"))
            }))
            .unwrap();
        tools
            .register(Arc::new(RunsAMember(FnTool::new("a", move |_, ctx| {
                let (a, signal) = (a.clone(), signal.clone());
                async move {
                    let out = ask(&a, &ctx).await;
                    signal.notify_one();
                    out
                }
            }))))
            .unwrap();
        tools
            .register(Arc::new(RunsAMember(FnTool::new("b", move |_, ctx| {
                let (b, wait) = (b.clone(), a_done.clone());
                async move {
                    wait.notified().await;
                    tokio::task::yield_now().await;
                    ask(&b, &ctx).await
                }
            }))))
            .unwrap();
        let io = io(calls_then_answers(), tools, ledger.clone(), "");
        Fan {
            ledger,
            io,
            b_model,
        }
    }

    async fn run(&self) -> GraphRun {
        let limits = Limits {
            user: Some(PeriodLimit {
                key: "user:1".into(),
                max_usd_micros: FAN_CAP,
            }),
            ..Limits::default()
        };
        let flow = Workflow::parse("test/fan.toml", FAN).unwrap();
        let mut run = GraphRun::new(flow, Map::new(), limits, &self.io)
            .await
            .unwrap();
        let _ = drive(&mut run, &self.io).await;
        run
    }
}

/// Member A hands its 20 micros and in-process room to node `a`, and the
/// graph's record of it is refused too. The room must stay held while the
/// graph owes, so member B, whose worst case fits only alone, pauses with
/// no model call; the graph records A's cost once when it settles.
#[tokio::test]
async fn a_parallel_node_is_not_admitted_into_room_a_refused_handed_debt_still_needs() {
    let fan = Fan::new(3);
    let run = fan.run().await;
    assert_eq!(
        fan.b_model.calls(),
        0,
        "member B was admitted into room A's refused handed debt still needs: record attempts {}, user:1 cost {}, owes {}, debts {:?}, owed_tries {}, steps {}, status {:?}",
        fan.ledger.seen.load(Ordering::SeqCst),
        fan.ledger.cost("user:1"),
        run.owes(),
        run.debts(),
        run.owed_tries(),
        run.steps(),
        run.status()
    );
    assert!(
        !run.owes(),
        "the graph settled A's debt when its step ended"
    );
    assert_eq!(
        fan.ledger.cost("user:1"),
        20,
        "A's handed debt was not counted exactly once"
    );
}

/// The graph records member A's handed debt at once, so the room A handed
/// over is freed right after that record and member B is admitted.
#[tokio::test]
async fn a_handed_room_is_freed_once_the_graph_records_the_debt() {
    let fan = Fan::new(2);
    let run = fan.run().await;
    assert_eq!(
        fan.b_model.calls(),
        1,
        "a recorded debt's room lingered and kept B out"
    );
    assert!(!run.owes());
    assert_eq!(fan.ledger.cost("user:1"), 40);
}

/// Every record is refused, so the graph ends owing A's debt and holds its
/// room. A probe member is kept out while the run lives and fits once the
/// run is dropped, so the room is freed on drop.
#[tokio::test]
async fn a_dropped_graph_frees_the_room_of_the_debt_it_still_owed() {
    let fan = Fan::new(1_000);
    let run = fan.run().await;
    assert!(run.owes(), "the refusing ledger took the debt");
    let (probe, probe_model) = big_member(fan.ledger.clone());
    let probe_ctx = |index: usize| {
        troupekit_tools::ToolContext::for_call(troupekit_core::ids::RunId::new(), 0, index)
            .with_ledger(
                troupekit_core::store::LedgerId::of(fan.ledger.as_ref()),
                vec!["user:1".into()],
            )
            .with_periods(
                None,
                Some(PeriodLimit {
                    key: "user:1".into(),
                    max_usd_micros: FAN_CAP,
                }),
            )
    };
    let _ = ask(&probe, &probe_ctx(0)).await;
    assert_eq!(probe_model.calls(), 0, "the owing run's room was not held");
    drop(run);
    let _ = ask(&probe, &probe_ctx(1)).await;
    assert_eq!(
        probe_model.calls(),
        1,
        "the dropped run's room was never freed"
    );
}

/// The real SQLite ledger, refusing once the first record, held or not,
/// of a usage costing `refuse_cost`; everything else reaches the store.
struct RefusesOnceSqlite {
    inner: troupekit_store_sqlite::SqliteStore,
    refuse_cost: u64,
    refused: std::sync::atomic::AtomicBool,
}

impl RefusesOnceSqlite {
    fn refuses(&self, usage: &Usage) -> bool {
        usage.cost_usd_micros == self.refuse_cost && !self.refused.swap(true, Ordering::SeqCst)
    }
}

#[async_trait]
impl UsageLedger for RefusesOnceSqlite {
    fn records_held_once(&self) -> bool {
        self.inner.records_held_once()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.refuses(&usage) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.inner.release(id).await
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        if self.refuses(&usage) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record_held(key, usage, hold).await
    }
}

const ANY_LOSER: &str = "name = 'race'\nstart = 'a'\n[state]\nseed = 'string?'\nb1 = 'string?'\nb2 = 'string?'\nsummary = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'seed'\n[[nodes]]\nid = 'b1'\nkind = 'tool'\ntool = 't'\nwrites = 'b1'\n[[nodes]]\nid = 'b2'\nkind = 'tool'\ntool = 't'\nwrites = 'b2'\n[[nodes]]\nid = 'c'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'summary'\n[[nodes]]\nid = 'j'\nkind = 'join'\nmode = 'any'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b1'\n[[edges]]\nfrom = 'b1'\nto = 'b2'\n[[edges]]\nfrom = 'a'\nto = 'c'\n[[edges]]\nfrom = 'b2'\nto = 'j'\n[[edges]]\nfrom = 'c'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// rev-01 GR5-1 on SQLite: an any-join closes in the step where its losing
/// agent branch `c` paid 777 in a tool step its ledger refused. The close
/// moves that debt into the run, recorded from the next step on, and the
/// save is lost; the restore re-applies the kept writes and closes again.
/// The 777 keeps the tool call's hold id, so `record_held` counts it once.
#[tokio::test]
async fn an_any_join_losers_refused_tool_spend_counts_once_after_a_lost_save() {
    use troupekit_core::store::CheckpointStore;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(RefusesOnceSqlite {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        refuse_cost: 777,
        refused: std::sync::atomic::AtomicBool::new(false),
    });
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", |_, _| async {
            Ok(ToolOutput::text("fast"))
        }))
        .unwrap();
    tools
        .register(FnTool::new("spend", |_, _| async {
            Ok(ToolOutput::text("spent").with_usage(Usage {
                cost_usd_micros: 777,
                ..Usage::default()
            }))
        }))
        .unwrap();
    let model = Arc::new(FnModel::new("fake/m", |req| {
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
                    name: "spend".into(),
                    arguments: json!({}),
                }],
            },
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
            stop: StopReason::ToolUse,
        })
    }));
    let io = io(model, tools, ledger.clone(), "tools = ['spend']");
    let limits = Limits {
        user: period("user:1"),
        ..Limits::default()
    };
    let store = troupekit_core::inmem::InMemCheckpoints::with_history();
    let flow = troupekit_graph::Flow::parse("test/race.toml", ANY_LOSER).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), limits, &io)
        .await
        .unwrap();
    store.save(run.checkpoint()).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            run.step_durable(&io, &store).await.unwrap(),
            GraphOutcome::Continue
        );
        store.save(run.checkpoint()).await.unwrap();
    }
    run.step_durable(&io, &store).await.unwrap();
    assert!(
        ledger.refused.load(Ordering::SeqCst),
        "the loser's tool spend was never refused"
    );
    let paid = ledger.period_total("user:1").await.unwrap();
    assert!(run.owes(), "the close dropped the loser's refused spend");
    assert!(
        paid < 777,
        "the step that took the loser's debt recorded it: {paid}"
    );
    let mut run = GraphRun::restore(&store, run.run_id()).await.unwrap();
    run.step_durable(&io, &store).await.unwrap();
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        paid,
        "the restored close recorded the loser's debt in its own step"
    );
    for _ in 0..20 {
        store.save(run.checkpoint()).await.unwrap();
        if let GraphOutcome::Done(_) = run.step_durable(&io, &store).await.unwrap() {
            break;
        }
    }
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        paid + 777,
        "only once"
    );
    assert_eq!(
        ledger.held("user:1").await.unwrap(),
        0,
        "a hold outlived the recorded spend"
    );
}

/// The any-join loser's lost save on a store that keeps whole steps only:
/// no kept write survives, so the restore re-runs the loser's tool step
/// under the same idempotency key and records its fresh 777 once, in that
/// step; the lost step's refused 777 is lost with its save. A tool that
/// ignores the key spends twice, and that spend is the tool's own.
#[tokio::test]
async fn an_any_join_losers_tool_step_replays_under_its_key_after_a_lost_whole_step_save() {
    use troupekit_core::store::CheckpointStore;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(RefusesOnceSqlite {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        refuse_cost: 777,
        refused: std::sync::atomic::AtomicBool::new(false),
    });
    let keys: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
    let seen = keys.clone();
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", |_, _| async {
            Ok(ToolOutput::text("fast"))
        }))
        .unwrap();
    tools
        .register(FnTool::new("spend", move |_, ctx| {
            seen.lock().unwrap().push(ctx.idempotency_key.clone());
            async {
                Ok(ToolOutput::text("spent").with_usage(Usage {
                    cost_usd_micros: 777,
                    ..Usage::default()
                }))
            }
        }))
        .unwrap();
    let model = Arc::new(FnModel::new("fake/m", |req| {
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
                    name: "spend".into(),
                    arguments: json!({}),
                }],
            },
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
            stop: StopReason::ToolUse,
        })
    }));
    let io = io(model, tools, ledger.clone(), "tools = ['spend']");
    let limits = Limits {
        user: period("user:1"),
        ..Limits::default()
    };
    let store = troupekit_core::inmem::InMemCheckpoints::default();
    let flow = troupekit_graph::Flow::parse("test/race.toml", ANY_LOSER).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), limits, &io)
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
    assert!(
        ledger.refused.load(Ordering::SeqCst),
        "the loser's tool spend was never refused"
    );
    let paid = ledger.period_total("user:1").await.unwrap();
    assert!(paid < 777, "the lost step recorded the 777: {paid}");
    drop(run);
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    run.step_durable(&io, &store).await.unwrap();
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        paid + 777,
        "the replayed tool step records its own 777 in its step"
    );
    store.save(run.checkpoint()).await.unwrap();
    assert!(
        matches!(
            run.step_durable(&io, &store).await.unwrap(),
            GraphOutcome::Done(_)
        ),
        "the step after the replayed tool step finishes the run"
    );
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        paid + 777,
        "the 777 is recorded exactly once after the run finished"
    );
    let keys = keys.lock().unwrap().clone();
    assert_eq!(
        keys.len(),
        2,
        "the lost step and its replay each call the tool: {keys:?}"
    );
    assert!(keys[0].is_some(), "the tool call has a key: {keys:?}");
    assert_eq!(keys[0], keys[1], "the replay keeps the lost call's key");
}

/// A ledger whose `fail_at`-th write of either kind, counted from 1, lands
/// and then returns a store error, as a commit whose reply was lost does;
/// `record_once` keeps the inner dedupe per op and key.
struct LandsThenFails {
    inner: InMemoryLedger,
    fail_at: usize,
    seen: AtomicUsize,
}

impl LandsThenFails {
    fn lost(&self) -> Result<(), CoreError> {
        if self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_at {
            return Err(CoreError::Store("connection reset".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl UsageLedger for LandsThenFails {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.inner.record(key, usage).await?;
        self.lost()
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.inner.record_once(key, usage, op).await?;
        self.lost()
    }
}

/// `TOOL_FLOW` with `x` typed as a member's reply object, so a tool node
/// that returns an `AgentTool` reply writes it.
const MEMBER_FLOW: &str = "name = 'w'\nstart = 'a'\n[state]\nx = '{member_run_id: string, answer: string}'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

/// A graph tool node asks a member whose second call is recorded but the
/// ledger's reply is lost, so the member hands that call over as owed
/// under its call op. The node records it under that op, so the ledger
/// counts it once, never twice.
#[tokio::test]
async fn a_graph_tool_step_counts_a_landed_member_write_once() {
    let ledger = Arc::new(LandsThenFails {
        inner: InMemoryLedger::default(),
        fail_at: 2,
        seen: AtomicUsize::new(0),
    });
    let model = Arc::new(FnModel::new("fake/m", |req| {
        let answered = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        if answered {
            return text_reply("member answer", 10);
        }
        Ok(CompletionResponse {
            message: Message::new(
                Role::Assistant,
                vec![ContentPart::ToolCall {
                    id: "m1".into(),
                    name: "nope".into(),
                    arguments: json!({}),
                }],
            )
            .unwrap(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
            stop: StopReason::ToolUse,
        })
    }));
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    let persona = troupekit_agent::Persona::parse(
        "test/helper.toml",
        "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
         instructions = 'Answer it.'\nmodel = 'fake/m'\n",
    )
    .unwrap();
    let member = Arc::new(
        troupekit_agent::AgentTool::new(
            "inner",
            "Asks the helper.",
            persona,
            Arc::new(member_io),
            troupekit_agent::DelegateSettings::default(),
        )
        .unwrap(),
    );
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(RunsAMember(FnTool::new("t", move |_, ctx| {
            let member = member.clone();
            async move { ask(&member, &ctx).await }
        }))))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = Limits {
        scope: period("goal:1"),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", MEMBER_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    assert!(
        run.state()["x"]["answer"]
            .as_str()
            .is_some_and(|x| x.contains("member answer")),
        "the member's answer was not the node's write: {:?}",
        run.state()
    );
    assert!(!run.owes());
    assert!(
        ledger.seen.load(Ordering::SeqCst) >= 2,
        "the lost write happened"
    );
    assert_eq!(
        ledger.inner.usage("goal:1").cost_usd_micros,
        run.usage().cost_usd_micros,
        "the member's landed call was recorded again by the graph"
    );
}

/// A ledger whose `lose_at`-th write, counted from 1, lands and then
/// returns a store error, as a commit whose reply was lost does, and whose
/// `refuse_at`-th write is refused without landing; `record_once` keeps
/// the inner dedupe per op and key.
struct LosesThenRefuses {
    inner: InMemoryLedger,
    lose_at: usize,
    refuse_at: usize,
    seen: AtomicUsize,
}

impl LosesThenRefuses {
    /// Counts one write. Output: whether it lands, and its reply.
    fn next(&self) -> (bool, Result<(), CoreError>) {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        let lost = || Err(CoreError::Store("connection reset".into()));
        match n {
            n if n == self.lose_at => (true, lost()),
            n if n == self.refuse_at => (false, lost()),
            _ => (true, Ok(())),
        }
    }
}

#[async_trait]
impl UsageLedger for LosesThenRefuses {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        let (lands, reply) = self.next();
        if lands {
            self.inner.record(key, usage).await?;
        }
        reply
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        let (lands, reply) = self.next();
        if lands {
            self.inner.record_once(key, usage, op).await?;
        }
        reply
    }
}

/// A member that finishes Done in the step whose judge call's record
/// lands but loses its reply, so it returns owing that call, hands the
/// debt to the graph's tool node and answers with its own Done, not a
/// transient error. The graph's record of the debt is refused, it settles
/// it when the run ends, and the ledger counts every call exactly once.
#[tokio::test]
async fn a_graph_tool_node_gets_the_answer_of_a_member_that_handed_its_debt_over() {
    let ledger = Arc::new(LosesThenRefuses {
        inner: InMemoryLedger::default(),
        lose_at: 2,
        refuse_at: 3,
        seen: AtomicUsize::new(0),
    });
    let model = Arc::new(FnModel::new("fake/m", |req| {
        let judging = req
            .messages
            .iter()
            .any(|m| m.text_content().contains("Criteria:\nAnswer is short"));
        if judging {
            return text_reply(r#"{"score": 8, "reason": "short"}"#, 10);
        }
        text_reply("member answer", 10)
    }));
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    let persona = troupekit_agent::Persona::parse(
        "test/helper.toml",
        "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
         instructions = 'Answer it.'\nmodel = 'fake/m'\nevals = [\"judge('Answer is short', 7)\"]\n",
    )
    .unwrap();
    let member = Arc::new(
        troupekit_agent::AgentTool::new(
            "inner",
            "Asks the helper.",
            persona,
            Arc::new(member_io),
            troupekit_agent::DelegateSettings::default(),
        )
        .unwrap(),
    );
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(RunsAMember(FnTool::new("t", move |_, ctx| {
            let member = member.clone();
            async move { ask(&member, &ctx).await }
        }))))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = Limits {
        scope: period("goal:1"),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", MEMBER_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    assert!(
        run.state()["x"]["answer"]
            .as_str()
            .is_some_and(|x| x.contains("member answer")),
        "the node did not get the member's answer: {:?}",
        run.state()
    );
    assert!(!run.owes());
    assert_eq!(
        ledger.seen.load(Ordering::SeqCst),
        4,
        "the answer and judge records, the refused hand-over record and its settle"
    );
    let total = ledger.inner.usage("goal:1").cost_usd_micros;
    assert!(total > 0, "the member's calls cost something");
    assert_eq!(
        total,
        run.usage().cost_usd_micros,
        "the member's spend was not recorded exactly once"
    );
}

/// A tool hands the graph a hold-less debt under its call op and the
/// ledger refuses the graph's record of it: the debt stays owed under
/// that same op, not a fresh one, and is recorded once when the ledger
/// is back.
#[tokio::test]
async fn a_refused_handed_debt_stays_owed_under_its_own_op() {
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
                l.down.store(true, Ordering::SeqCst);
                let debt = OwedEntry::new("goal:1", owed, None, None)
                    .with_op("member-call-1")
                    .unwrap();
                Ok(ToolOutput::text("ok")
                    .with_usage(owed)
                    .with_recorded_keys(vec!["goal:1".into()])
                    .with_owed(vec![debt]))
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
    let ops: Vec<Option<String>> = run
        .owed_entries()
        .into_iter()
        .filter(|e| e.key == "goal:1")
        .map(|e| e.op)
        .collect();
    assert_eq!(
        ops,
        vec![Some("member-call-1".to_string())],
        "the refused handed debt lost its own op"
    );
    ledger.down.store(false, Ordering::SeqCst);
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert!(!run.owes());
    assert_eq!(ledger.usage_of("goal:1"), 300, "recorded once");
}

const TWO_PAID: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 't'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'b'\nto = 'e'\n";

#[tokio::test]
async fn a_paid_tool_node_is_refused_when_the_run_cap_is_spent() {
    let ledger = Arc::new(InMemoryLedger::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let io = io(
        calls_then_answers(),
        paid_tool(calls.clone()),
        ledger.clone(),
        "",
    );
    let limits = Limits {
        run: Some(700),
        ..Limits::default()
    };
    let flow = Workflow::parse("test/wf.toml", TWO_PAID).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(
        matches!(&out, GraphOutcome::Waiting(PauseReason::Budget { limit }) if limit == "run"),
        "expected a `run` pause: {out:?}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the second node ran at cap 0"
    );
}

const ROOM_CAP: u64 = 1_000;

const TWO_NODES: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'u'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'b'\nto = 'e'\n";

fn room_limits() -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: ROOM_CAP,
        }),
        ..Limits::default()
    }
}

type Told = Arc<std::sync::Mutex<Vec<Option<u64>>>>;

/// A tool costing `price` that notes the cap it is told. One that honours
/// the cap spends at most it and errors at a cap of 0, else it spends
/// `price` whatever it is told.
fn priced(name: &str, price: u64, honours: bool, told: Told) -> Arc<dyn troupekit_tools::Tool> {
    FnTool::new(name, move |_, ctx| {
        let cap = ctx.max_usd_micros;
        told.lock().unwrap().push(cap);
        async move {
            if honours && cap == Some(0) {
                return Ok(ToolOutput::error("no room"));
            }
            let cost_usd_micros = match cap {
                Some(cap) if honours => price.min(cap),
                _ => price,
            };
            Ok(ToolOutput::text("ok").with_usage(Usage {
                cost_usd_micros,
                ..Usage::default()
            }))
        }
    })
}

struct HeldByAnother {
    out: GraphOutcome,
    told: Vec<Option<u64>>,
    after_tool: u64,
    held: u64,
    settled: u64,
}

/// One paid tool node in a user period another run holds `held` of, which
/// that run then spends in full.
async fn node_beside_a_hold(held: u64, price: u64, honours: bool) -> HeldByAnother {
    let ledger = Arc::new(InMemoryLedger::default());
    let told = Told::default();
    let mut tools = ToolRegistry::new();
    tools
        .register(priced("t", price, honours, told.clone()))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = room_limits();
    let other = troupekit_agent::budget::hold_room(&limits, held, ledger.as_ref())
        .await
        .unwrap()
        .expect("a period cap is set")
        .expect("the period has room");
    let flow = Workflow::parse("test/wf.toml", TOOL_FLOW).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    let after_tool = ledger.period_total("user:u").await.unwrap();
    let spend = Usage {
        cost_usd_micros: other.amount(),
        ..Usage::default()
    };
    ledger.record("user:u", spend).await.unwrap();
    other.release(ledger.as_ref()).await.unwrap();
    let told = told.lock().unwrap().clone();
    HeldByAnother {
        out,
        told,
        after_tool,
        held,
        settled: ledger.period_total("user:u").await.unwrap(),
    }
}

/// Another run holding all of a user's period keeps it: a tool node whose
/// tool honours its cap adds nothing beside that hold.
#[tokio::test]
async fn a_tool_node_beside_a_full_hold_adds_nothing_to_the_period() {
    let r = node_beside_a_hold(ROOM_CAP, 700, true).await;
    assert!(
        r.after_tool + r.held <= ROOM_CAP,
        "total {} and held {} pass the cap; told {:?}, {:?}",
        r.after_tool,
        r.held,
        r.told,
        r.out
    );
    assert_eq!(r.settled, ROOM_CAP);
}

/// A ledger that refuses a record of exactly `cost` while `on`.
struct RefusesCost {
    inner: InMemoryLedger,
    cost: u64,
    on: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl UsageLedger for RefusesCost {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.on.load(Ordering::SeqCst) && usage.cost_usd_micros == self.cost {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }
}

/// Node `a` spends the whole cap, then node `b` costs 700. With `owed`, the
/// ledger refuses `a`'s record until after `b`'s step. Output: the outcome
/// of `b`'s step, the caps `b` was told, and the total once nothing is owed.
async fn second_node_after_a_full_spend(
    owed: bool,
    honours: bool,
) -> (GraphOutcome, Vec<Option<u64>>, u64) {
    let ledger = Arc::new(RefusesCost {
        inner: InMemoryLedger::default(),
        cost: ROOM_CAP,
        on: owed.into(),
    });
    let told = Told::default();
    let mut tools = ToolRegistry::new();
    tools
        .register(priced("t", ROOM_CAP, true, Told::default()))
        .unwrap();
    tools
        .register(priced("u", 700, honours, told.clone()))
        .unwrap();
    let io = io(calls_then_answers(), tools, ledger.clone(), "");
    let limits = room_limits();
    let flow = Workflow::parse("test/wf.toml", TWO_NODES).unwrap();
    let mut run = GraphRun::new(flow, Map::new(), limits.clone(), &io)
        .await
        .unwrap();
    assert_eq!(run.step(&io).await, GraphOutcome::Continue);
    assert_eq!(run.owes(), owed);
    let room = troupekit_agent::budget::period_room(&limits, ledger.as_ref())
        .await
        .unwrap();
    assert_eq!(room, Some(0), "`a`'s spend or its hold fills the cap");
    let out = run.step(&io).await;
    ledger.on.store(false, Ordering::SeqCst);
    for _ in 0..10 {
        if !run.owes() {
            break;
        }
        run.step(&io).await;
    }
    assert!(!run.owes(), "the owed spend was never recorded: {out:?}");
    let total = ledger.period_total("user:u").await.unwrap();
    let told = told.lock().unwrap().clone();
    (out, told, total)
}

#[tokio::test]
async fn a_tool_node_after_a_recorded_full_spend_is_refused() {
    let (out, told, total) = second_node_after_a_full_spend(false, false).await;
    assert!(
        matches!(&out, GraphOutcome::Waiting(PauseReason::Budget { limit }) if limit == "user"),
        "{out:?}"
    );
    assert!(told.is_empty(), "the second tool ran at a spent cap");
    assert_eq!(total, ROOM_CAP);
}

/// The room a node keeps held for its owed spend is not handed to the next
/// node: a tool that honours its cap adds nothing to the period.
#[tokio::test]
async fn a_tool_node_after_an_owed_full_spend_adds_nothing_to_the_period() {
    let (out, told, total) = second_node_after_a_full_spend(true, true).await;
    assert_eq!(total, ROOM_CAP, "told {told:?}, {out:?}");
}
