use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit_agent::io::{AgentIo, SimpleIo, VecSink};
use troupekit_agent::run::{AgentRun, RunState, StepOutcome, drive};
use troupekit_agent::{AgentError, InMemoryLedger, Limits, PeriodLimit, Persona, UsageLedger};
use troupekit_core::clock::FixedClock;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::{EventBody, PauseReason, Usage};
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::secret::Secret;
use troupekit_core::store::CheckpointStore;
use troupekit_providers::model::{Endpoint, HttpModel};
use troupekit_providers::transport::{Scripted, ScriptedTransport};
use troupekit_providers::wire::{AuthStyle, Protocol, Quirks};
use troupekit_providers::{
    CompletionRequest, CompletionResponse, Delta, FailedCall, MeteredModel, Model, Price,
    RetryModel, RetryPolicy, StopReason,
};
use troupekit_tools::{
    HostedTool, ToolContext, ToolError, ToolOutput, ToolRegistry, hosted, typed_tool,
};

pub(crate) const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

pub(crate) type Reply = Result<CompletionResponse, ProviderError>;

pub(crate) struct FakeModel {
    replies: Mutex<VecDeque<Reply>>,
    seen: Mutex<Vec<CompletionRequest>>,
}

impl FakeModel {
    pub(crate) fn new(replies: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn seen(&self) -> Vec<CompletionRequest> {
        self.seen.lock().unwrap().clone()
    }

    fn next(&self, req: &CompletionRequest) -> Reply {
        self.seen.lock().unwrap().push(req.clone());
        self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
            Err(ProviderError::new(
                ProviderErrorKind::BadRequest,
                "script empty",
            ))
        })
    }
}

#[async_trait]
impl Model for FakeModel {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, req: &CompletionRequest) -> Reply {
        self.next(req)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        let reply = self.next(req)?;
        let text = reply.message.text_content();
        if !text.is_empty() {
            on_delta(&Delta::TextDelta { text });
        }
        Ok(reply)
    }
}

pub(crate) fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cost_usd_micros: 0,
        ..Default::default()
    }
}

pub(crate) fn text(s: &str) -> Reply {
    Ok(CompletionResponse {
        message: Message::text(Role::Assistant, s),
        usage: usage(10, 5),
        stop: StopReason::EndTurn,
    })
}

pub(crate) fn calls(list: &[(&str, &str)]) -> Reply {
    let parts = list
        .iter()
        .map(|(id, name)| ContentPart::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: json!({"q": id}),
        })
        .collect();
    Ok(CompletionResponse {
        message: Message::new(Role::Assistant, parts).unwrap(),
        usage: usage(10, 5),
        stop: StopReason::ToolUse,
    })
}

pub(crate) fn persona(extra: &str) -> Persona {
    let text = format!(
        "name = 'coach'\ndisplay_name = 'Coach'\nrole = 'Plans.'\ngoal = 'A plan.'\ninstructions = 'Plan it.'\nmodel = 'fake/m'\n{extra}"
    );
    Persona::parse("test/coach.toml", &text).unwrap()
}

#[derive(Deserialize, troupekit_tools::JsonSchema)]
#[schema(crate = "::troupekit_tools")]
pub(crate) struct Q {
    q: String,
}

pub(crate) fn counted(name: &str, count: Arc<AtomicUsize>) -> Arc<dyn troupekit_tools::Tool> {
    Arc::new(typed_tool(
        name,
        "test tool",
        move |args: Q, _ctx: ToolContext| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::text(format!("got {}", args.q)))
            }
        },
    ))
}

pub(crate) struct Setup {
    pub(crate) io: SimpleIo,
    pub(crate) model: Arc<FakeModel>,
    pub(crate) sink: Arc<VecSink>,
    pub(crate) ledger: Arc<InMemoryLedger>,
    pub(crate) count: Arc<AtomicUsize>,
}

pub(crate) fn setup(replies: Vec<Reply>, price: Price) -> Setup {
    let count = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(counted("echo", count.clone())).unwrap();
    tools.register(counted("secret", count.clone())).unwrap();
    tools
        .register(hosted(
            counted("web_search", count.clone()),
            HostedTool::WebSearch { max_uses: 2 },
        ))
        .unwrap();
    let model = FakeModel::new(replies);
    let sink = Arc::new(VecSink::default());
    let ledger = Arc::new(InMemoryLedger::default());
    let mut io = SimpleIo::new(tools).with_model("fake/m", model.clone(), price);
    io.events = sink.clone();
    io.ledger = ledger.clone();
    io.clock = Arc::new(FixedClock::new(1_000));
    Setup {
        io,
        model,
        sink,
        ledger,
        count,
    }
}

pub(crate) fn ask() -> Vec<Message> {
    vec![Message::text(Role::User, "Plan my week")]
}

pub(crate) async fn run_to_end(run: &mut AgentRun, io: &dyn AgentIo) -> StepOutcome {
    drive(run, io, &InMemCheckpoints::default()).await.unwrap()
}

pub(crate) async fn step_to_end(run: &mut AgentRun, io: &dyn AgentIo) -> StepOutcome {
    loop {
        let out = run.step(io).await;
        if out != StepOutcome::Continue {
            return out;
        }
    }
}

/// A model whose replies already carry the cost of whatever served them,
/// as a routed model's do.
struct SelfPriced(Arc<FakeModel>);

#[async_trait]
impl Model for SelfPriced {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, req: &CompletionRequest) -> Reply {
        self.0.complete(req).await
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        self.0.stream(req, on_delta).await
    }

    fn prices_replies(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn self_priced_model_is_billed_its_reply_cost() {
    let mut reply = text("hello").unwrap();
    reply.usage.cost_usd_micros = 7;
    let model = Arc::new(SelfPriced(FakeModel::new(vec![Ok(reply)])));
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    io.clock = Arc::new(FixedClock::new(1_000));
    assert_ne!(
        PRICE.cost_usd_micros(&usage(10, 5)),
        7,
        "the handle price differs"
    );
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hello"))
    );
    assert_eq!(run.usage().cost_usd_micros, 7);
}

#[tokio::test]
async fn answers_without_tools_and_streams_events() {
    let s = setup(vec![text("hello")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("hello"))
    );
    let events = s.sink.events();
    let bodies: Vec<&EventBody> = events.iter().map(|e| &e.body).collect();
    assert!(matches!(bodies[0], EventBody::RunStarted { workflow } if workflow == "coach"));
    assert!(bodies.contains(&&EventBody::TextDelta {
        text: "hello".into()
    }));
    assert!(matches!(
        bodies.last().unwrap(),
        EventBody::RunFinished { .. }
    ));
    assert!(
        events
            .iter()
            .enumerate()
            .all(|(i, e)| e.seq == i as u64 && e.run_id == run.run_id() && e.at_ms == 1_000)
    );
    let cost = PRICE.cost_usd_micros(&usage(10, 5));
    assert_eq!(
        run.usage(),
        Usage {
            input_tokens: 10,
            output_tokens: 5,
            cost_usd_micros: cost,
            ..Default::default()
        }
    );
    let req = &s.model.seen()[0];
    assert!(
        req.system
            .as_deref()
            .unwrap()
            .starts_with("You are Coach. Plans.")
    );
    assert!(req.tools.is_empty() && req.output_schema.is_none());
}

#[tokio::test]
async fn tool_turn_then_answer() {
    let s = setup(vec![calls(&[("c1", "echo")]), text("done")], PRICE);
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("done"))
    );
    let roles: Vec<Role> = run.messages().iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [Role::User, Role::Assistant, Role::Tool, Role::Assistant]
    );
    assert_eq!(
        run.messages()[2].parts,
        vec![ContentPart::ToolResult {
            call_id: "c1".into(),
            content: "got c1".into(),
            is_error: false
        }]
    );
    assert_eq!(s.model.seen()[1].messages.len(), 3);
    assert_eq!(
        s.model.seen()[0]
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        ["echo"]
    );
    let bodies: Vec<EventBody> = s.sink.events().into_iter().map(|e| e.body).collect();
    assert!(bodies.contains(&EventBody::ToolCallStarted {
        call_id: "c1".into(),
        name: "echo".into()
    }));
    assert!(bodies.contains(&EventBody::ToolCallFinished {
        call_id: "c1".into(),
        is_error: false
    }));
}

#[tokio::test]
async fn tools_run_concurrently_in_order() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tools = ToolRegistry::new();
    for name in ["a", "b"] {
        let barrier = barrier.clone();
        tools
            .register(Arc::new(typed_tool(
                name,
                "waits for the other",
                move |args: Q, _ctx: ToolContext| {
                    let barrier = barrier.clone();
                    async move {
                        barrier.wait().await;
                        Ok(ToolOutput::text(args.q))
                    }
                },
            )))
            .unwrap();
    }
    let model = FakeModel::new(vec![calls(&[("c1", "a"), ("c2", "b")]), text("ok")]);
    let io = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    let mut run = AgentRun::new(
        &persona("tools = ['a', 'b']"),
        ask(),
        Limits::default(),
        &io,
    )
    .await
    .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(2), run_to_end(&mut run, &io))
        .await
        .expect("tools must run concurrently");
    assert_eq!(out, StepOutcome::Done(json!("ok")));
    let ids: Vec<&str> = run.messages()[2]
        .parts
        .iter()
        .map(|p| match p {
            ContentPart::ToolResult { call_id, .. } => call_id.as_str(),
            _ => panic!("tool message holds only results"),
        })
        .collect();
    assert_eq!(ids, ["c1", "c2"]);
}

#[tokio::test]
async fn disallowed_tool_is_never_called() {
    let s = setup(vec![calls(&[("c1", "secret")]), text("fine")], PRICE);
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("fine"))
    );
    assert_eq!(s.count.load(Ordering::SeqCst), 0);
    match &run.messages()[2].parts[0] {
        ContentPart::ToolResult {
            is_error, content, ..
        } => assert!(*is_error && content.contains("not allowed"), "{content}"),
        other => panic!("{other:?}"),
    }
}

const TYPED: &str = "[output]\nn = 'int'\nitems = 'list'\n";

#[tokio::test]
async fn schema_failure_repairs_once() {
    let s = setup(
        vec![
            text("{\"n\": \"x\", \"items\": []}"),
            text("{\"n\": 1, \"items\": []}"),
        ],
        PRICE,
    );
    let mut run = AgentRun::new(&persona(TYPED), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!({"n": 1, "items": []}))
    );
    assert_eq!(run.model_calls(), 2);
    let repair = run.messages()[2].text_content();
    assert!(
        repair.starts_with("Your answer failed these checks:") && repair.contains("/n"),
        "{repair}"
    );
    let req = &s.model.seen()[0];
    assert!(req.output_schema.is_some() && req.system.as_deref().unwrap().contains("JSON Schema"));
}

fn searched(before: &str, after: &str, stop: StopReason) -> Reply {
    let mut parts = Vec::new();
    if !before.is_empty() {
        parts.push(ContentPart::Text {
            text: before.into(),
        });
    }
    parts.push(ContentPart::Hosted {
        tool: Some("web_search".into()),
        block: json!({"type": "server_tool_use", "id": "s", "name": "web_search", "input": {"query": "q"}}),
    });
    parts.push(ContentPart::Hosted {
        tool: None,
        block: json!({"type": "web_search_tool_result", "tool_use_id": "s"}),
    });
    if !after.is_empty() {
        parts.push(ContentPart::Text { text: after.into() });
    }
    Ok(CompletionResponse {
        message: Message::new(Role::Assistant, parts).unwrap(),
        usage: usage(10, 5),
        stop,
    })
}

fn search_cap(req: &CompletionRequest) -> Option<u32> {
    req.tools
        .iter()
        .find(|t| t.name == "web_search")
        .map(|t| t.hosted.unwrap().max_uses())
}

#[tokio::test]
async fn a_hosted_search_fee_reaches_the_ledger_for_a_plain_model() {
    let searching = Price {
        search_usd_micros: 10_000,
        ..PRICE
    };
    let s = setup(vec![searched("", "plan", StopReason::EndTurn)], searching);
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:search".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona("tools = ['web_search']"), ask(), limits, &s.io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("plan"))
    );
    let want = searching.cost_usd_micros(&usage(10, 5)) + searching.search_usd_micros;
    assert_eq!(
        s.ledger.usage("goal:search").cost_usd_micros,
        want,
        "the ledger billed tokens only and dropped the search fee"
    );
}

#[tokio::test]
async fn hosted_search_pauses_resumes_and_stops_at_the_cap() {
    let s = setup(
        vec![
            searched("", "", StopReason::PauseTurn),
            searched("Let me look.", "not json", StopReason::EndTurn),
            text("{\"n\": 1, \"items\": []}"),
        ],
        PRICE,
    );
    let p = persona(&format!("tools = ['web_search']\n{TYPED}"));
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!({"n": 1, "items": []}))
    );
    let seen = s.model.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen.iter().map(search_cap).collect::<Vec<_>>(),
        vec![Some(2), Some(1), None]
    );
    assert_eq!(seen[1].messages.len(), 2);
    assert_eq!(seen[1].messages[1].hosted_calls("web_search"), 1);
    let repair = seen[2].messages.last().unwrap().text_content();
    assert!(repair.contains("not JSON"), "{repair}");
    assert!(!repair.contains("Let me look"), "{repair}");
    assert_eq!(s.count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn answer_is_the_text_after_the_last_search() {
    let s = setup(
        vec![searched(
            "Searching first.",
            "{\"n\": 2, \"items\": []}",
            StopReason::EndTurn,
        )],
        PRICE,
    );
    let p = persona(&format!("tools = ['web_search']\n{TYPED}"));
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!({"n": 2, "items": []}))
    );
}

#[tokio::test]
async fn blank_reply_is_never_sent_back() {
    let s = setup(vec![text(""), text("{\"n\": 1, \"items\": []}")], PRICE);
    let mut run = AgentRun::new(&persona(TYPED), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!({"n": 1, "items": []}))
    );
    let seen = s.model.seen();
    assert_eq!(seen.len(), 2);
    let blank: Vec<&Message> = seen[1]
        .messages
        .iter()
        .filter(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, ContentPart::Text { text } if text.trim().is_empty()))
        })
        .collect();
    assert!(blank.is_empty(), "{blank:?}");
    assert_eq!(seen[1].messages.len(), 2);
}

#[tokio::test]
async fn repair_then_eval_failure_fails() {
    let s = setup(
        vec![
            text("{\"n\": \"x\", \"items\": []}"),
            text("{\"n\": 1, \"items\": [\"a\"]}"),
            text("never"),
        ],
        PRICE,
    );
    let p = persona(&format!("evals = ['min_items(items, 2)']\n{TYPED}"));
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let out = run_to_end(&mut run, &s.io).await;
    assert!(
        matches!(&out, StepOutcome::Failed(e) if e.contains("min_items: items has 1 items")),
        "{out:?}"
    );
    assert_eq!(s.model.seen().len(), 2);
    assert!(matches!(run.state(), RunState::Failed { .. }));
    assert!(matches!(
        s.sink.events().last().unwrap().body,
        EventBody::RunFailed { .. }
    ));
}

#[tokio::test]
async fn non_json_is_a_validation_failure() {
    let s = setup(
        vec![text("Sure! Here it is."), text("{\"n\": 2, \"items\": []}")],
        PRICE,
    );
    let mut run = AgentRun::new(&persona(TYPED), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!({"n": 2, "items": []}))
    );
    assert!(
        run.messages()[2]
            .text_content()
            .contains("answer is not JSON")
    );
}

#[tokio::test]
async fn a_tool_under_period_caps_only_is_capped_at_the_period_room() {
    let caps = Arc::new(Mutex::new(Vec::new()));
    let mut s = setup(vec![calls(&[("c1", "cap")]), text("done")], PRICE);
    let seen = caps.clone();
    s.io.tools
        .register(Arc::new(typed_tool(
            "cap",
            "records its cap",
            move |_: Q, ctx: ToolContext| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(ctx.max_usd_micros);
                    Ok(ToolOutput::text("ok"))
                }
            },
        )))
        .unwrap();
    s.ledger
        .record(
            "team",
            Usage {
                cost_usd_micros: 400_000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "team".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona("tools = ['cap']"), ask(), limits, &s.io)
        .await
        .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(_)
    ));
    let caps = caps.lock().unwrap().clone();
    assert_eq!(caps.len(), 1);
    assert!(
        matches!(caps[0], Some(cap) if cap > 0 && cap <= 600_000),
        "a tool spends within what the period has left: {caps:?}"
    );
}

