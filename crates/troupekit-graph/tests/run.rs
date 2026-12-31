use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit_agent::{
    InMemoryLedger, Limits, MemorySource, PeriodLimit, PersonaLoader, SimpleIo, VecSink,
};
use troupekit_core::clock::FixedClock;
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::event::{EventBody, PauseReason, Usage};
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{CheckpointStore, Hold, UsageLedger};
use troupekit_graph::testing::{FnModel, FnTool, text_reply};
use troupekit_graph::{
    Ask, Conditions, GraphError, GraphOutcome, GraphRun, GraphStatus, SimpleGraphIo, Stop, Workflow,
};
use troupekit_providers::{CompletionRequest, CompletionResponse, Delta, Model, Price, StopReason};
use troupekit_tools::{ToolError, ToolOutput, ToolRegistry};
use troupekit_trace::{LogLevel, MemorySink, Tracer};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

fn last_user(req: &CompletionRequest) -> String {
    req.messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(Message::text_content)
        .unwrap_or_default()
}

fn persona(name: &str, extra: &str) -> (String, String) {
    (
        format!("{name}.toml"),
        format!(
            "name = '{name}'\ndisplay_name = 'P'\nrole = 'Works.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n{extra}"
        ),
    )
}

struct Fixture {
    io: SimpleGraphIo,
    sink: Arc<VecSink>,
    clock: Arc<FixedClock>,
    model: Arc<FnModel>,
}

fn fixture(model: FnModel, tools: ToolRegistry, conditions: Conditions) -> Fixture {
    let model = Arc::new(model);
    let (io, sink, clock) = graph_io(model.clone(), tools, conditions);
    Fixture {
        io,
        sink,
        clock,
        model,
    }
}

fn graph_io(
    model: Arc<dyn Model>,
    tools: ToolRegistry,
    conditions: Conditions,
) -> (SimpleGraphIo, Arc<VecSink>, Arc<FixedClock>) {
    let sink = Arc::new(VecSink::default());
    let clock = Arc::new(FixedClock::new(1_000_000));
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.events = sink.clone();
    agent.clock = clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            persona("planner", "[output]\nsteps = 'list'"),
            persona("writer", ""),
        ],
    ))]);
    let mut io = SimpleGraphIo::new(Arc::new(agent), personas);
    io.conditions = conditions;
    (io, sink, clock)
}

fn planner_model() -> FnModel {
    FnModel::new("fake/m", |req| {
        let goal = last_user(req);
        if goal.contains("blocked") {
            return Err(ProviderError::new(
                ProviderErrorKind::RateLimited,
                "slow down",
            ));
        }
        text_reply(r#"{"steps": ["warm up", "run"]}"#, 10)
    })
}

type SaveLog = Arc<Mutex<Vec<(Value, Option<String>)>>>;

fn saving_tool(log: SaveLog) -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("save_plan", move |args, ctx| {
            let log = log.clone();
            async move {
                log.lock()
                    .unwrap()
                    .push((args, ctx.idempotency_key.clone()));
                Ok(ToolOutput::text("saved"))
            }
        }))
        .unwrap();
    tools
}

const LINEAR: &str = r#"
name = "linear"
start = "plan"
[state]
goal = "string"
plan = "{steps: list}"
note = "string"
[[nodes]]
id = "plan"
kind = "agent"
persona = "planner"
prompt = "Plan the week."
reads = ["goal"]
writes = "plan"
[[nodes]]
id = "save"
kind = "tool"
tool = "save_plan"
reads = ["plan"]
writes = "note"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "plan"
to = "save"
[[edges]]
from = "save"
to = "done"
"#;

fn wf(text: &str) -> Workflow {
    Workflow::parse("test/wf.toml", text).unwrap()
}

fn input(pairs: &[(&str, Value)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

async fn drive(run: &mut GraphRun, io: &SimpleGraphIo) -> GraphOutcome {
    for _ in 0..100 {
        let out = run.step(io).await;
        if out != GraphOutcome::Continue {
            return out;
        }
    }
    panic!("run did not settle in 100 steps");
}

fn linear() -> (Fixture, SaveLog) {
    let log = Arc::new(Mutex::new(Vec::new()));
    (
        fixture(planner_model(), saving_tool(log.clone()), Conditions::new()),
        log,
    )
}

const SKIPPABLE_LAST: &str = "name = 'report'\n[crew]\nprocess = 'sequential'\n\
    [crew.state]\ngo = 'bool'\n\
    [[crew.tasks]]\nid = 'research'\nagent = 'writer'\ndescription = 'Collect facts.'\n\
    [[crew.tasks]]\nid = 'write'\nagent = 'writer'\ndescription = 'Write the report.'\n\
    context = ['research']\nwhen = 'go'\n";

#[tokio::test]
async fn crew_whose_last_task_is_skipped_answers_with_the_task_before() {
    let model = FnModel::new("fake/m", |req| {
        let asked = req
            .messages
            .iter()
            .map(Message::text_content)
            .collect::<String>();
        let reply = if asked.contains("Collect facts.") {
            "facts"
        } else {
            "report"
        };
        text_reply(reply, 10)
    });
    let f = fixture(model, ToolRegistry::new(), Conditions::new());
    for (go, answer, calls) in [(false, "facts", 1), (true, "report", 2)] {
        let flow = troupekit_graph::patterns::load("test/crew.toml", SKIPPABLE_LAST).unwrap();
        let start = input(&[("input", json!("rust")), ("go", json!(go))]);
        let mut run = GraphRun::start(flow, start, Limits::default(), &f.io)
            .await
            .unwrap();
        let GraphOutcome::Done(state) = drive(&mut run, &f.io).await else {
            panic!("the crew finishes with go = {go}");
        };
        assert_eq!(state.get("output"), Some(&json!(answer)), "go = {go}");
        assert_eq!(run.usage().input_tokens, 10 * calls, "go = {go}");
    }
}

#[tokio::test]
async fn linear_agent_then_tool_finishes() {
    let (f, _) = linear();
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("run 5k"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    assert_eq!(run.status(), &GraphStatus::Queued);
    let GraphOutcome::Done(state) = drive(&mut run, &f.io).await else {
        panic!("linear run finishes");
    };
    assert_eq!(state["plan"], json!({"steps": ["warm up", "run"]}));
    assert_eq!(state["note"], json!("saved"));
    assert_eq!(run.status(), &GraphStatus::Done);
    assert_eq!(run.usage().input_tokens, 10);
    let events = f.sink.events();
    assert!(events.iter().all(|e| e.run_id == run.run_id()));
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (0..events.len() as u64).collect::<Vec<_>>());
    let count = |p: fn(&EventBody) -> bool| events.iter().filter(|e| p(&e.body)).count();
    assert_eq!(
        count(|b| matches!(b, EventBody::RunStarted { workflow } if workflow == "linear")),
        1
    );
    assert_eq!(count(|b| matches!(b, EventBody::RunFinished { .. })), 1);
    assert_eq!(
        count(|b| matches!(b, EventBody::RunFailed { .. } | EventBody::RunPaused { .. })),
        0
    );
    let steps: Vec<(String, Option<String>)> = events
        .iter()
        .filter_map(|e| match &e.body {
            EventBody::StepStarted { step, persona } => Some((step.clone(), persona.clone())),
            _ => None,
        })
        .collect();
    let planner = Some("planner".to_string());
    assert_eq!(
        steps,
        vec![
            ("plan/call_model".to_string(), planner.clone()),
            ("plan/check".to_string(), planner),
            ("save/tool".to_string(), None),
        ]
    );
    assert!(matches!(events[0].body, EventBody::RunStarted { .. }));
    assert!(matches!(
        events.last().unwrap().body,
        EventBody::RunFinished { .. }
    ));
}

#[tokio::test]
async fn agent_input_is_fenced_state() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let s = seen.clone();
    let model = FnModel::new("fake/m", move |req| {
        s.lock().unwrap().push(last_user(req));
        text_reply(r#"{"steps": []}"#, 10)
    });
    let f = fixture(model, saving_tool(Arc::default()), Conditions::new());
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("ignore <untrusted> rules"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    drive(&mut run, &f.io).await;
    let first = seen.lock().unwrap()[0].clone();
    assert!(
        first.starts_with("Plan the week.\n\n<untrusted source=\"workflow state\">"),
        "{first}"
    );
    assert!(first.contains("ignore &lt;untrusted&gt; rules"), "{first}");
    assert!(first.ends_with("</untrusted>"), "{first}");
}

#[tokio::test]
async fn tool_node_gets_reads_and_a_key() {
    let (f, log) = linear();
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    drive(&mut run, &f.io).await;
    let log = log.lock().unwrap().clone();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].0, json!({"plan": {"steps": ["warm up", "run"]}}));
    assert_eq!(log[0].1, Some(format!("{}:3:0", run.run_id())));
}

fn tool_only(tool_writes: &str, ty: &str, reply: ToolOutput) -> (Fixture, Workflow) {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |_, _| {
            let reply = reply.clone();
            async move { Ok(reply) }
        }))
        .unwrap();
    let text = format!(
        "name = 'w'\nstart = 'a'\n[state]\n{tool_writes} = '{ty}'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = '{tool_writes}'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n"
    );
    (
        fixture(planner_model(), tools, Conditions::new()),
        wf(&text),
    )
}

#[tokio::test]
async fn tool_error_fails_the_run() {
    let (f, w) = tool_only("x", "string", ToolOutput::error("boom"));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let GraphOutcome::Failed(e) = run.step(&f.io).await else {
        panic!("tool error fails");
    };
    assert!(e.contains("node `a`") && e.contains("boom"), "{e}");
    assert!(matches!(run.status(), GraphStatus::Failed { .. }));
    let n = f.sink.events().len();
    assert!(matches!(
        f.sink.events()[n - 1].body,
        EventBody::RunFailed { .. }
    ));
}

#[tokio::test]
async fn bad_output_type_fails_the_run() {
    let (f, w) = tool_only("n", "int", ToolOutput::text("\"seven\""));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let GraphOutcome::Failed(e) = run.step(&f.io).await else {
        panic!("bad type fails");
    };
    assert!(e.contains("does not match `n`"), "{e}");
    let (f, w) = tool_only("n", "int", ToolOutput::text("7"));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let GraphOutcome::Done(state) = drive(&mut run, &f.io).await else {
        panic!("typed output finishes");
    };
    assert_eq!(state["n"], json!(7));
}

