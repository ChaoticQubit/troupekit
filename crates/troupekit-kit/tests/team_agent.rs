use crate::common::{calc_model, echo_model, greeter};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use troupekit::{Agent, AsTool, KitError, Storage, TeamMode, Tool, ToolContext};
use troupekit_agent::{Limits, PeriodLimit};
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore};
use troupekit_graph::testing::{FnModel, text_reply};
use troupekit_providers::{CompletionResponse, Model, StopReason};

fn call_then_answer(tool: &'static str, args: Value) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |req| {
        let result = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            });
        match result {
            Some(content) => text_reply(&format!("Lead got: {content}"), 10),
            None => Ok(CompletionResponse {
                message: Message::new(
                    Role::Assistant,
                    vec![ContentPart::ToolCall {
                        id: "c1".into(),
                        name: tool.into(),
                        arguments: args.clone(),
                    }],
                )
                .unwrap(),
                usage: Usage {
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

fn member(name: &str) -> Agent {
    Agent::new(name)
        .instructions("Answer the task.")
        .role("A researcher.")
        .goal("Find facts.")
        .model("fake/m")
        .model_client(echo_model())
}

fn lead(model: Arc<dyn Model>) -> Agent {
    Agent::new("lead")
        .instructions("Lead the work.")
        .model("fake/m")
        .model_client(model)
}

fn config_message(err: KitError) -> String {
    match err {
        KitError::Config { message, .. } => message,
        other => panic!("expected a config error, got {other:?}"),
    }
}

#[tokio::test]
async fn agent_tool_in_one_line() {
    let model = call_then_answer("researcher", json!({"task": "find facts"}));
    let built = lead(model)
        .agent_tool(member("researcher"))
        .build()
        .await
        .unwrap();
    assert_eq!(built.persona().tools, ["researcher"]);
    let out = built.run_with("Go").await.unwrap();
    assert!(out.text().starts_with("Lead got: "), "{}", out.text());
    assert!(
        out.text().contains("Hello! You said: find facts"),
        "{}",
        out.text()
    );
    assert_eq!(out.member_runs().len(), 1);
    assert_ne!(out.member_runs()[0], out.run_id());
    assert!(greeter().build().await.unwrap().persona().tools.is_empty());
}

#[tokio::test]
async fn built_agent_is_a_tool() {
    let built = greeter().build().await.unwrap();
    assert_eq!(built.spec().name, "greeter");
    assert_eq!(built.spec().schema["required"], json!(["task"]));
    let ctx = ToolContext::for_call(RunId::new(), 1, 0);
    let out = built.call(json!({"task": "hi"}), &ctx).await.unwrap();
    assert!(!out.is_error, "{}", out.content);
    let reply: Value = serde_json::from_str(&out.content).unwrap();
    assert!(reply["member_run_id"].is_string());
    let answer = reply["answer"].as_str().unwrap();
    assert!(answer.contains("Hello! You said: hi"), "{answer}");
    let model = call_then_answer("greeter", json!({"task": "say hi"}));
    let leader = lead(model).tool(built.clone()).build().await.unwrap();
    assert_eq!(leader.persona().tools, ["greeter"]);
    let text = leader.run("Go").await.unwrap();
    assert!(text.contains("Hello! You said: say hi"), "{text}");
    let arc = built.into_arc();
    assert_eq!(arc.spec().name, "greeter");
}

#[tokio::test]
async fn delegates_adds_delegate_work_and_ask_question() {
    let model = call_then_answer(
        "delegate_work",
        json!({"coworker": "checker", "task": "check facts"}),
    );
    let built = lead(model)
        .delegates([member("researcher"), member("checker")])
        .build()
        .await
        .unwrap();
    assert_eq!(built.persona().tools, ["delegate_work", "ask_question"]);
    let out = built.run_with("Go").await.unwrap();
    assert!(
        out.text().contains("Hello! You said: check facts"),
        "{}",
        out.text()
    );
    assert_eq!(out.member_runs().len(), 1);
    let again = built.run_with("Go").await.unwrap();
    assert_ne!(again.member_runs(), out.member_runs());
    let twice = lead(echo_model())
        .delegates([member("researcher"), member("researcher")])
        .build()
        .await
        .unwrap_err();
    assert!(format!("{twice}").contains("listed twice"), "{twice}");
    let empty = lead(echo_model())
        .delegates(Vec::<Agent>::new())
        .build()
        .await
        .unwrap_err();
    assert!(format!("{empty}").contains("empty"), "{empty}");
    let clash = lead(echo_model())
        .agent_tool(member("researcher"))
        .agent_tool(member("researcher"))
        .build()
        .await
        .unwrap_err();
    assert!(format!("{clash}").contains("researcher"), "{clash}");
}

#[tokio::test]
async fn graph_refuses_agent_with_members() {
    let leader = lead(echo_model()).agent_tool(member("researcher"));
    let err = troupekit::Graph::new("g")
        .agent("lead", leader)
        .build()
        .await
        .unwrap_err();
    let message = format!("{err}");
    assert!(
        message.contains("agent tools, delegates, members or handoffs"),
        "{message}"
    );
}

#[tokio::test]
async fn batch_returns_results_in_input_order() {
    let built = greeter().build().await.unwrap();
    let results = built.batch(["a", "b", "c", "d"], 2).await.unwrap();
    let texts: Vec<String> = results
        .into_iter()
        .map(|r| r.unwrap().text().to_string())
        .collect();
    assert_eq!(
        texts,
        [
            "Hello! You said: a",
            "Hello! You said: b",
            "Hello! You said: c",
            "Hello! You said: d"
        ]
    );
    assert!(built.batch(Vec::<&str>::new(), 2).await.unwrap().is_empty());
    let zero = built.batch(["a"], 0).await.unwrap_err();
    assert!(config_message(zero).contains("concurrency"));
    let many = built.batch(["a"], 65).await.unwrap_err();
    assert!(config_message(many).contains("concurrency"));
}

#[tokio::test]
async fn batch_concurrency_cap_holds() {
    let live = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (l, p) = (live.clone(), peak.clone());
    let slow = troupekit::tool("add", "Adds slowly", move |x: crate::common::AddArgs| {
        let (l, p) = (l.clone(), p.clone());
        async move {
            let now = l.fetch_add(1, Ordering::SeqCst) + 1;
            p.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            l.fetch_sub(1, Ordering::SeqCst);
            x.a + x.b
        }
    });
    let built = Agent::new("calc")
        .instructions("Add.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(slow)
        .build()
        .await
        .unwrap();
    let results = built
        .batch(["1", "2", "3", "4", "5", "6"], 2)
        .await
        .unwrap();
    assert_eq!(results.len(), 6);
    assert!(
        results
            .iter()
            .all(|r| r.as_ref().unwrap().text() == "The sum is 42")
    );
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

fn durable_calc(store: Arc<InMemCheckpoints>) -> Agent {
    Agent::new("calc")
        .instructions("Add.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(crate::common::add_tool())
        .checkpoints(Storage::custom(store))
}

#[tokio::test]
async fn agent_history_and_fork() {
    let store = Arc::new(InMemCheckpoints::with_history());
    let built = durable_calc(store.clone()).build().await.unwrap();
    let out = built.run_with("Add 2 and 40").await.unwrap();
    let history = built.history(out.run_id()).await.unwrap();
    assert!(history.len() >= 3, "{}", history.len());
    assert!(history.windows(2).all(|w| w[0].step + 1 == w[1].step));
    let first = history[0].step;
    let child = built.fork(out.run_id(), first).await.unwrap();
    assert_ne!(child, out.run_id());
    let links = store.forks(out.run_id()).await.unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].child(), child);
    assert_eq!(links[0].parent_step(), first);
    assert_eq!(built.resume(child).await.unwrap(), "The sum is 42");
    let past = built.fork(out.run_id(), 10_000).await.unwrap_err();
    assert!(config_message(past).contains("no checkpoint at step"));
    let memory = greeter().build().await.unwrap();
    let none = memory.history(out.run_id()).await.unwrap_err();
    assert!(config_message(none).contains("Storage::sqlite"));
}

#[tokio::test]
async fn continue_from_message() {
    let store = Arc::new(InMemCheckpoints::with_history());
    let built = durable_calc(store.clone()).build().await.unwrap();
    let out = built.run_with("Add 2 and 40").await.unwrap();
    assert_eq!(out.messages().len(), 4);
    let next = built
        .continue_from(out.run_id(), 3, "And again?")
        .await
        .unwrap();
    assert_ne!(next.run_id(), out.run_id());
    assert_eq!(next.messages()[..3], out.messages()[..3]);
    assert_eq!(next.messages()[3].text_content(), "And again?");
    assert_eq!(next.text(), "The sum is 42");
    let links = store.forks(out.run_id()).await.unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].child(), next.run_id());
    let inside = built.continue_from(out.run_id(), 2, "x").await.unwrap_err();
    assert!(
        format!("{inside}").contains("user or tool message"),
        "{inside}"
    );
    let two = vec![
        Message::text(Role::User, "a"),
        Message::text(Role::User, "b"),
    ];
    let err = built.continue_from(out.run_id(), 3, two).await.unwrap_err();
    assert!(config_message(err).contains("at most one message"));
}

#[tokio::test]
async fn continue_from_and_fork_refuse_another_agents_run() {
    let store = Arc::new(InMemCheckpoints::with_history());
    let built = durable_calc(store.clone()).build().await.unwrap();
    let out = built.run_with("Add 2 and 40").await.unwrap();
    let other = Agent::new("other")
        .instructions("Add.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(crate::common::add_tool())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let err = other
        .continue_from(out.run_id(), 3, "And again?")
        .await
        .unwrap_err();
    assert!(config_message(err).contains("started by agent `calc`"));
    let first = built.history(out.run_id()).await.unwrap()[0].step;
    let err = other.fork(out.run_id(), first).await.unwrap_err();
    assert!(config_message(err).contains("started by agent `calc`"));
    assert!(store.forks(out.run_id()).await.unwrap().is_empty());
}

#[tokio::test]
async fn history_refuses_another_agents_run() {
    let store = Arc::new(InMemCheckpoints::with_history());
    let built = durable_calc(store.clone()).build().await.unwrap();
    let out = built.run_with("Add 2 and 40").await.unwrap();
    let other = Agent::new("other")
        .instructions("Add.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(crate::common::add_tool())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let err = other.history(out.run_id()).await.unwrap_err();
    assert!(config_message(err).contains("started by agent `calc`"));
    assert!(other.history(RunId::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn continue_from_keeps_the_persona_budget() {
    let store = Arc::new(InMemCheckpoints::with_history());
    let built = durable_calc(store.clone()).build().await.unwrap();
    let out = built.run_with("Add 2 and 40").await.unwrap();
    let capped = Agent::from_toml(
        "name = \"calc\"\ndisplay_name = \"Calc\"\nrole = \"Adds.\"\ngoal = \"A sum.\"\ninstructions = \"Add.\"\nmodel = \"fake/m\"\ntools = [\"add\"]\nbudget = { call_usd = 0.05, run_usd = 0.5 }\n",
    )
    .model_client(calc_model())
    .tool(crate::common::add_tool())
    .checkpoints(Storage::custom(store.clone()))
    .build()
    .await
    .unwrap();
    let next = capped
        .continue_from(out.run_id(), 3, "And again?")
        .await
        .unwrap();
    let cp = store.latest(next.run_id()).await.unwrap().unwrap();
    let run = troupekit_agent::AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(run.limits().run, Some(500_000));
    assert_eq!(run.limits().call, Some(50_000));
}

fn counted_echo(count: Arc<AtomicUsize>) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |req| {
        count.fetch_add(1, Ordering::SeqCst);
        let asked = req
            .messages
            .last()
            .map(|m| m.text_content())
            .unwrap_or_default();
        text_reply(&format!("Hello! You said: {asked}"), 10)
    }))
}

fn team_agent(name: &str, model: Arc<dyn Model>) -> Agent {
    Agent::new(name)
        .instructions("Do the work.")
        .model("fake/m")
        .model_client(model)
}

fn delegate_then_answer() -> Arc<dyn Model> {
    counted_manager(Arc::new(AtomicUsize::new(0)))
}

/// A manager model that delegates to `tech` once, then answers with the
/// tool result, adding one to `count` on every call it is sent.
/// Output: the model.
fn counted_manager(count: Arc<AtomicUsize>) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |req| {
        count.fetch_add(1, Ordering::SeqCst);
        let result = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            });
        match result {
            Some(content) => text_reply(&format!("Manager got: {content}"), 10),
            None => Ok(CompletionResponse {
                message: Message::new(
                    Role::Assistant,
                    vec![ContentPart::ToolCall {
                        id: "c1".into(),
                        name: "delegate_work".into(),
                        arguments: json!({"coworker": "tech", "task": "check the cable"}),
                    }],
                )
                .unwrap(),
                usage: Usage {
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

fn team_config(err: KitError) -> String {
    match err {
        KitError::Config { message, .. } => message,
        other => panic!("expected a config error, got {other:?}"),
    }
}

#[tokio::test]
async fn members_route_in_one_line() {
    let (billing, tech) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let router = Arc::new(FnModel::new("fake/m", |_req| {
        text_reply(r#"{"next":"tech","reason":"broken device"}"#, 10)
    }));
    let built = team_agent("desk", router)
        .members(
            [
                team_agent("billing", counted_echo(billing.clone())),
                team_agent("tech", counted_echo(tech.clone())),
            ],
            TeamMode::Route,
        )
        .build()
        .await
        .unwrap();
    let out = built.run_with("My laptop broke").await.unwrap();
    assert!(
        out.text().starts_with("Hello! You said: "),
        "{}",
        out.text()
    );
    assert!(out.text().contains("My laptop broke"), "{}", out.text());
    assert_eq!(tech.load(Ordering::SeqCst), 1);
    assert_eq!(billing.load(Ordering::SeqCst), 0);
    assert_eq!(out.model_calls(), 0);
    assert_eq!(out.messages().len(), 2);
    assert!(out.member_runs().is_empty());
    let plain = team_agent("desk", counted_echo(Arc::new(AtomicUsize::new(0))))
        .build()
        .await
        .unwrap();
    assert_eq!(plain.run("hi").await.unwrap(), "Hello! You said: hi");
}

fn counted_reply(count: Arc<AtomicUsize>, reply: &'static str) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |_req| {
        count.fetch_add(1, Ordering::SeqCst);
        text_reply(reply, 10)
    }))
}

#[tokio::test]
async fn handoffs_in_one_line() {
    let (desk, billing, tech) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let to_tech = r#"{"next":"tech","reason":"hardware","answer":""}"#;
    let fixed = r#"{"next":"end","reason":"done","answer":"Replace the screen."}"#;
    let built = team_agent("desk", counted_reply(desk.clone(), to_tech))
        .handoffs([
            team_agent("billing", counted_reply(billing.clone(), fixed)),
            team_agent("tech", counted_reply(tech.clone(), fixed)),
        ])
        .build()
        .await
        .unwrap();
    let out = built.run_with("My laptop broke").await.unwrap();
    assert_eq!(out.text(), "Replace the screen.");
    assert_eq!(desk.load(Ordering::SeqCst), 1);
    assert_eq!(tech.load(Ordering::SeqCst), 1);
    assert_eq!(billing.load(Ordering::SeqCst), 0);
    assert_eq!(out.messages().len(), 2);
    let both = team_agent("desk", counted_reply(desk.clone(), to_tech))
        .handoffs([team_agent("tech", counted_reply(tech.clone(), fixed))])
        .members(
            [team_agent("billing", counted_reply(billing, fixed))],
            TeamMode::Route,
        )
        .build()
        .await;
    let message = team_config(both.expect_err("members and handoffs together"));
    assert!(
        message.contains("members or handoffs, not both"),
        "{message}"
    );
}

/// A store that keeps everything in `inner` and records which runs it
/// saved and how many branch writes it kept.
struct Recording {
    inner: InMemCheckpoints,
    runs: std::sync::Mutex<std::collections::BTreeSet<RunId>>,
    branch_saves: AtomicUsize,
}

impl Recording {
    fn new() -> Arc<Recording> {
        Arc::new(Recording {
            inner: InMemCheckpoints::with_history(),
            runs: std::sync::Mutex::default(),
            branch_saves: AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl CheckpointStore for Recording {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.runs.lock().unwrap().insert(cp.run_id);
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
        self.branch_saves.fetch_add(1, Ordering::SeqCst);
        self.inner.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.inner.branch_writes(run_id, step).await
    }
    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.inner.drop_branch_writes(run_id, below).await
    }
}

#[tokio::test]
async fn a_broadcast_team_keeps_each_finished_member_before_the_step_ends() {
    let (a, b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let store = Recording::new();
    let built = team_agent("lead", echo_model())
        .checkpoints(Storage::custom(store.clone()))
        .members(
            [
                team_agent("billing", counted_echo(a.clone())),
                team_agent("tech", counted_echo(b.clone())),
            ],
            TeamMode::Broadcast,
        )
        .build()
        .await
        .unwrap();
    built.run_with("Refund my order").await.unwrap();
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (1, 1));
    assert!(
        store.branch_saves.load(Ordering::SeqCst) >= 2,
        "each parallel member's result is kept, so a crash never pays for it again"
    );
}

#[tokio::test]
async fn a_coordinate_team_checkpoints_its_delegated_member_in_the_team_store() {
    let tech = Arc::new(AtomicUsize::new(0));
    let store = Recording::new();
    let built = team_agent("manager", delegate_then_answer())
        .checkpoints(Storage::custom(store.clone()))
        .members(
            [team_agent("tech", counted_echo(tech.clone()))],
            TeamMode::Coordinate,
        )
        .build()
        .await
        .unwrap();
    let out = built.run_with("Fix my network").await.unwrap();
    assert_eq!(tech.load(Ordering::SeqCst), 1);
    let runs = store.runs.lock().unwrap().clone();
    assert!(runs.contains(&out.run_id()), "{runs:?}");
    assert!(
        runs.iter().any(|r| *r != out.run_id()),
        "the member's run checkpoints to the team store, so it resumes after a restart: {runs:?}"
    );
}

#[tokio::test]
async fn stream_refuses_a_team_agent_instead_of_running_its_leader_alone() {
    let tech = Arc::new(AtomicUsize::new(0));
    let lead = Arc::new(AtomicUsize::new(0));
    let built = team_agent("manager", counted_echo(lead.clone()))
        .manages([team_agent("tech", counted_echo(tech.clone()))])
        .build()
        .await
        .unwrap();
    let err = built.stream("Fix my network").await.unwrap_err();
    assert!(team_config(err).contains("team agent"));
    assert_eq!(lead.load(Ordering::SeqCst), 0, "the leader never ran alone");
    assert_eq!(tech.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn manages_runs_hierarchical_crew() {
    let tech = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(InMemCheckpoints::with_history());
    let built = team_agent("manager", delegate_then_answer())
        .checkpoints(Storage::custom(store.clone()))
        .manages([team_agent("tech", counted_echo(tech.clone()))])
        .build()
        .await
        .unwrap();
    let out = built.run_with("Fix my network").await.unwrap();
    assert!(out.text().starts_with("Manager got: "), "{}", out.text());
    assert!(
        out.text().contains("Hello! You said: check the cable"),
        "{}",
        out.text()
    );
    assert_eq!(tech.load(Ordering::SeqCst), 1);
    assert_eq!(built.resume(out.run_id()).await.unwrap(), out.text());
    let history = built.history(out.run_id()).await.unwrap_err();
    assert!(team_config(history).contains("team agent"));
    let two = vec![
        Message::text(Role::User, "a"),
        Message::text(Role::User, "b"),
    ];
    let err = built.run_with(two).await.unwrap_err();
    assert!(team_config(err).contains("one user text"));
}

#[tokio::test]
async fn members_tasks_loops_until_done() {
    let passes = Arc::new(AtomicUsize::new(0));
    let count = passes.clone();
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let saw = seen.clone();
    let leader = Arc::new(FnModel::new("fake/m", move |req| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            text_reply(
                r#"{"done":false,"tasks":["check the tax"],"finished":["the bill is 40 dollars"],"answer":""}"#,
                10,
            )
        } else {
            let asked: String = req.messages.iter().map(|m| m.text_content()).collect();
            *saw.lock().unwrap() = asked;
            text_reply(
                r#"{"done":true,"tasks":[],"finished":["the tax is 4 dollars"],"answer":"All settled."}"#,
                10,
            )
        }
    }));
    let member = Arc::new(AtomicUsize::new(0));
    let built = team_agent("lead", leader)
        .members(
            [team_agent("billing", counted_echo(member.clone()))],
            TeamMode::Tasks,
        )
        .build()
        .await
        .unwrap();
    let out = built.run_with("Sort out my account").await.unwrap();
    assert_eq!(out.text(), "All settled.");
    assert_eq!(passes.load(Ordering::SeqCst), 2);
    assert_eq!(member.load(Ordering::SeqCst), 0);
    let second = seen.lock().unwrap().clone();
    assert!(second.contains("the bill is 40 dollars"), "{second}");
    assert!(second.contains("check the tax"), "{second}");
    let stuck_passes = Arc::new(AtomicUsize::new(0));
    let stuck_count = stuck_passes.clone();
    let stuck = Arc::new(FnModel::new("fake/m", move |_req| {
        stuck_count.fetch_add(1, Ordering::SeqCst);
        text_reply(
            r#"{"done":false,"tasks":["more"],"finished":[],"answer":""}"#,
            10,
        )
    }));
    let looping = team_agent("lead", stuck)
        .members(
            [team_agent("billing", counted_echo(member))],
            TeamMode::Tasks,
        )
        .build()
        .await
        .unwrap();
    let err = looping.run_with("Never done").await.unwrap_err();
    assert!(
        matches!(&err, KitError::Failed { reason, .. } if reason.contains("last pass")),
        "{err}"
    );
    assert_eq!(
        stuck_passes.load(Ordering::SeqCst),
        5,
        "a leader never done runs max_iterations passes"
    );
}

#[tokio::test]
async fn team_build_refusals() {
    let echo0 = || counted_echo(Arc::new(AtomicUsize::new(0)));
    let none = team_agent("lead", echo0()).members(Vec::<Agent>::new(), TeamMode::Route);
    assert!(team_config(none.build().await.unwrap_err()).contains("1 to 32 members"));
    let limited = team_agent("a", echo0()).limits(Limits {
        run: Some(5),
        ..Limits::default()
    });
    let own = team_agent("lead", echo0()).members([limited], TeamMode::Broadcast);
    let message = team_config(own.build().await.unwrap_err());
    assert!(
        message.contains("member `a` sets its own limits"),
        "{message}"
    );
    assert!(message.contains("on the leader"), "{message}");
    let stored = team_agent("a", echo0())
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())));
    let own = team_agent("lead", echo0()).members([stored], TeamMode::Route);
    let message = team_config(own.build().await.unwrap_err());
    assert!(
        message.contains("member `a` sets its own checkpoint storage"),
        "{message}"
    );
    let leader_store = Storage::custom(Arc::new(InMemCheckpoints::default()));
    team_agent("lead", echo0())
        .checkpoints(leader_store)
        .members([team_agent("a", echo0())], TeamMode::Route)
        .build()
        .await
        .unwrap();
    let team = team_agent("inner", echo0()).members([team_agent("a", echo0())], TeamMode::Route);
    let outer = team_agent("lead", echo0()).agent_tool(team.clone());
    let message = team_config(outer.build().await.unwrap_err());
    assert!(message.contains("leads a team"), "{message}");
    let built = team.build().await.unwrap();
    let ctx = ToolContext::for_call(RunId::new(), 1, 0);
    let refused = built.call(json!({"task": "x"}), &ctx).await.unwrap_err();
    assert!(refused.to_string().contains("leads a team"), "{refused}");
}

fn busy_first(calls: Arc<AtomicUsize>, busy: usize) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |_req| {
        if calls.fetch_add(1, Ordering::SeqCst) < busy {
            Err(ProviderError::new(ProviderErrorKind::Server, "busy").with_retry_after(1))
        } else {
            text_reply("fixed", 10)
        }
    }))
}

async fn route_to_busy_tech(
    retries: Option<u32>,
    busy: usize,
) -> (Result<String, KitError>, usize) {
    let calls = Arc::new(AtomicUsize::new(0));
    let router = Arc::new(FnModel::new("fake/m", |_req| {
        text_reply(r#"{"next":"tech","reason":"broken device"}"#, 10)
    }));
    let mut desk = team_agent("desk", router);
    if let Some(r) = retries {
        desk = desk.retries(r);
    }
    let built = desk
        .members(
            [team_agent("tech", busy_first(calls.clone(), busy))],
            TeamMode::Route,
        )
        .build()
        .await
        .unwrap();
    let out = built.run("My laptop broke").await;
    (out, calls.load(Ordering::SeqCst))
}

#[tokio::test]
async fn team_flow_takes_the_leader_retries() {
    let (out, calls) = route_to_busy_tech(Some(0), 1).await;
    assert!(matches!(out, Err(KitError::Failed { .. })), "{out:?}");
    assert_eq!(calls, 1, "retries(0) never retries the member");
    let (out, calls) = route_to_busy_tech(Some(1), 2).await;
    assert!(matches!(out, Err(KitError::Failed { .. })), "{out:?}");
    assert_eq!(calls, 2, "retries(1) retries the member once");
}

#[tokio::test]
async fn team_flow_keeps_five_retries_when_the_leader_sets_none() {
    let (out, calls) = route_to_busy_tech(None, 4).await;
    assert_eq!(
        out.unwrap(),
        "fixed",
        "four failures fit the team default of 5"
    );
    assert_eq!(calls, 5);
    let (out, calls) = route_to_busy_tech(None, 6).await;
    assert!(matches!(out, Err(KitError::Failed { .. })), "{out:?}");
    assert_eq!(calls, 6, "the sixth failure is past the default of 5");
}

const PAID: troupekit_providers::Price = troupekit_providers::Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

/// The cap of the managed-member rows. At `PAID` a manager call is bound
/// at 10_240 plus twice its request bytes (1024 overhead tokens and the
/// bytes in at twice the input rate, 4096 tokens out), under this cap up
/// to 2_870 bytes; a member's 8192 output tokens alone bound it at 16_384.
const MANAGED_CAP: u64 = 16_000;

#[tokio::test]
async fn team_members_stay_within_the_leader_run_cap() {
    let tech = Arc::new(AtomicUsize::new(0));
    let member = team_agent("tech", counted_echo(tech.clone()))
        .price(PAID)
        .max_tokens(8192);
    let manager = Arc::new(AtomicUsize::new(0));
    let built = team_agent("manager", counted_manager(manager.clone()))
        .price(PAID)
        .limits(Limits {
            run: Some(MANAGED_CAP),
            ..Limits::default()
        })
        .manages([member])
        .build()
        .await
        .unwrap();
    let out = built
        .run_with("The cable is loose")
        .await
        .unwrap_or_else(|e| {
            panic!(
                "the manager answers within its run cap: {e:?}, manager calls {}, tech calls {}",
                manager.load(Ordering::SeqCst),
                tech.load(Ordering::SeqCst)
            )
        });
    assert_eq!(
        tech.load(Ordering::SeqCst),
        0,
        "the member estimate is above what the manager has left"
    );
    assert!(out.text().contains("paused"), "{}", out.text());
    assert!(out.usage().cost_usd_micros <= MANAGED_CAP);
}

#[tokio::test]
async fn team_usage_includes_member_spend() {
    let tech = Arc::new(AtomicUsize::new(0));
    let built = team_agent("manager", delegate_then_answer())
        .price(PAID)
        .limits(Limits {
            run: Some(100_000),
            ..Limits::default()
        })
        .manages([team_agent("tech", counted_echo(tech.clone())).price(PAID)])
        .build()
        .await
        .unwrap();
    let out = built.run_with("The cable is loose").await.unwrap();
    assert_eq!(tech.load(Ordering::SeqCst), 1);
    assert_eq!(
        out.usage().cost_usd_micros,
        60,
        "two manager calls and one member call, 20 micros each"
    );
}

fn user_cap(max_usd_micros: u64) -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: "user:u".into(),
            max_usd_micros,
        }),
        ..Limits::default()
    }
}