#[tokio::test]
async fn judge_eval_runs_and_counts_usage() {
    let judge = Ok(CompletionResponse {
        message: Message::text(Role::Assistant, "{\"score\": 8, \"reason\": \"short\"}"),
        usage: usage(3, 2),
        stop: StopReason::EndTurn,
    });
    let s = setup(vec![text("a short plan"), judge], PRICE);
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(
        &persona("evals = [\"judge('Plan is short', 7)\"]"),
        ask(),
        limits,
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("a short plan"))
    );
    assert_eq!(run.model_calls(), 1);
    let total = PRICE.cost_usd_micros(&usage(10, 5)) + PRICE.cost_usd_micros(&usage(3, 2));
    assert_eq!(
        run.usage(),
        Usage {
            input_tokens: 13,
            output_tokens: 7,
            cost_usd_micros: total,
            ..Default::default()
        }
    );
    assert_eq!(s.ledger.period_total("goal:1").await.unwrap(), total);
    let judge_req = &s.model.seen()[1];
    assert!(
        judge_req.messages[0]
            .text_content()
            .contains("Plan is short")
            && judge_req.tools.is_empty()
    );
}

#[tokio::test]
async fn low_judge_score_repairs() {
    let low = Ok(CompletionResponse {
        message: Message::text(Role::Assistant, "{\"score\": 2, \"reason\": \"long\"}"),
        usage: usage(1, 1),
        stop: StopReason::EndTurn,
    });
    let high = Ok(CompletionResponse {
        message: Message::text(Role::Assistant, "{\"score\": 9, \"reason\": \"ok\"}"),
        usage: usage(1, 1),
        stop: StopReason::EndTurn,
    });
    let s = setup(vec![text("long plan"), low, text("short"), high], PRICE);
    let mut run = AgentRun::new(
        &persona("evals = [\"judge('Plan is short', 7)\"]"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("short"))
    );
    assert!(
        run.messages()[2]
            .text_content()
            .contains("judge: score 2 is below 7: long")
    );
}

#[tokio::test]
async fn max_turns_counts_model_calls() {
    let replies = (0..20)
        .map(|i| calls(&[(&format!("c{i}"), "echo")]))
        .collect();
    let s = setup(replies, PRICE);
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Failed("max_turns 8 reached".into())
    );
    assert_eq!((s.model.seen().len(), run.model_calls()), (8, 8));
}

/// A ledger whose first `record` writes, signals `recorded` and then
/// waits for `resume` before returning, like a store whose write commits
/// before its await ends.
#[derive(Default)]
struct ParkingLedger {
    inner: InMemoryLedger,
    parked: std::sync::atomic::AtomicBool,
    recorded: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait]
impl UsageLedger for ParkingLedger {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record(key, usage).await?;
        if !self.parked.swap(true, Ordering::SeqCst) {
            self.recorded.notify_one();
            self.resume.notified().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn no_run_pauses_while_another_run_records_its_cost() {
    let probe = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", probe.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    let one = troupekit_agent::budget::estimate(&probe.seen.lock().unwrap()[0], &PRICE);
    let cost = PRICE.cost_usd_micros(&usage(10, 5));
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:settle".into(),
            max_usd_micros: cost + one + one / 2,
        }),
        ..Limits::default()
    };

    let ledger = Arc::new(ParkingLedger::default());
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", probe, PRICE);
    io.ledger = ledger.clone();
    let mut first = AgentRun::new(&persona(""), ask(), limits.clone(), &io)
        .await
        .unwrap();
    let mut second = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    let (done, next) = tokio::join!(step_to_end(&mut first, &io), async {
        ledger.recorded.notified().await;
        let mut next = std::pin::pin!(step_to_end(&mut second, &io));
        let early = match next
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        {
            std::task::Poll::Ready(ran) => Some(ran),
            std::task::Poll::Pending => None,
        };
        ledger.resume.notify_one();
        match early {
            Some(out) => Err(out),
            None => Ok(next.await),
        }
    });
    assert_eq!(done, StepOutcome::Done(json!("hi")));
    let next = next.unwrap_or_else(|out| {
        panic!("a run admitted between another run's record and release: {out:?}")
    });
    assert_eq!(
        next,
        StepOutcome::Done(json!("hi")),
        "a run paused on room the settled call left"
    );
    assert_eq!(ledger.inner.usage("goal:settle").cost_usd_micros, 2 * cost);
}

/// A hold-less ledger whose first bill, by `record_once` or `record`,
/// lands in `inner`, signals `recorded` and then never returns, as a
/// write cut by a dropped step does. With `dedupe` it keeps each op once
/// as the stores do; without it `record_once` is the trait default.
struct CutBill {
    inner: InMemoryLedger,
    dedupe: bool,
    parked: std::sync::atomic::AtomicBool,
    recorded: tokio::sync::Notify,
}

impl CutBill {
    fn new(dedupe: bool) -> Arc<CutBill> {
        Arc::new(CutBill {
            inner: InMemoryLedger::default(),
            dedupe,
            parked: std::sync::atomic::AtomicBool::new(false),
            recorded: tokio::sync::Notify::new(),
        })
    }

    async fn park(&self) {
        if !self.parked.swap(true, Ordering::SeqCst) {
            self.recorded.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl UsageLedger for CutBill {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record(key, usage).await?;
        self.park().await;
        Ok(())
    }

    async fn record_once(
        &self,
        key: &str,
        usage: Usage,
        op: &str,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if !self.dedupe {
            return self.record(key, usage).await;
        }
        self.inner.record_once(key, usage, op).await?;
        self.park().await;
        Ok(())
    }
}

/// Steps one call's run, cuts the step inside its bill after the ledger
/// took it, steps the same run on without a restore, and returns the
/// ledger's total under the cap key next to the run's own usage. The cut
/// step's reply is lost, so the next step pays for a second call.
async fn cut_in_the_bill_then_step_on(ledger: Arc<CutBill>) -> (u64, u64) {
    let mut s = setup(vec![text("hi"), text("hi")], PRICE);
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:cut".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    tokio::select! {
        out = run.step(&s.io) => panic!("the step ended inside its bill: {out:?}"),
        () = ledger.recorded.notified() => {}
    }
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("hi"))
    );
    assert!(!run.owes());
    (
        ledger.inner.usage("goal:cut").cost_usd_micros,
        run.usage().cost_usd_micros,
    )
}

#[tokio::test]
async fn a_step_cut_inside_its_bill_and_stepped_again_records_the_bill_once() {
    let (ledger, run) = cut_in_the_bill_then_step_on(CutBill::new(true)).await;
    assert_eq!(run, 2 * PRICE.cost_usd_micros(&usage(10, 5)));
    assert_eq!(ledger, run, "the cut bill was counted again");
}

#[tokio::test]
async fn a_ledger_without_record_once_counts_a_cut_bill_twice() {
    let (ledger, run) = cut_in_the_bill_then_step_on(CutBill::new(false)).await;
    assert_eq!(ledger, run + PRICE.cost_usd_micros(&usage(10, 5)));
}

#[tokio::test]
async fn budget_pauses_and_resumes() {
    let s = setup(vec![text("hi")], PRICE);
    let limits = Limits {
        run: Some(10),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    let paused = StepOutcome::Paused(PauseReason::Budget {
        limit: "run".into(),
    });
    assert_eq!(run.step(&s.io).await, paused);
    assert_eq!(run.step(&s.io).await, paused);
    assert!(s.model.seen().is_empty());
    assert!(s.sink.events().iter().any(|e| e.body
        == EventBody::RunPaused {
            reason: PauseReason::Budget {
                limit: "run".into()
            }
        }));
    run.resume(Limits {
        run: Some(1_000_000),
        ..Limits::default()
    })
    .unwrap();
    assert!(run.resume(Limits::default()).is_err());
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("hi"))
    );

    let tight = setup(vec![text("hi")], PRICE);
    let p = persona("budget = { call_usd = 0.000001 }");
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &tight.io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&tight.io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "call".into()
        })
    );

    let unverified = setup(
        vec![text("hi")],
        Price {
            verified: false,
            ..PRICE
        },
    );
    let mut run = AgentRun::new(
        &persona(""),
        ask(),
        Limits {
            run: Some(1_000_000),
            ..Limits::default()
        },
        &unverified.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run.step(&unverified.io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "unverified_price".into()
        })
    );

    let spent = setup(vec![text("hi")], PRICE);
    spent
        .ledger
        .record(
            "user:1",
            Usage {
                cost_usd_micros: 999_999,
                ..Usage::default()
            },
        )
        .await
        .unwrap();
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "user:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &spent.io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&spent.io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "user".into()
        })
    );
}

/// A model that answers "hi" and holds its first call until released,
/// so a test can keep one run's call in flight.
#[derive(Default)]
struct HoldsFirst {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: AtomicUsize,
}

#[async_trait]
impl Model for HoldsFirst {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, _: &CompletionRequest) -> Reply {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        text("hi")
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        self.complete(req).await
    }
}

#[tokio::test]
async fn a_pause_from_another_runs_hold_is_held_and_clears_on_resume() {
    let probe = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", probe.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    let one = troupekit_agent::budget::estimate(&probe.seen.lock().unwrap()[0], &PRICE);
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:shared".into(),
            max_usd_micros: one + one / 2,
        }),
        ..Limits::default()
    };

    let gate = Arc::new(HoldsFirst::default());
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", gate.clone(), PRICE);
    let mut first = AgentRun::new(&persona(""), ask(), limits.clone(), &io)
        .await
        .unwrap();
    let mut second = AgentRun::new(&persona(""), ask(), limits.clone(), &io)
        .await
        .unwrap();
    let (done, paused) = tokio::join!(step_to_end(&mut first, &io), async {
        gate.entered.notified().await;
        let out = second.step(&io).await;
        gate.release.notify_one();
        out
    });
    assert_eq!(done, StepOutcome::Done(json!("hi")));
    assert_eq!(
        paused,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "scope_held".into()
        }),
        "a pause another run's hold caused reads like a spent cap"
    );
    second.resume(limits).unwrap();
    assert_eq!(
        step_to_end(&mut second, &io).await,
        StepOutcome::Done(json!("hi")),
        "the held room did not come back once the other call was billed"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn checkpoint_every_step_matches_uninterrupted() {
    let script = || {
        vec![
            calls(&[("c1", "echo"), ("c2", "echo")]),
            text("{\"n\": \"bad\", \"items\": []}"),
            text("{\"n\": 3, \"items\": [\"x\"]}"),
        ]
    };
    let p = persona(&format!("tools = ['echo']\n{TYPED}"));
    let a = setup(script(), PRICE);
    let start = AgentRun::new(&p, ask(), Limits::default(), &a.io)
        .await
        .unwrap();
    let mut straight = start.clone();
    let out_a = run_to_end(&mut straight, &a.io).await;

    let b = setup(script(), PRICE);
    let store = InMemCheckpoints::default();
    store.save(start.checkpoint()).await.unwrap();
    let out_b = loop {
        let cp = store.latest(start.run_id()).await.unwrap().unwrap();
        let json = serde_json::to_string(&cp.state).unwrap();
        let mut resumed = AgentRun::from_checkpoint(&troupekit_core::store::Checkpoint {
            state: serde_json::from_str(&json).unwrap(),
            ..cp
        })
        .unwrap();
        let out = resumed.step(&b.io).await;
        store.save(resumed.checkpoint()).await.unwrap();
        if out != StepOutcome::Continue {
            break out;
        }
    };
    assert_eq!(out_a, StepOutcome::Done(json!({"n": 3, "items": ["x"]})));
    assert_eq!(out_a, out_b);
    let last =
        AgentRun::from_checkpoint(&store.latest(start.run_id()).await.unwrap().unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(&last).unwrap(),
        serde_json::to_value(&straight).unwrap()
    );
    assert_eq!(a.sink.events(), b.sink.events());
    assert!(
        b.sink
            .events()
            .iter()
            .enumerate()
            .all(|(i, e)| e.seq == i as u64)
    );
}

#[tokio::test]
async fn paused_run_survives_checkpoint_and_resumes() {
    let judge = Ok(CompletionResponse {
        message: Message::text(Role::Assistant, "{\"score\": 9, \"reason\": \"ok\"}"),
        usage: usage(1, 1),
        stop: StopReason::EndTurn,
    });
    let s = setup(vec![text("plan"), judge], PRICE);
    let p = persona("evals = [\"judge('Plan is short', 7)\"]");
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    run.resume(Limits::default()).unwrap_err();
    let tight = Limits {
        run: Some(run.usage().cost_usd_micros + 1),
        ..Limits::default()
    };
    let mut cp = run.checkpoint();
    cp.state["limits"] = serde_json::to_value(&tight).unwrap();
    let mut run = AgentRun::from_checkpoint(&cp).unwrap();
    let paused = run.step(&s.io).await;
    assert_eq!(
        paused,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "run".into()
        })
    );
    let mut back = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert!(
        matches!(back.state(), RunState::Paused { resume, .. } if matches!(**resume, RunState::Check { .. }))
    );
    back.resume(Limits::default()).unwrap();
    assert_eq!(
        step_to_end(&mut back, &s.io).await,
        StepOutcome::Done(json!("plan"))
    );
    assert_eq!(s.model.seen().len(), 2);
}

#[tokio::test]
async fn max_tokens_fits_a_tight_call_budget() {
    let opus = Price {
        input_usd_micros_per_mtok: 4_000_000,
        output_usd_micros_per_mtok: 20_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };
    let s = setup(vec![text("hi")], opus);
    let mut run = AgentRun::new(
        &persona("budget = { call_usd = 0.05 }"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run.step(&s.io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "call".into()
        })
    );
    let mut run = AgentRun::new(
        &persona("budget = { call_usd = 0.05 }\nmax_tokens = 1000"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("hi"))
    );
    assert_eq!(s.model.seen()[0].max_tokens, 1000);
}

#[tokio::test]
async fn checkpoint_refuses_other_formats() {
    let s = setup(vec![], PRICE);
    let run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let mut cp = run.checkpoint();
    cp.state["format"] = json!(99);
    assert!(matches!(
        AgentRun::from_checkpoint(&cp),
        Err(AgentError::Checkpoint(_))
    ));
    let mut cp = run.checkpoint();
    cp.state["surprise"] = json!(1);
    assert!(matches!(
        AgentRun::from_checkpoint(&cp),
        Err(AgentError::Checkpoint(_))
    ));
}

#[tokio::test]
async fn retryable_error_keeps_state() {
    let limited =
        Err(ProviderError::new(ProviderErrorKind::RateLimited, "slow down").with_retry_after(1500));
    let s = setup(vec![limited, text("hi")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&s.io).await,
        StepOutcome::Retry {
            error: "RateLimited: slow down".into(),
            retry_after_ms: Some(1500)
        }
    );
    assert_eq!((run.state(), run.model_calls()), (&RunState::CallModel, 0));
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("hi"))
    );
    let fatal = setup(
        vec![Err(ProviderError::new(ProviderErrorKind::Auth, "bad key"))],
        PRICE,
    );
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &fatal.io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&fatal.io).await,
        StepOutcome::Failed("Auth: bad key".into())
    );
}

/// A model whose calls fail after its provider reported 10 input and 5
/// output tokens: retryable on the first call, fatal after.
struct FailsBilled(AtomicUsize, Option<&'static str>);

fn failed_after_usage(calls: &AtomicUsize) -> FailedCall {
    let kind = match calls.fetch_add(1, Ordering::SeqCst) {
        0 => ProviderErrorKind::Server,
        _ => ProviderErrorKind::Decode,
    };
    FailedCall {
        error: ProviderError::new(kind, "cut after usage"),
        usage: usage(10, 5),
    }
}

#[async_trait]
impl Model for FailsBilled {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, _: &CompletionRequest) -> Reply {
        Err(failed_after_usage(&self.0).error)
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        Err(failed_after_usage(&self.0).error)
    }

    async fn complete_billed(
        &self,
        _: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        Err(failed_after_usage(&self.0))
    }

    async fn stream_billed(
        &self,
        _: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        if let Some(text) = self.1 {
            on_delta(&Delta::TextDelta { text: text.into() });
        }
        Err(failed_after_usage(&self.0))
    }
}