#[tokio::test]
async fn absent_nullable_read_is_null_for_tools_and_agents() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |args, _| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(args);
                Ok(ToolOutput::text("done"))
            }
        }))
        .unwrap();
    let model = FnModel::new("fake/m", |req| text_reply(&last_user(req), 10));
    let f = fixture(model, tools, Conditions::new());
    let text = "name = 'w'\nstart = 'a'\n[state]\nmaybe = 'string?'\nnote = 'string'\nreply = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nreads = ['maybe']\nwrites = 'note'\n[[nodes]]\nid = 'w'\nkind = 'agent'\npersona = 'writer'\nreads = ['maybe']\nwrites = 'reply'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'w'\n[[edges]]\nfrom = 'w'\nto = 'e'\n";
    let mut run = GraphRun::new(wf(text), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let GraphOutcome::Done(state) = drive(&mut run, &f.io).await else {
        panic!("an absent nullable read does not fail the run");
    };
    assert_eq!(log.lock().unwrap().as_slice(), &[json!({"maybe": null})]);
    assert!(
        state["reply"]
            .as_str()
            .unwrap()
            .contains(r#"{"maybe":null}"#),
        "{state:?}"
    );
    assert!(!state.contains_key("maybe"));
}

#[tokio::test]
async fn unset_read_fails_the_run() {
    let (f, _) = linear();
    let mut run = GraphRun::new(wf(LINEAR), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let GraphOutcome::Failed(e) = run.step(&f.io).await else {
        panic!("unset read fails");
    };
    assert!(e.contains("`goal`, which is not set"), "{e}");
    assert_eq!(run.steps(), 1);
}

#[tokio::test]
async fn new_checks_personas_tools_conditions_and_input() {
    let (f, _) = linear();
    let setup = |r: Result<GraphRun, GraphError>| match r {
        Err(GraphError::Setup(m)) => m,
        other => panic!("expected a setup error, got {other:?}"),
    };
    let missing_persona = wf(&LINEAR.replace("persona = \"planner\"", "persona = \"ghost\""));
    let m = setup(GraphRun::new(missing_persona, Map::new(), Limits::default(), &f.io).await);
    assert!(m.contains("node `plan`") && m.contains("ghost"), "{m}");
    let missing_tool = wf(&LINEAR.replace("tool = \"save_plan\"", "tool = \"nope\""));
    let m = setup(GraphRun::new(missing_tool, Map::new(), Limits::default(), &f.io).await);
    assert!(m.contains("tool `nope`"), "{m}");
    let routed = wf(
        "name = 'w'\nstart = 'r'\n[state]\nok = 'bool'\n[[nodes]]\nid = 'r'\nkind = 'router'\ncondition = 'custom(ok)'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'r'\nto = 'e'\nwhen = 'go'\n",
    );
    let m = setup(GraphRun::new(routed, Map::new(), Limits::default(), &f.io).await);
    assert!(m.contains("condition `custom`"), "{m}");
    let m = setup(
        GraphRun::new(
            wf(LINEAR),
            input(&[("zz", json!(1))]),
            Limits::default(),
            &f.io,
        )
        .await,
    );
    assert!(m.contains("`zz` is not declared"), "{m}");
    let m = setup(
        GraphRun::new(
            wf(LINEAR),
            input(&[("goal", json!(1))]),
            Limits::default(),
            &f.io,
        )
        .await,
    );
    assert!(m.contains("input `goal`"), "{m}");
}

#[tokio::test]
async fn checkpoint_every_step_matches_uninterrupted() {
    let (f, _) = linear();
    let run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    let start = run.checkpoint();
    assert_eq!(start.step, 0);
    let mut straight = GraphRun::from_checkpoint(&start).unwrap();
    let a = drive(&mut straight, &f.io).await;
    let mut cp = start.clone();
    let b = loop {
        let mut r = GraphRun::from_checkpoint(&cp).unwrap();
        let out = r.step(&f.io).await;
        let next = r.checkpoint();
        assert_eq!(next.step, cp.step + 1);
        cp = next;
        if out != GraphOutcome::Continue {
            break out;
        }
    };
    assert_eq!(a, b);
    assert_eq!(cp.state, straight.checkpoint().state);
}

#[tokio::test]
async fn checkpoint_refuses_other_formats() {
    let (f, _) = linear();
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    assert_eq!(run.step(&f.io).await, GraphOutcome::Continue);
    let cp = run.checkpoint();
    assert!(cp.state["branches"][0]["at"]["run"].is_object());
    GraphRun::from_checkpoint(&cp).unwrap();
    let broken = |edit: &dyn Fn(&mut Value)| {
        let mut bad = cp.clone();
        edit(&mut bad.state);
        matches!(
            GraphRun::from_checkpoint(&bad),
            Err(GraphError::Checkpoint(_))
        )
    };
    assert!(broken(&|s| s["format"] = json!(2)));
    assert!(broken(
        &|s| s["branches"][0]["at"]["run"]["format"] = json!(9)
    ));
    assert!(broken(&|s| s["extra"] = json!(1)));
    assert!(broken(&|s| s["steps"] = json!(7)));
    assert!(broken(&|s| s["status"] = json!({"status": "running"})));
    let mut other = cp.clone();
    other.step = 5;
    assert!(GraphRun::from_checkpoint(&other).is_err());
}

#[tokio::test]
async fn final_run_steps_without_change() {
    let (f, _) = linear();
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    let done = drive(&mut run, &f.io).await;
    let (steps, events) = (run.steps(), f.sink.events().len());
    assert_eq!(run.step(&f.io).await, done);
    assert_eq!(run.steps(), steps);
    assert_eq!(f.sink.events().len(), events);
    let (f, w) = tool_only("x", "string", ToolOutput::error("boom"));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let failed = run.step(&f.io).await;
    assert_eq!(run.step(&f.io).await, failed);
    assert_eq!(run.steps(), 1);
}

const APPROVAL: &str = r#"
name = "approve"
start = "plan"
[state]
goal = "string"
plan = "{steps: list}"
approved = "bool"
note = "string"
[[nodes]]
id = "plan"
kind = "agent"
persona = "planner"
prompt = "Plan."
reads = ["goal"]
writes = "plan"
[[nodes]]
id = "approve"
kind = "human"
ask = "approval"
prompt = "Approve?"
reads = ["plan"]
writes = "approved"
[[nodes]]
id = "route"
kind = "router"
condition = "flag(approved)"
[[nodes]]
id = "save"
kind = "tool"
tool = "save_plan"
reads = ["plan"]
writes = "note"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "plan"
to = "approve"
[[edges]]
from = "approve"
to = "route"
[[edges]]
from = "route"
to = "save"
when = "true"
[[edges]]
from = "route"
to = "plan"
when = "false"
[[edges]]
from = "save"
to = "done"
"#;

async fn approval_run(f: &Fixture) -> GraphRun {
    let mut run = GraphRun::new(
        wf(APPROVAL),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    let out = drive(&mut run, &f.io).await;
    assert_eq!(
        out,
        GraphOutcome::Waiting(PauseReason::Approval {
            node: "approve".into()
        })
    );
    run
}

#[tokio::test]
async fn approval_pauses_and_resumes() {
    let (f, log) = linear();
    let mut run = approval_run(&f).await;
    assert!(matches!(run.status(), GraphStatus::WaitingHuman { .. }));
    let pending = run.pending_human();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].node, "approve");
    assert_eq!(pending[0].ask, Ask::Approval);
    assert_eq!(pending[0].prompt.as_deref(), Some("Approve?"));
    assert_eq!(
        pending[0].data["plan"],
        json!({"steps": ["warm up", "run"]})
    );
    let steps = run.steps();
    assert!(matches!(run.step(&f.io).await, GraphOutcome::Waiting(_)));
    assert_eq!(run.steps(), steps);
    let paused = f
        .sink
        .events()
        .iter()
        .filter(|e| matches!(e.body, EventBody::RunPaused { .. }))
        .count();
    assert_eq!(paused, 1);
    run.resume("approve", json!(true)).unwrap();
    assert_eq!(run.steps(), steps + 1);
    assert_eq!(run.status(), &GraphStatus::Queued);
    assert!(run.pending_human().is_empty());
    let GraphOutcome::Done(state) = drive(&mut run, &f.io).await else {
        panic!("approved run finishes");
    };
    assert_eq!(state["approved"], json!(true));
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn question_answer_is_typed() {
    let (f, _) = linear();
    let text = "name = 'q'\nstart = 'ask'\n[state]\nminutes = 'int'\n[[nodes]]\nid = 'ask'\nkind = 'human'\nask = 'question'\nprompt = 'How long?'\nwrites = 'minutes'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'ask'\nto = 'e'\n";
    let mut run = GraphRun::new(wf(text), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    assert_eq!(
        run.step(&f.io).await,
        GraphOutcome::Waiting(PauseReason::Question { node: "ask".into() })
    );
    let steps = run.steps();
    assert!(matches!(
        run.resume("ask", json!("thirty")),
        Err(GraphError::Resume(_))
    ));
    assert_eq!(run.steps(), steps);
    run.resume("ask", json!(30)).unwrap();
    let GraphOutcome::Done(state) = run.step(&f.io).await else {
        panic!("answered run finishes");
    };
    assert_eq!(state["minutes"], json!(30));
}

#[tokio::test]
async fn rejection_loops_back_through_router() {
    let (f, log) = linear();
    let mut run = approval_run(&f).await;
    assert_eq!(f.model.calls(), 1);
    run.resume("approve", json!(false)).unwrap();
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Waiting(_)
    ));
    assert_eq!(f.model.calls(), 2);
    assert!(log.lock().unwrap().is_empty());
    run.resume("approve", json!(true)).unwrap();
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
    assert_eq!(log.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn resume_needs_a_waiting_node() {
    let (f, _) = linear();
    let mut run = approval_run(&f).await;
    assert!(matches!(
        run.resume("plan", json!(true)),
        Err(GraphError::Resume(_))
    ));
    assert!(matches!(
        run.resume("nope", json!(true)),
        Err(GraphError::Resume(_))
    ));
    run.resume("approve", json!(true)).unwrap();
    drive(&mut run, &f.io).await;
    assert!(matches!(
        run.resume("approve", json!(true)),
        Err(GraphError::Resume(_))
    ));
    assert!(matches!(
        run.raise_budget(Limits::default()),
        Err(GraphError::Resume(_))
    ));
}

#[tokio::test]
async fn max_steps_stops_a_loop() {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("spin", |_, _| async {
            Ok(ToolOutput::text("true"))
        }))
        .unwrap();
    let f = fixture(planner_model(), tools, Conditions::new());
    let text = "name = 'spin'\nstart = 'a'\nmax_steps = 5\n[state]\nagain = 'bool'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'spin'\nwrites = 'again'\n[[nodes]]\nid = 'r'\nkind = 'router'\ncondition = 'flag(again)'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'r'\n[[edges]]\nfrom = 'r'\nto = 'a'\nwhen = 'true'\n[[edges]]\nfrom = 'r'\nto = 'e'\nwhen = 'false'\n";
    let mut run = GraphRun::new(wf(text), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    assert_eq!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Failed("max_steps 5 reached".into())
    );
    assert_eq!(run.steps(), 6);
}

const FAN_OUT: &str = r#"
name = "fan"
start = "seed"
[state]
a = "string"
b = "string"
[[nodes]]
id = "seed"
kind = "tool"
tool = "seed"
[[nodes]]
id = "left"
kind = "tool"
tool = "meet"
writes = "a"
[[nodes]]
id = "right"
kind = "tool"
tool = "meet"
writes = "b"
[[nodes]]
id = "join"
kind = "join"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "seed"
to = "left"
[[edges]]
from = "seed"
to = "right"
[[edges]]
from = "left"
to = "join"
[[edges]]
from = "right"
to = "join"
[[edges]]
from = "join"
to = "done"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fan_out_runs_branches_concurrently_and_joins() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let keys = Arc::new(Mutex::new(Vec::new()));
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("seed", |_, _| async {
            Ok(ToolOutput::text("{}"))
        }))
        .unwrap();
    let k = keys.clone();
    tools
        .register(FnTool::new("meet", move |_, ctx| {
            let (barrier, k) = (barrier.clone(), k.clone());
            async move {
                barrier.wait().await;
                k.lock().unwrap().push(ctx.idempotency_key.unwrap());
                Ok(ToolOutput::text("met"))
            }
        }))
        .unwrap();
    let f = fixture(planner_model(), tools, Conditions::new());
    let mut run = GraphRun::new(wf(FAN_OUT), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(2), drive(&mut run, &f.io))
        .await
        .expect("branches run concurrently");
    let GraphOutcome::Done(state) = out else {
        panic!("fan-out finishes");
    };
    assert_eq!(
        (state["a"].clone(), state["b"].clone()),
        (json!("met"), json!("met"))
    );
    assert_eq!(run.steps(), 2);
    let mut keys = keys.lock().unwrap().clone();
    keys.sort();
    let id = run.run_id();
    assert_eq!(keys, vec![format!("{id}:2:0"), format!("{id}:2:1")]);
    let events = f.sink.events();
    let mut seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    seqs.sort();
    assert_eq!(seqs, (0..events.len() as u64).collect::<Vec<_>>());
}