fn costly_member(count: Arc<AtomicUsize>) -> Agent {
    team_agent("tech", counted_echo(count))
        .role("A technician.")
        .goal("Fix it.")
        .price(PAID)
        .max_tokens(8192)
}

#[tokio::test]
async fn a_tool_member_without_limits_stays_within_the_leader_user_cap() {
    let tech = Arc::new(AtomicUsize::new(0));
    let built = team_agent("lead", call_then_answer("tech", json!({"task": "fix it"})))
        .price(PAID)
        .limits(user_cap(12_000))
        .agent_tool(costly_member(tech.clone()))
        .build()
        .await
        .unwrap();
    let out = built.run_with("The cable is loose").await.unwrap();
    assert_eq!(
        tech.load(Ordering::SeqCst),
        0,
        "the member estimate is above what the user has left"
    );
    assert!(out.text().contains("paused"), "{}", out.text());
    assert!(out.text().contains("user"), "{}", out.text());
    assert!(out.usage().cost_usd_micros <= 12_000);
}

#[tokio::test]
async fn a_managed_member_stays_within_the_manager_user_cap() {
    let tech = Arc::new(AtomicUsize::new(0));
    let manager = Arc::new(AtomicUsize::new(0));
    let built = team_agent("manager", counted_manager(manager.clone()))
        .price(PAID)
        .limits(user_cap(MANAGED_CAP))
        .manages([costly_member(tech.clone())])
        .build()
        .await
        .unwrap();
    let out = built
        .run_with("The cable is loose")
        .await
        .unwrap_or_else(|e| {
            panic!(
                "the manager answers within the user cap: {e:?}, manager calls {}, tech calls {}",
                manager.load(Ordering::SeqCst),
                tech.load(Ordering::SeqCst)
            )
        });
    assert_eq!(
        tech.load(Ordering::SeqCst),
        0,
        "the member estimate is above what the user has left"
    );
    assert!(out.text().contains("paused"), "{}", out.text());
    assert!(out.usage().cost_usd_micros <= MANAGED_CAP);
}

