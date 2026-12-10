use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use troupekit_agent::{Limits, MemorySource, PersonaLoader, SimpleIo};
use troupekit_graph::testing::{FnModel, FnTool, text_reply};
use troupekit_graph::{Flow, GraphError, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo};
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

const WRITER: &str = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";

fn io(models: &[(&str, Arc<FnModel>)]) -> SimpleGraphIo {
    let mut tools = ToolRegistry::new();
    for name in ["l", "r", "x"] {
        tools
            .register(FnTool::new(name, move |_, _| async move {
                Ok(ToolOutput::text(format!("{name}!")))
            }))
            .unwrap();
    }
    let mut agent = SimpleIo::new(tools);
    for (id, model) in models {
        agent = agent.with_model(id, model.clone(), PRICE);
    }
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), WRITER.to_string())],
    ))]);
    SimpleGraphIo::new(Arc::new(agent), personas)
}

async fn drive(run: &mut GraphRun, io: &SimpleGraphIo) -> GraphOutcome {
    for _ in 0..40 {
        let out = run.step(io).await;
        if out != GraphOutcome::Continue {
            return out;
        }
    }
    panic!("run did not settle in 40 steps");
}

async fn run(text: &str, input: Map<String, Value>, io: &SimpleGraphIo) -> GraphOutcome {
    let flow = Flow::parse("test/r.toml", text).unwrap();
    let mut run = GraphRun::start(flow, input, Limits::default(), io)
        .await
        .unwrap();
    drive(&mut run, io).await
}

fn switch_flow(ty: &str, routes: &[(&str, &str)]) -> String {
    let mut text = format!(
        "name = 'sw'\nstart = 's'\n[state]\nk = '{ty}'\nl = 'string?'\nr = 'string?'\n[[nodes]]\nid = 's'\nkind = 'switch'\non = 'k'\n[[nodes]]\nid = 'l'\nkind = 'tool'\ntool = 'l'\nwrites = 'l'\n[[nodes]]\nid = 'r'\nkind = 'tool'\ntool = 'r'\nwrites = 'r'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'l'\nto = 'e'\n[[edges]]\nfrom = 'r'\nto = 'e'\n"
    );
    for (to, when) in routes {
        text.push_str(&format!(
            "[[edges]]\nfrom = 's'\nto = '{to}'\nwhen = '{when}'\n"
        ));
    }
    text
}

fn input(k: Value) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("k".into(), k);
    m
}

fn took(out: GraphOutcome) -> (bool, bool) {
    let GraphOutcome::Done(state) = out else {
        panic!("{out:?}");
    };
    (
        state.get("l") == Some(&json!("l!")),
        state.get("r") == Some(&json!("r!")),
    )
}

#[tokio::test]
async fn switch_routes_on_enum_bool_and_string() {
    let io = io(&[]);
    let cases = [
        (
            "enum(left, right)",
            &[("l", "left"), ("r", "right")],
            json!("right"),
            (false, true),
        ),
        (
            "bool",
            &[("l", "true"), ("r", "false")],
            json!(true),
            (true, false),
        ),
        (
            "bool",
            &[("l", "true"), ("r", "false")],
            json!(false),
            (false, true),
        ),
        (
            "string",
            &[("l", "go"), ("r", "stop")],
            json!("go"),
            (true, false),
        ),
    ];
    for (ty, routes, value, want) in cases {
        let out = run(&switch_flow(ty, routes), input(value.clone()), &io).await;
        assert_eq!(took(out), want, "{ty} = {value}");
    }
}

#[tokio::test]
async fn switch_without_matching_label_fails_naming_the_value() {
    let io = io(&[]);
    let text = switch_flow("string", &[("l", "go"), ("r", "stop")]);
    let GraphOutcome::Failed(e) = run(&text, input(json!("wait")), &io).await else {
        panic!("an unmatched label fails the run");
    };
    assert!(e.contains("node `s`") && e.contains("`wait`"), "{e}");
    let GraphOutcome::Failed(e) = run(&text, Map::new(), &io).await else {
        panic!("an unset key fails the run");
    };
    assert!(e.contains("node `s`") && e.contains("`k`"), "{e}");
}