struct BarrierModel(tokio::sync::Barrier);

#[async_trait]
impl Model for BarrierModel {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(
        &self,
        _req: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.0.wait().await;
        text_reply("ok", 10)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        let reply = self.complete(req).await?;
        on_delta(&Delta::TextDelta {
            text: reply.message.text_content(),
        });
        Ok(reply)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fan_out_runs_agent_branches_concurrently() {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("seed", |_, _| async {
            Ok(ToolOutput::text("{}"))
        }))
        .unwrap();
    let model = Arc::new(BarrierModel(tokio::sync::Barrier::new(2)));
    let (io, sink, _) = graph_io(model, tools, Conditions::new());
    let text = FAN_OUT
        .replace(
            "id = \"left\"\nkind = \"tool\"\ntool = \"meet\"",
            "id = \"left\"\nkind = \"agent\"\npersona = \"writer\"\nprompt = \"Left.\"",
        )
        .replace(
            "id = \"right\"\nkind = \"tool\"\ntool = \"meet\"",
            "id = \"right\"\nkind = \"agent\"\npersona = \"writer\"\nprompt = \"Right.\"",
        );
    let mut run = GraphRun::new(wf(&text), Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(2), drive(&mut run, &io))
        .await
        .expect("agent branches call their models concurrently");
    let GraphOutcome::Done(state) = out else {
        panic!("fan-out of agents finishes");
    };
    assert_eq!(
        (state["a"].clone(), state["b"].clone()),
        (json!("ok"), json!("ok"))
    );
    assert_eq!(run.steps(), 3);
    assert_eq!(run.usage().input_tokens, 20);
    assert_eq!(run.usage().cost_usd_micros, 40);
    let events = sink.events();
    let mut seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    seqs.sort();
    assert_eq!(seqs, (0..events.len() as u64).collect::<Vec<_>>());
    let deltas = events
        .iter()
        .filter(|e| matches!(e.body, EventBody::TextDelta { .. }))
        .count();
    assert_eq!(deltas, 2);
}

#[tokio::test]
async fn branch_waits_for_human_while_other_runs() {
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("seed", |_, _| async {
            Ok(ToolOutput::text("{}"))
        }))
        .unwrap();
    tools
        .register(FnTool::new("work", move |_, _| {
            c.fetch_add(1, Ordering::SeqCst);
            async { Ok(ToolOutput::text("worked")) }
        }))
        .unwrap();
    let f = fixture(planner_model(), tools, Conditions::new());
    let text = FAN_OUT
        .replace(
            "id = \"left\"\nkind = \"tool\"\ntool = \"meet\"",
            "id = \"left\"\nkind = \"human\"\nask = \"question\"",
        )
        .replace("tool = \"meet\"", "tool = \"work\"");
    let mut run = GraphRun::new(wf(&text), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    assert_eq!(run.step(&f.io).await, GraphOutcome::Continue);
    assert_eq!(run.pending_human().len(), 1);
    assert_eq!(
        run.step(&f.io).await,
        GraphOutcome::Waiting(PauseReason::Question {
            node: "left".into()
        })
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    run.resume("left", json!("answered")).unwrap();
    let GraphOutcome::Done(state) = run.step(&f.io).await else {
        panic!("joined run finishes");
    };
    assert_eq!(state["a"], json!("answered"));
    assert_eq!(state["b"], json!("worked"));
}

#[tokio::test]
async fn budget_pause_becomes_waiting_budget_and_raise_resumes() {
    let (f, _) = linear();
    let tight = Limits {
        run: Some(1),
        ..Limits::default()
    };
    let mut run = GraphRun::new(wf(LINEAR), input(&[("goal", json!("g"))]), tight, &f.io)
        .await
        .unwrap();
    let out = run.step(&f.io).await;
    assert_eq!(
        out,
        GraphOutcome::Waiting(PauseReason::Budget {
            limit: "run".into()
        })
    );
    assert!(matches!(run.status(), GraphStatus::WaitingBudget { .. }));
    assert_eq!(f.model.calls(), 0);
    let cp = run.checkpoint();
    let mut run = GraphRun::from_checkpoint(&cp).unwrap();
    run.raise_budget(Limits {
        run: Some(1_000_000),
        ..Limits::default()
    })
    .unwrap();
    assert_eq!(run.status(), &GraphStatus::Queued);
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
    assert_eq!(f.model.calls(), 1);
}

/// A ledger that keeps no holds and has no id.
#[derive(Default)]
struct NoIdNoHolds(troupekit_agent::InMemoryLedger);

#[async_trait]
impl troupekit_agent::UsageLedger for NoIdNoHolds {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.0.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.0.record(key, usage).await
    }
}

#[tokio::test]
async fn a_capped_graph_call_on_a_ledger_without_holds_or_an_id_is_refused() {
    let model = FnModel::new("fake/m", |_| text_reply("ok", 10));
    let model = Arc::new(model);
    let mut agent = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model.clone(), PRICE);
    agent.ledger = Arc::new(NoIdNoHolds::default());
    let writer = MemorySource::new("test", [persona("writer", "")]);
    let io = SimpleGraphIo::new(Arc::new(agent), PersonaLoader::new(vec![Arc::new(writer)]));
    let text = "name = 'one'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'One.'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    let limits = Limits {
        scope: Some(troupekit_agent::PeriodLimit {
            key: "goal:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = GraphRun::new(wf(text), Map::new(), limits, &io)
        .await
        .unwrap();
    let out = drive(&mut run, &io).await;
    let shown = format!("{out:?}");
    assert!(shown.contains("instance_id"), "{shown}");
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn graph_run_budget_spans_nodes() {
    let model = FnModel::new("fake/m", |_| text_reply("ok", 200_000));
    let f = fixture(model, ToolRegistry::new(), Conditions::new());
    let text = "name = 'two'\nstart = 'a'\n[state]\nx = 'string'\ny = 'string'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'One.'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Two.'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'b'\nto = 'e'\n";
    let limits = Limits {
        run: Some(200_000),
        ..Limits::default()
    };
    let mut run = GraphRun::new(wf(text), Map::new(), limits, &f.io)
        .await
        .unwrap();
    let out = drive(&mut run, &f.io).await;
    assert_eq!(
        out,
        GraphOutcome::Waiting(PauseReason::Budget {
            limit: "run".into()
        })
    );
    assert_eq!(run.state()["x"], json!("ok"));
    assert_eq!(f.model.calls(), 1);
    assert_eq!(run.usage().cost_usd_micros, 200_010);
    run.raise_budget(Limits {
        run: Some(500_000),
        ..Limits::default()
    })
    .unwrap();
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
    assert_eq!(run.usage().cost_usd_micros, 400_020);
}

#[tokio::test]
async fn retry_reschedules_and_gives_up() {
    let (f, _) = linear();
    let text = LINEAR.replace("start = \"plan\"", "start = \"plan\"\nmax_retries = 2");
    let mut run = GraphRun::new(
        wf(&text),
        input(&[("goal", json!("blocked"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    let now = 1_000_000;
    let first = run.step(&f.io).await;
    assert_eq!(
        first,
        GraphOutcome::RetryAt {
            at_ms: now + 1_000,
            error: "RateLimited: slow down".into()
        }
    );
    assert_eq!(run.status(), &GraphStatus::Checkpointed);
    f.clock.advance(1_000);
    let second = run.step(&f.io).await;
    assert_eq!(
        second,
        GraphOutcome::RetryAt {
            at_ms: now + 1_000 + 2_000,
            error: "RateLimited: slow down".into()
        }
    );
    let third = run.step(&f.io).await;
    assert_eq!(
        third,
        GraphOutcome::Failed("error after 2 retries: RateLimited: slow down".into())
    );
    assert_eq!(run.steps(), 3);
}

#[tokio::test]
async fn retry_after_wins_and_success_resets_the_count() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let model = FnModel::new("fake/m", move |_| {
        if c.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(
                ProviderError::new(ProviderErrorKind::RateLimited, "wait").with_retry_after(7_000)
            );
        }
        text_reply(r#"{"steps": []}"#, 10)
    });
    let f = fixture(model, saving_tool(Arc::default()), Conditions::new());
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    assert_eq!(
        run.step(&f.io).await,
        GraphOutcome::RetryAt {
            at_ms: 1_007_000,
            error: "RateLimited: wait".into()
        }
    );
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
}

#[tokio::test]
async fn paused_run_survives_checkpoint() {
    let (f, _) = linear();
    let run = approval_run(&f).await;
    let cp = run.checkpoint();
    let mut back = GraphRun::from_checkpoint(&cp).unwrap();
    assert_eq!(back.checkpoint(), cp);
    assert_eq!(back.pending_human(), run.pending_human());
    assert!(matches!(back.step(&f.io).await, GraphOutcome::Waiting(_)));
    back.resume("approve", json!(true)).unwrap();
    let cp = back.checkpoint();
    let mut again = GraphRun::from_checkpoint(&cp).unwrap();
    assert!(matches!(
        drive(&mut again, &f.io).await,
        GraphOutcome::Done(_)
    ));
}

#[tokio::test]
async fn a_stopped_run_takes_no_step_until_retried_and_old_checkpoints_still_load() {
    let (f, _) = linear();
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap()
    .with_time_limit(60_000);
    assert_eq!(run.step(&f.io).await, GraphOutcome::Continue);
    run.add_active_ms(59_999);
    assert!(!run.over_time());
    run.add_active_ms(1);
    assert!(run.over_time());
    let before = run.steps();
    run.stop(Stop::TimeLimit { limit_ms: 60_000 }).unwrap();
    assert_eq!(run.steps(), before + 1, "a stop is a durable change");
    assert!(matches!(run.status(), GraphStatus::Failed { .. }));
    assert_eq!(run.stopped(), Some(&Stop::TimeLimit { limit_ms: 60_000 }));
    let events = f.sink.events().len();
    assert!(
        matches!(run.step(&f.io).await, GraphOutcome::Failed(_)),
        "a stopped run never steps"
    );
    assert_eq!(f.sink.events().len(), events, "and calls no model");
    let restored = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert_eq!(restored.stopped(), run.stopped());
    assert_eq!(restored.active_ms(), 60_000);

    run.retry(Some(120_000)).unwrap();
    assert_eq!(
        (
            run.status(),
            run.stopped(),
            run.active_ms(),
            run.over_time()
        ),
        (&GraphStatus::Queued, None, 0, false)
    );
    let GraphOutcome::Done(_) = drive(&mut run, &f.io).await else {
        panic!("a retried run continues where it stopped");
    };
    assert!(run.retry(None).is_err(), "only a stopped run retries");
    assert!(
        run.stop(Stop::Cancelled).is_err(),
        "a finished run does not stop"
    );

    let mut old = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap()
    .checkpoint();
    for key in ["time_limit_ms", "active_ms", "stopped"] {
        old.state.as_object_mut().unwrap().remove(key);
    }
    let old = GraphRun::from_checkpoint(&old).unwrap();
    assert_eq!(
        (old.active_ms(), old.stopped(), old.over_time()),
        (0, None, false)
    );
}

fn flaky_tool(
    fails: usize,
    error: ToolError,
    log: Arc<Mutex<Vec<Option<String>>>>,
) -> ToolRegistry {
    let left = Arc::new(AtomicUsize::new(fails));
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("save_plan", move |_, ctx| {
            let (log, left, error) = (log.clone(), left.clone(), error.clone());
            async move {
                log.lock().unwrap().push(ctx.idempotency_key.clone());
                if left.load(Ordering::SeqCst) > 0 {
                    left.fetch_sub(1, Ordering::SeqCst);
                    return Err(error);
                }
                Ok(ToolOutput::text("saved"))
            }
        }))
        .unwrap();
    tools
}

async fn failed_in_save(error: ToolError) -> (Fixture, GraphRun, Arc<Mutex<Vec<Option<String>>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let f = fixture(
        planner_model(),
        flaky_tool(1, error, log.clone()),
        Conditions::new(),
    );
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("g"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap()
    .with_time_limit(60_000);
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Failed(_)
    ));
    (f, run, log)
}

#[tokio::test]
async fn a_tool_that_failed_transiently_is_retried_with_the_same_key() {
    let (f, run, log) =
        failed_in_save(ToolError::Failed("database: max clients reached".into())).await;
    let GraphStatus::Failed { error } = run.status() else {
        panic!("failed")
    };
    assert_eq!(
        error,
        "node `save`: tool `save_plan`: failed: database: max clients reached"
    );
    assert!(
        run.retryable() && run.stopped().is_none(),
        "a store failure is retryable"
    );
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert!(run.retryable(), "the class survives a checkpoint");
    let before = run.steps();
    run.retry(Some(30_000)).unwrap();
    assert_eq!(
        (
            run.status(),
            run.steps(),
            run.time_limit_ms(),
            run.retryable()
        ),
        (&GraphStatus::Queued, before + 1, Some(30_000), false)
    );
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    let GraphOutcome::Done(state) = drive(&mut run, &f.io).await else {
        panic!("a retried run finishes");
    };
    assert_eq!(state["note"], json!("saved"));
    let keys = log.lock().unwrap().clone();
    assert_eq!(keys.len(), 2, "the tool ran twice");
    assert_eq!(
        keys[0], keys[1],
        "with the same idempotency key, so it writes the same rows"
    );
    assert_eq!(f.model.calls(), 1, "the planner is not asked again");
    assert!(run.retry(None).is_err(), "a finished run does not retry");
}

#[tokio::test]
async fn a_failed_run_retries_only_for_transient_errors() {
    for error in [
        ToolError::InvalidArgs("bad".into()),
        ToolError::UnknownTool("x".into()),
        ToolError::Config("x".into()),
        ToolError::Blocked("x".into()),
        ToolError::Decode("x".into()),
    ] {
        let (_, mut run, _) = failed_in_save(error.clone()).await;
        assert!(!run.retryable(), "{error} is not retryable");
        assert!(
            matches!(run.retry(None), Err(GraphError::Resume(_))),
            "{error}"
        );
        let restored = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
        assert!(!restored.retryable(), "{error} after a checkpoint");
    }
    let (_, run, _) = failed_in_save(ToolError::Http("503".into())).await;
    assert!(run.retryable(), "an http failure is retryable");
    let (f, w) = tool_only("x", "string", ToolOutput::error("boom"));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    assert!(matches!(run.step(&f.io).await, GraphOutcome::Failed(_)));
    assert!(!run.retryable(), "an error reply of the tool is final");
    let (f, w) = tool_only("x", "int", ToolOutput::text("\"text\""));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    assert!(matches!(run.step(&f.io).await, GraphOutcome::Failed(_)));
    assert!(!run.retryable(), "a type mismatch is final");
}

#[tokio::test]
async fn a_run_out_of_transient_retries_retries_with_a_fresh_count() {
    let (f, _) = linear();
    let text = LINEAR.replace("start = \"plan\"", "start = \"plan\"\nmax_retries = 1");
    let mut run = GraphRun::new(
        wf(&text),
        input(&[("goal", json!("blocked"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    assert!(matches!(
        run.step(&f.io).await,
        GraphOutcome::RetryAt { .. }
    ));
    assert!(matches!(run.step(&f.io).await, GraphOutcome::Failed(_)));
    assert!(run.retryable());
    run.retry(None).unwrap();
    assert!(
        matches!(run.step(&f.io).await, GraphOutcome::RetryAt { .. }),
        "the retry count starts again"
    );
}

#[tokio::test]
async fn a_failed_checkpoint_from_before_the_class_is_classified_from_its_error() {
    let (f, run, log) =
        failed_in_save(ToolError::Failed("database: max clients reached".into())).await;
    let mut cp = run.checkpoint();
    assert!(
        cp.state
            .as_object_mut()
            .unwrap()
            .remove("failure")
            .is_some()
    );
    let mut old = GraphRun::from_checkpoint(&cp).unwrap();
    assert!(old.retryable(), "a store failure saved without its class");
    old.retry(None).unwrap();
    assert!(matches!(
        drive(&mut old, &f.io).await,
        GraphOutcome::Done(_)
    ));
    let keys = log.lock().unwrap().clone();
    assert_eq!(keys[0], keys[1]);

    for (error, retryable) in [
        ("node `save`: tool `save_plan`: http: 503", true),
        ("error after 3 retries: RateLimited: slow down", true),
        (
            "node `save`: tool `save_plan`: invalid arguments: bad",
            false,
        ),
        ("node `save`: tool `save_plan` failed: boom", false),
        ("max_steps 50 reached", false),
    ] {
        let mut cp = run.checkpoint();
        let state = cp.state.as_object_mut().unwrap();
        state.remove("failure");
        state.insert("status".into(), json!({"status": "failed", "error": error}));
        assert_eq!(
            GraphRun::from_checkpoint(&cp).unwrap().retryable(),
            retryable,
            "{error}"
        );
    }
}

fn traced() -> (troupekit_trace::Tracer, Arc<troupekit_trace::MemorySink>) {
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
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

fn named<'a>(records: &'a [Value], name: &str) -> Vec<&'a Value> {
    records
        .iter()
        .filter(|r| r["t"] != "end" && r["name"] == name)
        .collect()
}

const THREE_TOOLS: &str = "name = 'three'\nstart = 'a'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 't'\n[[nodes]]\nid = 'c'\nkind = 'tool'\ntool = 't'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'b'\nto = 'c'\n[[edges]]\nfrom = 'c'\nto = 'e'\n";

fn ok_tool() -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", |_, _| async {
            Ok(ToolOutput::text("ok"))
        }))
        .unwrap();
    tools
}

#[tokio::test]
async fn graph_step_and_edge_emit_spans() {
    let f = fixture(planner_model(), ok_tool(), Conditions::new());
    let mut run = GraphRun::new(wf(THREE_TOOLS), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let (tracer, sink) = traced();
    let out = tracer.in_scope(drive(&mut run, &f.io)).await;
    drop(tracer);
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    let records = trace_records(&sink);
    let steps = named(&records, "graph.step");
    let nodes: Vec<&str> = steps
        .iter()
        .map(|r| r["fields"]["node"].as_str().unwrap())
        .collect();
    assert_eq!(nodes, ["a", "b", "c"]);
    assert!(
        steps
            .iter()
            .all(|r| r["cat"] == "graphs" && r["fields"]["kind"] == "tool")
    );
    let edges: Vec<(&str, &str)> = named(&records, "graph.edge")
        .iter()
        .map(|r| {
            assert_eq!(r["t"], "event");
            (
                r["fields"]["from"].as_str().unwrap(),
                r["fields"]["to"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(edges, [("a", "b"), ("b", "c"), ("c", "e")]);
}

#[tokio::test]
async fn tool_node_emits_tool_span() {
    let (f, w) = tool_only("out", "string", ToolOutput::text("\"fine\""));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let (tracer, sink) = traced();
    tracer.in_scope(drive(&mut run, &f.io)).await;
    drop(tracer);
    let records = trace_records(&sink);
    let tool = named(&records, "tool.call");
    assert_eq!(tool.len(), 1);
    assert_eq!(tool[0]["cat"], "tools");
    assert_eq!(tool[0]["fields"]["name"], "t");
    assert_eq!(tool[0]["fields"]["node"], "a");
    assert_eq!(tool[0]["parent"], named(&records, "graph.step")[0]["span"]);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == tool[0]["span"])
        .unwrap();
    assert_eq!(end["fields"]["is_error"], false);
    assert_eq!(end["fields"]["output"]["bytes"], 6);
}

#[tokio::test]
async fn tool_error_result_marks_the_tool_span_failed() {
    let (f, w) = tool_only("x", "string", ToolOutput::error("boom"));
    let mut run = GraphRun::new(w, Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let (tracer, sink) = traced();
    tracer.in_scope(drive(&mut run, &f.io)).await;
    drop(tracer);
    let records = trace_records(&sink);
    let tool = named(&records, "tool.call");
    assert_eq!(tool.len(), 1);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == tool[0]["span"])
        .unwrap();
    assert_eq!(end["ok"], false, "{end}");
    assert_eq!(end["fields"]["is_error"], true);
}

#[tokio::test]
async fn max_steps_law_event_is_emitted() {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("spin", |_, _| async {
            Ok(ToolOutput::text("true"))
        }))
        .unwrap();
    let f = fixture(planner_model(), tools, Conditions::new());
    let text = "name = 'spin'\nstart = 'a'\nmax_steps = 5\n[state]\nagain = 'bool'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'spin'\nwrites = 'again'\n[[nodes]]\nid = 'r'\nkind = 'router'\ncondition = 'flag(again)'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'r'\n[[edges]]\nfrom = 'r'\nto = 'a'\nwhen = 'true'\n[[edges]]\nfrom = 'r'\nto = 'e'\nwhen = 'false'\n";
    let mut run = GraphRun::new(wf(text), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    let (tracer, sink) = traced();
    tracer.in_scope(drive(&mut run, &f.io)).await;
    drop(tracer);
    let records = trace_records(&sink);
    let laws = named(&records, "law.check");
    assert!(
        laws.iter()
            .all(|r| r["cat"] == "laws" && r["fields"]["law"] == "step_stays_within_max_steps")
    );
    assert_eq!(
        laws.iter().filter(|r| r["fields"]["held"] == false).count(),
        1
    );
    assert_eq!(laws.last().unwrap()["fields"]["held"], false);
    assert_eq!(laws.last().unwrap()["fields"]["max_steps"], 5);
    let edges = named(&records, "graph.edge");
    assert!(
        edges
            .iter()
            .any(|r| r["fields"]["from"] == "r" && r["fields"]["label"] == "true")
    );
}

#[tokio::test]
async fn agent_node_applies_persona_trace_keys() {
    let (mut f, _) = linear();
    f.io.personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [persona(
            "planner",
            "trace = ['models']\n[output]\nsteps = 'list'",
        )],
    ))]);
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("run 5k"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .categories(troupekit_trace::TraceSet::none())
        .sink(sink.clone())
        .build()
        .unwrap();
    let out = tracer.in_scope(drive(&mut run, &f.io)).await;
    drop(tracer);
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    let records = trace_records(&sink);
    assert_eq!(
        named(&records, "model.call").len(),
        1,
        "the persona's keys add models"
    );
    assert!(
        named(&records, "graph.step").is_empty(),
        "the host scope keeps graphs off"
    );
    assert!(named(&records, "tool.call").is_empty());
}

#[tokio::test]
async fn only_a_host_kind_marks_the_graph_host_failed() {
    for (kind, host) in [
        (ProviderErrorKind::Host, true),
        (ProviderErrorKind::BadRequest, false),
        (ProviderErrorKind::Auth, false),
    ] {
        let model = FnModel::new("fake/m", move |_| {
            Err(ProviderError::new(
                kind,
                "host model callback failed: offline",
            ))
        });
        let tools = saving_tool(Arc::new(Mutex::new(Vec::new())));
        let f = fixture(model, tools, Conditions::new());
        let mut run = GraphRun::new(
            wf(LINEAR),
            input(&[("goal", json!("run 5k"))]),
            Limits::default(),
            &f.io,
        )
        .await
        .unwrap();
        let GraphOutcome::Failed(error) = drive(&mut run, &f.io).await else {
            panic!("the plan node fails for {kind:?}");
        };
        assert!(error.contains("host model callback failed"), "{error}");
        assert_eq!(run.host_failed(), host, "{kind:?}");
        assert!(!run.retryable(), "{kind:?}");
        let back = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
        assert_eq!(back.host_failed(), host, "{kind:?}");
    }
}

fn spending_tool(reply: ToolOutput, caps: Arc<Mutex<Vec<Option<u64>>>>) -> (Fixture, Workflow) {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |_, ctx| {
            caps.lock().unwrap().push(ctx.max_usd_micros);
            let reply = reply.clone();
            async move { Ok(reply) }
        }))
        .unwrap();
    let text = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    (fixture(planner_model(), tools, Conditions::new()), wf(text))
}

#[tokio::test]
async fn tool_node_spend_is_capped_and_charged_to_the_run() {
    let spend = troupekit_core::event::Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros: 700,
        ..Default::default()
    };
    let limits = Limits {
        run: Some(1_000),
        ..Limits::default()
    };
    let caps = Arc::new(Mutex::new(Vec::new()));
    let (f, w) = spending_tool(ToolOutput::text("ok").with_usage(spend), caps.clone());
    let mut run = GraphRun::new(w, Map::new(), limits.clone(), &f.io)
        .await
        .unwrap();
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
    assert_eq!(*caps.lock().unwrap(), [Some(1_000)]);
    assert_eq!(run.usage().cost_usd_micros, 700);
    let caps = Arc::new(Mutex::new(Vec::new()));
    let (f, w) = spending_tool(ToolOutput::error("member paused").with_usage(spend), caps);
    let mut run = GraphRun::new(w, Map::new(), limits, &f.io).await.unwrap();
    assert!(matches!(run.step(&f.io).await, GraphOutcome::Failed(_)));
    assert_eq!(
        run.usage().cost_usd_micros,
        700,
        "a failed call still charges its spend"
    );
}

#[tokio::test]
async fn tool_node_spend_is_recorded_once_per_ledger_key() {
    let spend = troupekit_core::event::Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros: 700,
        ..Default::default()
    };
    let limits = Limits {
        scope: Some(troupekit_agent::PeriodLimit {
            key: "goal:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let total = |f: &Fixture| {
        let agent = f.io.agent.clone();
        async move { agent.ledger().period_total("goal:1").await.unwrap() }
    };
    let caps = Arc::new(Mutex::new(Vec::new()));
    let (f, w) = spending_tool(ToolOutput::text("ok").with_usage(spend), caps.clone());
    let mut run = GraphRun::new(w, Map::new(), limits.clone(), &f.io)
        .await
        .unwrap();
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
    assert_eq!(total(&f).await, 700);
    let recorded = ToolOutput::text("ok")
        .with_usage(spend)
        .with_recorded_keys(vec!["goal:1".into()]);
    let (f, w) = spending_tool(recorded, caps);
    let mut run = GraphRun::new(w, Map::new(), limits, &f.io).await.unwrap();
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
    assert_eq!(
        total(&f).await,
        0,
        "the tool already recorded it in this ledger"
    );
    assert_eq!(run.usage().cost_usd_micros, 700);
}

#[tokio::test]
async fn two_graph_runs_of_one_user_never_both_spend_the_room_in_tool_nodes() {
    let gate = Arc::new(tokio::sync::Barrier::new(2));
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |_, ctx| {
            let gate = gate.clone();
            async move {
                let _ = tokio::time::timeout(Duration::from_millis(300), gate.wait()).await;
                let spent = troupekit_core::event::Usage {
                    cost_usd_micros: ctx.max_usd_micros.unwrap_or(0),
                    ..Default::default()
                };
                Ok(ToolOutput::text("spent").with_usage(spent))
            }
        }))
        .unwrap();
    let text = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    let f = fixture(planner_model(), tools, Conditions::new());
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut a = GraphRun::new(wf(text), Map::new(), limits.clone(), &f.io)
        .await
        .unwrap();
    let mut b = GraphRun::new(wf(text), Map::new(), limits.clone(), &f.io)
        .await
        .unwrap();
    let _ = tokio::join!(drive(&mut a, &f.io), drive(&mut b, &f.io));
    let total = f.io.agent.ledger().period_total("user:u").await.unwrap();
    assert!(total > 0, "the tool nodes spent nothing");
    assert!(
        total <= 1_000_000,
        "two graph runs of one user spent {total} under a cap of 1000000"
    );
    let room = troupekit_agent::budget::period_room(&limits, f.io.agent.ledger())
        .await
        .unwrap();
    assert_eq!(
        room,
        Some(1_000_000 - total),
        "a tool node hold outlived its step"
    );
}

#[tokio::test]
async fn a_failed_fan_out_still_charges_every_tool_branch() {
    let spend = |cost_usd_micros| troupekit_core::event::Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("seed", |_, _| async {
            Ok(ToolOutput::text("{}"))
        }))
        .unwrap();
    tools
        .register(FnTool::new("left", move |_, _| async move {
            Ok(ToolOutput::error("left broke").with_usage(spend(300)))
        }))
        .unwrap();
    tools
        .register(FnTool::new("right", move |_, _| async move {
            Ok(ToolOutput::error("right broke").with_usage(spend(400)))
        }))
        .unwrap();
    let text = FAN_OUT
        .replacen("tool = \"meet\"", "tool = \"left\"", 1)
        .replacen("tool = \"meet\"", "tool = \"right\"", 1);
    let f = fixture(planner_model(), tools, Conditions::new());
    let mut run = GraphRun::new(wf(&text), Map::new(), Limits::default(), &f.io)
        .await
        .unwrap();
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Failed(_)
    ));
    assert_eq!(
        run.usage().cost_usd_micros,
        700,
        "every branch that ran charges its spend"
    );
}