#[tokio::test]
async fn private_leader_refuses_a_member_that_is_not_private() {
    let echo0 = || counted_echo(Arc::new(AtomicUsize::new(0)));
    let leaders = [
        team_agent("lead", echo0()).agent_tool(team_agent("a", echo0())),
        team_agent("lead", echo0()).delegates([team_agent("a", echo0())]),
        team_agent("lead", echo0()).members([team_agent("a", echo0())], TeamMode::Route),
        team_agent("lead", echo0()).handoffs([team_agent("a", echo0())]),
    ];
    for leader in leaders {
        let err = leader.private(true).build().await.unwrap_err();
        let message = team_config(err);
        assert!(message.contains("member `a` is not private"), "{message}");
    }
}

#[tokio::test]
async fn private_leader_refuses_a_built_agent_tool_that_is_not_private() {
    let built = greeter().build().await.unwrap();
    assert!(
        built.uses_network(),
        "a cloud agent used as a tool reports the network"
    );
    let err = lead(echo_model())
        .tool(built)
        .private(true)
        .build()
        .await
        .unwrap_err();
    let message = config_message(err);
    assert!(
        message.contains("cannot use network tool `greeter`"),
        "{message}"
    );
}

struct SavesThenFails {
    inner: InMemCheckpoints,
    left: std::sync::Mutex<usize>,
    run: std::sync::Mutex<Option<RunId>>,
}

