use crate::common::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use troupekit::prelude::{LogLevel, Trace};
use troupekit::{
    Agent, BuiltAgent, BuiltGraph, Graph, KitError, Storage, TeamMode, Tool, ToolContext, tool,
};
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_graph::testing::{FnModel, text_reply};
use troupekit_providers::{CompletionResponse, Model, StopReason};
use troupekit_trace::{MemorySink, TraceSet, Tracer, content, trace};

const CASE: &str = "TROUPEKIT_TEST_KIT_LOG_CASE";
const KEY_VAR: &str = "TROUPEKIT_TEST_KIT_LOG_KEY";
const KEY: &str = "sk-planted-kit-log-4471";
const PROMPT: &str = "planted prompt about the merger";

struct Ran {
    dir: tempfile::TempDir,
    stderr: String,
}

impl Ran {
    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn log_files(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(self.dir.path().join("log")) else {
            return Vec::new();
        };
        entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
            .map(|path| fs::read_to_string(path).unwrap())
            .collect()
    }

    fn log(&self) -> String {
        self.log_files().concat()
    }

    fn records(&self) -> Vec<Value> {
        self.log()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn child_run(case: &str, env: Option<&str>, log_dir: &str) -> Ran {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blocker"), "").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "logging::child",
            "--nocapture",
            "--test-threads=1",
        ])
        .current_dir(dir.path())
        .env(CASE, case)
        .env(KEY_VAR, KEY)
        .env("TROUPEKIT_LOG_DIR", dir.path().join(log_dir))
        .env("RUST_MIN_STACK", "8388608")
        .env_remove("TROUPEKIT_LOG");
    if let Some(level) = env {
        command.env("TROUPEKIT_LOG", level);
    }
    let out = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{case}: {stderr}");
    assert!(
        dir.path().join("ran").exists(),
        "{case}: the child did not run"
    );
    Ran { dir, stderr }
}

fn child_log(case: &str, env: Option<&str>) -> Ran {
    child_run(case, env, "log")
}

fn echo(name: &str) -> Agent {
    Agent::new(name)
        .instructions("Echo the user.")
        .model("fake/m")
        .model_client(echo_model())
}

fn failing(name: &str) -> Agent {
    Agent::new(name)
        .instructions("Echo the user.")
        .model("fake/m")
        .retries(0)
        .model_client(failing_model(ProviderErrorKind::Server))
}

fn set_agent(mut agent: Agent, ops: &str) -> Agent {
    for op in ops.split(',').filter(|op| !op.is_empty()) {
        agent = match op {
            "on" => agent.logging(true),
            "off" => agent.logging(false),
            "level-off" => agent.log_level(LogLevel::Off),
            "untraced" => agent.tracing(false),
            level => agent.log_level(level.parse::<LogLevel>().unwrap()),
        };
    }
    agent
}

fn set_graph(mut graph: Graph, ops: &str) -> Graph {
    for op in ops.split(',').filter(|op| !op.is_empty()) {
        graph = match op {
            "on" => graph.logging(true),
            "off" => graph.logging(false),
            "level-off" => graph.log_level(LogLevel::Off),
            "untraced" => graph.tracing(false),
            level => graph.log_level(level.parse::<LogLevel>().unwrap()),
        };
    }
    graph
}

#[derive(Deserialize, troupekit::JsonSchema)]
struct InnerArgs {
    input: String,
}

fn probed(file: &str) -> Agent {
    Agent::new("inner")
        .instructions("Add.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(tool("add", "Adds a and b", |x: AddArgs| async move {
            trace!(Trace::Agents, "probe", kept = content(PROMPT));
            x.a + x.b
        }))
        .trace([Trace::Agents])
        .trace_content(true)
        .trace_file(file)
}

async fn nested() {
    probed("alone.jsonl").run(PROMPT).await.unwrap();
    let built = Arc::new(probed("inner.jsonl").build().await.unwrap());
    let step = tool("ask", "Asks the inner agent", move |args: InnerArgs| {
        let built = built.clone();
        async move { built.run(args.input).await.unwrap() }
    });
    Graph::new("outer")
        .logging(true)
        .step("ask", step)
        .run(PROMPT)
        .await
        .unwrap();
}

const BRINGS: &[(&str, usize)] = &[
    ("member-run", 1),
    ("tool", 1),
    ("delegate", 1),
    ("nested", 2),
    ("team", 1),
    ("handoffs", 1),
    ("node-own-key", 1),
    ("subgraph-own-key", 1),
];

fn planted_key(kind: &str, n: usize) -> String {
    format!("sk-planted-{kind}-{n}")
}

fn keyed(kind: &str, n: usize) -> Agent {
    echo(&format!("m{n}")).api_key(secret(&planted_key(kind, n)))
}

fn leak(keys: String) -> impl Tool + 'static {
    tool("add", "Adds a and b", move |_: AddArgs| {
        let keys = keys.clone();
        async move {
            trace!(
                Trace::Agents,
                "probe",
                note = keys.clone(),
                kept = content(keys.clone())
            );
            keys
        }
    })
}

fn prober(kind: &str, count: usize) -> Agent {
    let keys: Vec<String> = (0..count).map(|n| planted_key(kind, n)).collect();
    echo("lead")
        .model_client(calc_model())
        .tool(leak(keys.join(" ")))
}