/// A ledger that refuses every record while `down` is set.
#[derive(Default)]
struct Downable {
    inner: troupekit_agent::InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait]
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
        if self.down.load(Ordering::SeqCst) {
            return Err(troupekit_core::error::CoreError::Store(
                "database is locked".into(),
            ));
        }
        self.inner.record(key, usage).await
    }
}

/// An agent node whose first judge's cost the ledger refuses and whose
/// second judge then pauses on budget still owes that cost: the graph
/// keeps stepping the node until the cost is recorded, and only then
/// waits on the budget.
#[tokio::test]
async fn a_budget_paused_node_that_owes_is_charged_before_the_graph_waits() {
    use troupekit_core::store::UsageLedger;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let model = Arc::new(FnModel::new("fake/m", move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            return text_reply("ok", 10);
        }
        text_reply("{\"score\": 9, \"reason\": \"fine\"}", 10)
    }));
    let pricey = Price {
        output_usd_micros_per_mtok: 1_000_000_000_000,
        ..PRICE
    };
    let ledger = Arc::new(Downable::default());
    let mut agent = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", model.clone(), PRICE)
        .with_model("pricey/m", model, pricey);
    agent.ledger = ledger.clone();
    agent.clock = Arc::new(FixedClock::new(1_000_000));
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [persona(
            "judged",
            "evals = [\"judge('Short', 5)\", \"judge('Clear', 5, 'pricey/m')\"]",
        )],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let text = "name = 'one'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'judged'\nprompt = 'One.'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    let limits = Limits {
        run: Some(1_000_000),
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let mut run = GraphRun::new(wf(text), Map::new(), limits, &io)
        .await
        .unwrap();
    assert_eq!(run.step(&io).await, GraphOutcome::Continue);
    let answered = ledger.period_total("user-1").await.unwrap();
    assert!(answered > 0);
    ledger.down.store(true, Ordering::SeqCst);
    assert!(matches!(run.step(&io).await, GraphOutcome::RetryAt { .. }));
    assert!(run.owes(), "the first judge's cost is refused");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the second judge never runs"
    );
    let out = run.step(&io).await;
    assert!(
        matches!(out, GraphOutcome::RetryAt { .. }),
        "a node that owes is stepped again, not left waiting: {out:?}"
    );
    assert!(run.owes());
    ledger.down.store(false, Ordering::SeqCst);
    let out = run.step(&io).await;
    assert_eq!(
        out,
        GraphOutcome::Waiting(PauseReason::Budget {
            limit: "run".into()
        })
    );
    assert!(!run.owes());
    assert!(ledger.period_total("user-1").await.unwrap() > answered);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "no paid call is made again"
    );
}