#[async_trait::async_trait]
impl CheckpointStore for SavesThenFails {
    async fn save(
        &self,
        cp: troupekit_core::store::Checkpoint,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.run.lock().unwrap().get_or_insert(cp.run_id);
        {
            let mut left = self.left.lock().unwrap();
            if *left == 0 {
                return Err(troupekit_core::error::CoreError::InvalidMessage(
                    "disk full".into(),
                ));
            }
            *left -= 1;
        }
        self.inner.save(cp).await
    }

    async fn latest(
        &self,
        run_id: RunId,
    ) -> Result<Option<troupekit_core::store::Checkpoint>, troupekit_core::error::CoreError> {
        self.inner.latest(run_id).await
    }
}

#[tokio::test]
async fn a_resumed_crew_takes_the_agent_s_current_limits() {
    let store = Arc::new(SavesThenFails {
        inner: InMemCheckpoints::default(),
        left: std::sync::Mutex::new(1),
        run: std::sync::Mutex::new(None),
    });
    let tech = Arc::new(AtomicUsize::new(0));
    let crew = |limits: Limits| {
        team_agent("manager", delegate_then_answer())
            .price(PAID)
            .checkpoints(Storage::custom(store.clone()))
            .limits(limits)
            .manages([team_agent("tech", counted_echo(tech.clone())).price(PAID)])
    };
    let first = crew(Limits::default()).build().await.unwrap();
    first
        .run_with("Fix my network")
        .await
        .expect_err("the second checkpoint save fails");
    let run_id = store
        .run
        .lock()
        .unwrap()
        .expect("the run saved a checkpoint");
    *store.left.lock().unwrap() = usize::MAX;
    let lowered = Limits {
        run: Some(1),
        ..Limits::default()
    };
    let second = crew(lowered).build().await.unwrap();
    let err = second
        .resume(run_id)
        .await
        .expect_err("a run cap of one micro stops the resumed crew");
    assert!(
        matches!(err, KitError::Paused { .. }),
        "the lowered cap pauses the run: {err:?}"
    );
}