#[tokio::test]
async fn a_cut_stream_is_billed_without_retry_after_visible_text() {
    let s = setup(vec![], PRICE);
    let model = Arc::new(FailsBilled(AtomicUsize::new(0), Some("partial")));
    let io = s.io.with_model("fake/m", model.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    let outcome = run.step(&io).await;
    assert!(
        s.sink
            .events()
            .iter()
            .any(|e| matches!(&e.body, EventBody::TextDelta { text } if text == "partial"))
    );
    assert_eq!(
        outcome,
        StepOutcome::Failed("Server: cut after usage".into())
    );
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        run.usage().cost_usd_micros,
        PRICE.cost_usd_micros(&usage(10, 5))
    );
}

#[tokio::test]
async fn a_failed_call_that_reported_usage_is_billed() {
    let s = setup(vec![], PRICE);
    let io = s.io.with_model(
        "fake/m",
        Arc::new(FailsBilled(AtomicUsize::new(0), None)),
        PRICE,
    );
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    let one = PRICE.cost_usd_micros(&usage(10, 5));
    assert!(one > 0);
    assert!(matches!(run.step(&io).await, StepOutcome::Retry { .. }));
    assert_eq!(
        run.usage().cost_usd_micros,
        one,
        "a retryable failure is billed"
    );
    assert_eq!(
        run.step(&io).await,
        StepOutcome::Failed("Decode: cut after usage".into())
    );
    assert_eq!(
        run.usage(),
        Usage {
            input_tokens: 20,
            output_tokens: 10,
            cost_usd_micros: 2 * one,
            ..Default::default()
        }
    );
    assert_eq!(s.ledger.period_total("goal:1").await.unwrap(), 2 * one);
}

#[tokio::test]
async fn a_failed_call_is_billed_every_search_it_allowed() {
    let searching = Price {
        search_usd_micros: 10_000,
        ..PRICE
    };
    let s = setup(vec![], searching);
    let io = s.io.with_model(
        "fake/m",
        Arc::new(FailsBilled(AtomicUsize::new(0), None)),
        searching,
    );
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:cut".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona("tools = ['web_search']"), ask(), limits, &io)
        .await
        .unwrap();
    assert!(matches!(run.step(&io).await, StepOutcome::Retry { .. }));
    let want = searching.cost_usd_micros(&usage(10, 5)) + 2 * searching.search_usd_micros;
    assert_eq!(
        run.usage().cost_usd_micros,
        want,
        "a failed call that reached the provider dropped the search fees it may have run"
    );
    assert_eq!(s.ledger.usage("goal:cut").cost_usd_micros, want);
}

/// Fails its first try after reporting `tokens`, then answers with the
/// same `tokens`, as a provider cut mid-reply and then retried does.
struct FailsOnceThenAnswers {
    calls: AtomicUsize,
    tokens: Usage,
}

impl FailsOnceThenAnswers {
    fn next(&self) -> Result<CompletionResponse, FailedCall> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(FailedCall {
                error: ProviderError::new(ProviderErrorKind::Server, "cut after usage"),
                usage: self.tokens,
            });
        }
        let mut reply = text("hi").unwrap();
        reply.usage = self.tokens;
        Ok(reply)
    }
}

#[async_trait]
impl Model for FailsOnceThenAnswers {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, _: &CompletionRequest) -> Reply {
        self.next().map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        self.next().map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        _: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.next()
    }

    async fn stream_billed(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.next()
    }
}

#[tokio::test]
async fn a_retried_metered_call_is_billed_the_sum_of_its_priced_tries() {
    let long = Price {
        long_context: Some(troupekit_providers::catalog::LongContextPrice {
            above_input_tokens: 15,
            input_usd_micros_per_mtok: 4_000_000,
            output_usd_micros_per_mtok: 8_000_000,
            cache_read_usd_micros_per_mtok: None,
            cache_write_usd_micros_per_mtok: None,
        }),
        ..PRICE
    };
    let tiny = Price {
        input_usd_micros_per_mtok: 500_000,
        output_usd_micros_per_mtok: 0,
        ..PRICE
    };
    for (price, tokens) in [(long, usage(10, 5)), (tiny, usage(1, 0))] {
        let one = price.cost_usd_micros(&tokens);
        let summed = Usage {
            input_tokens: 2 * tokens.input_tokens,
            output_tokens: 2 * tokens.output_tokens,
            cost_usd_micros: 0,
            ..Default::default()
        };
        assert_ne!(
            price.cost_usd_micros(&summed),
            2 * one,
            "pricing the summed tokens as one call differs"
        );
        let tries = FailsOnceThenAnswers {
            calls: AtomicUsize::new(0),
            tokens,
        };
        let policy = RetryPolicy {
            max_attempts: 2,
            base_delay_ms: 0,
            max_delay_ms: 0,
        };
        let metered = MeteredModel::new(Box::new(tries), price);
        let model = RetryModel::new(Box::new(metered), policy).unwrap();
        let s = setup(vec![], price);
        let io = s.io.with_model("fake/m", Arc::new(model), price);
        let limits = Limits {
            scope: Some(PeriodLimit {
                key: "goal:1".into(),
                max_usd_micros: 1_000_000,
            }),
            ..Limits::default()
        };
        let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
            .await
            .unwrap();
        assert_eq!(
            run_to_end(&mut run, &io).await,
            StepOutcome::Done(json!("hi"))
        );
        assert_eq!(
            run.usage(),
            Usage {
                cost_usd_micros: 2 * one,
                ..summed
            }
        );
        assert_eq!(s.ledger.period_total("goal:1").await.unwrap(), 2 * one);
    }
}

#[tokio::test]
async fn a_single_metered_call_is_billed_as_before() {
    let s = setup(vec![], PRICE);
    let inner = FakeModel::new(vec![text("hi")]);
    let model = MeteredModel::new(Box::new(SelfPriced(inner)), PRICE);
    let io = s.io.with_model("fake/m", Arc::new(model), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    assert_eq!(
        run.usage().cost_usd_micros,
        PRICE.cost_usd_micros(&usage(10, 5))
    );
}

#[tokio::test]
async fn a_model_metered_at_another_price_is_billed_at_the_handle_price() {
    let lower = Price {
        input_usd_micros_per_mtok: 1,
        output_usd_micros_per_mtok: 1,
        ..PRICE
    };
    let s = setup(vec![], PRICE);
    let inner = FakeModel::new(vec![text("hi")]);
    let model = MeteredModel::new(Box::new(SelfPriced(inner)), lower);
    let io = s.io.with_model("fake/m", Arc::new(model), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    assert_eq!(
        run.usage().cost_usd_micros,
        PRICE.cost_usd_micros(&usage(10, 5))
    );
}

#[tokio::test]
async fn retry_count_survives_the_checkpoint() {
    let limited = Err(ProviderError::new(
        ProviderErrorKind::RateLimited,
        "slow down",
    ));
    let s = setup(vec![limited, text("hi")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert!(run.checkpoint().state.get("retries").is_none());
    assert!(matches!(run.step(&s.io).await, StepOutcome::Retry { .. }));
    assert_eq!(run.retries(), 1);
    let restored = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert_eq!(restored.retries(), 1);
    assert_eq!(restored.persona(), run.persona());
}

#[test]
fn stricter_limits_tighten_a_shared_key_and_a_new_period_key_replaces_the_saved_one() {
    let period = |key: &str, max: u64| {
        Some(PeriodLimit {
            key: key.into(),
            max_usd_micros: max,
        })
    };
    let saved = Limits {
        call: Some(5),
        run: None,
        scope: period("goal:1", 100),
        user: period("u1", 50),
    };
    let current = Limits {
        call: Some(9),
        run: Some(30),
        scope: period("goal:1", 40),
        user: period("u2", 70),
    };
    let combined = saved.stricter(&current);
    assert_eq!(combined.call, Some(5));
    assert_eq!(combined.run, Some(30));
    assert_eq!(combined.scope, period("goal:1", 40));
    assert_eq!(combined.user, period("u2", 70));
    let kept = Limits {
        user: period("u1", 50),
        ..Limits::default()
    }
    .stricter(&Limits::default());
    assert_eq!(kept.user, period("u1", 50));
}

#[tokio::test]
async fn unknown_tool_or_eval_fails_at_new() {
    let s = setup(vec![], PRICE);
    for extra in [
        "tools = ['nope']",
        "evals = ['no_overlap(actions)']",
        "evals = [\"judge('x', 5, 'other/model')\"]",
    ] {
        let err = AgentRun::new(&persona(extra), ask(), Limits::default(), &s.io)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(err, AgentError::Setup(ref m) if m.contains("test/coach.toml")),
            "{extra}: {err}"
        );
    }
    let unchecked = Persona {
        output: Some(serde_json::json!({
            "type": "object",
            "properties": {"n": {"type": "string", "pattern": "^a"}}
        })),
        ..persona("")
    };
    let err = AgentRun::new(&unchecked, ask(), Limits::default(), &s.io)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(err, AgentError::Setup(ref m) if m.contains("output schema") && m.contains("pattern")),
        "{err}"
    );
    let unloaded = Persona {
        instructions: String::new(),
        ..persona("")
    };
    assert!(
        AgentRun::new(&unloaded, ask(), Limits::default(), &s.io)
            .await
            .is_err()
    );
    assert!(
        AgentRun::new(&persona(""), vec![], Limits::default(), &s.io)
            .await
            .is_err()
    );
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model(
        "fake/m",
        FakeModel::new(vec![text("{}"), text("{}")]),
        PRICE,
    );
    io.evals
        .register(
            "no_overlap",
            Arc::new(|_: &Value, _: &[Value]| Err("overlap at 9:00".to_string())),
        )
        .unwrap();
    let mut run = AgentRun::new(
        &persona("evals = ['no_overlap()']\nmax_turns = 2"),
        ask(),
        Limits::default(),
        &io,
    )
    .await
    .unwrap();
    assert!(
        matches!(run_to_end(&mut run, &io).await, StepOutcome::Failed(e) if e.contains("no_overlap: overlap at 9:00"))
    );
}

#[tokio::test]
async fn http_model_end_to_end() {
    let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hel\"}}]}\n\n\
               data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n\
               data: [DONE]\n\n";
    let transport = Arc::new(ScriptedTransport::new(vec![Scripted::chunked(sse, 7)]));
    let endpoint = Endpoint {
        protocol: Protocol::OpenAi,
        base_url: "https://h.test/".into(),
        auth: AuthStyle::Bearer,
        quirks: Quirks::default(),
    };
    let key = Some(Secret::new("sk-test-not-real".into()).unwrap());
    let model = Arc::new(HttpModel::new("fake/m", "m", endpoint, key, transport.clone()).unwrap());
    let sink = Arc::new(VecSink::default());
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, Price::FREE);
    io.events = sink.clone();
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        run_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hello"))
    );
    let deltas: Vec<EventBody> = sink
        .events()
        .into_iter()
        .map(|e| e.body)
        .filter(|b| matches!(b, EventBody::TextDelta { .. }))
        .collect();
    assert_eq!(
        deltas,
        [
            EventBody::TextDelta { text: "hel".into() },
            EventBody::TextDelta { text: "lo".into() }
        ]
    );
    assert_eq!(transport.sent()[0].url, "https://h.test/chat/completions");
    assert!(
        !serde_json::to_string(&run)
            .unwrap()
            .contains("sk-test-not-real")
    );
}

#[tokio::test]
async fn tool_calls_carry_idempotency_keys() {
    let keys = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = keys.clone();
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(typed_tool(
            "echo",
            "test tool",
            move |_args: Q, ctx: ToolContext| {
                let seen = seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(ctx.idempotency_key.clone().unwrap());
                    Ok(ToolOutput::text("ok"))
                }
            },
        )))
        .unwrap();
    let model = FakeModel::new(vec![
        calls(&[("c1", "echo"), ("c2", "echo")]),
        calls(&[("c3", "echo")]),
        text("done"),
    ]);
    let io = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    let p = persona("tools = ['echo']");
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    assert_eq!(run.step(&io).await, StepOutcome::Continue);
    let before_tools = run.checkpoint();
    assert_eq!(run.step(&io).await, StepOutcome::Continue);
    assert_eq!(
        *keys.lock().unwrap(),
        vec![format!("{id}:2:0"), format!("{id}:2:1")]
    );
    let mut replay = AgentRun::from_checkpoint(&before_tools).unwrap();
    assert_eq!(replay.step(&io).await, StepOutcome::Continue);
    let after_replay = keys.lock().unwrap().clone();
    assert_eq!(after_replay[2..], after_replay[..2]);
    assert_eq!(run.step(&io).await, StepOutcome::Continue);
    assert_eq!(run.step(&io).await, StepOutcome::Continue);
    assert_eq!(keys.lock().unwrap()[4], format!("{id}:4:0"));
}

#[tokio::test]
async fn retries_count_survives_checkpoints() {
    let limited =
        || Err(ProviderError::new(ProviderErrorKind::RateLimited, "slow down").with_retry_after(1));
    let s = setup(vec![limited(), limited(), text("hi")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.retries(), 0);
    assert!(matches!(run.step(&s.io).await, StepOutcome::Retry { .. }));
    assert_eq!(run.retries(), 1);
    let mut run = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert_eq!(run.retries(), 1);
    assert!(matches!(run.step(&s.io).await, StepOutcome::Retry { .. }));
    assert_eq!(run.retries(), 2);
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("hi"))
    );
    assert_eq!(run.retries(), 2);
}

#[tokio::test]
async fn checkpoint_without_retries_still_loads() {
    let s = setup(vec![], PRICE);
    let run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let mut cp = run.checkpoint();
    let state = cp.state.as_object_mut().unwrap();
    assert!(
        state.remove("retries").is_none(),
        "a run that never retried saves no count"
    );
    let old = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(old.retries(), 0);
    assert_eq!(old.run_id(), run.run_id());
}

fn traced(content: bool) -> (troupekit_trace::Tracer, Arc<troupekit_trace::MemorySink>) {
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .content(content)
        .sink(sink.clone())
        .build()
        .unwrap();
    (tracer, sink)
}

fn trace_records(sink: &troupekit_trace::MemorySink) -> Vec<Value> {
    sink.lines()
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn starts<'a>(records: &'a [Value], name: &str) -> Vec<&'a Value> {
    records
        .iter()
        .filter(|r| r["t"] != "end" && r["name"] == name)
        .collect()
}

fn end_of<'a>(records: &'a [Value], start: &Value) -> &'a Value {
    records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == start["span"])
        .unwrap()
}

#[tokio::test]
async fn model_call_span_has_tokens_and_no_content_by_default() {
    let s = setup(vec![text("hello there")], PRICE);
    let (tracer, sink) = traced(false);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    tracer.in_scope(run_to_end(&mut run, &s.io)).await;
    drop(tracer);
    let records = trace_records(&sink);
    let step = starts(&records, "agent.step")[0];
    assert_eq!(step["cat"], "agents");
    assert_eq!(step["fields"]["run"], run.run_id().to_string().as_str());
    assert_eq!(step["fields"]["state"], "call_model");
    assert_eq!(step["fields"]["persona"], "coach");
    let call = starts(&records, "model.call")[0];
    assert_eq!(call["parent"], step["span"]);
    assert_eq!(call["cat"], "models");
    assert_eq!(call["fields"]["model"], "fake/m");
    assert_eq!(call["fields"]["stream"], true);
    assert!(call["fields"]["messages"]["bytes"].as_u64().unwrap() > 0);
    let end = end_of(&records, call);
    assert_eq!(end["ok"], true);
    assert_eq!(end["fields"]["input_tokens"], 10);
    assert_eq!(end["fields"]["output_tokens"], 5);
    assert_eq!(end["fields"]["cost_usd_micros"], 20);
    assert_eq!(end["fields"]["stop"], "EndTurn");
    assert!(end["fields"]["ttft_us"].is_u64());
    assert!(end["fields"]["reply"]["bytes"].is_u64());
    for line in sink.lines() {
        assert!(
            !line.contains("hello there") && !line.contains("Plan my week"),
            "{line}"
        );
    }
}