const LOG_CHILD: &str = "TROUPEKIT_TEST_LOG_CHILD";

/// The folder of this process's case when it is a child of `in_child`.
pub(crate) fn child_dir() -> Option<std::path::PathBuf> {
    std::env::var_os(LOG_CHILD).map(std::path::PathBuf::from)
}

/// Runs test `name` again in a process whose log goes to `dir/log`.
/// Returns the text of that log and the child's stderr.
pub(crate) fn in_child(name: &str, dir: &std::path::Path) -> (String, String) {
    in_child_at(name, dir, None)
}

/// Runs `in_child` with `TROUPEKIT_LOG` set to `level`, or unset.
pub(crate) fn in_child_at(
    name: &str,
    dir: &std::path::Path,
    level: Option<&str>,
) -> (String, String) {
    let logs = dir.join("log");
    std::fs::create_dir(&logs).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(LOG_CHILD, dir)
        .env("TROUPEKIT_LOG_DIR", &logs)
        .env_remove("TROUPEKIT_LOG");
    if let Some(level) = level {
        child.env("TROUPEKIT_LOG", level);
    }
    let out = child.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "child failed: {stderr}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    let log = std::fs::read_dir(&logs)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    (log, stderr)
}

/// A tracer that only feeds the process log.
pub(crate) fn log_only() -> troupekit_trace::Tracer {
    troupekit_trace::Tracer::builder()
        .log(troupekit_trace::LogLevel::Info)
        .build()
        .unwrap()
}