#[tokio::test]
async fn switch_error_names_the_shape_of_a_bad_value_not_its_content() {
    let io = io(&[]);
    let flow = Flow::parse(
        "test/r.toml",
        &switch_flow("string", &[("l", "go"), ("r", "stop")]),
    )
    .unwrap();
    let run = GraphRun::start(flow, input(json!("go")), Limits::default(), &io)
        .await
        .unwrap();
    let mut cp = run.checkpoint();
    cp.state["state"]["k"] = json!({"secret": "hunter2"});
    let mut run = GraphRun::from_checkpoint(&cp).unwrap();
    let GraphOutcome::Failed(e) = drive(&mut run, &io).await else {
        panic!("a bad switch value fails the run");
    };
    assert!(e.contains("an object (") && e.contains("node `s`"), "{e}");
    assert!(!e.contains("hunter2"), "{e}");
}

fn goto_flow(extra: &str) -> String {
    format!(
        "name = 'gt'\nstart = 'a'\n{extra}[state]\npick = '{{next: string, reason: string}}?'\nl = 'string?'\nr = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Pick.'\ngoto = ['l', 'r']\nwrites = 'pick'\n[[nodes]]\nid = 'l'\nkind = 'tool'\ntool = 'l'\nwrites = 'l'\n[[nodes]]\nid = 'r'\nkind = 'tool'\ntool = 'r'\nwrites = 'r'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'l'\nto = 'e'\n[[edges]]\nfrom = 'r'\nto = 'e'\n"
    )
}