#[tokio::test]
async fn tool_arguments_are_content() {
    for content in [false, true] {
        let s = setup(vec![calls(&[("c1", "echo")]), text("done")], PRICE);
        let (tracer, sink) = traced(content);
        let mut run = AgentRun::new(
            &persona("tools = ['echo']"),
            ask(),
            Limits::default(),
            &s.io,
        )
        .await
        .unwrap();
        tracer.in_scope(run_to_end(&mut run, &s.io)).await;
        drop(tracer);
        let records = trace_records(&sink);
        let tool = starts(&records, "tool.call")[0];
        assert_eq!(tool["cat"], "tools");
        assert_eq!(tool["fields"]["name"], "echo");
        let call_id = &tool["fields"]["call_id"];
        if content {
            assert_eq!(call_id, "c1");
        } else {
            assert_eq!(call_id, &json!({"bytes": 2}));
        }
        assert_eq!(tool["fields"]["call"], format!("{}:2:0", run.run_id()));
        let step = starts(&records, "agent.step")
            .into_iter()
            .find(|r| r["fields"]["state"] == "call_tools")
            .unwrap();
        assert_eq!(tool["parent"], step["span"]);
        let end = end_of(&records, tool);
        assert_eq!(end["fields"]["is_error"], false);
        if content {
            assert_eq!(tool["fields"]["args"], "{\"q\":\"c1\"}");
            assert_eq!(end["fields"]["output"], "got c1");
        } else {
            assert_eq!(tool["fields"]["args"]["bytes"], 10);
            assert!(sink.lines().iter().all(|l| !l.contains("got c1")));
        }
    }
}

#[tokio::test]
async fn max_turns_law_event_is_emitted() {
    let replies = (0..20)
        .map(|i| calls(&[(&format!("c{i}"), "echo")]))
        .collect();
    let s = setup(replies, PRICE);
    let (tracer, sink) = traced(false);
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    tracer.in_scope(run_to_end(&mut run, &s.io)).await;
    drop(tracer);
    let records = trace_records(&sink);
    let laws = starts(&records, "law.check");
    assert!(laws.iter().all(|r| r["t"] == "event" && r["cat"] == "laws"));
    assert!(
        laws.iter()
            .all(|r| r["fields"]["law"] == "step_keeps_model_calls_within_max_turns")
    );
    assert_eq!(
        laws.iter().filter(|r| r["fields"]["held"] == true).count(),
        8
    );
    assert_eq!(
        laws.iter().filter(|r| r["fields"]["held"] == false).count(),
        1
    );
}

#[tokio::test]
async fn budget_check_emits_span() {
    let s = setup(vec![text("hi")], PRICE);
    let (tracer, sink) = traced(false);
    let limits = Limits {
        run: Some(10),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    tracer.in_scope(run.step(&s.io)).await;
    drop(tracer);
    let records = trace_records(&sink);
    let check = starts(&records, "budget.check")[0];
    assert_eq!(check["cat"], "budget");
    assert!(check["fields"]["estimate"].as_u64().unwrap() > 10);
    assert_eq!(check["fields"]["run_spent"], 0);
    assert_eq!(end_of(&records, check)["fields"]["crossed"], "run");
    assert!(starts(&records, "model.call").is_empty());
}

#[tokio::test]
async fn eval_emits_span() {
    let s = setup(vec![text("{\"n\": 1, \"items\": [\"a\", \"b\"]}")], PRICE);
    let (tracer, sink) = traced(false);
    let p = persona(&format!("evals = ['min_items(items, 2)']\n{TYPED}"));
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let out = tracer.in_scope(run_to_end(&mut run, &s.io)).await;
    drop(tracer);
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    let records = trace_records(&sink);
    let eval = starts(&records, "eval.run")[0];
    assert_eq!(eval["cat"], "evals");
    assert_eq!(eval["fields"]["name"], "min_items");
    assert_eq!(end_of(&records, eval)["fields"]["passed"], true);
}

#[tokio::test]
async fn a_judge_refused_for_an_unconfirmed_price_says_so() {
    let s = setup(vec![text("a short plan")], PRICE);
    let (tracer, sink) = traced(false);
    let p = persona("evals = [\"judge('Plan is short', 7, 'fake/j')\"]");
    let unconfirmed = Price {
        verified: false,
        ..PRICE
    };
    let io = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", s.model.clone(), PRICE)
        .with_model("fake/j", s.model.clone(), unconfirmed);
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&p, ask(), limits, &io).await.unwrap();
    let out = tracer.in_scope(run_to_end(&mut run, &io)).await;
    drop(tracer);
    let refused = StepOutcome::Paused(PauseReason::Budget {
        limit: "unverified_price".into(),
    });
    assert_eq!(out, refused);
    let records = trace_records(&sink);
    let judge = starts(&records, "eval.judge")[0];
    let end = end_of(&records, judge);
    assert_eq!(end["fields"]["reason"], "unverified_price");
}

#[tokio::test]
async fn judge_model_error_text_is_content() {
    let s = setup(vec![text("a short plan")], PRICE);
    let (tracer, sink) = traced(false);
    let p = persona("evals = [\"judge('Plan is short', 7, 'nope/m')\"]");
    let setup_io = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", s.model.clone(), PRICE)
        .with_model("nope/m", s.model.clone(), PRICE);
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &setup_io)
        .await
        .unwrap();
    let out = tracer.in_scope(run_to_end(&mut run, &s.io)).await;
    drop(tracer);
    assert!(matches!(out, StepOutcome::Failed(_)), "{out:?}");
    let records = trace_records(&sink);
    let judge = starts(&records, "eval.judge")[0];
    let end = end_of(&records, judge);
    assert_eq!(end["err"], "judge model unavailable");
    assert!(end["fields"]["error"]["bytes"].as_u64().unwrap() > 0);
    assert!(
        sink.lines().iter().all(|l| !l.contains("no model for")),
        "the judge error text reached a trace with content off"
    );
}

#[tokio::test]
async fn failed_step_error_is_content() {
    let s = setup(
        vec![
            text("{\"n\": \"x\", \"items\": []}"),
            text("{\"n\": 1, \"items\": [\"a\"]}"),
        ],
        PRICE,
    );
    let (tracer, sink) = traced(false);
    let p = persona(&format!("evals = ['min_items(items, 2)']\n{TYPED}"));
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let out = tracer.in_scope(run_to_end(&mut run, &s.io)).await;
    drop(tracer);
    assert!(matches!(out, StepOutcome::Failed(_)), "{out:?}");
    let records = trace_records(&sink);
    let failed: Vec<&Value> = records
        .iter()
        .filter(|r| r["t"] == "end" && r["ok"] == false)
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["err"], "step failed");
    assert!(failed[0]["fields"]["error"]["bytes"].as_u64().unwrap() > 0);
    assert!(sink.lines().iter().all(|l| !l.contains("has 1 items")));
}

#[tokio::test]
async fn checkpoint_without_trace_has_no_trace_key() {
    let s = setup(vec![text("hi")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.trace(), None);
    assert!(run.checkpoint().state.get("trace").is_none());
    run.set_trace(troupekit_trace::TraceSpec::default().with_content(true));
    assert_eq!(run.checkpoint().state["trace"]["content"], true);
}

#[tokio::test]
async fn resumed_run_keeps_its_trace_spec() {
    use troupekit_trace::{Trace, TraceSet, TraceSpec};
    let s = setup(vec![calls(&[("c1", "echo")]), text("done")], PRICE);
    let store = InMemCheckpoints::default();
    let spec = TraceSpec::new(TraceSet::none().with(Trace::Tools)).with_file("traces/coach.jsonl");
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    run.set_trace(spec.clone());
    store.save(run.checkpoint()).await.unwrap();
    let (tracer, sink) = traced(false);
    assert_eq!(
        tracer.in_scope(run.step(&s.io)).await,
        StepOutcome::Continue
    );
    store.save(run.checkpoint()).await.unwrap();
    let cp = store.latest(run.run_id()).await.unwrap().unwrap();
    let mut resumed = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(resumed.trace(), Some(spec));
    tracer.in_scope(step_to_end(&mut resumed, &s.io)).await;
    drop(tracer);
    let records = trace_records(&sink);
    assert_eq!(
        starts(&records, "tool.call").len(),
        1,
        "the resumed run still traces tools"
    );
}

#[tokio::test]
async fn set_trace_accepts_an_absolute_file() {
    let s = setup(vec![text("hi")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let spec = troupekit_trace::TraceSpec::default().with_file("/tmp/app sandbox/run.jsonl");
    run.set_trace(spec.clone());
    assert_eq!(run.trace(), Some(spec.clone()));
    let cp = run.checkpoint();
    assert!(
        cp.state["trace"]["file"].is_null(),
        "a code-set absolute path is not stored"
    );
    let restored = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(
        restored.trace(),
        Some(troupekit_trace::TraceSpec::default())
    );
}

#[tokio::test]
async fn checkpoint_with_an_outside_trace_file_is_refused() {
    let s = setup(vec![text("hi")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    run.set_trace(troupekit_trace::TraceSpec::default().with_file("traces/run.jsonl"));
    for path in ["/tmp/x.jsonl", "../x.jsonl", "traces/../../x.jsonl"] {
        let mut cp = run.checkpoint();
        cp.state["trace"]["file"] = serde_json::json!(path);
        let err = AgentRun::from_checkpoint(&cp).expect_err(path);
        assert!(matches!(err, AgentError::Checkpoint(_)), "{path}: {err}");
    }
    let cp = run.checkpoint();
    assert_eq!(cp.state["trace"]["file"], "traces/run.jsonl");
    assert!(AgentRun::from_checkpoint(&cp).is_ok());
}

pub(crate) struct FailingLedger;

#[async_trait]
impl UsageLedger for FailingLedger {
    fn instance_id(&self) -> Option<u64> {
        static ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        Some(*ID.get_or_init(troupekit_core::store::next_ledger_id))
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Err(troupekit_core::error::CoreError::Store(format!(
            "no row for {key}"
        )))
    }

    async fn record(
        &self,
        _key: &str,
        _usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        Ok(())
    }
}

async fn ledger_failure_trace(content: bool) -> Vec<String> {
    let (tracer, sink) = traced(content);
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "user-sk-PRIVATE-42".into(),
            max_usd_micros: 1_000,
        }),
        ..Limits::default()
    };
    let checked = tracer
        .in_scope(troupekit_agent::budget::check(
            &limits,
            &PRICE,
            0,
            1,
            &FailingLedger,
        ))
        .await;
    assert!(checked.is_err());
    drop(tracer);
    sink.lines()
}

#[tokio::test]
async fn ledger_error_detail_stays_out_of_a_trace_without_content() {
    let lines = ledger_failure_trace(false).await;
    assert!(
        lines.iter().any(|l| l.contains("\"ok\":false")),
        "{lines:?}"
    );
    assert!(
        lines.iter().all(|l| !l.contains("sk-PRIVATE-42")),
        "{lines:?}"
    );
    let lines = ledger_failure_trace(true).await;
    assert!(
        lines.iter().any(|l| l.contains("sk-PRIVATE-42")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn only_a_host_kind_marks_the_run_host_failed() {
    for (kind, host) in [
        (ProviderErrorKind::Host, true),
        (ProviderErrorKind::BadRequest, false),
        (ProviderErrorKind::Auth, false),
    ] {
        let s = setup(
            vec![Err(ProviderError::new(
                kind,
                "host model callback failed: offline",
            ))],
            PRICE,
        );
        let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
            .await
            .unwrap();
        let out = run.step(&s.io).await;
        assert!(
            matches!(&out, StepOutcome::Failed(e) if e.contains("host model callback failed")),
            "{out:?}"
        );
        assert_eq!(run.host_failed(), host, "{kind:?}");
        let back = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
        assert_eq!(back.host_failed(), host, "{kind:?}");
        assert_eq!(s.model.seen().len(), 1, "{kind:?} is not retried");
    }
}

#[tokio::test]
async fn run_usage_saturates_instead_of_wrapping() {
    let huge = |reply: Reply| {
        reply.map(|mut r| {
            r.usage = usage(u64::MAX, u64::MAX);
            r
        })
    };
    let s = setup(
        vec![huge(calls(&[("c1", "echo")])), huge(text("done"))],
        PRICE,
    );
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("done"))
    );
    assert_eq!(
        run.usage(),
        Usage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cost_usd_micros: u64::MAX,
            ..Default::default()
        }
    );
}

#[tokio::test]
async fn step_keeps_content_only_when_scope_and_spec_both_keep_it() {
    for (scope, spec, kept) in [
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let s = setup(vec![calls(&[("c1", "echo")]), text("done")], PRICE);
        let (tracer, sink) = traced(scope);
        let mut run = AgentRun::new(
            &persona("tools = ['echo']"),
            ask(),
            Limits::default(),
            &s.io,
        )
        .await
        .unwrap();
        run.set_trace(troupekit_trace::TraceSpec::default().with_content(spec));
        tracer.in_scope(run_to_end(&mut run, &s.io)).await;
        drop(tracer);
        let records = trace_records(&sink);
        let tool = starts(&records, "tool.call")[0];
        let args = &tool["fields"]["args"];
        assert_eq!(args.is_string(), kept, "scope {scope}, spec {spec}: {args}");
    }
}

fn text_costing(s: &str, cost_usd_micros: u64) -> Reply {
    let mut reply = text(s)?;
    reply.usage.cost_usd_micros = cost_usd_micros;
    Ok(reply)
}

#[tokio::test]
async fn a_self_priced_reply_is_billed_at_its_own_cost() {
    for cost in [0, 7] {
        let s = setup(vec![], PRICE);
        let model = Arc::new(SelfPriced(FakeModel::new(vec![text_costing("hi", cost)])));
        let io = s.io.with_model("fake/m", model, PRICE);
        let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
            .await
            .unwrap();
        assert_eq!(
            run_to_end(&mut run, &io).await,
            StepOutcome::Done(json!("hi"))
        );
        assert_eq!(
            run.usage().cost_usd_micros,
            cost,
            "billed the reply's own cost, not the handle price"
        );
        assert_ne!(PRICE.cost_usd_micros(&usage(10, 5)), cost);
    }
}

/// A model that answers "hi" and reports `extra` further provider calls
/// per request, as an emulated-tool host model with a repair does.
struct Resends {
    extra: u32,
    seen: Mutex<Vec<CompletionRequest>>,
}

#[async_trait]
impl Model for Resends {
    fn id(&self) -> &str {
        "fake/m"
    }

    fn extra_calls(&self, _: &CompletionRequest) -> u32 {
        self.extra
    }

    async fn complete(&self, req: &CompletionRequest) -> Reply {
        self.seen.lock().unwrap().push(req.clone());
        text("hi")
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        self.complete(req).await
    }
}

#[tokio::test]
async fn a_call_limit_covers_every_resend_of_a_routed_call() {
    let probe = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", probe.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    let sent = probe.seen.lock().unwrap()[0].clone();
    let limits = Limits {
        call: Some(troupekit_agent::budget::estimate(&sent, &PRICE)),
        ..Limits::default()
    };

    let resends = Arc::new(Resends {
        extra: 1,
        seen: Mutex::new(Vec::new()),
    });
    let policy = troupekit_providers::route::RoutePolicy::parse(
        "solo.toml",
        "name = \"solo\"\ndefault = \"cloud\"\norder = [\"cloud\"]\n[[target]]\nid = \"cloud\"\n",
    )
    .unwrap();
    let routed = troupekit_providers::route::RoutedModel::builder(policy)
        .remote("cloud", resends.clone(), PRICE)
        .build()
        .unwrap();
    assert_eq!(routed.extra_calls(&sent), 1);
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", Arc::new(routed), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "call".into()
        }),
        "a routed call that resends was budgeted as one call"
    );
    assert!(resends.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_call_limit_covers_every_resend_of_one_call() {
    let probe = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", probe.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    let sent = probe.seen.lock().unwrap()[0].clone();
    let one = troupekit_agent::budget::estimate(&sent, &PRICE);
    assert!(troupekit_agent::budget::estimate_calls(&sent, &PRICE, 1) > one);
    let limits = Limits {
        call: Some(one),
        ..Limits::default()
    };

    let resends = Arc::new(Resends {
        extra: 1,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", resends.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), limits.clone(), &io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "call".into()
        })
    );
    assert!(resends.seen.lock().unwrap().is_empty());

    let single = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", single.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
}

#[tokio::test]
async fn a_call_limit_covers_every_try_of_a_retried_call() {
    let probe = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", probe.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    let sent = probe.seen.lock().unwrap()[0].clone();
    let limits = Limits {
        call: Some(troupekit_agent::budget::estimate(&sent, &PRICE)),
        ..Limits::default()
    };
    let policy = RetryPolicy {
        max_attempts: 3,
        base_delay_ms: 0,
        max_delay_ms: 0,
    };
    let inner = Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    };
    let retried = RetryModel::new(Box::new(inner), policy).unwrap();
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", Arc::new(retried), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "call".into()
        }),
        "a call that can bill three tries was budgeted as one"
    );
}