/// A ledger that refuses every record while `down` is set.
#[derive(Default)]
struct DownLedger {
    inner: troupekit_agent::InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl troupekit_core::store::UsageLedger for DownLedger {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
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
}

/// R4-6: a team run that ends while its leader's cost is refused is not
/// reported as merely failed. With no retries the run fails on its first
/// refused try and the call returns `Retries` naming the debt, as a graph
/// run does; a resume once the ledger is back records the 20 micros once.
#[tokio::test]
async fn a_team_run_that_ends_owing_names_its_debt_and_a_resume_records_it_once() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(DownLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    let store = Arc::new(InMemCheckpoints::default());
    let tech = Arc::new(AtomicUsize::new(0));
    let crew = team_agent("manager", delegate_then_answer())
        .price(PAID)
        .limits(user_cap(1_000_000))
        .ledger(ledger.clone())
        .retries(0)
        .checkpoints(Storage::custom(store))
        .manages([team_agent("tech", counted_echo(tech.clone())).price(PAID)])
        .build()
        .await
        .unwrap();
    let err = crew.run_with("The cable is loose").await.unwrap_err();
    let KitError::Retries {
        run_id, last_error, ..
    } = err
    else {
        panic!("a team run that ends owing names its debt: {err:?}");
    };
    assert!(last_error.starts_with("usage ledger: "), "{last_error}");
    assert!(last_error.contains("user:u"), "{last_error}");
    assert_eq!(tech.load(Ordering::SeqCst), 0);
    assert_eq!(ledger.period_total("user:u").await.unwrap(), 0);
    ledger.down.store(false, Ordering::SeqCst);
    let _ = crew.resume(run_id).await;
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        20,
        "the resume records the leader's refused call"
    );
    let _ = crew.resume(run_id).await;
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        20,
        "a second resume counts it again"
    );
}