fn watched(agent: Agent) -> Agent {
    agent
        .logging(true)
        .trace([Trace::Agents, Trace::Models, Trace::Tools])
        .trace_content(true)
        .trace_file("trace.jsonl")
}

fn watched_graph(name: &str) -> Graph {
    Graph::new(name)
        .logging(true)
        .trace([Trace::Agents, Trace::Models, Trace::Tools])
        .trace_content(true)
        .trace_file("trace.jsonl")
}

fn calls(name: &'static str) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |req| {
        let answered = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        if answered {
            return text_reply("done", 10);
        }
        let call = ContentPart::ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments: json!({"task": "go"}),
        };
        Ok(CompletionResponse {
            message: Message::new(Role::Assistant, vec![call]).unwrap(),
            usage: Default::default(),
            stop: StopReason::ToolUse,
        })
    }))
}

async fn brings(kind: &str, count: usize) {
    let lead = || prober(kind, count);
    let one = || keyed(kind, 0);
    let agent = match kind {
        "member-run" => echo("lead").model_client(calls("m0")).agent_tool(
            one()
                .model_client(calc_model())
                .tool(leak(planted_key(kind, 0))),
        ),
        "tool" => lead().agent_tool(one()),
        "delegate" => lead().delegates([one()]),
        "nested" => lead().agent_tool(one().agent_tool(keyed(kind, 1))),
        "team" => lead().members([one()], TeamMode::Coordinate),
        "handoffs" => lead().handoffs([one()]),
        graph => return brings_graph(graph, lead()).await,
    };
    let built = watched(agent).build().await.unwrap();
    let _ = built.run("hi").await;
}

async fn brings_graph(kind: &str, lead: Agent) {
    let keyed_node = lead.api_key(secret(&planted_key(kind, 0)));
    let graph = match kind {
        "node-own-key" => watched_graph("g").agent("a", keyed_node),
        "subgraph-own-key" => {
            watched_graph("g").subgraph("s", Graph::new("c").agent("a", keyed_node))
        }
        other => panic!("unknown kind {other}"),
    };
    let built = graph.build().await.unwrap();
    let _ = built.run("hi").await;
}

fn crowded(mut graph: Graph, keys: &str) -> Graph {
    for s in 0..17 {
        let mut part = Graph::new(format!("part-{s}"));
        for a in 0..61 {
            let n = if keys == "shared" { 0 } else { s * 61 + a };
            let agent = echo(&format!("a{s}-{a}")).api_key(secret(&planted_key("crowd", n)));
            part = part.agent(format!("a{a}"), agent);
        }
        graph = graph.subgraph(format!("s{s}"), part);
    }
    graph
}

async fn crowd(keys: &str) {
    let graph = Graph::new("crowd").logging(true).law("ok");
    crowded(graph, keys).build().await.unwrap();
}

fn overfull_graph() -> Graph {
    let key = planted_key("crowd", 1037);
    let holder = echo("holder")
        .api_key(secret(&key))
        .model_client(calc_model())
        .tool(leak(key));
    let graph = Graph::new("overfull")
        .agent("holder", holder)
        .agent("stop", failing("stop"));
    crowded(graph, "distinct")
}

async fn overfull() {
    let built = Box::pin(overfull_graph().build()).await.unwrap();
    assert!(Box::pin(built.run("go")).await.is_err());
}

async fn overfull_inside(scope: &str) {
    let builder = match scope {
        "quiet" => Tracer::builder(),
        "unlisted" => Tracer::builder()
            .categories([Trace::Tools].into_iter().collect::<TraceSet>())
            .sink(Arc::new(MemorySink::default())),
        other => panic!("unknown scope {other}"),
    };
    let tracer = builder.log(LogLevel::Off).build().unwrap();
    tracer
        .in_scope(Box::pin(overfull_graph().build()))
        .await
        .unwrap();
}

#[derive(Deserialize, troupekit::JsonSchema)]
struct Carried {
    ask: Value,
}

async fn hand_on(note: String) -> String {
    let turns = vec![("add", json!({"a": 1, "b": 2}))];
    let agent = echo("mid")
        .model_client(in_turn(turns))
        .tool(leak(note))
        .trace([Trace::Agents, Trace::Models, Trace::Tools])
        .trace_content(true)
        .trace_file("mid.jsonl");
    Box::pin(agent.run("hi")).await.unwrap().to_string()
}

async fn carried() {
    let refusing = FnModel::new("fake/m", |_| {
        let message = format!("Incorrect API key provided: {KEY}");
        Err(ProviderError::new(ProviderErrorKind::Auth, message))
    });
    let inner = echo("deep")
        .retries(0)
        .model_client(Arc::new(refusing))
        .api_key(secret(KEY));
    let inner = inner.build().await.unwrap();
    let ask = tool("ask", "Asks", move |_: InnerArgs| {
        let inner = inner.clone();
        async move { inner.run("go").await.unwrap_err().to_string() }
    });
    let tenant = tool("tenant", "Tenant", |args: Carried| async move {
        Box::pin(hand_on(args.ask.to_string())).await
    });
    let graph = Graph::new("shared")
        .logging(false)
        .step("ask", ask)
        .approval("ok", "Ship?")
        .step("tenant", tenant)
        .edge("ask", "ok")
        .edge("ok", "tenant")
        .checkpoints(Storage::sqlite("runs.db"));
    let built = graph.build().await.unwrap();
    let Err(KitError::Paused { run_id, .. }) = Box::pin(built.run_with("go")).await else {
        panic!("no pause");
    };
    Box::pin(built.answer(run_id, "ok", json!(true)))
        .await
        .unwrap();
}