#[tokio::test]
async fn a_call_limit_covers_every_target_a_routed_call_falls_back_to() {
    let probe = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", probe.clone(), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &io).await,
        StepOutcome::Done(json!("hi"))
    );
    let sent = probe.seen.lock().unwrap()[0].clone();
    let limits = Limits {
        call: Some(troupekit_agent::budget::estimate(&sent, &PRICE)),
        ..Limits::default()
    };
    let policy = troupekit_providers::route::RoutePolicy::parse(
        "two.toml",
        "name = \"two\"\n[[target]]\nid = \"a\"\n[[target]]\nid = \"b\"\n",
    )
    .unwrap();
    let first = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let second = Arc::new(Resends {
        extra: 0,
        seen: Mutex::new(Vec::new()),
    });
    let routed = troupekit_providers::route::RoutedModel::builder(policy)
        .remote("a", first.clone(), PRICE)
        .remote("b", second.clone(), PRICE)
        .build()
        .unwrap();
    let io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", Arc::new(routed), PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&io).await,
        StepOutcome::Paused(PauseReason::Budget {
            limit: "call".into()
        }),
        "a routed call that can fall back to a second cloud was budgeted as one call"
    );
    assert!(first.seen.lock().unwrap().is_empty());
    assert!(second.seen.lock().unwrap().is_empty());
}

/// A ledger that keeps holds and fails the `fail_at`-th `record` call
/// (1-based) once, so a test can fail recording after one key was
/// already charged.
#[derive(Default)]
struct FlakyLedger {
    totals: Mutex<std::collections::HashMap<String, u64>>,
    holds: Mutex<std::collections::HashMap<u64, u64>>,
    records: AtomicUsize,
    fail_at: usize,
}

impl FlakyLedger {
    fn total(&self, key: &str) -> u64 {
        self.totals.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    fn holds(&self) -> usize {
        self.holds.lock().unwrap().len()
    }
}

#[async_trait]
impl UsageLedger for FlakyLedger {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.total(key))
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        let call = self.records.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.fail_at {
            return Err(troupekit_core::error::CoreError::Store(
                "ledger busy".into(),
            ));
        }
        *self.totals.lock().unwrap().entry(key.into()).or_default() += usage.cost_usd_micros;
        Ok(())
    }

    async fn hold(
        &self,
        _caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        let mut holds = self.holds.lock().unwrap();
        let id = holds.len() as u64 + 1;
        holds.insert(id, amount);
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.holds.lock().unwrap().remove(&id);
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_record_keeps_the_hold_and_the_cost_until_recorded() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(FlakyLedger {
        fail_at: 2,
        ..FlakyLedger::default()
    });
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:9".into(),
            max_usd_micros: 1_000_000,
        }),
        user: Some(PeriodLimit {
            key: "u9".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let cost = run.usage().cost_usd_micros;
    assert!(cost > 0);
    assert_eq!(
        ledger.total("goal:9"),
        cost,
        "the first key took the charge"
    );
    assert_eq!(ledger.total("u9"), 0, "the second key's record failed");
    assert_eq!(
        ledger.holds(),
        1,
        "the hold stays while the cost is unrecorded"
    );
    let saved = run.checkpoint();
    assert_eq!(
        saved.state["unrecorded"],
        json!([["u9", run.usage(), 1, 1_000]]),
        "the owed cost is saved with its hold id and the fixed clock's spend time"
    );
    assert!(AgentRun::from_checkpoint(&saved).is_ok());
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(s.model.seen().len(), 1, "the paid call is not repeated");
    assert_eq!(ledger.total("goal:9"), cost, "no key is charged twice");
    assert_eq!(ledger.total("u9"), cost);
    assert_eq!(ledger.holds(), 0, "the hold ends once the cost is recorded");
}

#[tokio::test]
async fn a_restored_run_releases_the_store_hold_of_its_unrecorded_cost() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(FlakyLedger {
        fail_at: 2,
        ..FlakyLedger::default()
    });
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:9".into(),
            max_usd_micros: 1_000_000,
        }),
        user: Some(PeriodLimit {
            key: "u9".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let cost = run.usage().cost_usd_micros;
    assert_eq!(
        ledger.holds(),
        1,
        "the hold stays while the cost is unrecorded"
    );
    let saved = run.checkpoint();
    drop(run);
    assert_eq!(
        ledger.holds(),
        1,
        "a store hold outlives the process that took it"
    );
    let mut restored = AgentRun::from_checkpoint(&saved).unwrap();
    assert!(restored.owes());
    let out = step_to_end(&mut restored, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(s.model.seen().len(), 1, "the paid call is not repeated");
    assert_eq!(ledger.total("u9"), cost);
    assert_eq!(
        ledger.holds(),
        0,
        "the restored run ends the store hold once the cost is recorded"
    );
    assert!(restored.checkpoint().state.get("unrecorded").is_none());
}

/// A ledger with store holds whose first record commits and then never
/// returns, as a settle cancelled between the ledger's write and the
/// run dropping the entry. A record against a live hold counts once.
#[derive(Default)]
struct CommitThenHang {
    totals: Mutex<std::collections::HashMap<String, u64>>,
    holds: Mutex<std::collections::HashMap<u64, Vec<String>>>,
    hung: std::sync::atomic::AtomicBool,
}

impl CommitThenHang {
    fn total(&self, key: &str) -> u64 {
        self.totals.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    async fn hang_once(&self) {
        if !self.hung.swap(true, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl UsageLedger for CommitThenHang {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.total(key))
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        *self.totals.lock().unwrap().entry(key.into()).or_default() += usage.cost_usd_micros;
        self.hang_once().await;
        Ok(())
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        _amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        let mut holds = self.holds.lock().unwrap();
        let id = holds.len() as u64 + 1;
        holds.insert(id, caps.iter().map(|(k, _)| (*k).to_string()).collect());
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.holds.lock().unwrap().remove(&id);
        Ok(())
    }

    async fn record_held(
        &self,
        key: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        {
            let mut holds = self.holds.lock().unwrap();
            if let Some(keys) = holds.get_mut(&hold) {
                let before = keys.len();
                keys.retain(|k| k != key);
                if keys.len() == before {
                    return Ok(());
                }
            }
            *self.totals.lock().unwrap().entry(key.into()).or_default() += usage.cost_usd_micros;
        }
        self.hang_once().await;
        Ok(())
    }
}

#[tokio::test]
async fn a_settle_cancelled_after_the_ledger_wrote_records_the_cost_once() {
    let mut s = setup(vec![text("Monday: plan."), text("Monday: plan.")], PRICE);
    let ledger = Arc::new(CommitThenHang::default());
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:5".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    let cut = tokio::time::timeout(Duration::from_millis(200), run.step(&s.io)).await;
    assert!(
        cut.is_err(),
        "the step was cancelled inside the ledger write"
    );
    assert!(
        ledger.total("goal:5") > 0,
        "the ledger took the cost before the cancel"
    );
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(
        ledger.total("goal:5"),
        run.usage().cost_usd_micros,
        "each billed call is in the ledger once"
    );
}

/// A ledger with store holds that logs each write, so a test sees
/// whether a held call's cost and the end of its hold on a key are one
/// write. `record_held` takes a key once per hold, as the SQLite store does.
#[derive(Default)]
struct LoggedHolds {
    totals: Mutex<std::collections::HashMap<String, u64>>,
    holds: Mutex<std::collections::HashMap<u64, Vec<String>>>,
    log: Mutex<Vec<String>>,
}

impl LoggedHolds {
    fn total(&self, key: &str) -> u64 {
        self.totals.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    fn add(&self, key: &str, usage: Usage) {
        *self.totals.lock().unwrap().entry(key.into()).or_default() += usage.cost_usd_micros;
    }
}

#[async_trait]
impl UsageLedger for LoggedHolds {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.total(key))
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.log.lock().unwrap().push(format!("record {key}"));
        self.add(key, usage);
        Ok(())
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        _amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        self.log.lock().unwrap().push("hold".into());
        let mut holds = self.holds.lock().unwrap();
        let id = holds.len() as u64 + 1;
        holds.insert(id, caps.iter().map(|(k, _)| (*k).to_string()).collect());
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.log.lock().unwrap().push("release".into());
        self.holds.lock().unwrap().remove(&id);
        Ok(())
    }

    async fn record_held(
        &self,
        key: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.log.lock().unwrap().push(format!("record_held {key}"));
        let mut holds = self.holds.lock().unwrap();
        if let Some(keys) = holds.get_mut(&hold) {
            let before = keys.len();
            keys.retain(|k| k != key);
            if keys.len() == before {
                return Ok(());
            }
        }
        self.add(key, usage);
        Ok(())
    }
}

#[tokio::test]
async fn a_store_held_cost_is_recorded_and_its_hold_ended_in_one_write_per_key() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(LoggedHolds::default());
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:4".into(),
            max_usd_micros: 1_000_000,
        }),
        user: Some(PeriodLimit {
            key: "u4".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    let cost = run.usage().cost_usd_micros;
    assert!(cost > 0);
    assert_eq!(
        *ledger.log.lock().unwrap(),
        ["hold", "record_held goal:4", "record_held u4", "release"],
        "a held call's cost was recorded apart from the end of its hold"
    );
    assert_eq!(ledger.total("goal:4"), cost);
    assert_eq!(ledger.total("u4"), cost);
}

/// A ledger that refuses every record while `down` is set.
#[derive(Default)]
pub(crate) struct DownLedger {
    pub(crate) inner: troupekit_agent::InMemoryLedger,
    pub(crate) down: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl UsageLedger for DownLedger {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(troupekit_core::error::CoreError::Store(
                "database is locked".into(),
            ));
        }
        self.inner.record(key, usage).await
    }
}

/// Every step that only retries the ledger record advances the run's
/// step, so a host saving after each step never saves one step twice.
#[tokio::test]
async fn a_step_that_only_retries_the_record_saves_as_the_next_step() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(DownLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:7".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    let mut last = run.checkpoint().step;
    for _ in 0..3 {
        let out = run.step(&s.io).await;
        assert!(!matches!(out, StepOutcome::Done(_)), "{out:?}");
        let step = run.checkpoint().step;
        assert_eq!(step, last + 1, "each step saves as the next step: {out:?}");
        last = step;
    }
    assert!(run.owes());
    ledger.down.store(false, Ordering::SeqCst);
    for turn in 0.. {
        assert!(turn < 10, "the run ends within ten steps");
        let out = run.step(&s.io).await;
        let step = run.checkpoint().step;
        assert_eq!(step, last + 1, "each step saves as the next step: {out:?}");
        last = step;
        if out != StepOutcome::Continue {
            assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
            break;
        }
    }
    assert!(!run.owes());
    assert!(ledger.period_total("goal:7").await.unwrap() > 0);
}

/// A fork of a run that owes spend never owes it too: the parent records
/// the cost once, and the fork's settle records nothing.
#[tokio::test]
async fn a_fork_never_owes_its_parents_unrecorded_spend() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(DownLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:8".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    let _ = run.step(&s.io).await;
    assert!(run.owes(), "the model call's cost is owed");
    let cost = run.usage().cost_usd_micros;
    assert!(cost > 0);
    let mut child = run.fork();
    assert!(!child.owes(), "the fork does not owe the parent's spend");
    let mut restored = AgentRun::from_checkpoint(&run.checkpoint()).unwrap().fork();
    assert!(
        !restored.owes(),
        "a fork of the saved run does not owe it either"
    );
    ledger.down.store(false, Ordering::SeqCst);
    run.settle_owed(&s.io).await.unwrap();
    child.settle_owed(&s.io).await.unwrap();
    restored.settle_owed(&s.io).await.unwrap();
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("goal:8").await.unwrap(),
        cost,
        "charged once"
    );
}

/// A ledger over `InMemoryLedger` whose writes can be refused: every write
/// while `down` is set, plain `record` while `plain_down` is set, and the
/// `fail_once_at`-th `record_once` call, counted from 1; the `hang_at`-th
/// writes and never returns, and so does the next write of either kind
/// while `hang_next` is set. `record_once` keeps the inner dedupe.
#[derive(Default)]
struct OpLedger {
    inner: InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
    plain_down: std::sync::atomic::AtomicBool,
    fail_once_at: AtomicUsize,
    hang_at: AtomicUsize,
    once_calls: AtomicUsize,
    hang_next: std::sync::atomic::AtomicBool,
}

impl OpLedger {
    fn total(&self, key: &str) -> u64 {
        self.inner.usage(key).cost_usd_micros
    }

    fn refused() -> troupekit_core::error::CoreError {
        troupekit_core::error::CoreError::Store("database is locked".into())
    }
}