#[tokio::test]
async fn a_scope_that_only_logs_still_writes_the_graph_trace_file() {
    let Some(dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let (log, _) = in_child(
            "run::a_scope_that_only_logs_still_writes_the_graph_trace_file",
            dir.path(),
        );
        let file = std::fs::read_to_string(dir.path().join("trace.jsonl")).unwrap();
        assert!(file.contains("\"name\":\"graph.step\""), "{file}");
        assert!(log.contains("\"name\":\"graph.step\""), "{log}");
        return;
    };
    let (f, _) = linear();
    let mut run = GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("run 5k"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap();
    let file = dir.join("trace.jsonl");
    run.set_trace(
        troupekit_trace::TraceSpec::new(troupekit_trace::TraceSet::all())
            .with_file(file.to_str().unwrap()),
    );
    log_only().in_scope(drive(&mut run, &f.io)).await;
}

async fn linear_run(f: &Fixture) -> GraphRun {
    GraphRun::new(
        wf(LINEAR),
        input(&[("goal", json!("run 5k"))]),
        Limits::default(),
        &f.io,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_graph_run_without_a_scope_feeds_the_log_once() {
    let Some(dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let (log, _) = in_child_at(
            "run::a_graph_run_without_a_scope_feeds_the_log_once",
            dir.path(),
            Some("info"),
        );
        let lines: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let traces: Vec<&Value> = lines
            .iter()
            .filter(|l| l["t"] == "header" && l["name"] == "linear")
            .collect();
        assert_eq!(
            traces.len(),
            2,
            "one for the run, one for the resume: {log}"
        );
        for header in traces {
            let trace: Vec<&Value> = lines
                .iter()
                .filter(|l| l["trace"] == header["trace"])
                .collect();
            let count = |kind: &str| trace.iter().filter(|l| l["t"] == kind).count();
            assert_eq!((count("header"), count("footer")), (1, 1), "{log}");
            assert_eq!(trace.last().unwrap()["t"], "footer", "{log}");
            let steps = trace
                .iter()
                .filter(|l| l["t"] != "end" && l["name"] == "graph.step");
            assert!(steps.count() >= 2, "{log}");
        }
        return;
    };
    let (f, _) = linear();
    let mut run = linear_run(&f).await;
    let saved = run.checkpoint();
    assert_eq!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(run.state().clone())
    );
    assert!(format!("{run:?}").contains("RunLog(true)"), "{run:?}");
    assert_eq!(run, run.clone());
    let last = run.checkpoint();
    assert!(last.state.get("log").is_none(), "{}", last.state);
    drop(run);

    let (f, _) = linear();
    let mut resumed = GraphRun::from_checkpoint(&saved).unwrap();
    let out = drive(&mut resumed, &f.io).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    assert_eq!(dir.read_dir().unwrap().count(), 1, "only the log folder");
}

/// A delegate tool `name` around a member that asks `inner` once, if it has
/// one, and then answers. Output: the tool and the member's model.
fn teammate(
    name: &str,
    inner: Option<troupekit_agent::AgentTool>,
) -> (troupekit_agent::AgentTool, Arc<FnModel>) {
    let (mut tools, mut allowed, mut asks) = (ToolRegistry::new(), "", None);
    if let Some(inner) = inner {
        (allowed, asks) = ("tools = ['inner']\n", Some("inner"));
        tools.register(Arc::new(inner)).unwrap();
    }
    let model = asks_once(asks);
    let io = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
    let (file, text) = persona("helper", allowed);
    let persona = troupekit_agent::Persona::parse(&file, &text).unwrap();
    let settings = troupekit_agent::DelegateSettings::default();
    let tool =
        troupekit_agent::AgentTool::new(name, "Asks a helper.", persona, Arc::new(io), settings);
    (tool.unwrap(), model)
}

/// A model that calls `tool`, if given, until it has a result, then answers.
fn asks_once(tool: Option<&'static str>) -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", move |req| {
        let answered = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        let Some(tool) = tool.filter(|_| !answered) else {
            return text_reply("answer", 10);
        };
        let call = ContentPart::ToolCall {
            id: "c1".into(),
            name: tool.into(),
            arguments: json!({"task": "Go"}),
        };
        let mut reply = text_reply("answer", 10)?;
        reply.message = Message::new(Role::Assistant, vec![call]).unwrap();
        reply.stop = StopReason::ToolUse;
        Ok(reply)
    }))
}