const TENANTS: usize = 70;

fn tenant_key(n: usize) -> String {
    format!("sk-planted-tenant-{n:03}-end")
}

async fn serve_tenant(n: usize) -> String {
    let inner = echo("m0").api_key(secret(&tenant_key(n)));
    let inner = inner.build().await.unwrap();
    let turns = vec![
        ("ask", json!({"input": "go"})),
        ("add", json!({"a": 1, "b": 2})),
    ];
    let tenant = echo("tenant")
        .model_client(in_turn(turns))
        .tool(leak(tenant_key(n)))
        .tool(asking(inner, false))
        .trace([Trace::Agents, Trace::Models, Trace::Tools])
        .trace_content(true)
        .trace_file(format!("tenant-{n}.jsonl"));
    Box::pin(tenant.run("hi")).await.unwrap().to_string()
}

async fn shared_quiet_agent() {
    let served = Arc::new(AtomicUsize::new(0));
    let serve = tool("serve", "Serves the next tenant", move |_: InnerArgs| {
        let n = served.fetch_add(1, Ordering::SeqCst);
        async move { Box::pin(serve_tenant(n)).await }
    });
    let shared = echo("shared")
        .logging(false)
        .model_client(in_turn(vec![("serve", json!({"input": "go"}))]))
        .tool(serve);
    let built = shared.build().await.unwrap();
    for _ in 0..TENANTS {
        built.run("hi").await.unwrap();
    }
}

async fn shared_quiet_graph() {
    let step = tool("serve", "Serves one tenant", |args: InnerArgs| async move {
        Box::pin(serve_tenant(args.input.parse().unwrap())).await
    });
    let graph = Graph::new("shared").logging(false).step("serve", step);
    let built = graph.build().await.unwrap();
    for n in 0..TENANTS {
        built.run(n.to_string()).await.unwrap();
    }
}

async fn build_members(leader: &str, member: &str) {
    let helper = |name: &str| set_agent(echo(name), member).law("ok");
    set_agent(echo("lead"), leader)
        .agent_tool(helper("mid").agent_tool(helper("deep")))
        .delegates([helper("coworker")])
        .build()
        .await
        .unwrap();
}

async fn run_quiet_member() {
    let member = echo("quiet")
        .logging(false)
        .model_client(calc_model())
        .tool(leak("from the member".into()));
    echo("lead")
        .logging(true)
        .model_client(calls("quiet"))
        .agent_tool(member)
        .run("hi")
        .await
        .unwrap();
}

async fn run_case(case: &str) {
    let (kind, ops) = case.split_once(':').unwrap_or((case, ""));
    match kind {
        "agent" => {
            set_agent(echo("plain"), ops).run("hi").await.unwrap();
        }
        "graph" => {
            set_graph(Graph::new("g").agent("a", echo("a")), ops)
                .run("hi")
                .await
                .unwrap();
        }
        "agent-fails" => {
            assert!(set_agent(failing("sad"), ops).run("hi").await.is_err());
        }
        "planted" => {
            let built = echo("planted")
                .api_key_env(KEY_VAR)
                .logging(true)
                .log_level(LogLevel::Debug)
                .trace([Trace::Agents, Trace::Models])
                .trace_content(true)
                .trace_file("trace.jsonl")
                .build()
                .await
                .unwrap();
            built.run(format!("{PROMPT} {KEY}")).await.unwrap();
        }
        "tools-only" => {
            let ran = failing("listed")
                .logging(true)
                .trace([Trace::Tools])
                .trace_file("trace.jsonl")
                .run("hi")
                .await;
            assert!(ran.is_err());
        }
        "paths" => {
            let built = echo("paths").logging(true).build().await.unwrap();
            assert_eq!(built.trace_path(), None);
            assert_eq!(built.run_with("hi").await.unwrap().trace_path(), None);
            let graph = Graph::new("g")
                .logging(true)
                .agent("a", echo("a"))
                .build()
                .await
                .unwrap();
            assert_eq!(graph.trace_path(), None);
        }
        "bad-file" => {
            let agent = echo("bad")
                .logging(true)
                .tracing(true)
                .trace_file("blocker/t.jsonl");
            assert!(agent.build().await.is_err());
        }
        "two" => {
            let first = echo("first").logging(true).build().await.unwrap();
            let second = echo("second").logging(true).build().await.unwrap();
            first.run("hi").await.unwrap();
            second.run("hi").await.unwrap();
        }
        "nested" => nested().await,
        "crowd" => crowd(ops).await,
        "overfull" => Box::pin(overfull()).await,
        "overfull-inside" => Box::pin(overfull_inside(ops)).await,
        "carried" => Box::pin(carried()).await,
        "tenants" if ops == "agent" => Box::pin(shared_quiet_agent()).await,
        "tenants" => Box::pin(shared_quiet_graph()).await,
        "members" => {
            let (leader, member) = ops.split_once('/').unwrap();
            build_members(leader, member).await;
        }
        "quiet-member" => run_quiet_member().await,
        "brings" => {
            let (_, count) = BRINGS.iter().find(|(kind, _)| *kind == ops).unwrap();
            brings(ops, *count).await;
        }
        "secret-name" => {
            echo(KEY)
                .api_key_env(KEY_VAR)
                .logging(true)
                .run("hi")
                .await
                .unwrap();
        }
        "windows" if ops == "agent" => Box::pin(windows_agent()).await,
        "windows" => Box::pin(windows_graph()).await,
        "enter" => Box::pin(enter(ops)).await,
        "quiet-inside" => quiet_inside().await,
        "batch-scope" => batch_scope().await,
        "told" => Box::pin(told(ops)).await,
        other => panic!("unknown case {other}"),
    }
}