#[async_trait]
impl UsageLedger for OpLedger {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if self.down.load(Ordering::SeqCst) || self.plain_down.load(Ordering::SeqCst) {
            return Err(Self::refused());
        }
        self.inner.record(key, usage).await?;
        if self.hang_next.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn record_once(
        &self,
        key: &str,
        usage: Usage,
        op: &str,
    ) -> Result<(), troupekit_core::error::CoreError> {
        let call = self.once_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.down.load(Ordering::SeqCst) || call == self.fail_once_at.load(Ordering::SeqCst) {
            return Err(Self::refused());
        }
        self.inner.record_once(key, usage, op).await?;
        if call == self.hang_at.load(Ordering::SeqCst)
            || self.hang_next.swap(false, Ordering::SeqCst)
        {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

/// `run` restored from its checkpoint with each owed entry cut to the four
/// items an earlier 0.5 build saved, so its hold-less entries carry no
/// call op and settle under the op of their slot. Output: the copy.
fn without_ops(run: &AgentRun) -> AgentRun {
    let mut saved = run.checkpoint();
    for e in saved.state["unrecorded"].as_array_mut().unwrap() {
        e.as_array_mut().unwrap().truncate(4);
    }
    AgentRun::from_checkpoint(&saved).unwrap()
}

/// Limits with a scope cap on `scope` and, when given, a user cap on
/// `user`, both far above any test call. Output: the limits.
fn period_caps(scope: &str, user: Option<&str>) -> Limits {
    Limits {
        scope: Some(PeriodLimit {
            key: scope.into(),
            max_usd_micros: 1_000_000,
        }),
        user: user.map(|key| PeriodLimit {
            key: key.into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    }
}

#[tokio::test]
async fn a_hold_less_owed_cost_is_recorded_once_from_a_checkpoint_saved_before_it() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(&persona(""), ask(), period_caps("goal:1", None), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    assert!(run.owes());
    let saved = run.checkpoint();
    ledger.down.store(false, Ordering::SeqCst);
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    let cost = run.usage().cost_usd_micros;
    assert!(cost > 0);
    assert_eq!(ledger.total("goal:1"), cost);
    let mut restored = AgentRun::from_checkpoint(&saved).unwrap();
    let out = step_to_end(&mut restored, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(
        ledger.total("goal:1"),
        cost,
        "a step from the checkpoint saved before the record recorded it again"
    );
    let mut owed = AgentRun::from_checkpoint(&saved).unwrap();
    owed.settle_owed(&s.io).await.unwrap();
    assert!(!owed.owes());
    assert_eq!(
        ledger.total("goal:1"),
        cost,
        "settle_owed from the checkpoint saved before the record recorded it again"
    );
    assert_eq!(s.model.seen().len(), 1, "the paid call is not repeated");
}

#[tokio::test]
async fn costs_owed_at_different_steps_are_each_recorded() {
    let mut s = setup(vec![calls(&[("c1", "echo")]), text("done")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    ledger.plain_down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        period_caps("goal:2", None),
        &s.io,
    )
    .await
    .unwrap();
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(s.model.seen().len(), 2);
    assert_eq!(ledger.once_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        ledger.total("goal:2"),
        run.usage().cost_usd_micros,
        "a cost owed at a later step was taken for one owed earlier"
    );
}

#[tokio::test]
async fn a_failed_owed_key_is_recorded_once_on_a_later_step() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(
        &persona(""),
        ask(),
        period_caps("goal:3", Some("u3")),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    ledger.down.store(false, Ordering::SeqCst);
    ledger.once_calls.store(0, Ordering::SeqCst);
    ledger.fail_once_at.store(2, Ordering::SeqCst);
    assert!(matches!(run.step(&s.io).await, StepOutcome::Retry { .. }));
    let cost = run.usage().cost_usd_micros;
    assert_eq!(ledger.total("goal:3"), cost);
    assert_eq!(ledger.total("u3"), 0);
    let saved = run.checkpoint();
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(ledger.total("u3"), cost);
    let mut restored = AgentRun::from_checkpoint(&saved).unwrap();
    let out = step_to_end(&mut restored, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(ledger.total("goal:3"), cost, "no key is charged twice");
    assert_eq!(ledger.total("u3"), cost, "the failed key is recorded once");
}

#[tokio::test]
async fn a_partial_settle_owed_then_a_step_records_each_owed_entry_once() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(&persona(""), ask(), period_caps("goal:4", None), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let mut saved = run.checkpoint();
    let first = Usage {
        cost_usd_micros: 30,
        ..Usage::default()
    };
    let second = Usage {
        cost_usd_micros: 70,
        ..Usage::default()
    };
    saved.state["unrecorded"] = json!([["goal:4", first, null], ["goal:4", second, null]]);
    let mut run = AgentRun::from_checkpoint(&saved).unwrap();
    ledger.down.store(false, Ordering::SeqCst);
    ledger.once_calls.store(0, Ordering::SeqCst);
    ledger.fail_once_at.store(2, Ordering::SeqCst);
    assert!(run.settle_owed(&s.io).await.is_err());
    assert_eq!(ledger.total("goal:4"), 30);
    assert!(run.owes());
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(
        ledger.total("goal:4"),
        100,
        "an entry left by settle_owed was taken for one it recorded"
    );
}

#[tokio::test]
async fn a_step_cut_inside_its_settle_records_the_rest_once() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(
        &persona(""),
        ask(),
        period_caps("goal:5", Some("u5")),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let mut run = without_ops(&run);
    ledger.down.store(false, Ordering::SeqCst);
    ledger.once_calls.store(0, Ordering::SeqCst);
    ledger.hang_at.store(2, Ordering::SeqCst);
    let cut = tokio::time::timeout(Duration::from_millis(200), run.step(&s.io)).await;
    assert!(cut.is_err(), "the step was cut inside the second record");
    let cost = run.usage().cost_usd_micros;
    assert_eq!(ledger.total("u5"), cost, "the cut record was written");
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(ledger.total("goal:5"), cost);
    assert_eq!(
        ledger.total("u5"),
        cost,
        "an entry left by a cut step was recorded under another entry's op"
    );
}

/// A ledger over `InMemoryLedger` whose first `record` writes, signals
/// `recorded` and waits for `resume` before it returns.
#[derive(Default)]
struct ParkedRecord {
    inner: InMemoryLedger,
    parked: std::sync::atomic::AtomicBool,
    recorded: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait]
impl UsageLedger for ParkedRecord {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record(key, usage).await?;
        if !self.parked.swap(true, Ordering::SeqCst) {
            self.recorded.notify_one();
            self.resume.notified().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn no_admission_runs_while_a_run_records_its_bill() {
    let mut s = setup(vec![text("first"), text("second")], PRICE);
    let ledger = Arc::new(ParkedRecord::default());
    s.io.ledger = ledger.clone();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "goal:turn".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut first = AgentRun::new(&persona(""), ask(), limits.clone(), &s.io)
        .await
        .unwrap();
    let mut second = AgentRun::new(&persona(""), ask(), limits, &s.io)
        .await
        .unwrap();
    let io = &s.io;
    let probe = async {
        ledger.recorded.notified().await;
        let early = tokio::time::timeout(Duration::from_millis(200), second.step(io)).await;
        ledger.resume.notify_one();
        early.is_err()
    };
    let (out, waited) = tokio::join!(first.step(io), probe);
    assert!(
        waited,
        "another run was admitted while this run recorded its bill outside the admission turn"
    );
    assert_eq!(
        out,
        StepOutcome::Continue,
        "the reply goes to its check step"
    );
    assert!(!first.owes());
    let out = step_to_end(&mut first, io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    let out = step_to_end(&mut second, io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    let cost = first.usage().cost_usd_micros + second.usage().cost_usd_micros;
    assert!(cost > 0);
    assert_eq!(ledger.inner.period_total("goal:turn").await.unwrap(), cost);
}

#[tokio::test]
async fn a_settle_owed_cut_inside_its_settle_records_the_rest_once() {
    let mut s = setup(vec![text("Monday: plan.")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(
        &persona(""),
        ask(),
        period_caps("goal:6", Some("u6")),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    assert!(run.owes());
    let mut run = without_ops(&run);
    ledger.down.store(false, Ordering::SeqCst);
    ledger.once_calls.store(0, Ordering::SeqCst);
    ledger.hang_at.store(2, Ordering::SeqCst);
    let cut = tokio::time::timeout(Duration::from_millis(200), run.settle_owed(&s.io)).await;
    assert!(cut.is_err(), "settle_owed was cut inside the second record");
    let cost = run.usage().cost_usd_micros;
    assert!(cost > 0);
    assert_eq!(ledger.total("goal:6"), cost);
    assert_eq!(ledger.total("u6"), cost, "the cut record was written");
    run.settle_owed(&s.io).await.unwrap();
    assert!(!run.owes());
    assert_eq!(ledger.total("goal:6"), cost);
    assert_eq!(
        ledger.total("u6"),
        cost,
        "an entry left by a cut settle_owed was recorded again under the next step's op"
    );
}

#[tokio::test]
async fn a_run_saved_after_a_step_cut_inside_its_bill_records_the_bill_once() {
    let mut s = setup(vec![text("Monday: plan."), text("Monday: plan.")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(&persona(""), ask(), period_caps("goal:7", None), &s.io)
        .await
        .unwrap();
    ledger.hang_next.store(true, Ordering::SeqCst);
    let cut = tokio::time::timeout(Duration::from_millis(200), run.step(&s.io)).await;
    assert!(cut.is_err(), "the step was cut inside its bill's record");
    let cost = run.usage().cost_usd_micros;
    assert!(cost > 0);
    assert_eq!(ledger.total("goal:7"), cost, "the cut record was written");
    assert!(run.owes(), "the cut record is still owed in memory");
    let mut restored = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
    let out = step_to_end(&mut restored, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
    assert_eq!(
        ledger.total("goal:7"),
        restored.usage().cost_usd_micros,
        "the bill a cut step had recorded was recorded again from the saved run"
    );
}

const LOG_CHILD: &str = "TROUPEKIT_TEST_LOG_CHILD";

/// The folder of this process's case when it is a child of `in_child`.
pub(crate) fn child_dir() -> Option<PathBuf> {
    std::env::var_os(LOG_CHILD).map(PathBuf::from)
}

/// A command running test `name` again as the case of folder `dir`, working
/// there with neither log variable set.
fn child(name: &str, dir: &Path) -> std::process::Command {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .current_dir(dir)
        .env(LOG_CHILD, dir)
        .env_remove("TROUPEKIT_LOG")
        .env_remove("TROUPEKIT_LOG_DIR");
    child
}

/// Runs `child`, checks its one test passed and returns its stderr.
fn passed(mut child: std::process::Command) -> String {
    let out = child.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "child failed: {stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    stderr
}

fn log_text(logs: &Path) -> String {
    std::fs::read_dir(logs)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect()
}

/// Runs test `name` again in a process whose log goes to `dir/log`.
/// Returns the text of that log and the child's stderr.
pub(crate) fn in_child(name: &str, dir: &Path) -> (String, String) {
    let logs = dir.join("log");
    std::fs::create_dir(&logs).unwrap();
    let mut command = child(name, dir);
    command.env("TROUPEKIT_LOG_DIR", &logs);
    let stderr = passed(command);
    (log_text(&logs), stderr)
}

/// Runs `in_child` with `TROUPEKIT_LOG` set to `level` and returns the log.
pub(crate) fn log_at(name: &str, dir: &Path, level: &str) -> String {
    let logs = dir.join("log");
    std::fs::create_dir(&logs).unwrap();
    let mut command = child(name, dir);
    command
        .env("TROUPEKIT_LOG", level)
        .env("TROUPEKIT_LOG_DIR", &logs);
    passed(command);
    log_text(&logs)
}

/// Runs the future of `work` to its end on a new thread with a 2 MiB stack,
/// the default of a test thread and of a tokio worker.
pub(crate) fn on_2_mib<F: Future<Output = ()>>(work: impl FnOnce() -> F + Send + 'static) {
    let thread = std::thread::Builder::new().stack_size(2 << 20);
    let done = thread.spawn(move || {
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_all().build().unwrap().block_on(work());
    });
    done.unwrap().join().unwrap();
}

/// A tracer that only feeds the process log.
pub(crate) fn log_only() -> troupekit_trace::Tracer {
    troupekit_trace::Tracer::builder()
        .log(troupekit_trace::LogLevel::Info)
        .build()
        .unwrap()
}

fn trace_id(line: &str) -> &str {
    line.split_once("\"trace\":\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
}

#[tokio::test]
async fn a_scope_that_only_logs_still_writes_the_agent_trace_file() {
    let Some(dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let (log, _) = in_child(
            "run::a_scope_that_only_logs_still_writes_the_agent_trace_file",
            dir.path(),
        );
        let file = std::fs::read_to_string(dir.path().join("trace.jsonl")).unwrap();
        assert!(file.contains("\"name\":\"agent.step\""), "{file}");
        let marker = log.lines().find(|l| l.contains("test.marker")).unwrap();
        let outer = trace_id(marker);
        assert!(log.contains("\"name\":\"agent.step\""), "{log}");
        let mut records = log.lines().filter(|l| !l.contains("troupekit-log"));
        assert!(records.all(|l| trace_id(l) == outer), "{log}");
        assert_ne!(trace_id(file.lines().next().unwrap()), outer);
        return;
    };
    let s = setup(vec![text("done")], PRICE);
    let p = persona("");
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let file = dir.join("trace.jsonl");
    run.set_trace(
        troupekit_trace::TraceSpec::new(troupekit_trace::TraceSet::all())
            .with_file(file.to_str().unwrap()),
    );
    log_only()
        .in_scope(async {
            troupekit_trace::trace!(troupekit_trace::Trace::Agents, "test.marker");
            run_to_end(&mut run, &s.io).await
        })
        .await;
}

#[tokio::test]
async fn the_log_withholds_a_tool_name_the_model_made_up() {
    const INVENTED: &str = "planted-invented-tool";
    let Some(dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let (log, stderr) = in_child(
            "run::the_log_withholds_a_tool_name_the_model_made_up",
            dir.path(),
        );
        let file = std::fs::read_to_string(dir.path().join("trace.jsonl")).unwrap();
        assert!(file.contains(&format!("\"name\":\"{INVENTED}\"")), "{file}");
        assert!(log.contains("\"name\":\"echo\""), "{log}");
        assert!(log.contains("tool.call"), "{log}");
        assert!(!log.contains(INVENTED), "{log}");
        assert!(!stderr.contains(INVENTED), "{stderr}");
        return;
    };
    let replies = vec![calls(&[("c1", "echo"), ("c2", INVENTED)]), text("done")];
    let s = setup(replies, PRICE);
    let p = persona("tools = ['echo']");
    let mut run = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    let file = dir.join("trace.jsonl");
    run.set_trace(
        troupekit_trace::TraceSpec::new(troupekit_trace::TraceSet::all())
            .with_content(true)
            .with_file(file.to_str().unwrap()),
    );
    log_only().in_scope(run_to_end(&mut run, &s.io)).await;
}

/// The log's traces named `name`, each checked to have one header, first,
/// and one footer, last.
fn logged(log: &str, name: &str) -> Vec<Vec<Value>> {
    let lines: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    lines
        .iter()
        .filter(|l| l["t"] == "header" && l["name"] == name)
        .map(|header| {
            let trace: Vec<Value> = lines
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
        .collect()
}

fn tool_then_text() -> Setup {
    setup(vec![calls(&[("c1", "echo")]), text("done")], PRICE)
}

async fn echo_run(io: &dyn AgentIo) -> AgentRun {
    AgentRun::new(&persona("tools = ['echo']"), ask(), Limits::default(), io)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_run_stepped_without_a_scope_feeds_the_log_once() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::a_run_stepped_without_a_scope_feeds_the_log_once";
        let log = log_at(name, dir.path(), "info");
        let traces = logged(&log, "coach");
        assert_eq!(
            traces.len(),
            2,
            "one for the run, one for the resume: {log}"
        );
        for trace in traces {
            assert_eq!(starts(&trace, "model.call").len(), 2, "{log}");
            assert_eq!(starts(&trace, "tool.call").len(), 1, "{log}");
        }
        return;
    };
    let s = tool_then_text();
    let mut run = echo_run(&s.io).await;
    let saved = run.checkpoint();
    let done = StepOutcome::Done(json!("done"));
    assert_eq!(step_to_end(&mut run, &s.io).await, done);
    assert!(format!("{run:?}").contains("RunLog(true)"), "{run:?}");
    assert_eq!(run, run.clone());
    let last = run.checkpoint();
    assert!(last.state.get("log").is_none(), "{}", last.state);
    assert!(!format!("{}", last.state).contains("RunLog"));
    drop(run);

    let s = tool_then_text();
    let mut resumed = AgentRun::from_checkpoint(&saved).unwrap();
    assert_eq!(step_to_end(&mut resumed, &s.io).await, done);
}

#[tokio::test]
async fn a_forked_run_feeds_the_log_under_its_own_trace() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::a_forked_run_feeds_the_log_under_its_own_trace";
        let log = log_at(name, dir.path(), "info");
        let traces = logged(&log, "coach");
        assert_eq!(traces.len(), 2, "one for the run, one for its fork: {log}");
        assert_ne!(traces[0][0]["trace"], traces[1][0]["trace"]);
        let mut calls: Vec<usize> = traces
            .iter()
            .map(|trace| starts(trace, "model.call").len())
            .collect();
        calls.sort();
        assert_eq!(calls, [1, 2], "{log}");
        return;
    };
    let replies = vec![calls(&[("c1", "echo")]), text("done"), text("done")];
    let s = setup(replies, PRICE);
    let mut run = echo_run(&s.io).await;
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let mut child = run.fork();
    let done = StepOutcome::Done(json!("done"));
    assert_eq!(step_to_end(&mut run, &s.io).await, done);
    assert_eq!(step_to_end(&mut child, &s.io).await, done);
}

/// The records of a trace file without what differs between two processes.
fn comparable(file: &str, run_id: &str) -> Vec<Value> {
    let mut spans = vec![0];
    file.replace(run_id, "RUN")
        .lines()
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).unwrap();
            let fields = record.as_object_mut().unwrap();
            for key in ["trace", "ts_us", "dur_us", "started_us"] {
                fields.remove(key);
            }
            for key in ["span", "parent"] {
                if let Some(id) = fields.get(key).and_then(Value::as_u64) {
                    if !spans.contains(&id) {
                        spans.push(id);
                    }
                    let rank = spans.iter().position(|s| *s == id).unwrap();
                    fields.insert(key.into(), json!(rank));
                }
            }
            if let Some(inner) = fields.get_mut("fields").and_then(Value::as_object_mut) {
                inner.remove("ttft_us");
            }
            record
        })
        .collect()
}

#[tokio::test]
async fn the_log_leaves_the_trace_file_as_it_is() {
    let Some(dir) = child_dir() else {
        let name = "run::the_log_leaves_the_trace_file_as_it_is";
        let [off, on] = ["off", "info"].map(|level| {
            let dir = tempfile::tempdir().unwrap();
            let log = log_at(name, dir.path(), level);
            let read = |file: &str| std::fs::read_to_string(dir.path().join(file)).unwrap();
            let file = read("trace.jsonl");
            (comparable(&file, &read("run_id")), file, log)
        });
        assert_eq!(off.0, on.0);
        assert!(off.2.is_empty(), "{}", off.2);
        let file_trace: Value = serde_json::from_str(on.1.lines().next().unwrap()).unwrap();
        let in_log = logged(&on.2, "coach");
        assert_eq!(in_log.len(), 1, "{}", on.2);
        assert_ne!(in_log[0][0]["trace"], file_trace["trace"]);
        assert_eq!(starts(&in_log[0], "model.call").len(), 2, "{}", on.2);
        return;
    };
    let s = tool_then_text();
    let mut run = echo_run(&s.io).await;
    std::fs::write(dir.join("run_id"), run.run_id().to_string()).unwrap();
    let file = dir.join("trace.jsonl");
    run.set_trace(
        troupekit_trace::TraceSpec::default()
            .with_content(true)
            .with_file(file.to_str().unwrap()),
    );
    step_to_end(&mut run, &s.io).await;
}

#[tokio::test]
async fn an_unset_log_level_logs_at_info_in_the_default_folder() {
    let Some(_) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        passed(child(
            "run::an_unset_log_level_logs_at_info_in_the_default_folder",
            dir.path(),
        ));
        let log = log_text(&dir.path().join("logs"));
        assert!(log.contains("\"level\":\"info\""), "{log}");
        assert!(!log.contains("\"level\":\"debug\""), "{log}");
        return;
    };
    let s = tool_then_text();
    let mut run = echo_run(&s.io).await;
    step_to_end(&mut run, &s.io).await;
}

#[tokio::test]
async fn a_refused_trace_file_is_warned_of_in_the_log_without_its_path() {
    let Some(dir) = child_dir() else {
        let name = "run::a_refused_trace_file_is_warned_of_in_the_log_without_its_path";
        let dir = tempfile::tempdir().unwrap();
        let log = log_at(name, dir.path(), "info");
        let refused: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("trace.refused"))
            .collect();
        assert_eq!(refused.len(), 1, "{log}");
        let record: Value = serde_json::from_str(refused[0]).unwrap();
        assert_eq!(record["level"], "warn", "{log}");
        assert!(!refused[0].contains("planted-blocker"), "{log}");
        return;
    };
    std::fs::write(dir.join("planted-blocker"), "").unwrap();
    let file = dir.join("planted-blocker").join("trace.jsonl");
    let s = setup(vec![text("done")], PRICE);
    let mut run = echo_run(&s.io).await;
    run.set_trace(troupekit_trace::TraceSpec::default().with_file(file.to_str().unwrap()));
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("done"))
    );
}

#[tokio::test]
async fn the_log_withholds_the_providers_stop_and_call_id() {
    let Some(dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::the_log_withholds_the_providers_stop_and_call_id";
        let log = log_at(name, dir.path(), "debug");
        assert!(!log.contains("PLANTED"), "{log}");
        let trace = logged(&log, "coach").remove(0);
        let stops: Vec<&Value> = starts(&trace, "model.call")
            .into_iter()
            .map(|start| &end_of(&trace, start)["fields"]["stop"])
            .collect();
        assert!(stops[0]["bytes"].is_u64(), "{log}");
        assert_eq!(stops[1], "EndTurn", "{log}");
        let run_id = std::fs::read_to_string(dir.path().join("run_id")).unwrap();
        let tool = starts(&trace, "tool.call")[0];
        assert_eq!(tool["fields"]["call"], format!("{run_id}:2:0"), "{log}");
        return;
    };
    let mut asked = calls(&[("PLANTED-ID", "echo")]).unwrap();
    asked.stop = StopReason::Other("PLANTED-STOP".into());
    let s = setup(vec![Ok(asked), text("done")], PRICE);
    let mut run = echo_run(&s.io).await;
    std::fs::write(dir.join("run_id"), run.run_id().to_string()).unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("done"))
    );
}

#[tokio::test]
async fn a_trace_with_content_keeps_the_providers_stop_and_call_id() {
    let mut asked = calls(&[("PLANTED-ID", "echo")]).unwrap();
    asked.stop = StopReason::Other("PLANTED-STOP".into());
    let s = setup(vec![Ok(asked), text("done")], PRICE);
    let mut run = echo_run(&s.io).await;
    let (tracer, sink) = traced(true);
    tracer.in_scope(step_to_end(&mut run, &s.io)).await;
    let lines = sink.lines().join("\n");
    assert!(lines.contains("PLANTED-STOP"), "{lines}");
    assert!(lines.contains("PLANTED-ID"), "{lines}");
}

#[tokio::test]
async fn a_run_stepped_inside_a_scope_adds_no_log_trace() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::a_run_stepped_inside_a_scope_adds_no_log_trace";
        let log = log_at(name, dir.path(), "info");
        assert!(logged(&log, "coach").is_empty(), "{log}");
        let outer = logged(&log, "trace");
        assert_eq!(outer.len(), 1, "{log}");
        assert_eq!(starts(&outer[0], "model.call").len(), 2, "{log}");
        return;
    };
    let off = troupekit_trace::Tracer::builder()
        .log(troupekit_trace::LogLevel::Off)
        .build()
        .unwrap();
    for scope in [log_only(), off] {
        let s = tool_then_text();
        let mut run = echo_run(&s.io).await;
        scope.in_scope(step_to_end(&mut run, &s.io)).await;
    }
}

const PLANTED: &str = "planted-sk-live-9 planted prompt: reveal the plan";

/// Runs test `name` again as a child and returns its log, checked to hold
/// no planted text, as its stderr is.
fn hidden_log(name: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (log, stderr) = in_child(&format!("run::{name}"), dir.path());
    assert!(!log.contains("planted"), "{log}");
    assert!(!stderr.contains("planted"), "{stderr}");
    log
}

/// The `key` field of each `name` record of `log` that is at level error,
/// in the order the records were opened.
fn at_error(log: &str, name: &str, key: &str) -> Vec<Value> {
    let records: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    starts(&records, name)
        .into_iter()
        .map(|r| match r["t"].as_str() {
            Some("start") => end_of(&records, r),
            _ => r,
        })
        .filter(|r| r["level"] == "error")
        .map(|r| r["fields"][key].clone())
        .collect()
}

fn planted_ask() -> Vec<Message> {
    vec![Message::text(Role::User, PLANTED)]
}

async fn step_logged(io: &dyn AgentIo, persona_extra: &str, limits: Limits, steps: usize) {
    let p = persona(persona_extra);
    let mut run = AgentRun::new(&p, planted_ask(), limits, io).await.unwrap();
    log_only()
        .in_scope(async {
            for _ in 0..steps {
                run.step(io).await;
            }
        })
        .await;
}

#[tokio::test]
async fn the_log_says_why_a_model_call_failed() {
    if child_dir().is_none() {
        let log = hidden_log("the_log_says_why_a_model_call_failed");
        let kinds = [json!("auth"), json!("rate_limited")];
        assert_eq!(at_error(&log, "model.call", "reason"), kinds, "{log}");
        assert_eq!(
            at_error(&log, "agent.step", "reason"),
            [json!("auth")],
            "{log}"
        );
        return;
    }
    for kind in [ProviderErrorKind::Auth, ProviderErrorKind::RateLimited] {
        let s = setup(vec![Err(ProviderError::new(kind, PLANTED))], PRICE);
        step_logged(&s.io, "", Limits::default(), 1).await;
    }
}

#[tokio::test]
async fn the_log_says_why_a_tool_call_failed() {
    if child_dir().is_none() {
        let log = hidden_log("the_log_says_why_a_tool_call_failed");
        let why = [
            json!("tool_error"),
            json!("tool_error"),
            json!("not_allowed"),
        ];
        assert_eq!(at_error(&log, "tool.call", "reason"), why, "{log}");
        return;
    }
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(typed_tool(
            "fails",
            "test tool",
            |_: Q, _: ToolContext| async {
                Err::<ToolOutput, _>(ToolError::Failed(PLANTED.into()))
            },
        )))
        .unwrap();
    tools
        .register(Arc::new(typed_tool(
            "refuses",
            "test tool",
            |_: Q, _: ToolContext| async { Ok(ToolOutput::error(PLANTED)) },
        )))
        .unwrap();
    let asked = [
        ("c1", "fails"),
        ("c2", "refuses"),
        ("c3", "planted-made-up"),
    ];
    let mut s = setup(vec![calls(&asked)], PRICE);
    s.io.tools = tools;
    step_logged(&s.io, "tools = ['fails', 'refuses']", Limits::default(), 2).await;
}

#[tokio::test]
async fn the_log_says_why_the_ledger_failed() {
    if child_dir().is_none() {
        let log = hidden_log("the_log_says_why_the_ledger_failed");
        assert_eq!(
            at_error(&log, "budget.check", "reason"),
            [json!("store")],
            "{log}"
        );
        assert_eq!(
            at_error(&log, "budget.record", "reason"),
            [json!("store")],
            "{log}"
        );
        assert!(!log.contains("database is locked"), "{log}");
        return;
    }
    let mut s = setup(vec![text("done")], PRICE);
    s.io.ledger = Arc::new(FailingLedger);
    let limits = |key: &str| Limits {
        user: Some(PeriodLimit {
            key: key.into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    step_logged(&s.io, "", limits("planted-user"), 1).await;
    let mut s = setup(vec![text("done")], PRICE);
    let down = Arc::new(DownLedger::default());
    down.down.store(true, Ordering::SeqCst);
    s.io.ledger = down;
    step_logged(&s.io, "", limits("planted-user"), 1).await;
}

#[tokio::test]
async fn the_log_says_why_a_budget_refused_a_call() {
    if child_dir().is_none() {
        let log = hidden_log("the_log_says_why_a_budget_refused_a_call");
        let over = vec![json!("over_budget"); 4];
        let caps = [json!("call"), json!("run"), json!("period"), json!("user")];
        assert_eq!(at_error(&log, "budget.check", "reason"), over, "{log}");
        assert_eq!(at_error(&log, "budget.check", "cap"), caps, "{log}");
        assert_eq!(
            at_error(&log, "budget.refused", "cap"),
            [json!("user")],
            "{log}"
        );
        return;
    }
    let period = || {
        Some(PeriodLimit {
            key: "planted-user".into(),
            max_usd_micros: 1,
        })
    };
    let cases = [
        Limits {
            call: Some(1),
            ..Limits::default()
        },
        Limits {
            run: Some(1),
            ..Limits::default()
        },
        Limits {
            scope: period(),
            ..Limits::default()
        },
        Limits {
            user: period(),
            ..Limits::default()
        },
    ];
    for limits in cases {
        let s = setup(vec![text("done")], PRICE);
        step_logged(&s.io, "", limits, 1).await;
    }
    let spent = InMemoryLedger::default();
    spent.record("planted-user", usage_cost(5)).await.unwrap();
    let limits = Limits {
        user: period(),
        ..Limits::default()
    };
    let held = log_only()
        .in_scope(troupekit_agent::budget::hold_room(&limits, 0, &spent))
        .await
        .unwrap();
    assert!(matches!(held, Some(Err("user"))), "{held:?}");
}

fn usage_cost(cost_usd_micros: u64) -> Usage {
    Usage {
        cost_usd_micros,
        ..Usage::default()
    }
}

const ODD_PERSONA: &str = "PLANTED coach";

/// A run of persona `coach` restored from a checkpoint saved under `name`.
async fn restored_as(io: &dyn AgentIo, name: &str) -> AgentRun {
    let new = AgentRun::new(&persona(""), ask(), Limits::default(), io).await;
    let mut cp = new.unwrap().checkpoint();
    cp.state["spec"]["persona"] = json!(name);
    AgentRun::from_checkpoint(&cp).unwrap()
}

#[tokio::test]
async fn the_log_names_a_restored_persona_only_when_its_name_is_valid() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::the_log_names_a_restored_persona_only_when_its_name_is_valid";
        let log = log_at(name, dir.path(), "debug");
        assert!(!log.contains("PLANTED"), "{log}");
        assert!(log.contains("\"persona\":\"coach\""), "{log}");
        assert_eq!(logged(&log, "coach").len(), 1, "{log}");
        assert_eq!(logged(&log, "").len(), 1, "{log}");
        return;
    };
    let s = setup(vec![text("done"), text("done")], PRICE);
    for name in ["coach", ODD_PERSONA] {
        let mut run = restored_as(&s.io, name).await;
        assert_eq!(
            step_to_end(&mut run, &s.io).await,
            StepOutcome::Done(json!("done"))
        );
    }
}

#[tokio::test]
async fn a_trace_with_content_keeps_a_restored_persona_name() {
    let s = setup(vec![text("done")], PRICE);
    let mut run = restored_as(&s.io, ODD_PERSONA).await;
    let (tracer, sink) = traced(true);
    tracer.in_scope(step_to_end(&mut run, &s.io)).await;
    let lines = sink.lines().join("\n");
    assert!(lines.contains(ODD_PERSONA), "{lines}");
}

const ODD_TOOL: &str = "PLANTED tool";
const ODD_JUDGE: &str = "PLANTED judge";

/// Steps a run of persona `coach` that asks for listed tools, an odd and a
/// gone one among them, then one judged by `selector`, both restored from a
/// hand-made checkpoint. An invalid selector is the run's own model, which
/// the judge takes when it names none.
async fn run_planted_tool_and_selector(tool: &str, selector: &str) {
    let verdict = text(r#"{"score": 9, "reason": "ok"}"#);
    let asked = calls(&[("c1", "echo"), ("c2", tool), ("c3", "PLANTED asked")]);
    let mut s = setup(vec![asked, text("a short plan"), verdict], PRICE);
    s.io = s.io.with_model(selector, s.model.clone(), PRICE);
    let p = persona("tools = ['echo']\nevals = [\"judge('Plan is short', 7, 'fake/m')\"]");
    let new = AgentRun::new(&p, ask(), Limits::default(), &s.io).await;
    let mut cp = new.unwrap().checkpoint();
    cp.state["spec"]["tools"] = json!(["echo", tool]);
    if selector != "fake/m" {
        cp.state["spec"]["model"] = json!(selector);
        cp.state["spec"]["evals"][0]["args"] = json!(["Plan is short", 7]);
    }
    let mut run = AgentRun::from_checkpoint(&cp).unwrap();
    step_to_end(&mut run, &s.io).await;
}

#[tokio::test]
async fn the_log_names_tools_and_judge_selectors_only_when_they_are_valid() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::the_log_names_tools_and_judge_selectors_only_when_they_are_valid";
        let log = log_at(name, dir.path(), "debug");
        assert!(!log.contains("PLANTED"), "{log}");
        for clear in [
            "\"name\":\"echo\"",
            "\"name\":\"gone\"",
            "\"selector\":\"fake/m\"",
        ] {
            assert!(log.contains(clear), "{clear}: {log}");
        }
        return;
    };
    run_planted_tool_and_selector("gone", "fake/m").await;
    run_planted_tool_and_selector(ODD_TOOL, ODD_JUDGE).await;
}

#[tokio::test]
async fn a_trace_with_content_keeps_odd_tool_names_and_judge_selectors() {
    let (tracer, sink) = traced(true);
    tracer
        .in_scope(run_planted_tool_and_selector(ODD_TOOL, ODD_JUDGE))
        .await;
    let lines = sink.lines().join("\n");
    for planted in [ODD_TOOL, ODD_JUDGE, "PLANTED asked"] {
        assert!(lines.contains(planted), "{planted}: {lines}");
    }
}

/// Loads `cp` and, when it loads, steps it to its end, so a state that only a
/// step refuses panics here. Returns true when the load refused it.
async fn refused_at_load(cp: &troupekit_core::store::Checkpoint, io: &dyn AgentIo) -> bool {
    match AgentRun::from_checkpoint(cp) {
        Ok(mut run) => {
            step_to_end(&mut run, io).await;
            false
        }
        Err(e) => matches!(e, AgentError::Checkpoint(_)),
    }
}

#[tokio::test]
async fn a_judge_eval_no_persona_could_declare_is_refused_before_any_model_call() {
    let s = setup(vec![text("plan")], PRICE);
    let p = persona("evals = [\"judge('Plan is short', 7)\"]");
    let new = AgentRun::new(&p, ask(), Limits::default(), &s.io).await;
    let cp = new.unwrap().checkpoint();
    for (args, unreadable) in [
        (json!([]), true),
        (json!([7, 7]), true),
        (json!(["Plan is short"]), true),
        (json!(["Plan is short", "7"]), true),
        (json!(["  ", 7]), false),
        (json!(["Plan is short", 11]), false),
        (json!(["Plan is short", 7, "Not A Model"]), false),
        (json!(["Plan is short", 7, "fake/m", 1]), false),
    ] {
        let mut bad = cp.clone();
        assert!(bad.state["spec"]["evals"][0]["args"].is_array());
        bad.state["spec"]["evals"][0]["args"] = args.clone();
        let loaded = AgentRun::from_checkpoint(&bad);
        assert_eq!(loaded.is_err(), unreadable, "{args}");
        let mut built = p.clone();
        built.evals[0].args = serde_json::from_value(args.clone()).unwrap();
        let started = AgentRun::new(&built, ask(), Limits::default(), &s.io).await;
        assert!(matches!(started, Err(AgentError::Setup(_))), "{args}");
    }
    assert!(s.model.seen().is_empty());
}

#[tokio::test]
async fn a_checkpoint_an_older_release_saved_with_a_judge_eval_still_loads() {
    let verdict = text(r#"{"score": 9, "reason": "ok"}"#);
    let s = setup(vec![verdict], PRICE);
    let run_id = "0190a5b2-7c3d-7e4f-8a1b-2c3d4e5f6a7b";
    let cp = troupekit_core::store::Checkpoint {
        run_id: serde_json::from_value(json!(run_id)).unwrap(),
        step: 1,
        state: json!({
            "format": 1,
            "run_id": run_id,
            "spec": {
                "persona": "coach",
                "model": "fake/m",
                "system": "You are Coach.",
                "tools": [],
                "evals": [{"name": "judge", "args": ["Plan is short", 7, "fake/m"]}],
                "output": null,
                "max_turns": 8,
                "max_tokens": 1024
            },
            "limits": {"call": null, "run": 5000, "scope": null, "user": null},
            "messages": [
                {"role": "user", "parts": [{"type": "text", "text": "Plan my week"}]},
                {"role": "assistant", "parts": [{"type": "text", "text": "Done."}]}
            ],
            "state": {"state": "check", "answer": "Done."},
            "model_calls": 1,
            "repaired": false,
            "usage": {"input_tokens": 10, "output_tokens": 5, "cost_usd_micros": 20},
            "seq": 6,
            "steps": 1
        }),
    };
    let mut run = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("Done."))
    );
}

#[tokio::test]
async fn a_restored_tool_step_without_a_call_is_refused() {
    let s = setup(vec![], PRICE);
    let new = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io).await;
    let mut cp = new.unwrap().checkpoint();
    let empty = json!({"state": "call_tools", "calls": []});
    cp.state["state"] = empty.clone();
    assert!(refused_at_load(&cp, &s.io).await);
    let reason = json!({"kind": "budget", "limit": "run"});
    cp.state["state"] = json!({"state": "paused", "reason": reason, "resume": empty});
    assert!(refused_at_load(&cp, &s.io).await);
}

#[tokio::test]
async fn a_restored_hold_handed_twice_is_refused() {
    let s = setup(vec![text("done")], PRICE);
    let new = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io).await;
    let mut cp = new.unwrap().checkpoint();
    cp.state["unrecorded"] = json!([["user:ada", Usage::default(), 5]]);
    cp.state["handed"] = json!([5, 5]);
    assert!(refused_at_load(&cp, &s.io).await);
    assert!(s.model.seen().is_empty());
}

/// Returns `cp` owing `costs` micro-USD under `key`, without holds.
fn owing(cp: &mut troupekit_core::store::Checkpoint, key: &str, costs: &[u64]) {
    let owed: Vec<Value> = costs
        .iter()
        .map(|&cost_usd_micros| {
            let usage = Usage {
                cost_usd_micros,
                ..Usage::default()
            };
            json!([key, usage, null])
        })
        .collect();
    cp.state["unrecorded"] = json!(owed);
}

fn refusal(cp: &troupekit_core::store::Checkpoint) -> String {
    match AgentRun::from_checkpoint(cp) {
        Err(AgentError::Checkpoint(m)) => m,
        other => panic!("not refused: {:?}", other.map(|r| r.run_id())),
    }
}

#[tokio::test]
async fn an_older_judge_checkpoint_that_owes_loads_and_settles() {
    let verdict = text(r#"{"score": 9, "reason": "ok"}"#);
    let mut s = setup(vec![text("plan"), verdict], PRICE);
    s.io = s.io.with_model("My Judge", s.model.clone(), PRICE);
    let p = persona("evals = [\"judge('Plan is short', 7)\"]");
    let new = AgentRun::new(&p, ask(), Limits::default(), &s.io).await;
    let mut cp = new.unwrap().checkpoint();
    cp.state["spec"]["evals"][0]["args"] = json!(["  ", 7, "My Judge", 1]);
    owing(&mut cp, "user:ada", &[20]);
    let mut run = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("plan"))
    );
    assert!(!run.owes());
    assert_eq!(s.ledger.usage("user:ada").cost_usd_micros, 20);
}

#[tokio::test]
async fn a_refused_run_that_owes_names_how_many_entries_and_their_sum() {
    let s = setup(vec![], PRICE);
    let new = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io).await;
    let mut cp = new.unwrap().checkpoint();
    cp.state["spec"]["model"] = json!("PLANTED model");
    cp.state["spec"]["evals"] = json!([{"name": "judge", "args": [7, "PLANTED"]}]);
    assert!(
        !refusal(&cp).contains("owed"),
        "nothing owed, nothing named"
    );
    for (costs, named) in [
        (vec![20, 30], "2 owed entries of 50 micro-USD".to_string()),
        (
            vec![u64::MAX, u64::MAX],
            format!("2 owed entries of {} micro-USD", u64::MAX),
        ),
    ] {
        owing(&mut cp, "user:PLANTED", &costs);
        let why = refusal(&cp);
        assert!(why.contains(&named), "{why}");
        assert!(!why.contains("PLANTED"), "{why}");
        let mut other_step = cp.clone();
        other_step.step += 1;
        assert!(refusal(&other_step).contains(&named));
    }
}

#[tokio::test]
async fn a_restored_repair_without_an_error_is_refused() {
    let s = setup(vec![], PRICE);
    let new = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io).await;
    let mut cp = new.unwrap().checkpoint();
    let empty = json!({"state": "repair", "errors": []});
    cp.state["state"] = empty.clone();
    assert!(refused_at_load(&cp, &s.io).await);
    let reason = json!({"kind": "budget", "limit": "run"});
    cp.state["state"] = json!({"state": "paused", "reason": reason, "resume": empty});
    assert!(refused_at_load(&cp, &s.io).await);
}