/// A team run whose step fails on a store error names its run, as graph
/// and agent runs do, on its first run and on a resume.
#[tokio::test]
async fn a_failed_team_step_names_its_run() {
    let store = Arc::new(SavesThenFails {
        inner: InMemCheckpoints::default(),
        left: std::sync::Mutex::new(1),
        run: std::sync::Mutex::new(None),
    });
    let crew = team_agent("manager", delegate_then_answer())
        .price(PAID)
        .checkpoints(Storage::custom(store.clone()))
        .manages([team_agent("tech", counted_echo(Arc::default())).price(PAID)])
        .build()
        .await
        .unwrap();
    let err = crew
        .run_with("Fix my network")
        .await
        .expect_err("the second checkpoint save fails");
    let id = store
        .run
        .lock()
        .unwrap()
        .expect("the run saved a checkpoint");
    assert!(
        matches!(&err, KitError::InRun { run_id, .. } if *run_id == id),
        "a failed team step did not name its run: {err:?}"
    );
    let resumed = crew.resume(id).await.expect_err("every save fails");
    assert!(
        matches!(&resumed, KitError::InRun { run_id, .. } if *run_id == id),
        "a failed resumed team step did not name its run: {resumed:?}"
    );
}

/// A team whose member persona TOML turns on its own tracing is refused
/// at build with an error naming the member, as a graph node is; the same
/// member without the trace keys builds.
#[tokio::test]
async fn a_team_refuses_a_member_persona_that_turns_on_its_own_tracing() {
    let member = |trace: &str| {
        Agent::from_toml(format!(
            "name = \"tech\"\ndisplay_name = \"Tech\"\nrole = \"Fixes.\"\ngoal = \"A fix.\"\n\
             instructions = \"Fix it.\"\nmodel = \"fake/m\"\n{trace}"
        ))
        .model_client(echo_model())
    };
    let traced = "trace = true\ntrace_content = true\ntrace_file = \"x.jsonl\"\n";
    let err = team_agent("manager", delegate_then_answer())
        .manages([member(traced)])
        .build()
        .await
        .expect_err("a team took a member persona that turns on its own tracing");
    let message = config_message(err);
    assert!(
        message.contains("turns on tracing in its persona") && message.contains("`tech`"),
        "{message}"
    );
    team_agent("manager", delegate_then_answer())
        .manages([member("")])
        .build()
        .await
        .expect("a member persona without trace keys builds");
}