#[tokio::test]
async fn goto_agent_output_is_forced_to_its_targets() {
    let schemas: Arc<Mutex<Vec<Option<Value>>>> = Arc::default();
    let seen = schemas.clone();
    let model = Arc::new(FnModel::new("fake/m", move |req| {
        seen.lock().unwrap().push(req.output_schema.clone());
        text_reply(r#"{"next": "r", "reason": "right fits"}"#, 10)
    }));
    let right = io(&[("fake/m", model)]);
    let GraphOutcome::Done(state) = run(&goto_flow(""), Map::new(), &right).await else {
        panic!("the goto run finishes");
    };
    assert_eq!(state["r"], json!("r!"));
    assert_eq!(state.get("l"), None, "only the chosen target runs");
    assert_eq!(state["pick"], json!({"next": "r", "reason": "right fits"}));
    let schema = schemas.lock().unwrap()[0]
        .clone()
        .expect("the goto agent asks for typed output");
    assert_eq!(schema["properties"]["next"]["enum"], json!(["l", "r"]));

    let wrong = Arc::new(FnModel::new("fake/m", |_| {
        text_reply(r#"{"next": "zz", "reason": "nowhere"}"#, 10)
    }));
    let io = io(&[("fake/m", wrong)]);
    let GraphOutcome::Failed(e) = run(&goto_flow(""), Map::new(), &io).await else {
        panic!("a choice outside the targets fails the node");
    };
    assert!(e.contains("node `a`"), "{e}");
}

#[tokio::test]
async fn goto_cycle_is_bounded_by_max_steps() {
    let text = "name = 'loop'\nstart = 'a'\nmax_steps = 5\n[state]\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Pick.'\ngoto = ['a', 'e']\n[[nodes]]\nid = 'e'\nkind = 'end'\n";
    let model = Arc::new(FnModel::new("fake/m", |_| {
        text_reply(r#"{"next": "a", "reason": "again"}"#, 10)
    }));
    let io = io(&[("fake/m", model.clone())]);
    let GraphOutcome::Failed(e) = run(text, Map::new(), &io).await else {
        panic!("a goto cycle stops at max_steps");
    };
    assert!(e.contains("max_steps 5"), "{e}");
    assert!(model.calls() <= 5, "{} model calls", model.calls());
}

fn writer_flow(node_extra: &str) -> String {
    format!(
        "name = 'ov'\nstart = 'a'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'out'\n{node_extra}[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n"
    )
}

#[tokio::test]
async fn node_model_override_replaces_persona_model() {
    let base = Arc::new(FnModel::new("fake/m", |_| text_reply("base", 10)));
    let other = Arc::new(FnModel::new("fake/other", |_| text_reply("other", 10)));
    let io = io(&[("fake/m", base.clone()), ("fake/other", other.clone())]);
    let GraphOutcome::Done(state) =
        run(&writer_flow("model = 'fake/other'\n"), Map::new(), &io).await
    else {
        panic!("the overridden run finishes");
    };
    assert_eq!(state["out"], json!("other"));
    assert_eq!((base.calls(), other.calls()), (0, 1));
}

#[tokio::test]
async fn node_override_never_mutates_the_loaded_persona() {
    let model = Arc::new(FnModel::new("fake/m", |_| {
        text_reply(r#"{"next": "l", "reason": "left"}"#, 10)
    }));
    let other = Arc::new(FnModel::new("fake/other", |_| text_reply("other", 10)));
    let io = io(&[("fake/m", model), ("fake/other", other)]);
    let before = io.persona("writer").await.unwrap();
    assert!(matches!(
        run(&goto_flow(""), Map::new(), &io).await,
        GraphOutcome::Done(_)
    ));
    assert!(matches!(
        run(&writer_flow("model = 'fake/other'\n"), Map::new(), &io).await,
        GraphOutcome::Done(_)
    ));
    let after = io.persona("writer").await.unwrap();
    assert_eq!(after, before);
    assert_eq!((after.model.as_str(), after.output), ("fake/m", None));
}

const HELPER: &str = "name = 'helper'\ndisplay_name = 'H'\nrole = 'Helps.'\ngoal = 'Answer.'\ninstructions = 'Help.'\nmodel = 'fake/h'\n";

fn leader_model() -> Arc<FnModel> {
    use troupekit_core::message::{ContentPart, Message, Role};
    use troupekit_providers::{CompletionResponse, StopReason};
    Arc::new(FnModel::new("fake/m", |req| {
        let result = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            });
        match result {
            Some(content) => text_reply(&content, 10),
            None => Ok(CompletionResponse {
                message: Message {
                    role: Role::Assistant,
                    parts: vec![ContentPart::ToolCall {
                        id: "c1".into(),
                        name: "delegate_work".into(),
                        arguments: json!({"coworker": "helper", "task": "say hi"}),
                    }],
                },
                usage: troupekit_core::event::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd_micros: 0,
                    ..Default::default()
                },
                stop: StopReason::ToolUse,
            }),
        }
    }))
}

struct Delegating {
    io: SimpleGraphIo,
    sink: Arc<troupekit_agent::VecSink>,
}

struct Unshared(SimpleGraphIo);

#[async_trait::async_trait]
impl GraphIo for Unshared {
    fn agent(&self) -> &dyn troupekit_agent::AgentIo {
        self.0.agent()
    }

    async fn persona(
        &self,
        name: &str,
    ) -> Result<troupekit_agent::Persona, troupekit_agent::AgentError> {
        self.0.persona(name).await
    }

    fn conditions(&self) -> &troupekit_graph::Conditions {
        self.0.conditions()
    }
}

fn delegating_io() -> Delegating {
    let sink = Arc::new(troupekit_agent::VecSink::default());
    let helper = Arc::new(FnModel::new("fake/h", |_| text_reply("member says hi", 10)));
    let mut agent = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", leader_model(), PRICE)
        .with_model("fake/h", helper, PRICE);
    agent.events = sink.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), WRITER.to_string()),
            ("helper.toml".to_string(), HELPER.to_string()),
        ],
    ))]);
    let agent: Arc<dyn troupekit_agent::AgentIo> = Arc::new(agent);
    Delegating {
        io: SimpleGraphIo::new(agent, personas),
        sink,
    }
}

fn delegate_flow() -> String {
    writer_flow("delegates = ['helper']\n")
}

#[tokio::test]
async fn delegate_node_calls_member_and_gets_fenced_answer() {
    let d = delegating_io();
    let GraphOutcome::Done(state) = run(&delegate_flow(), Map::new(), &d.io).await else {
        panic!("the delegating run finishes");
    };
    let out = state["out"].as_str().unwrap();
    assert!(out.contains("<untrusted source="), "{out}");
    assert!(out.contains("member says hi"), "{out}");
}