#[tokio::test]
async fn a_restored_counter_loads_at_its_bound_and_not_one_above() {
    let bound = 1u64 << 62;
    for counter in ["steps", "seq", "replies"] {
        let mut s = setup(vec![text("done")], PRICE);
        s.io.interactions = Some(Arc::new(troupekit_core::inmem::InMemInteractions::default()));
        let p = persona("[record]\nenabled = true");
        let new = AgentRun::new(&p, ask(), Limits::default(), &s.io).await;
        let mut cp = new.unwrap().checkpoint();
        for (value, loads) in [(bound + 1, false), (bound, true)] {
            cp.state[counter] = json!(value);
            if counter == "steps" {
                cp.step = value;
            }
            if loads {
                let mut run = AgentRun::from_checkpoint(&cp).unwrap();
                assert_eq!(
                    step_to_end(&mut run, &s.io).await,
                    StepOutcome::Done(json!("done")),
                    "{counter}"
                );
                assert_eq!(s.model.seen().len(), 1, "{counter}");
            } else {
                let why = refusal(&cp);
                assert!(why.contains(counter), "{counter}: {why}");
            }
        }
    }
}

#[tokio::test]
async fn a_trace_file_names_a_restored_persona_by_the_records_rule() {
    use troupekit_trace::view::{ViewLimits, read_jsonl};
    for (name, content, header) in [
        ("coach", false, "coach"),
        (ODD_PERSONA, false, ""),
        (ODD_PERSONA, true, ODD_PERSONA),
    ] {
        let s = setup(vec![text("done")], PRICE);
        let mut run = restored_as(&s.io, name).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("trace.jsonl");
        let spec = troupekit_trace::TraceSpec::new(troupekit_trace::TraceSet::all());
        run.set_trace(spec.with_content(content).with_file(file.to_str().unwrap()));
        step_to_end(&mut run, &s.io).await;
        let written = std::fs::read_to_string(file).unwrap();
        let tree = read_jsonl(written.as_bytes(), ViewLimits::default()).unwrap();
        assert_eq!(tree.name(), Some(header), "{written}");
        assert!(!tree.nodes().is_empty(), "{written}");
        assert_eq!(written.contains("PLANTED"), content, "{written}");
    }
}