/// A later `members` or `manages` call with another mode than the first is
/// refused at build, not silently applied; the same mode twice joins the
/// lists.
#[tokio::test]
async fn a_second_different_team_mode_is_refused() {
    let desk = || team_agent("desk", delegate_then_answer());
    let members = |names: [&str; 1]| names.map(|n| team_agent(n, echo_model()));
    let err = desk()
        .members(members(["a"]), TeamMode::Route)
        .members(members(["b"]), TeamMode::Collaborate)
        .build()
        .await
        .expect_err("two team modes built");
    let message = team_config(err);
    assert!(
        message.contains("route") && message.contains("collaborate"),
        "{message}"
    );
    let err = desk()
        .members(members(["a"]), TeamMode::Route)
        .manages(members(["b"]))
        .build()
        .await
        .expect_err("members then manages built");
    assert!(team_config(err).contains("coordinate"));
    desk()
        .members(members(["a"]), TeamMode::Collaborate)
        .members(members(["b"]), TeamMode::Collaborate)
        .build()
        .await
        .expect("the same mode twice builds");
}

fn fan(depth: u32, width: u32, name: &str) -> Agent {
    let agent = team_agent(name, echo_model());
    if depth == 0 {
        return agent;
    }
    (0..width).fold(agent, |a, i| {
        a.agent_tool(fan(depth - 1, width, &format!("{name}-{i}")))
    })
}