#[test]
fn child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_case(&case));
    fs::write("ran", "").unwrap();
}

#[test]
fn code_and_variable_decide_whether_the_log_is_on() {
    let rows: &[(&str, Option<&str>, bool)] = &[
        ("", None, true),
        ("", Some("info"), true),
        ("", Some("off"), false),
        ("", Some("loud"), true),
        ("on", None, true),
        ("on", Some("off"), false),
        ("on", Some("loud"), true),
        ("off", None, false),
        ("off", Some("info"), false),
        ("info", None, true),
        ("info", Some("off"), false),
        ("info", Some("error"), true),
        ("error", Some("info"), false),
        ("off", Some("debug"), false),
        ("debug", Some("off"), false),
        ("on,off", None, false),
        ("off,on", None, true),
        ("error,on", None, true),
        ("on,error", None, false),
        ("untraced", None, true),
        ("untraced", Some("info"), true),
        ("untraced,on", None, true),
    ];
    for kind in ["agent", "graph"] {
        for (ops, env, logged) in rows {
            let ran = child_log(&format!("{kind}:{ops}"), *env);
            let text = ran.log();
            assert_eq!(
                text.contains(".run\""),
                *logged,
                "{kind} [{ops}] env {env:?}: {text}"
            );
        }
    }
}

#[test]
fn a_run_with_no_setting_logs_at_info_and_off_leaves_no_file() {
    for kind in ["agent", "graph"] {
        let records = child_log(&format!("{kind}:"), None).records();
        assert!(records.iter().any(|r| r["level"] == "info"), "{records:?}");
        assert!(records.iter().all(|r| r["level"] != "debug"), "{records:?}");
        for (ops, env) in [("", Some("off")), ("off", None), ("level-off", None)] {
            let ran = child_log(&format!("{kind}:{ops}"), env);
            let files = ran.log_files().len();
            assert_eq!(files, 0, "{kind} [{ops}] env {env:?}");
        }
    }
}

#[test]
fn error_level_logs_a_failed_run() {
    let ran = child_log("agent-fails:error", Some("debug"));
    let records = ran.records();
    assert!(
        records
            .iter()
            .any(|r| r["t"] == "end" && r["level"] == "error"),
        "{records:?}"
    );
    assert!(
        records
            .iter()
            .all(|r| r["level"] != "info" || r["t"] == "start"),
        "{records:?}"
    );
}

#[test]
fn an_unwritable_log_folder_never_fails_build_or_run() {
    for case in ["agent:", "graph:", "agent:on", "graph:on"] {
        let ran = child_run(case, None, "blocker/log");
        let notes = ran.stderr.matches("log file unavailable").count();
        assert_eq!(notes, 1, "{case}: {}", ran.stderr);
    }
}

#[test]
fn the_variable_off_silences_the_log_and_keeps_the_trace_file() {
    let ran = child_log("planted", Some("off"));
    assert!(!ran.dir.path().join("log").exists(), "{}", ran.log());
    let trace = ran.file("trace.jsonl");
    assert!(trace.contains("agent.run"), "{trace}");
    assert!(trace.contains(PROMPT), "{trace}");
}

#[test]
fn a_planted_key_and_prompt_stay_out_of_the_log() {
    let ran = child_log("planted", None);
    let log = ran.log();
    assert!(log.contains("agent.run"), "{log}");
    assert!(!log.contains(KEY), "key leaked into the log");
    assert!(!log.contains(PROMPT), "prompt leaked into the log");
    let trace = ran.file("trace.jsonl");
    assert!(trace.contains(PROMPT), "{trace}");
    assert!(!trace.contains(KEY), "key leaked into the trace file");
}