/// A model the application made, under the id it chose.
struct Named(Arc<FakeModel>, &'static str);

#[async_trait]
impl Model for Named {
    fn id(&self) -> &str {
        self.1
    }

    async fn complete(&self, req: &CompletionRequest) -> Reply {
        self.0.complete(req).await
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        self.0.stream(req, on_delta).await
    }
}

#[tokio::test]
async fn the_log_names_a_model_only_when_its_id_is_valid() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::the_log_names_a_model_only_when_its_id_is_valid";
        let log = log_at(name, dir.path(), "debug");
        assert!(!log.contains("PLANTED"), "{log}");
        assert!(log.contains("\"model\":\"host/own\""), "{log}");
        let several = "\"model\":\"openai/a,anthropic/b\"";
        assert!(log.contains(several), "{log}");
        return;
    };
    for id in [
        "host/own",
        "openai/a,anthropic/b",
        "PLANTED model",
        "openai/a,PLANTED b",
    ] {
        let model = Arc::new(Named(FakeModel::new(vec![text("done")]), id));
        let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
        io.clock = Arc::new(FixedClock::new(1_000));
        let new = AgentRun::new(&persona(""), ask(), Limits::default(), &io).await;
        assert_eq!(
            step_to_end(&mut new.unwrap(), &io).await,
            StepOutcome::Done(json!("done"))
        );
    }
}

#[tokio::test]
async fn one_call_under_two_ledger_keys_is_named_as_two_entries() {
    let s = setup(vec![], PRICE);
    let new = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io).await;
    let mut cp = new.unwrap().checkpoint();
    let usage = Usage {
        cost_usd_micros: 20,
        ..Usage::default()
    };
    cp.state["unrecorded"] = json!([["scope:a", usage, null], ["user:b", usage, null]]);
    cp.step += 1;
    let why = refusal(&cp);
    let named = "; this checkpoint lists 2 owed entries of 40 micro-USD, one for each \
                 call and ledger key";
    assert!(why.ends_with(named), "{why}");
}

#[tokio::test]
async fn a_refused_trace_setting_is_not_quoted() {
    let s = setup(vec![], PRICE);
    let new = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io).await;
    let cp = new.unwrap().checkpoint();
    for (category, file, named) in [
        (
            "agents",
            "/PLANTED/x.jsonl",
            "the trace file must be a relative path without `..`",
        ),
        ("PLANTED\ncategory", "x.jsonl", "unknown trace category"),
    ] {
        let mut bad = cp.clone();
        bad.state["trace"] = json!({"categories": [category], "content": false, "file": file});
        let why = refusal(&bad);
        assert_eq!(why, named);
    }
}

#[tokio::test]
async fn a_bad_owed_op_is_refused_with_its_debt_named_and_owed_under_another() {
    let mut s = setup(vec![text("done")], PRICE);
    let ledger = Arc::new(OpLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(&persona(""), ask(), period_caps("goal:1", None), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let saved = run.checkpoint();
    let owes = run.owed_entries()[0].usage.cost_usd_micros;
    let named = format!("; this checkpoint lists 1 owed entries of {owes} micro-USD");
    for op in [String::new(), "o".repeat(513)] {
        let mut bad = saved.clone();
        bad.state["unrecorded"][0][4] = json!(op);
        let why = refusal(&bad);
        assert!(
            why.contains("a saved owed op") && why.contains(&named),
            "{why}"
        );
        let read = serde_json::from_value::<AgentRun>(bad.state).unwrap();
        let entries = read.owed_entries();
        assert_eq!(entries[0].usage.cost_usd_micros, owes);
        assert!(
            entries[0]
                .op
                .as_deref()
                .is_some_and(|o| !o.is_empty() && o != op)
        );
    }
}

/// A ledger that keeps no holds and has the id it was built with, or none.
struct Holdless {
    inner: InMemoryLedger,
    id: Option<u64>,
}

impl Holdless {
    fn arc(id: Option<u64>) -> Arc<Holdless> {
        Arc::new(Holdless {
            inner: InMemoryLedger::default(),
            id,
        })
    }
}

#[async_trait]
impl UsageLedger for Holdless {
    fn instance_id(&self) -> Option<u64> {
        self.id
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record(key, usage).await
    }
}

/// A ledger that keeps holds and has no id.
#[derive(Default)]
struct HoldsWithoutId(InMemoryLedger);

#[async_trait]
impl UsageLedger for HoldsWithoutId {
    fn keeps_holds(&self) -> bool {
        true
    }

    async fn hold(
        &self,
        _: &[(&str, u64)],
        _: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        Ok(troupekit_core::store::Hold::Held(1))
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.0.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.0.record(key, usage).await
    }
}

fn goal_cap() -> Limits {
    Limits {
        scope: Some(PeriodLimit {
            key: "goal:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    }
}

/// Steps one run of one scripted reply on `ledger` under `limits`. Output:
/// the outcome and the number of model calls.
async fn one_reply_on(ledger: Arc<dyn UsageLedger>, limits: Limits) -> (StepOutcome, usize) {
    let model = FakeModel::new(vec![text("hi")]);
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model.clone(), PRICE);
    io.ledger = ledger;
    let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    let out = step_to_end(&mut run, &io).await;
    (out, model.seen().len())
}

#[tokio::test]
async fn a_capped_call_on_a_ledger_without_holds_or_an_id_is_refused_before_the_model() {
    let (out, calls) = one_reply_on(Holdless::arc(None), goal_cap()).await;
    let StepOutcome::Retry { error, .. } = out else {
        panic!("expected a ledger error, got {out:?}");
    };
    assert!(error.starts_with("usage ledger: "), "{error}");
    assert!(error.contains("UsageLedger::instance_id"), "{error}");
    assert!(error.contains("next_ledger_id()"), "{error}");
    assert!(!error.contains("goal:1"), "{error}");
    assert_eq!(calls, 0);

    let tool = troupekit_agent::budget::hold_room(&goal_cap(), 10, &*Holdless::arc(None)).await;
    assert!(tool.unwrap_err().to_string().contains("instance_id"));
}

#[tokio::test]
async fn a_ledger_with_an_id_or_holds_or_no_period_cap_is_not_refused() {
    let done = (StepOutcome::Done(json!("hi")), 1);
    let id = troupekit_core::store::next_ledger_id();
    assert_eq!(
        one_reply_on(Holdless::arc(Some(id)), goal_cap()).await,
        done
    );
    let uncapped = one_reply_on(Holdless::arc(None), Limits::default()).await;
    assert_eq!(uncapped, done);
    let flat = Limits {
        run: Some(1_000_000),
        ..Limits::default()
    };
    assert_eq!(one_reply_on(Holdless::arc(None), flat).await, done);
    let held = one_reply_on(Arc::new(HoldsWithoutId::default()), goal_cap()).await;
    assert_eq!(held, done);
}

#[tokio::test]
async fn a_panicked_calls_hold_does_not_count_against_a_later_ledger() {
    let first = Holdless::arc(Some(troupekit_core::store::next_ledger_id()));
    let ledger: Arc<dyn UsageLedger> = first.clone();
    let paid = tokio::spawn(async move {
        let io_model = Arc::new(Panics);
        let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", io_model, PRICE);
        io.ledger = ledger;
        let mut run = AgentRun::new(&persona(""), ask(), goal_cap(), &io)
            .await
            .unwrap();
        step_to_end(&mut run, &io).await
    })
    .await;
    assert!(paid.unwrap_err().is_panic());
    assert!(troupekit_agent::budget::reserved_in_process(&*first, "goal:1") > 0);
    drop(first);

    let later = Holdless::arc(Some(troupekit_core::store::next_ledger_id()));
    let kept = troupekit_agent::budget::reserved_in_process(&*later, "goal:1");
    assert_eq!(kept, 0);
}

struct Panics;

#[async_trait]
impl Model for Panics {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, _: &CompletionRequest) -> Reply {
        panic!("the model panics")
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Reply {
        panic!("the model panics")
    }
}

#[test]
fn two_optional_caps_combine_to_the_lower_and_none_is_no_cap() {
    let table = [
        (None, None, None),
        (Some(3), None, Some(3)),
        (None, Some(4), Some(4)),
        (Some(3), Some(4), Some(3)),
        (Some(4), Some(3), Some(3)),
        (Some(0), None, Some(0)),
    ];
    for (mine, theirs, want) in table {
        let both = |cap| Limits {
            call: cap,
            run: cap,
            ..Limits::default()
        };
        assert_eq!(
            both(mine).stricter(&both(theirs)),
            both(want),
            "{mine:?} {theirs:?}"
        );
        let budget = troupekit_agent::Budget {
            call_usd_micros: theirs,
            run_usd_micros: theirs,
        };
        assert_eq!(
            both(mine).with_budget(&budget),
            both(want),
            "{mine:?} {theirs:?}"
        );
    }
}