#[test]
fn maximum_tool_member_nesting_builds_on_a_default_worker() {
    const CHILD: &str = "TROUPEKIT_TEST_NESTED_BUILDER";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "team_agent::maximum_tool_member_nesting_builds_on_a_default_worker",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::spawn(async {
                fan(16, 1, "root").build().await.unwrap();
                let error = fan(17, 1, "root").build().await.unwrap_err();
                assert!(team_config(error).contains("deeper than 16"));
            })
            .await
            .unwrap();
        });
}

/// Member builds are capped across the whole tree, not only per leader.
#[tokio::test]
async fn member_builds_are_capped_across_the_tree() {
    let err = fan(3, 7, "root")
        .build()
        .await
        .expect_err("a tree of 399 members built");
    let message = team_config(err);
    assert!(message.contains("member agents"), "{message}");
    fan(3, 3, "root")
        .build()
        .await
        .expect("a tree of 39 members builds");
}

#[tokio::test]
async fn cancelling_the_leader_stops_its_member_run() {
    use crate::common::AddArgs;
    use troupekit_core::event::EventBody;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let model: Arc<dyn Model> = Arc::new(FnModel::new("fake/m", move |req| {
        seen.fetch_add(1, Ordering::SeqCst);
        let ran = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        if ran {
            return text_reply("late answer", 10);
        }
        Ok(CompletionResponse {
            message: Message::new(
                Role::Assistant,
                vec![ContentPart::ToolCall {
                    id: "n1".into(),
                    name: "nap".into(),
                    arguments: json!({"a": 1, "b": 2}),
                }],
            )
            .unwrap(),
            usage: Usage::default(),
            stop: StopReason::ToolUse,
        })
    }));
    let nap = troupekit::tool("nap", "Naps", |_x: AddArgs| async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        0
    });
    let helper = Agent::new("helper")
        .instructions("Answer the task.")
        .role("A researcher.")
        .goal("Find facts.")
        .model("fake/m")
        .model_client(model)
        .tool(nap);
    let built = lead(call_then_answer("helper", json!({"task": "go"})))
        .agent_tool(helper)
        .build()
        .await
        .unwrap();
    let stream = built.stream("Go").await.unwrap();
    while let Some(event) = stream.next().await {
        if matches!(event.body, EventBody::ToolCallStarted { .. }) {
            break;
        }
    }
    stream.cancel();
    while stream.next().await.is_some() {}
    let err = stream.finish().await.unwrap_err();
    assert!(matches!(err, KitError::Cancelled { .. }), "{err:?}");
    assert!(
        calls.load(Ordering::SeqCst) <= 1,
        "the member made {} model calls after the cancel",
        calls.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn dropping_a_team_run_stops_the_member_it_delegated_to() {
    use crate::common::AddArgs;
    let member_calls = Arc::new(AtomicUsize::new(0));
    let seen = member_calls.clone();
    let napper: Arc<dyn Model> = Arc::new(FnModel::new("fake/m", move |req| {
        seen.fetch_add(1, Ordering::SeqCst);
        let ran = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        if ran {
            return text_reply("late answer", 10);
        }
        Ok(CompletionResponse {
            message: Message::new(
                Role::Assistant,
                vec![ContentPart::ToolCall {
                    id: "n1".into(),
                    name: "nap".into(),
                    arguments: json!({"a": 1, "b": 2}),
                }],
            )
            .unwrap(),
            usage: Usage::default(),
            stop: StopReason::ToolUse,
        })
    }));
    let nap = troupekit::tool("nap", "Naps", |_x: AddArgs| async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        0
    });
    let built = team_agent("manager", delegate_then_answer())
        .members([team_agent("tech", napper).tool(nap)], TeamMode::Coordinate)
        .build()
        .await
        .unwrap();
    let ran = tokio::time::timeout(Duration::from_millis(100), built.run("Fix my network")).await;
    assert!(ran.is_err(), "the run is still in the member's nap");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        member_calls.load(Ordering::SeqCst),
        1,
        "the member made a model call after the run was dropped"
    );
}

struct SlowReply {
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Model for SlowReply {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(
        &self,
        _req: &troupekit_providers::CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        text_reply("slow answer", 10)
    }

    async fn stream(
        &self,
        req: &troupekit_providers::CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d troupekit_providers::Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn dropping_a_team_run_mid_member_call_records_its_spend_once() {
    use troupekit_core::store::UsageLedger;
    let member_calls = Arc::new(AtomicUsize::new(0));
    let slow: Arc<dyn Model> = Arc::new(SlowReply {
        calls: member_calls.clone(),
    });
    let ledger = Arc::new(troupekit_agent::InMemoryLedger::default());
    let built = team_agent("manager", delegate_then_answer())
        .price(PAID)
        .limits(user_cap(100_000))
        .ledger(ledger.clone())
        .members([team_agent("tech", slow).price(PAID)], TeamMode::Coordinate)
        .build()
        .await
        .unwrap();
    let ran = tokio::time::timeout(Duration::from_millis(100), built.run("Fix my network")).await;
    assert!(ran.is_err(), "the run is still in the member's model call");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(member_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        40,
        "one manager call and the member call, 20 micros each, each recorded once"
    );
}