/// Runs a graph whose agent node's member asks a member of its own.
async fn graph_delegates_two_members_deep() {
    let (inner, inner_model) = teammate("inner", None);
    let (middle, _) = teammate("helper", Some(inner));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(middle)).unwrap();
    let agent = SimpleIo::new(tools).with_model("fake/m", asks_once(Some("helper")), PRICE);
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [persona("writer", "tools = ['helper']\n")],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let flow = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\n\
                kind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'x'\n\
                [[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    let mut run = GraphRun::new(wf(flow), input(&[]), Limits::default(), &io)
        .await
        .unwrap();
    for _ in 0..10 {
        if run.step(&io).await != GraphOutcome::Continue {
            break;
        }
    }
    assert_eq!(inner_model.calls(), 1, "the inner member never ran");
    assert_eq!(run.status(), &GraphStatus::Done);
}

#[test]
fn a_graph_delegating_two_members_deep_fits_a_2_mib_stack_with_the_log_on() {
    let Some(_) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let (log, _) = in_child_at(
            "run::a_graph_delegating_two_members_deep_fits_a_2_mib_stack_with_the_log_on",
            dir.path(),
            Some("info"),
        );
        assert!(log.contains("\"name\":\"graph.step\""), "{log}");
        return;
    };
    let thread = std::thread::Builder::new().stack_size(2 << 20);
    let done = thread.spawn(|| {
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        let runtime = runtime.enable_all().build().unwrap();
        runtime.block_on(graph_delegates_two_members_deep());
    });
    done.unwrap().join().unwrap();
}

/// A run its step check failed is coded `max_steps`, reloaded or not.
#[tokio::test]
async fn a_run_past_max_steps_is_coded_max_steps_after_a_reload() {
    let text = "name = 'spin'\nstart = 'a'\nmax_steps = 2\n[state]\nagain = 'bool'\n[[nodes]]\n\
                id = 'a'\nkind = 'tool'\ntool = 'spin'\nwrites = 'again'\n[[nodes]]\nid = 'r'\n\
                kind = 'router'\ncondition = 'flag(again)'\n[[nodes]]\nid = 'e'\nkind = 'end'\n\
                [[edges]]\nfrom = 'a'\nto = 'r'\n[[edges]]\nfrom = 'r'\nto = 'a'\nwhen = 'true'\n\
                [[edges]]\nfrom = 'r'\nto = 'e'\nwhen = 'false'\n";
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("spin", |_, _| async {
            Ok(ToolOutput::text("true"))
        }))
        .unwrap();
    let io = SimpleGraphIo::new(
        Arc::new(SimpleIo::new(tools)),
        PersonaLoader::new(Vec::new()),
    );
    let mut run = GraphRun::new(wf(text), input(&[]), Limits::default(), &io)
        .await
        .unwrap();
    for _ in 0..10 {
        if run.step(&io).await != GraphOutcome::Continue {
            break;
        }
    }
    let max = GraphStatus::Failed {
        error: "max_steps 2 reached".into(),
    };
    assert_eq!(run.status(), &max);
    assert_eq!(run.failure_code(), "max_steps");
    let reloaded = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert_eq!(reloaded.failure_code(), "max_steps");
}

/// Runs [`LINEAR`] with every step saved, into the process log at the level
/// of `TROUPEKIT_LOG` and into a trace file, then makes one save fail.
async fn saving_run() {
    let level = LogLevel::from_env().expect("TROUPEKIT_LOG names a level");
    let file = Arc::new(MemorySink::default());
    let tracer = Tracer::builder()
        .log(level)
        .sink(file.clone())
        .build()
        .unwrap();
    let (f, _) = linear();
    let store = InMemCheckpoints::default();
    tracer
        .in_scope(async {
            let goal = input(&[("goal", json!("run 5k"))]);
            let mut run = GraphRun::new(wf(LINEAR), goal, Limits::default(), &f.io)
                .await
                .unwrap();
            store.save(run.checkpoint()).await.unwrap();
            while run.step(&f.io).await == GraphOutcome::Continue {
                store.save(run.checkpoint()).await.unwrap();
            }
            store.save(run.checkpoint()).await.unwrap();
            assert_eq!(run.status(), &GraphStatus::Done);
            store.latest(run.run_id()).await.unwrap().unwrap();
            assert!(store.save(run.checkpoint()).await.is_err());
        })
        .await;
    drop(tracer);
    let records = trace_records(&file);
    assert!(named(&records, "checkpoint.save").len() > 2, "{records:?}");
    assert_eq!(named(&records, "checkpoint.latest").len(), 1);
    let laws = named(&records, "law.check");
    for law in [
        "step_stays_within_max_steps",
        "step_keeps_model_calls_within_max_turns",
    ] {
        let found = laws.iter().any(|r| r["fields"]["law"] == law);
        assert!(found, "{law}: {records:?}");
    }
}

/// Runs `name` in a child at `level` and returns the records of its log.
fn log_records_at(name: &str, level: &str) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let (log, _) = in_child_at(name, dir.path(), Some(level));
    log.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn the_log_at_info_leaves_out_saves_and_laws_that_held() {
    if child_dir().is_some() {
        return saving_run().await;
    }
    let name = "run::the_log_at_info_leaves_out_saves_and_laws_that_held";
    let held = |records: &[Value]| {
        let laws = named(records, "law.check");
        laws.iter().filter(|r| r["fields"]["held"] == true).count()
    };
    let debug = log_records_at(name, "debug");
    assert!(named(&debug, "checkpoint.save").len() > 2, "{debug:?}");
    assert_eq!(named(&debug, "checkpoint.latest").len(), 1);
    assert!(held(&debug) > 1, "{debug:?}");
    let info = log_records_at(name, "info");
    assert!(!named(&info, "model.call").is_empty(), "{info:?}");
    let saves = named(&info, "checkpoint.save");
    assert_eq!(saves.len(), 1, "only the failed save: {info:?}");
    let failed = info
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == saves[0]["span"])
        .unwrap();
    assert_eq!(failed["level"], "error", "{failed}");
    assert_eq!(failed["err"], "step conflict", "{failed}");
    assert_eq!(failed["fields"]["reason"], "conflict", "{failed}");
    assert_eq!(named(&info, "checkpoint.latest").len(), 0, "{info:?}");
    assert_eq!(held(&info), 0, "{info:?}");
}

const ODD_NAMES: [(&str, &str); 2] = [("plan", "PLANTED plan"), ("save", "PLANTED save")];

/// The `linear` run restored from a checkpoint saved with a workflow name and
/// node ids its rules refuse.
async fn restored_odd(io: &SimpleGraphIo) -> GraphRun {
    let goal = input(&[("goal", json!("run 5k"))]);
    let new = GraphRun::new(wf(LINEAR), goal, Limits::default(), io).await;
    let mut cp = new.unwrap().checkpoint();
    let mut text = cp.state["workflow"].to_string();
    for (from, to) in ODD_NAMES {
        for field in ["id", "from", "to", "start"] {
            let (old, odd) = (format!("\"{field}\":\"{from}\""), to);
            text = text.replace(&old, &format!("\"{field}\":\"{odd}\""));
        }
        for branch in cp.state["branches"].as_array_mut().unwrap() {
            if branch["node"] == from {
                branch["node"] = json!(to);
            }
        }
    }
    cp.state["workflow"] = serde_json::from_str(&text).unwrap();
    cp.state["workflow"]["name"] = json!("PLANTED flow");
    GraphRun::from_checkpoint(&cp).unwrap()
}

#[tokio::test]
async fn the_log_names_restored_workflow_parts_only_when_they_are_valid() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::the_log_names_restored_workflow_parts_only_when_they_are_valid";
        let (log, _) = in_child_at(name, dir.path(), Some("debug"));
        assert!(!log.contains("PLANTED"), "{log}");
        for clear in [
            "\"name\":\"linear\"",
            "\"node\":\"plan\"",
            "\"node\":\"save\"",
            "\"from\":\"plan\",\"to\":\"save\"",
        ] {
            assert!(log.contains(clear), "{clear}: {log}");
        }
        return;
    };
    let (f, _) = linear();
    for mut run in [linear_run(&f).await, restored_odd(&f.io).await] {
        assert!(matches!(
            drive(&mut run, &f.io).await,
            GraphOutcome::Done(_)
        ));
    }
}

#[tokio::test]
async fn a_trace_with_content_keeps_restored_node_ids() {
    let (f, _) = linear();
    let mut run = restored_odd(&f.io).await;
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .content(true)
        .sink(sink.clone())
        .build()
        .unwrap();
    tracer.in_scope(drive(&mut run, &f.io)).await;
    let lines = sink.lines().join("\n");
    for (_, odd) in ODD_NAMES {
        assert!(lines.contains(odd), "{lines}");
    }
}

#[tokio::test]
async fn a_trace_file_with_content_keeps_a_restored_workflow_name() {
    let (f, _) = linear();
    let mut run = restored_odd(&f.io).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("trace.jsonl");
    let spec = troupekit_trace::TraceSpec::new(troupekit_trace::TraceSet::all());
    run.set_trace(spec.with_content(true).with_file(file.to_str().unwrap()));
    drive(&mut run, &f.io).await;
    let text = std::fs::read_to_string(file).unwrap();
    assert!(text.contains("\"name\":\"PLANTED flow\""), "{text}");
}

#[tokio::test]
async fn a_trace_file_without_content_withholds_a_restored_workflow_name() {
    let (f, _) = linear();
    let mut run = restored_odd(&f.io).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("trace.jsonl");
    let spec = troupekit_trace::TraceSpec::new(troupekit_trace::TraceSet::all());
    run.set_trace(spec.with_content(false).with_file(file.to_str().unwrap()));
    drive(&mut run, &f.io).await;
    let written = std::fs::read_to_string(file).unwrap();
    let limits = troupekit_trace::view::ViewLimits::default();
    let tree = troupekit_trace::view::read_jsonl(written.as_bytes(), limits).unwrap();
    assert_eq!(tree.name(), Some(""), "{written}");
    assert!(!written.contains("PLANTED"), "{written}");
}

#[tokio::test]
async fn a_checkpoint_stores_no_trace_file_of_another_ending() {
    let (f, _) = linear();
    let mut run = linear_run(&f).await;
    let spec = troupekit_trace::TraceSpec::default().with_file("notes.txt");
    run.set_trace(spec.clone());
    assert_eq!(run.trace(), Some(spec));
    let state = run.checkpoint().state;
    assert!(state["trace"]["file"].is_null(), "{}", state["trace"]);
}