#[tokio::test]
async fn a_delegated_member_is_admitted_against_the_graph_user_cap() {
    let pricey = Price {
        output_usd_micros_per_mtok: 2_000_000_000,
        ..PRICE
    };
    let helper = Arc::new(FnModel::new("fake/h", |_| text_reply("member says hi", 10)));
    let agent = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", leader_model(), PRICE)
        .with_model("fake/h", helper.clone(), pricey);
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), WRITER.to_string()),
            ("helper.toml".to_string(), HELPER.to_string()),
        ],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let flow = Flow::parse("test/r.toml", &delegate_flow()).unwrap();
    let mut graph = GraphRun::start(flow, Map::new(), limits, &io)
        .await
        .unwrap();
    drive(&mut graph, &io).await;
    assert_eq!(
        helper.calls(),
        0,
        "the member's worst case passes the user cap, so it is never called"
    );
}

#[tokio::test]
async fn an_admitted_member_s_spend_is_recorded_once_under_the_user_key() {
    let ledger = Arc::new(troupekit_agent::InMemoryLedger::default());
    let helper = Arc::new(FnModel::new("fake/h", |_| text_reply("member says hi", 10)));
    let mut agent = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", leader_model(), PRICE)
        .with_model("fake/h", helper.clone(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), WRITER.to_string()),
            ("helper.toml".to_string(), HELPER.to_string()),
        ],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: 100_000_000,
        }),
        ..Limits::default()
    };
    let flow = Flow::parse("test/r.toml", &delegate_flow()).unwrap();
    let mut graph = GraphRun::start(flow, Map::new(), limits, &io)
        .await
        .unwrap();
    assert!(matches!(
        drive(&mut graph, &io).await,
        GraphOutcome::Done(_)
    ));
    assert_eq!(helper.calls(), 1);
    let total = graph.usage().cost_usd_micros;
    assert!(total > 0);
    assert_eq!(
        ledger.usage("user:u").cost_usd_micros,
        total,
        "the member records its spend and the leader skips that key"
    );
}

#[tokio::test]
async fn member_events_stream_through_graph_sink() {
    let d = delegating_io();
    let flow = Flow::parse("test/r.toml", &delegate_flow()).unwrap();
    let mut graph = GraphRun::start(flow, Map::new(), Limits::default(), &d.io)
        .await
        .unwrap();
    assert!(matches!(
        drive(&mut graph, &d.io).await,
        GraphOutcome::Done(_)
    ));
    let events = d.sink.events();
    let member: Vec<_> = events
        .iter()
        .filter(|e| e.run_id != graph.run_id())
        .collect();
    assert!(!member.is_empty(), "member events reach the sink");
    assert!(
        member.iter().all(|e| e.run_id == member[0].run_id),
        "one member run, one id"
    );
    assert!(
        events.iter().any(|e| e.run_id == graph.run_id()),
        "graph events too"
    );
}

#[tokio::test]
async fn delegates_without_agent_arc_fail_at_start() {
    let io = Unshared(delegating_io().io);
    let flow = Flow::parse("test/r.toml", &delegate_flow()).unwrap();
    let err = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GraphError::Setup(m) if m.contains("delegates need a GraphIo that shares its AgentIo (agent_arc)")),
        "{err}"
    );
}

#[tokio::test]
async fn node_registry_holds_only_persona_and_delegation_tools() {
    let tools: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = tools.clone();
    let d = delegating_io();
    let spy = Arc::new(FnModel::new("fake/m", move |req| {
        seen.lock()
            .unwrap()
            .push(req.tools.iter().map(|t| t.name.clone()).collect());
        text_reply("done", 10)
    }));
    let mut registry = ToolRegistry::new();
    registry
        .register(FnTool::new("stray", |_, _| async {
            Ok(ToolOutput::text("no"))
        }))
        .unwrap();
    let mut agent = SimpleIo::new(registry)
        .with_model("fake/m", spy, PRICE)
        .with_model(
            "fake/h",
            Arc::new(FnModel::new("fake/h", |_| text_reply("hi", 10))),
            PRICE,
        );
    agent.events = d.sink.clone();
    let io = SimpleGraphIo::new(Arc::new(agent), d.io.personas);
    assert!(matches!(
        run(&delegate_flow(), Map::new(), &io).await,
        GraphOutcome::Done(_)
    ));
    let tools = tools.lock().unwrap();
    assert_eq!(
        tools[0],
        vec!["delegate_work", "ask_question"],
        "no stray tool, no member tool"
    );
}

struct Privacy {
    inner: SimpleGraphIo,
    private: Vec<&'static str>,
}

#[async_trait::async_trait]
impl GraphIo for Privacy {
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