fn parsed(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn listed_categories_limit_the_trace_file_and_not_the_log() {
    let ran = child_log("tools-only", None);
    let failed_model_call = |r: &Value| r["cat"] == "models" && r["t"] == "start";
    let records = ran.records();
    let call = records.iter().find(|r| failed_model_call(r)).unwrap();
    assert!(
        records
            .iter()
            .any(|r| r["t"] == "end" && r["span"] == call["span"] && r["level"] == "error"),
        "{records:?}"
    );
    let trace = parsed(&ran.file("trace.jsonl"));
    assert_eq!(trace[0]["t"], "header");
    assert!(
        trace
            .iter()
            .all(|r| !failed_model_call(r) && r["level"] != "error"),
        "{trace:?}"
    );
}

#[test]
fn a_log_only_tracer_has_no_trace_path() {
    let ran = child_log("paths", None);
    assert!(ran.log().contains("agent.run"));
    assert!(!ran.dir.path().join("traces").exists());
}

#[test]
fn a_trace_file_that_cannot_be_created_still_fails_build() {
    child_log("bad-file", None);
}

#[test]
fn two_agents_share_one_log() {
    let ran = child_log("two", None);
    let files = ran.log_files();
    assert_eq!(files.len(), 1);
    assert!(files[0].contains("\"first\""), "{}", files[0]);
    assert!(files[0].contains("\"second\""), "{}", files[0]);
}

fn without_ids_and_times(text: &str) -> Vec<Value> {
    let mut spans = vec![0];
    let mut records = parsed(text);
    for record in &mut records {
        for key in ["trace", "ts_us", "dur_us", "started_us"] {
            record.as_object_mut().unwrap().remove(key);
        }
        if record["t"] == "start" {
            spans.push(record["span"].as_u64().unwrap());
        }
        for key in ["span", "parent"] {
            if let Some(id) = record.get(key).and_then(Value::as_u64) {
                let seen = spans.iter().position(|span| *span == id);
                record[key] = seen.expect("an id the file opened").into();
            }
        }
        if let Some(fields) = record.get_mut("fields").and_then(Value::as_object_mut) {
            for key in ["run", "run_id"] {
                if let Some(id) = fields.get_mut(key) {
                    *id = Value::Null;
                }
            }
        }
    }
    records
}

#[test]
fn an_agent_with_its_own_trace_file_keeps_it_inside_a_logging_graph() {
    let ran = child_log("nested", None);
    let inner = ran.file("inner.jsonl");
    assert!(inner.contains("agent.run"), "{inner}");
    assert!(inner.contains(PROMPT), "content was withheld: {inner}");
    assert!(
        parsed(&inner)
            .iter()
            .filter(|r| r.get("cat").is_some())
            .all(|r| r["cat"] == "agents"),
        "{inner}"
    );
    assert_eq!(
        without_ids_and_times(&inner),
        without_ids_and_times(&ran.file("alone.jsonl"))
    );
    let inner = parsed(&inner);
    let file_id = inner[0]["trace"].clone();
    assert_eq!(inner[0]["t"], "header");
    assert!(inner.iter().all(|r| r["trace"] == file_id), "{inner:?}");
    let records = ran.records();
    assert!(
        records
            .iter()
            .any(|r| r["cat"] == "models" && r["t"] == "start"),
        "{records:?}"
    );
    let graph_trace = records
        .iter()
        .find(|r| r["t"] == "start" && r["name"] == "graph.run")
        .map(|r| r["trace"].clone())
        .unwrap();
    assert_ne!(file_id, graph_trace);
    let alone = records
        .iter()
        .find(|r| r["t"] == "header" && r["name"] == "inner")
        .map(|r| r["trace"].clone())
        .unwrap();
    assert!(
        records
            .iter()
            .filter(|r| r.get("cat").is_some())
            .all(|r| r["trace"] == graph_trace || r["trace"] == alone),
        "{records:?}"
    );
    assert!(!ran.log().contains(PROMPT), "prompt leaked into the log");
}

#[test]
fn the_log_scrubs_a_key_in_a_field_it_keeps() {
    let log = child_log("secret-name", None).log();
    assert!(log.contains("[redacted]"), "{log}");
    assert!(!log.contains(KEY), "key leaked into the log");
}

#[tokio::test]
async fn a_log_setting_on_a_node_subgraph_or_team_member_is_refused() {
    let node = |ops: &str| Graph::new("g").agent("a", set_agent(echo("a"), ops));
    let sub = |ops: &str| {
        let child = set_graph(Graph::new("child"), ops).agent("b", echo("b"));
        Graph::new("g").subgraph("s", child)
    };
    for ops in ["on", "off", "debug", "off,error"] {
        for (graph, names) in [
            (node(ops), "agent node `a` sets its own logging"),
            (sub(ops), "subgraph `s`: sets its own logging"),
        ] {
            let Err(error) = graph.build().await else {
                panic!("{ops}: {names}");
            };
            assert!(matches!(error, KitError::Config { .. }), "{ops}: {error}");
            assert!(error.to_string().contains(names), "{ops}: {error}");
        }
        let lead = echo("lead").manages([set_agent(echo("w"), ops)]);
        let Err(error) = lead.build().await else {
            panic!("{ops}: the member was not refused");
        };
        assert!(matches!(error, KitError::Config { .. }), "{ops}: {error}");
        let names = "member `w` sets its own logging; set it on the leader";
        assert!(error.to_string().contains(names), "{ops}: {error}");
    }
}

#[test]
fn the_key_of_everything_an_agent_brings_stays_out_of_the_trace_file_and_the_log() {
    let mut leaks = Vec::new();
    for (kind, count) in BRINGS {
        let ran = child_log(&format!("brings:{kind}"), None);
        let (log, file) = (ran.log(), ran.file("trace.jsonl"));
        assert!(log.contains("\"probe\""), "{kind}: the log has no probe");
        assert!(
            file.contains("\"probe\""),
            "{kind}: the trace file has no probe"
        );
        for n in 0..*count {
            let key = planted_key(kind, n);
            if log.contains(&key) {
                leaks.push(format!("{kind} member {n} in the log"));
            }
            if file.contains(&key) {
                leaks.push(format!("{kind} member {n} in the trace file"));
            }
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
}

#[test]
fn agents_that_share_one_key_do_not_fill_the_secret_limit() {
    let ran = child_log("crowd:shared", None);
    let log = ran.log();
    assert!(log.contains("law.load"), "no log of the build");
    assert!(!log.contains("log.unavailable"));
    assert!(!log.contains("sk-planted"), "a planted key was written");
}

#[test]
fn a_log_that_cannot_start_is_reported_once_and_does_not_fail_build() {
    let ran = child_log("crowd:distinct", None);
    let warnings: Vec<&str> = ran
        .stderr
        .lines()
        .filter(|line| line.contains("log.unavailable"))
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains(" warn "), "{warnings:?}");
    for text in [ran.stderr.clone(), ran.log()] {
        assert!(!text.contains("sk-planted"), "a planted key was written");
    }
    assert!(!ran.log().contains("law.load"));
}

#[test]
fn a_leaders_log_setting_holds_while_its_members_are_built() {
    let rows = [
        ("off/", false),
        ("off/on", false),
        ("error/", false),
        ("error/debug", false),
        ("on/", true),
        ("on/off", true),
        ("/", true),
    ];
    for (ops, logged) in rows {
        let ran = child_log(&format!("members:{ops}"), Some("info"));
        let log = ran.log();
        for name in ["mid", "deep", "coworker"] {
            let built = log.contains(&format!("\"owner\":\"{name}\""));
            assert_eq!(built, logged, "[{ops}] {name}: {log}");
        }
    }
}

#[test]
fn a_member_follows_a_leader_without_a_log_setting_while_it_is_built() {
    let ran = child_log("members:/off", None);
    let log = ran.log();
    for name in ["mid", "deep", "coworker"] {
        let built = log.contains(&format!("\"owner\":\"{name}\""));
        assert!(built, "{name}: {log}");
    }
}

#[test]
fn a_members_own_log_setting_does_not_change_its_runs() {
    let ran = child_log("quiet-member", None);
    assert!(ran.log().contains("\"probe\""), "{}", ran.log());
}

async fn windows_agent() {
    let agent = echo("w")
        .api_key_env(KEY_VAR)
        .model_client(calc_model())
        .tool(leak(KEY.into()))
        .logging(true)
        .trace([Trace::Agents, Trace::Models, Trace::Tools])
        .trace_file("trace.jsonl")
        .checkpoints(Storage::sqlite("runs.db"));
    let (built, run_id) = agent.start(PROMPT).await.unwrap();
    let window = Duration::from_secs(60);
    built.resume_for(run_id, window).await.unwrap();
    let nothing = Vec::<Message>::new();
    built.continue_from(run_id, 1, nothing).await.unwrap();
}

async fn windows_graph() {
    let node = echo("a")
        .api_key_env(KEY_VAR)
        .model_client(calc_model())
        .tool(leak(KEY.into()));
    let graph = Graph::new("g")
        .logging(true)
        .tracing(true)
        .trace_file("trace.jsonl")
        .checkpoints(Storage::sqlite("runs.db"))
        .agent("a", node);
    let built = graph.build().await.unwrap();
    let run_id = built.start(PROMPT).await.unwrap();
    let window = Duration::from_secs(60);
    built.resume_for(run_id, window).await.unwrap();
}

#[test]
fn a_run_taken_in_windows_or_forked_is_traced_and_logged_like_run() {
    for (case, root, calls) in [
        ("windows:agent", "agent.run", 3),
        ("windows:graph", "graph.run", 2),
    ] {
        let ran = child_log(case, None);
        for (output, text) in [("log", ran.log()), ("file", ran.file("trace.jsonl"))] {
            let roots = parsed(&text)
                .iter()
                .filter(|r| r["t"] == "start" && r["name"] == root)
                .count();
            assert_eq!(roots, calls, "{case} {output}");
            assert!(text.contains("\"probe\""), "{case} {output}: no probe");
            assert!(!text.contains(PROMPT), "{case} {output}: the prompt");
            assert!(!text.contains(KEY), "{case} {output}: the key");
        }
    }
}

const ENTRIES: &[&str] = &[
    "agent",
    "stream",
    "batch",
    "start",
    "members",
    "team",
    "graph",
    "graph-stream",
    "graph-start",
    "tool-call",
];

async fn enter(case: &str) {
    let (entry, ops) = case.split_once('/').unwrap();
    match entry {
        "agent" | "stream" | "batch" | "tool-call" => Box::pin(enter_agent(entry, ops)).await,
        "start" => Box::pin(enter_start(ops)).await,
        "members" | "team" => Box::pin(enter_leader(entry, ops)).await,
        _ => Box::pin(enter_graph(entry, ops)).await,
    }
}

async fn enter_agent(entry: &str, ops: &str) {
    let agent = set_agent(echo("lead"), ops);
    match entry {
        "agent" => drop(Box::pin(agent.run("hi")).await.unwrap()),
        "stream" => {
            let stream = Box::pin(agent.stream("hi")).await.unwrap();
            stream.finish().await.unwrap();
        }
        "batch" => {
            let built = Box::pin(agent.build()).await.unwrap();
            let runs = built.batch(["a", "b"], 2).await.unwrap();
            assert!(runs.iter().all(Result::is_ok));
        }
        _ => {
            let built = Box::pin(agent.build()).await.unwrap();
            let task = json!({"task": "go"});
            let context = ToolContext::default();
            Box::pin(built.call(task, &context)).await.unwrap();
        }
    }
}

async fn enter_start(ops: &str) {
    let agent = set_agent(echo("lead"), ops).checkpoints(Storage::sqlite("runs.db"));
    let (built, run_id) = Box::pin(agent.start("hi")).await.unwrap();
    let window = Duration::from_secs(60);
    built.resume_for(run_id, window).await.unwrap();
}

async fn enter_leader(entry: &str, ops: &str) {
    let agent = set_agent(echo("lead"), ops);
    let lead = match entry {
        "members" => agent.model_client(calls("m0")).agent_tool(echo("m0")),
        _ => agent.members([echo("m0"), echo("m1")], TeamMode::Broadcast),
    };
    Box::pin(lead.run("hi")).await.unwrap();
}

async fn enter_graph(entry: &str, ops: &str) {
    let part = Graph::new("c").agent("b", echo("b"));
    let graph = set_graph(Graph::new("g"), ops)
        .agent("a", echo("a"))
        .subgraph("s", part);
    match entry {
        "graph" => drop(Box::pin(graph.run("hi")).await.unwrap()),
        "graph-stream" => {
            let stream = Box::pin(graph.stream("hi")).await.unwrap();
            stream.finish().await.unwrap();
        }
        "graph-start" => {
            let stored = graph.checkpoints(Storage::sqlite("runs.db"));
            let built = Box::pin(stored.build()).await.unwrap();
            let run_id = built.start("hi").await.unwrap();
            let window = Duration::from_secs(60);
            built.resume_for(run_id, window).await.unwrap();
        }
        other => panic!("unknown entry {other}"),
    }
}

async fn quiet_inside() {
    let quiet = echo("quiet")
        .logging(false)
        .model_client(calc_model())
        .tool(leak("from the quiet agent".into()));
    let built = quiet.build().await.unwrap();
    let step = tool("ask", "Asks the quiet agent", move |args: InnerArgs| {
        let built = built.clone();
        async move { built.run(args.input).await.unwrap() }
    });
    Graph::new("outer")
        .logging(true)
        .step("ask", step)
        .run("hi")
        .await
        .unwrap();
}

#[test]
fn logging_off_in_code_holds_however_a_run_steps() {
    let mut wrong = Vec::new();
    let settings = [("", true), ("off", false), ("level-off", false)];
    for entry in ENTRIES {
        for (ops, logs) in settings {
            let ran = child_log(&format!("enter:{entry}/{ops}"), Some("info"));
            if ran.dir.path().join("log").exists() != logs {
                wrong.push(format!("{entry} with `{ops}`: log folder is not {logs}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_scope_that_is_already_there_decides_for_an_agent_with_logging_off() {
    let ran = child_log("quiet-inside", None);
    assert!(ran.log().contains("from the quiet agent"));
}

async fn batch_scope() {
    let each = echo("each")
        .model_client(calc_model())
        .tool(leak("from the batch".into()));
    let built = each.build().await.unwrap();
    let step = tool("ask", "Asks in a batch", move |args: InnerArgs| {
        let built = built.clone();
        async move {
            let inputs = [args.input.clone(), args.input];
            built.batch(inputs, 2).await.unwrap().len()
        }
    });
    let graph = watched_graph("outer").step("ask", step);
    graph.run("hi").await.unwrap();
}

#[test]
fn a_batch_inside_a_traced_scope_records_in_it() {
    let ran = child_log("batch-scope", None);
    assert!(ran.log().contains("from the batch"), "not in the log");
    let file = ran.file("trace.jsonl");
    assert!(file.contains("from the batch"), "not in the trace file");
}

fn in_turn(turns: Vec<(&'static str, Value)>) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |req| {
        let answered = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter(|p| matches!(p, ContentPart::ToolResult { .. }))
            .count();
        let Some((name, arguments)) = turns.get(answered) else {
            return text_reply("done", 10);
        };
        let call = ContentPart::ToolCall {
            id: format!("c{answered}"),
            name: (*name).into(),
            arguments: arguments.clone(),
        };
        Ok(CompletionResponse {
            message: Message::new(Role::Assistant, vec![call]).unwrap(),
            usage: Default::default(),
            stop: StopReason::ToolUse,
        })
    }))
}

fn asking(built: BuiltAgent, batched: bool) -> impl Tool + 'static {
    tool("ask", "Asks the finished agent", move |args: InnerArgs| {
        let built = built.clone();
        async move {
            if !batched {
                return built.run(args.input).await.unwrap();
            }
            let runs = built.batch([args.input], 1).await.unwrap();
            format!("{} runs", runs.len())
        }
    })
}

async fn finished_agent(traced: bool) -> BuiltAgent {
    let mut finished = keyed("finished", 0).agent_tool(keyed("finished", 1));
    if traced {
        finished = finished.tracing(true).trace_file("member.jsonl");
    }
    Box::pin(finished.build()).await.unwrap()
}

fn leader_of(how: &str, built: BuiltAgent) -> Agent {
    let keys = [planted_key("finished", 0), planted_key("finished", 1)].join(" ");
    let first = match how {
        "tool" | "traced-tool" => ("m0", json!({"task": "go"})),
        _ => ("ask", json!({"input": "go"})),
    };
    let turns = vec![first, ("add", json!({"a": 1, "b": 2}))];
    let lead = echo("lead").model_client(in_turn(turns)).tool(leak(keys));
    let lead = match how {
        "tool" | "traced-tool" => lead.tool(built),
        _ => lead.tool(asking(built, how == "batch")),
    };
    watched(lead)
}

fn asking_graph(built: BuiltGraph, streamed: bool) -> impl Tool + 'static {
    let built = Arc::new(built);
    tool("ask", "Asks the finished graph", move |args: InnerArgs| {
        let built = built.clone();
        async move {
            if !streamed {
                return built.run(args.input).await.unwrap().to_string();
            }
            let stream = built.stream(args.input).await.unwrap();
            stream.finish().await.unwrap().output().to_string()
        }
    })
}

async fn told_graph(streamed: bool) {
    let inner = Graph::new("inner").agent("b", keyed("finished", 1));
    let finished = Graph::new("finished")
        .agent("a", keyed("finished", 0))
        .subgraph("s", inner);
    let built = Box::pin(finished.build()).await.unwrap();
    let keys = [planted_key("finished", 0), planted_key("finished", 1)].join(" ");
    let turns = vec![
        ("ask", json!({"input": "go"})),
        ("add", json!({"a": 1, "b": 2})),
    ];
    let lead = echo("lead")
        .model_client(in_turn(turns))
        .tool(leak(keys))
        .tool(asking_graph(built, streamed));
    Box::pin(watched(lead).run("hi")).await.unwrap();
}

async fn told(how: &str) {
    if how.starts_with("graph-") {
        return told_graph(how == "graph-stream").await;
    }
    let built = Box::pin(finished_agent(how == "traced-tool")).await;
    Box::pin(leader_of(how, built).run("hi")).await.unwrap();
}

#[test]
fn a_finished_agent_tells_the_scope_around_it_its_keys() {
    let mut leaks = Vec::new();
    for how in ["tool", "traced-tool", "closure", "batch"] {
        let ran = child_log(&format!("told:{how}"), None);
        let outputs = [("log", ran.log()), ("trace file", ran.file("trace.jsonl"))];
        for (output, text) in outputs {
            assert!(
                text.contains("\"probe\""),
                "{how}: no probe in the {output}"
            );
            for n in 0..2 {
                if text.contains(&planted_key("finished", n)) {
                    leaks.push(format!("{how}: key {n} in the {output}"));
                }
            }
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
}

#[test]
fn a_finished_graph_tells_the_scope_around_it_its_keys() {
    let mut leaks = Vec::new();
    for how in ["graph-run", "graph-stream"] {
        let ran = child_log(&format!("told:{how}"), None);
        let outputs = [("log", ran.log()), ("trace file", ran.file("trace.jsonl"))];
        for (output, text) in outputs {
            assert!(
                text.contains("\"probe\""),
                "{how}: no probe in the {output}"
            );
            for n in 0..2 {
                if text.contains(&planted_key("finished", n)) {
                    leaks.push(format!("{how}: key {n} in the {output}"));
                }
            }
        }
    }
    assert!(leaks.is_empty(), "{leaks:#?}");
}

#[test]
fn a_shared_quiet_agent_or_graph_keeps_no_key_of_one_run_for_the_next() {
    for kind in ["agent", "graph"] {
        let ran = child_log(&format!("tenants:{kind}"), Some("info"));
        let log = ran.log();
        let mut leaks = Vec::new();
        for n in 0..TENANTS {
            let key = tenant_key(n);
            let file = ran.file(&format!("tenant-{n}.jsonl"));
            assert!(file.contains("\"probe\""), "{kind}: no probe of {n}");
            if file.contains(&key) {
                leaks.push(format!("key {n} in its trace file"));
            }
            if log.contains(&key) {
                leaks.push(format!("key {n} in the log"));
            }
        }
        assert!(leaks.is_empty(), "{kind}: {leaks:#?}");
        let traces: BTreeSet<String> = ran
            .records()
            .iter()
            .filter(|record| record["name"] == "probe")
            .map(|record| record["trace"].to_string())
            .collect();
        assert_eq!(traces.len(), TENANTS, "{kind}: one trace id per run");
    }
}

#[test]
fn a_graph_with_more_keys_than_can_be_scrubbed_is_not_logged() {
    let ran = child_log("overfull", Some("info"));
    for text in [ran.stderr.clone(), ran.log()] {
        assert!(!text.contains("sk-planted"), "a planted key was written");
        let warnings = text.matches("log.unavailable").count();
        assert_eq!(warnings, 1, "{text}");
    }
    let others: Vec<Value> = ran
        .records()
        .into_iter()
        .filter(|r| r["t"] != "header" && r["t"] != "footer" && r["name"] != "log.unavailable")
        .collect();
    assert!(others.is_empty(), "{others:#?}");
}

#[test]
fn the_over_limit_warning_is_written_when_the_scope_around_does_not_take_it() {
    for scope in ["quiet", "unlisted"] {
        let ran = child_log(&format!("overfull-inside:{scope}"), Some("info"));
        for text in [ran.stderr.clone(), ran.log()] {
            let warnings = text.matches("log.unavailable").count();
            assert_eq!(warnings, 1, "{scope}: {text}");
        }
    }
}

#[test]
fn an_error_text_kept_over_an_approval_pause_has_the_model_key_replaced() {
    let ran = child_log("carried", Some("info"));
    let mut unread = vec![ran.dir.path().to_path_buf()];
    let mut with_key = Vec::new();
    while let Some(dir) = unread.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                unread.push(path);
            } else if String::from_utf8_lossy(&fs::read(&path).unwrap()).contains(KEY) {
                with_key.push(path);
            }
        }
    }
    assert!(with_key.is_empty(), "{with_key:#?}");
    assert!(!ran.stderr.contains(KEY));
    assert!(ran.file("mid.jsonl").contains("[redacted]"));
}
