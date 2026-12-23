use crate::common::*;
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use troupekit::prelude::{LogLevel, Trace};
use troupekit::{Agent, Graph, tool};
use troupekit_core::error::ProviderErrorKind;
use troupekit_trace::{content, trace};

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
        "node-settings" => {
            let child = Graph::new("child").logging(true).agent("b", echo("b"));
            Graph::new("g")
                .agent("a", echo("a").log_level(LogLevel::Debug))
                .subgraph("s", child)
                .run("hi")
                .await
                .unwrap();
        }
        "secret-name" => {
            echo(KEY)
                .api_key_env(KEY_VAR)
                .logging(true)
                .run("hi")
                .await
                .unwrap();
        }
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
        ("", None, false),
        ("", Some("info"), true),
        ("", Some("off"), false),
        ("", Some("loud"), false),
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
        ("untraced", None, false),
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
    for case in ["agent:on", "graph:on"] {
        let ran = child_run(case, None, "blocker/log");
        assert!(
            ran.stderr.contains("log file unavailable"),
            "{case}: {}",
            ran.stderr
        );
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
    assert!(
        records
            .iter()
            .filter(|r| r.get("cat").is_some())
            .all(|r| r["trace"] == graph_trace),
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

#[test]
fn a_graph_does_not_read_the_log_setting_of_a_node_or_subgraph() {
    let ran = child_log("node-settings", None);
    assert!(ran.log_files().is_empty(), "{}", ran.log());
}