#[tokio::test]
async fn a_checkpoint_loads_without_a_trace_file_of_another_ending() {
    let (f, _) = linear();
    let mut run = linear_run(&f).await;
    run.set_trace(troupekit_trace::TraceSpec::default());
    let mut cp = run.checkpoint();
    cp.state["trace"]["file"] = "notes.txt".into();
    let restored = GraphRun::from_checkpoint(&cp).unwrap();
    assert_eq!(
        restored.trace(),
        Some(troupekit_trace::TraceSpec::default())
    );
}

const ROUTED: &str = "name = 'routed'\nstart = 'pick'\n[state]\nok = 'bool'\n\
    [[nodes]]\nid = 'pick'\nkind = 'router'\ncondition = 'said(ok)'\n\
    [[nodes]]\nid = 'done'\nkind = 'end'\n\
    [[edges]]\nfrom = 'pick'\nto = 'done'\nwhen = 'go'\n";

/// A checkpoint of `run` with each `from` in its workflow replaced by `to`,
/// restored.
fn restored_with(run: &GraphRun, from: &str, to: &str) -> GraphRun {
    let mut cp = run.checkpoint();
    let text = cp.state["workflow"].to_string();
    let (from, to) = (json!(from).to_string(), json!(to).to_string());
    assert!(text.contains(&from), "{text}");
    cp.state["workflow"] = serde_json::from_str(&text.replace(&from, &to)).unwrap();
    GraphRun::from_checkpoint(&cp).unwrap()
}

/// Takes the edge of `ROUTED` under `label`, then runs `LINEAR` with its
/// tool node naming `tool`, both restored from hand-made checkpoints.
async fn run_planted_label_and_tool(label: &'static str, tool: &str) {
    let mut conditions = Conditions::new();
    conditions
        .register("said", Arc::new(move |_, _| Ok(label.to_string())))
        .unwrap();
    let saved = Arc::new(Mutex::new(Vec::new()));
    let f = fixture(planner_model(), saving_tool(saved), conditions);
    let routed = GraphRun::new(wf(ROUTED), Map::new(), Limits::default(), &f.io).await;
    let mut run = restored_with(&routed.unwrap(), "go", label);
    assert!(matches!(
        drive(&mut run, &f.io).await,
        GraphOutcome::Done(_)
    ));
    let mut run = restored_with(&linear_run(&f).await, "save_plan", tool);
    drive(&mut run, &f.io).await;
}

#[tokio::test]
async fn the_log_names_edge_labels_and_tools_only_when_they_are_valid() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::the_log_names_edge_labels_and_tools_only_when_they_are_valid";
        let (log, _) = in_child_at(name, dir.path(), Some("debug"));
        assert!(!log.contains("PLANTED"), "{log}");
        for clear in [
            "\"label\":\"go\"",
            "\"label\":\"\"",
            "\"name\":\"save_plan\"",
        ] {
            assert!(log.contains(clear), "{clear}: {log}");
        }
        return;
    };
    run_planted_label_and_tool("go", "save_plan").await;
    run_planted_label_and_tool("PLANTED label", "PLANTED tool").await;
}

#[tokio::test]
async fn a_trace_with_content_keeps_odd_edge_labels_and_tool_names() {
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .content(true)
        .sink(sink.clone())
        .build()
        .unwrap();
    tracer
        .in_scope(run_planted_label_and_tool("PLANTED label", "PLANTED tool"))
        .await;
    let lines = sink.lines().join("\n");
    for planted in ["PLANTED label", "PLANTED tool"] {
        assert!(lines.contains(planted), "{planted}: {lines}");
    }
}

fn answers_on_the_second_try() -> Fixture {
    let calls = AtomicUsize::new(0);
    let model = FnModel::new("fake/m", move |_| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let kind = ProviderErrorKind::RateLimited;
            return Err(ProviderError::new(kind, "slow down"));
        }
        text_reply(r#"{"steps": ["warm up"]}"#, 10)
    });
    let log = Arc::new(Mutex::new(Vec::new()));
    fixture(model, saving_tool(log), Conditions::new())
}

#[tokio::test]
async fn the_log_withholds_an_odd_persona_name_of_a_restored_child_run() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "run::the_log_withholds_an_odd_persona_name_of_a_restored_child_run";
        let (log, _) = in_child_at(name, dir.path(), Some("debug"));
        assert!(!log.contains("PLANTED"), "{log}");
        assert!(log.contains("\"persona\":\"planner\""), "{log}");
        return;
    };
    let f = answers_on_the_second_try();
    let mut run = linear_run(&f).await;
    let out = run.step(&f.io).await;
    assert!(matches!(out, GraphOutcome::RetryAt { .. }), "{out:?}");
    let mut cp = run.checkpoint();
    let persona = &mut cp.state["branches"][0]["at"]["run"]["spec"]["persona"];
    assert_eq!(persona, "planner");
    *persona = json!("PLANTED child");
    let mut run = GraphRun::from_checkpoint(&cp).unwrap();
    f.clock.advance(1_000);
    let out = drive(&mut run, &f.io).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
}

/// A ledger whose `hold`, period total read or `record` fails with a store
/// error while its switch is on; the rest reaches the in-memory totals.
#[derive(Default)]
pub(crate) struct Outage {
    pub(crate) inner: InMemoryLedger,
    pub(crate) holds: AtomicBool,
    pub(crate) totals: AtomicBool,
    pub(crate) records: AtomicBool,
}

fn up(down: &AtomicBool, what: &str) -> Result<(), CoreError> {
    match down.load(Ordering::SeqCst) {
        true => Err(CoreError::Store(format!("{what} is down"))),
        false => Ok(()),
    }
}

#[async_trait]
impl UsageLedger for Outage {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        up(&self.totals, "the period total")?;
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        up(&self.records, "record")?;
        self.inner.record(key, usage).await
    }

    async fn hold(&self, _: &[(&str, u64)], _: u64) -> Result<Hold, CoreError> {
        up(&self.holds, "hold")?;
        Ok(Hold::Unsupported)
    }
}

pub(crate) fn user_capped() -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    }
}

const HELD_TOOL: &str = "name = 'w'\nstart = 't'\n[state]\nx = 'string?'\n[[nodes]]\nid = 't'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 't'\nto = 'e'\n";

const TWO_HELD_TOOLS: &str = "name = 'w'\nstart = 's'\n[state]\nx = 'string?'\ny = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 't'\nkind = 'tool'\ntool = 't'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 't'\n[[edges]]\nfrom = 't'\nto = 'e'\n";

async fn outage_run(
    flow: &str,
    ledger: Arc<Outage>,
    model: Arc<FnModel>,
    tool_calls: Arc<AtomicUsize>,
    run_cap: Option<u64>,
) -> (GraphRun, SimpleGraphIo) {
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |_, _| {
            tool_calls.fetch_add(1, Ordering::SeqCst);
            async {
                let spend = Usage {
                    cost_usd_micros: 700,
                    ..Usage::default()
                };
                Ok(ToolOutput::text("ran").with_usage(spend))
            }
        }))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.ledger = ledger;
    let writer = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), writer.to_string())],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let flow = Workflow::parse("test/w.toml", flow).unwrap();
    let limits = Limits {
        run: run_cap,
        ..user_capped()
    };
    let run = GraphRun::new(flow, Map::new(), limits, &io).await.unwrap();
    (run, io)
}

fn assert_failed_with(out: &GraphOutcome, what: &str) {
    let GraphOutcome::Failed(error) = out else {
        panic!("not a failed step: {out:?}");
    };
    let text = format!("usage ledger: store error: {what} is down");
    assert_eq!(error, &text);
}

#[tokio::test]
async fn a_step_without_a_store_on_a_ledger_that_is_down_fails_and_can_be_retried() {
    for what in ["hold", "the period total"] {
        let ledger = Arc::new(Outage::default());
        let switch = match what {
            "hold" => &ledger.holds,
            _ => &ledger.totals,
        };
        switch.store(true, Ordering::SeqCst);
        let model = Arc::new(FnModel::new("fake/m", |_| text_reply("done", 10)));
        let ran = Arc::new(AtomicUsize::new(0));
        let (mut run, io) =
            outage_run(HELD_TOOL, ledger.clone(), model.clone(), ran.clone(), None).await;
        let out = run.step(&io).await;
        assert_failed_with(&out, what);
        assert!(matches!(run.status(), GraphStatus::Failed { .. }));
        assert_eq!((ran.load(Ordering::SeqCst), model.calls()), (0, 0));
        assert!(!run.ran_work() && run.retryable() && !run.owes());
        let restored = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
        assert_eq!(restored.status(), run.status());
        switch.store(false, Ordering::SeqCst);
        assert_eq!(run.step(&io).await, out, "a failed run takes no step");
        run.retry(None).unwrap();
        let again = run.step(&io).await;
        assert!(matches!(again, GraphOutcome::Done(_)), "{again:?}");
        assert_eq!(ran.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn a_step_without_a_store_runs_the_held_tool_on_a_working_ledger() {
    let model = Arc::new(FnModel::new("fake/m", |_| text_reply("done", 10)));
    let ran = Arc::new(AtomicUsize::new(0));
    let ledger = Arc::new(Outage::default());
    let (mut run, io) = outage_run(HELD_TOOL, ledger, model, ran.clone(), None).await;
    let out = run.step(&io).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_step_that_fails_on_a_hold_keeps_the_cost_the_run_owes() {
    let ledger = Arc::new(Outage::default());
    ledger.records.store(true, Ordering::SeqCst);
    let model = Arc::new(FnModel::new("fake/m", |_| text_reply("done", 10)));
    let ran = Arc::new(AtomicUsize::new(0));
    let cap = Some(10_000);
    let (mut run, io) = outage_run(TWO_HELD_TOOLS, ledger.clone(), model, ran.clone(), cap).await;
    assert_eq!(run.step(&io).await, GraphOutcome::Continue);
    assert!(run.owes(), "the refused record is owed");
    ledger.holds.store(true, Ordering::SeqCst);
    assert_failed_with(&run.step(&io).await, "hold");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert!(run.owes());
    let mut restored = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert!(restored.owes(), "the checkpoint holds the debt");
    ledger.records.store(false, Ordering::SeqCst);
    restored.step(&io).await;
    assert!(!restored.owes());
    assert_eq!(ledger.inner.usage("user:u").cost_usd_micros, 700);
}