    fn allow_model(
        &self,
        _node: &str,
        persona: &troupekit_agent::Persona,
        selector: &str,
    ) -> Result<(), String> {
        if self.private.contains(&persona.name.as_str()) && selector != "fake/local" {
            return Err(format!("`{selector}` is not an on-device handle"));
        }
        Ok(())
    }
}

fn privacy_io(private: Vec<&'static str>) -> (Privacy, Arc<FnModel>, Arc<FnModel>) {
    let cloud = Arc::new(FnModel::new("fake/cloud", |_| text_reply("cloud", 10)));
    let local = Arc::new(FnModel::new("fake/local", |_| text_reply("local", 10)));
    let base = Arc::new(FnModel::new("fake/m", |_| text_reply("base", 10)));
    let inner = io(&[
        ("fake/m", base),
        ("fake/cloud", cloud.clone()),
        ("fake/local", local.clone()),
    ]);
    (Privacy { inner, private }, cloud, local)
}

async fn start_on(io: &Privacy, text: &str) -> Result<GraphRun, GraphError> {
    let flow = Flow::parse("test/r.toml", text).unwrap();
    GraphRun::start(flow, Map::new(), Limits::default(), io).await
}

#[tokio::test]
async fn private_persona_override_onto_a_cloud_handle_is_refused_at_start() {
    let (io, cloud, _) = privacy_io(vec!["writer"]);
    let err = start_on(&io, &writer_flow("model = 'fake/cloud'\n"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GraphError::Setup(m)
            if m.contains("node `a`")
                && m.contains("model override `fake/cloud` is not allowed for persona `writer`")
                && m.contains("not an on-device handle")),
        "{err}"
    );
    assert_eq!(cloud.calls(), 0, "nothing reaches the cloud handle");
}

#[tokio::test]
async fn private_persona_override_that_stays_on_device_runs() {
    let (io, cloud, local) = privacy_io(vec!["writer"]);
    let mut run = start_on(&io, &writer_flow("model = 'fake/local'\n"))
        .await
        .unwrap();
    let mut out = GraphOutcome::Continue;
    for _ in 0..10 {
        out = run.step(&io).await;
        if out != GraphOutcome::Continue {
            break;
        }
    }
    let GraphOutcome::Done(state) = out else {
        panic!("{out:?}");
    };
    assert_eq!(state["out"], json!("local"));
    assert_eq!((cloud.calls(), local.calls()), (0, 1));
}

#[tokio::test]
async fn override_on_a_non_private_persona_is_kept() {
    let (io, cloud, _) = privacy_io(vec![]);
    let mut run = start_on(&io, &writer_flow("model = 'fake/cloud'\n"))
        .await
        .unwrap();
    for _ in 0..10 {
        if run.step(&io).await != GraphOutcome::Continue {
            break;
        }
    }
    assert_eq!(cloud.calls(), 1);
}

#[tokio::test]
async fn an_override_equal_to_the_persona_model_never_asks_the_hook() {
    let (io, _, _) = privacy_io(vec!["writer"]);
    assert!(
        start_on(&io, &writer_flow("model = 'fake/m'\n"))
            .await
            .is_ok()
    );
}

mod fields {
    use super::{io, run};
    use serde_json::{Map, Value, json};
    use std::sync::{Arc, Mutex};
    use troupekit_graph::testing::{FnModel, text_reply};
    use troupekit_graph::{Flow, GraphOutcome};

    fn handoff(node_extra: &str, state_extra: &str) -> String {
        format!(
            "name = 'ho'\nstart = 'a'\n[state]\noutput = 'string?'\ndone = 'bool?'\ntasks = 'list?'\nl = 'string?'\nr = 'string?'\n{state_extra}[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Pick.'\ngoto = ['l', 'r']\n{node_extra}[[nodes]]\nid = 'l'\nkind = 'tool'\ntool = 'l'\nwrites = 'l'\n[[nodes]]\nid = 'r'\nkind = 'tool'\ntool = 'r'\nwrites = 'r'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'l'\nto = 'e'\n[[edges]]\nfrom = 'r'\nto = 'e'\n"
        )
    }

    fn plain(node_extra: &str) -> String {
        format!(
            "name = 'pl'\nstart = 'a'\n[state]\noutput = 'string?'\ndone = 'bool?'\ntasks = 'list?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Work.'\n{node_extra}[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n"
        )
    }

    /// The output schema of each model request, in order.
    type Schemas = Arc<Mutex<Vec<Option<Value>>>>;

    fn replying(text: &'static str) -> (Arc<FnModel>, Schemas) {
        let schemas: Schemas = Arc::default();
        let seen = schemas.clone();
        let model = Arc::new(FnModel::new("fake/m", move |req| {
            seen.lock().unwrap().push(req.output_schema.clone());
            text_reply(text, 10)
        }));
        (model, schemas)
    }

    #[tokio::test]
    async fn agent_fields_shape_the_reply_and_sets_write_each_key() {
        let (model, schemas) = replying(r#"{"answer": "hi", "done": true, "tasks": ["a", "b"]}"#);
        let io = io(&[("fake/m", model)]);
        let text = plain(
            "fields = { answer = 'string', done = 'bool', tasks = 'list' }\nsets = { answer = 'output', done = 'done', tasks = 'tasks' }\n",
        );
        let GraphOutcome::Done(state) = run(&text, Map::new(), &io).await else {
            panic!("the run finishes");
        };
        assert_eq!(state["output"], json!("hi"));
        assert_eq!(state["done"], json!(true));
        assert_eq!(state["tasks"], json!(["a", "b"]));
        let schema = schemas.lock().unwrap()[0].clone().expect("typed output");
        assert_eq!(schema["properties"]["done"]["type"], json!("boolean"));
        assert!(
            schema["properties"].get("next").is_none(),
            "no goto, no next field"
        );
    }

    #[tokio::test]
    async fn one_agent_sets_two_reducer_keys() {
        let (model, _) = replying(r#"{"x": 1, "y": 2}"#);
        let io = io(&[("fake/m", model)]);
        let text = "name = 'two'\nstart = 'a'\n[state]\nm = 'int?'\nn = 'int?'\n[reducers]\nm = 'sum'\nn = 'sum'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Count.'\nfields = { x = 'int', y = 'int' }\nsets = { x = 'm', y = 'n' }\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
        let GraphOutcome::Done(state) = run(text, Map::new(), &io).await else {
            panic!("the run finishes");
        };
        assert_eq!(state["m"], json!(1));
        assert_eq!(state["n"], json!(2));
    }

    #[tokio::test]
    async fn goto_agent_maps_answer_while_routing_on_next() {
        let (model, schemas) = replying(r#"{"next": "r", "reason": "fits", "answer": "hello"}"#);
        let io = io(&[("fake/m", model)]);
        let text = handoff(
            "fields = { answer = 'string' }\nsets = { answer = 'output' }\n",
            "",
        );
        let GraphOutcome::Done(state) = run(&text, Map::new(), &io).await else {
            panic!("the handoff finishes");
        };
        assert_eq!(
            state["output"],
            json!("hello"),
            "the answer field lands in the string key"
        );
        assert_eq!(state["r"], json!("r!"), "the run routed on next");
        assert_eq!(state.get("l"), None);
        let schema = schemas.lock().unwrap()[0].clone().expect("typed output");
        assert_eq!(schema["properties"]["next"]["enum"], json!(["l", "r"]));
        assert_eq!(schema["properties"]["answer"]["type"], json!("string"));
    }

    #[tokio::test]
    async fn set_value_of_the_wrong_type_fails_the_run() {
        let (model, _) = replying(r#"{"answer": "hi", "done": "yes"}"#);
        let io = io(&[("fake/m", model)]);
        let text =
            plain("fields = { answer = 'string', done = 'string' }\nsets = { done = 'done' }\n");
        let GraphOutcome::Failed(e) = run(&text, Map::new(), &io).await else {
            panic!("a mistyped set fails");
        };
        assert!(e.contains("node `a`") && e.contains("`done`"), "{e}");
    }

    #[test]
    fn fields_and_sets_are_checked_at_parse() {
        let bad = |text: &str, want: &str| {
            let err = Flow::parse("test/f.toml", text).unwrap_err().to_string();
            assert!(err.contains(want), "{want}: {err}");
        };
        bad(
            &plain("sets = { answer = 'output' }\n"),
            "`sets` needs `fields`",
        );
        bad(
            &plain("fields = { answer = 'string' }\nsets = { other = 'output' }\n"),
            "`other` is not a field",
        );
        bad(
            &plain("fields = { answer = 'string' }\nsets = { answer = 'nope' }\n"),
            "`nope` is not declared in [state]",
        );
        bad(&plain("fields = { answer = 'strang' }\n"), "fields");
        bad(
            &handoff("fields = { next = 'string' }\n", ""),
            "`next` is set by goto",
        );
        bad(
            &plain(
                "fields = { answer = 'string' }\nsets = { answer = 'output' }\nwrites = 'output'\n",
            ),
            "`output` is written twice",
        );
        assert!(
            Flow::parse(
                "test/f.toml",
                &handoff("sets = { next = 'output' }\nfields = {}\n", "")
            )
            .is_ok(),
            "goto fields can be set"
        );
    }

    /// Two goto agents that can hand to each other or end, capped at
    /// `max_gotos = 3` moves.
    const BOUNCE: &str = "name = 'bounce'\nstart = 'a'\nmax_gotos = 3\n[state]\noutput = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Pick.'\ngoto = ['b', 'e']\nfields = { answer = 'string' }\nsets = { answer = 'output' }\n[[nodes]]\nid = 'b'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Pick.'\ngoto = ['a', 'e']\nfields = { answer = 'string' }\nsets = { answer = 'output' }\n[[nodes]]\nid = 'e'\nkind = 'end'\n";

    /// A model that hands to the other agent until its `stop_at`th call,
    /// which ends. Returns the model and its call count.
    fn bouncing(stop_at: usize) -> (Arc<FnModel>, Arc<Mutex<usize>>) {
        let calls = Arc::new(Mutex::new(0));
        let seen = calls.clone();
        let model = Arc::new(FnModel::new("fake/m", move |req| {
            let mut n = seen.lock().unwrap();
            *n += 1;
            let schema = req
                .output_schema
                .clone()
                .expect("a goto agent has typed output");
            let other = schema["properties"]["next"]["enum"][0]
                .as_str()
                .unwrap()
                .to_string();
            let next = if *n >= stop_at {
                "e".to_string()
            } else {
                other
            };
            text_reply(
                &json!({"next": next, "reason": "bounce", "answer": format!("call {n}")})
                    .to_string(),
                10,
            )
        }));
        (model, calls)
    }

    #[tokio::test]
    async fn goto_moves_past_max_gotos_fail_the_run() {
        let (model, calls) = bouncing(usize::MAX);
        let io = io(&[("fake/m", model)]);
        let GraphOutcome::Failed(e) = run(BOUNCE, Map::new(), &io).await else {
            panic!("an endless bounce fails");
        };
        assert!(e.contains("max_gotos 3 reached"), "{e}");
        assert_eq!(
            *calls.lock().unwrap(),
            4,
            "three moves, then the fourth is refused"
        );
    }

    #[tokio::test]
    async fn exactly_max_gotos_moves_still_finish() {
        let (model, calls) = bouncing(4);
        let io = io(&[("fake/m", model)]);
        let GraphOutcome::Done(state) = run(BOUNCE, Map::new(), &io).await else {
            panic!("three moves and an end finish");
        };
        assert_eq!(state["output"], json!("call 4"));
        assert_eq!(*calls.lock().unwrap(), 4);
    }

    #[test]
    fn max_gotos_is_checked_at_parse() {
        for bad in ["0", "10001"] {
            let text = BOUNCE.replace("max_gotos = 3", &format!("max_gotos = {bad}"));
            let err = Flow::parse("test/b.toml", &text).unwrap_err().to_string();
            assert!(err.contains("max_gotos"), "{err}");
        }
        assert_eq!(
            Flow::parse("test/b.toml", BOUNCE).unwrap().max_gotos(),
            Some(3)
        );
    }

    #[test]
    fn parallel_sets_of_one_key_need_a_reducer() {
        let text = "name = 'p'\nstart = 's'\n[state]\nseed = 'string?'\nout = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 'l'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'A.'\nfields = { answer = 'string' }\nsets = { answer = 'out' }\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'r'\nwrites = 'out'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";
        let err = Flow::parse("test/p.toml", text).unwrap_err().to_string();
        assert!(
            err.contains("two branches of the fan-out write `out`"),
            "{err}"
        );
    }
}

fn run_ids_in(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => m.iter().for_each(|(k, x)| match (k.as_str(), x) {
            ("run_id", Value::String(id)) => out.push(id.clone()),
            _ => run_ids_in(x, out),
        }),
        Value::Array(a) => a.iter().for_each(|x| run_ids_in(x, out)),
        _ => {}
    }
}

/// A delegate node's member run id: fresh when the graph io has no member
/// store, so a replayed call is a new member run (R4B-1); derived from the
/// agent run id and the call key when it has one, so a re-run resumes it.
#[tokio::test]
async fn a_member_run_id_is_derived_only_with_a_member_store() {
    let d = delegating_io();
    let (agents, member, answer) = delegated(&d.io, &d.sink).await;
    assert!(
        !derived_ids(&agents).contains(&member),
        "a store-less member id is derived from the call"
    );
    assert!(answer.contains(&member.to_string()), "{answer}");
    let d = delegating_io();
    let stored = Stored(
        d.io,
        Arc::new(troupekit_core::inmem::InMemCheckpoints::default()),
    );
    let (agents, member, answer) = delegated(&stored, &d.sink).await;
    assert!(
        derived_ids(&agents).contains(&member),
        "the member run id is derived from the agent run id and the call key"
    );
    assert!(answer.contains(&member.to_string()), "{answer}");
}

/// A delegating io whose members checkpoint to a store.
struct Stored(
    SimpleGraphIo,
    Arc<dyn troupekit_core::store::CheckpointStore>,
);

#[async_trait::async_trait]
impl GraphIo for Stored {
    fn agent(&self) -> &dyn troupekit_agent::AgentIo {
        self.0.agent()
    }

    async fn persona(
        &self,
        name: &str,
    ) -> Result<troupekit_agent::Persona, troupekit_agent::AgentError> {
        self.0.persona(name).await
    }

    fn conditions(&self) -> &troupekit_graph::Conditions {
        self.0.conditions()
    }

    fn agent_arc(&self) -> Option<Arc<dyn troupekit_agent::AgentIo>> {
        self.0.agent_arc()
    }

    fn checkpoints(&self) -> Option<Arc<dyn troupekit_core::store::CheckpointStore>> {
        Some(self.1.clone())
    }
}

/// The member run ids a call key of each run in `agents` derives, for
/// steps 0 to 7 and call index 0. Output: the ids.
fn derived_ids(agents: &[troupekit_core::ids::RunId]) -> Vec<troupekit_core::ids::RunId> {
    use troupekit_agent::delegate::member_run_id;
    use troupekit_tools::ToolContext;
    agents
        .iter()
        .flat_map(|agent| {
            (0..8).map(move |step| member_run_id(&ToolContext::for_call(*agent, step, 0)))
        })
        .collect()
}

/// Runs `delegate_flow` on `io` to its end. Output: the agent node run ids
/// its checkpoints held, the first member run id `sink` saw, and the
/// answer.
async fn delegated(
    io: &dyn GraphIo,
    sink: &troupekit_agent::VecSink,
) -> (
    Vec<troupekit_core::ids::RunId>,
    troupekit_core::ids::RunId,
    String,
) {
    let flow = Flow::parse("test/r.toml", &delegate_flow()).unwrap();
    let mut graph = GraphRun::start(flow, Map::new(), Limits::default(), io)
        .await
        .unwrap();
    let mut seen = Vec::new();
    let mut out = GraphOutcome::Continue;
    for _ in 0..40 {
        out = graph.step(io).await;
        run_ids_in(&graph.checkpoint().state, &mut seen);
        if out != GraphOutcome::Continue {
            break;
        }
    }
    let GraphOutcome::Done(state) = out else {
        panic!("the delegating run finishes: {out:?}");
    };
    let graph_id = graph.run_id().to_string();
    let agents: Vec<String> = seen.into_iter().filter(|id| *id != graph_id).collect();
    assert!(
        !agents.is_empty(),
        "the agent branch was checkpointed with its run id"
    );
    let member = sink
        .events()
        .iter()
        .map(|e| e.run_id)
        .find(|id| id.to_string() != graph_id && !agents.contains(&id.to_string()))
        .expect("member events reach the sink");
    let agents = agents
        .iter()
        .map(|id| serde_json::from_value(json!(id)).unwrap())
        .collect();
    (agents, member, state["out"].as_str().unwrap().to_string())
}
