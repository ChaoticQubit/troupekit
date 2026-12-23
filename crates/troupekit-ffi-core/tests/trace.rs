use serde_json::Value;
use std::process::Command;
use std::sync::{Arc, Mutex};
use troupekit_ffi_core::{
    AgentBuilder, ErrorCode, GraphBuilder, HostError, HostModel, HostModelCaps, HostReply,
    HostRequest, LogLevel, TokenSink, TraceListener, set_log_dir,
};

const DIR_CASE: &str = "TROUPEKIT_TEST_FFI_LOG_DIR_CASE";
const KEY: &str = "sk-trace-test-7f3a9c1e5b2d4f60";
const CASE: &str = "TROUPEKIT_TEST_FFI_LOG_CASE";
const PROMPT: &str = "planted prompt about the merger";

struct Says(String);

impl HostModel for Says {
    fn id(&self) -> String {
        "host/says".into()
    }

    fn capabilities(&self) -> HostModelCaps {
        HostModelCaps::default()
    }

    fn generate(
        &self,
        _request: HostRequest,
        _sink: Arc<TokenSink>,
    ) -> Result<HostReply, HostError> {
        let mut reply = HostReply::default();
        reply.text = self.0.clone();
        reply.input_tokens = 5;
        reply.output_tokens = 1;
        Ok(reply)
    }
}

#[derive(Default)]
struct Lines(Mutex<Vec<String>>);

impl TraceListener for Lines {
    fn on_record(&self, line: String) {
        self.0.lock().unwrap().push(line);
    }
}

impl Lines {
    fn records(&self) -> Vec<Value> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|l| serde_json::from_str(l).expect("each record is one JSON line"))
            .collect()
    }
}

fn says(name: &str, text: &str) -> Arc<AgentBuilder> {
    AgentBuilder::new(name.into())
        .instructions("Reply.".into())
        .host_model(Arc::new(Says(text.into())))
}

fn categories(records: &[Value]) -> Vec<String> {
    let mut cats: Vec<String> = records
        .iter()
        .filter_map(|r| r["cat"].as_str().map(str::to_string))
        .collect();
    cats.sort();
    cats.dedup();
    cats
}

#[tokio::test]
async fn tracing_on_reaches_listener() {
    let lines = Arc::new(Lines::default());
    let agent = says("echo", "hi")
        .tracing(true)
        .trace_listener(lines.clone())
        .build()
        .await
        .expect("builds");
    assert_eq!(agent.run("hello".into()).await.expect("runs"), "hi");
    let records = lines.records();
    assert!(!records.is_empty(), "a traced run sends records");
    let cats = categories(&records);
    assert!(cats.contains(&"agents".to_string()), "{cats:?}");
    assert!(cats.contains(&"models".to_string()), "{cats:?}");
}

#[tokio::test]
async fn trace_categories_limit_the_records() {
    let lines = Arc::new(Lines::default());
    let agent = says("echo", "hi")
        .trace(vec!["models".into()])
        .trace_listener(lines.clone())
        .build()
        .await
        .expect("builds");
    agent.run("hello".into()).await.expect("runs");
    assert_eq!(categories(&lines.records()), vec!["models".to_string()]);
}

#[tokio::test]
async fn tracing_off_sends_nothing() {
    let lines = Arc::new(Lines::default());
    let agent = says("echo", "hi")
        .trace_listener(lines.clone())
        .build()
        .await
        .expect("builds");
    agent.run("hello".into()).await.expect("runs");
    assert!(lines.records().is_empty());
}

#[tokio::test]
async fn unknown_trace_category_refused() {
    let err = says("echo", "hi")
        .trace(vec!["tools".into(), "bogus".into()])
        .build()
        .await
        .expect_err("refused");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("`bogus`"), "{}", err.message);
    assert!(err.message.contains("routing"), "{}", err.message);
}

#[tokio::test]
async fn trace_never_holds_key() {
    let lines = Arc::new(Lines::default());
    let agent = says("echo", &format!("the key is {KEY}"))
        .api_key(KEY.into())
        .tracing(true)
        .trace_content(true)
        .trace_listener(lines.clone())
        .build()
        .await
        .expect("builds");
    agent.run(format!("repeat {KEY}")).await.expect("runs");
    let all = lines.0.lock().unwrap().clone();
    assert!(!all.is_empty());
    for line in &all {
        assert!(!line.contains(KEY), "key in a span: {line}");
    }
}

#[tokio::test]
async fn trace_jsonl_writes_the_file() {
    let dir = std::env::temp_dir().join(format!("troupekit-ffi-trace-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("run.jsonl");
    let _ = std::fs::remove_file(&path);
    let agent = says("echo", "hi")
        .tracing(true)
        .trace_jsonl(path.to_string_lossy().into_owned())
        .build()
        .await
        .expect("builds");
    agent.run("hello".into()).await.expect("runs");
    drop(agent);
    let text = std::fs::read_to_string(&path).expect("trace file written");
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(text.lines().count() > 0);
    for line in text.lines() {
        serde_json::from_str::<Value>(line).expect("one JSON record per line");
    }
}

#[tokio::test]
async fn graph_tracing_reaches_listener() {
    let lines = Arc::new(Lines::default());
    let graph = GraphBuilder::new("pair".into())
        .agent("a".into(), says("a", "hi"))
        .tracing(true)
        .trace_listener(lines.clone())
        .build()
        .await
        .expect("builds");
    graph.run("hello".into()).await.expect("runs");
    let cats = categories(&lines.records());
    assert!(cats.contains(&"graphs".to_string()), "{cats:?}");
}

#[tokio::test]
async fn graph_unknown_trace_category_refused() {
    let err = GraphBuilder::new("pair".into())
        .agent("a".into(), says("a", "hi"))
        .trace(vec!["bogus".into()])
        .build()
        .await
        .expect_err("refused");
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("`bogus`"), "{}", err.message);
}

struct Fails;

impl HostModel for Fails {
    fn id(&self) -> String {
        "host/fails".into()
    }

    fn capabilities(&self) -> HostModelCaps {
        HostModelCaps::default()
    }

    fn generate(
        &self,
        _request: HostRequest,
        _sink: Arc<TokenSink>,
    ) -> Result<HostReply, HostError> {
        Err(HostError::new("boom"))
    }
}

fn logged_agent(model: Arc<dyn HostModel>, ops: &str) -> Arc<AgentBuilder> {
    let mut agent = AgentBuilder::new("logged".into())
        .instructions("Reply.".into())
        .retries(0)
        .host_model(model);
    for op in ops.split(',') {
        agent = match op {
            "" => agent,
            "on" => agent.logging(true),
            "off" => agent.logging(false),
            level => agent.log_level(level_of(level)),
        };
    }
    agent
}

fn logged_graph(model: Arc<dyn HostModel>, ops: &str) -> Arc<GraphBuilder> {
    let mut graph = GraphBuilder::new("pair".into()).agent("a".into(), logged_agent(model, ""));
    for op in ops.split(',') {
        graph = match op {
            "" => graph,
            "on" => graph.logging(true),
            "off" => graph.logging(false),
            level => graph.log_level(level_of(level)),
        };
    }
    graph
}

fn level_of(name: &str) -> LogLevel {
    match name {
        "error" => LogLevel::Error,
        "warn" => LogLevel::Warn,
        "info" => LogLevel::Info,
        "debug" => LogLevel::Debug,
        "level-off" => LogLevel::Off,
        other => panic!("unknown level {other}"),
    }
}

async fn run_case(case: &str) {
    let (kind, ops) = case.split_once(':').expect("kind:ops");
    let (model, fails): (Arc<dyn HostModel>, bool) = match kind {
        "agent" | "graph" => (Arc::new(Says(format!("re: {PROMPT}"))), false),
        _ => (Arc::new(Fails), true),
    };
    let failed = if kind.starts_with("agent") {
        let agent = logged_agent(model, ops).build().await.expect("builds");
        agent.run(PROMPT.into()).await.is_err()
    } else {
        let graph = logged_graph(model, ops).build().await.expect("builds");
        graph.run(PROMPT.into()).await.is_err()
    };
    assert_eq!(failed, fails);
}

#[test]
fn log_child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_case(&case));
    std::fs::write("ran", "").unwrap();
}

fn child_log(case: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "trace::log_child", "--test-threads=1"])
        .current_dir(dir.path())
        .env(CASE, case)
        .env("TROUPEKIT_LOG_DIR", dir.path().join("log"))
        .env_remove("TROUPEKIT_LOG")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{case}: {stderr}");
    assert!(
        dir.path().join("ran").exists(),
        "{case}: the child did not run"
    );
    let Ok(entries) = std::fs::read_dir(dir.path().join("log")) else {
        return String::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect()
}

#[test]
fn logging_and_log_level_decide_what_is_written() {
    for kind in ["agent", "graph"] {
        for (ops, written) in [
            ("", false),
            ("on", true),
            ("off", false),
            ("info", true),
            ("debug", true),
            ("warn", false),
            ("error", false),
            ("level-off", false),
            ("on,off", false),
            ("off,on", true),
            ("on,level-off", false),
        ] {
            let log = child_log(&format!("{kind}:{ops}"));
            assert_eq!(
                log.contains(&format!("{kind}.run\"")),
                written,
                "{kind} [{ops}]: {log}"
            );
            assert!(!log.contains(PROMPT), "{kind} [{ops}]: {log}");
            if matches!(ops, "" | "off" | "level-off" | "on,off" | "on,level-off") {
                assert!(log.is_empty(), "{kind} [{ops}]: {log}");
            }
        }
    }
}

#[test]
fn a_failed_run_is_logged_at_error() {
    for kind in ["agent-fails", "graph-fails"] {
        let log = child_log(&format!("{kind}:error"));
        let records: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON record per line"))
            .collect();
        assert!(
            records
                .iter()
                .any(|r| r["t"] == "end" && r["level"] == "error"),
            "{kind}: {log}"
        );
        assert!(
            records
                .iter()
                .all(|r| r["level"] != "info" || r["t"] == "start"),
            "{kind}: {log}"
        );
        assert!(!log.contains(PROMPT), "{kind}: {log}");
    }
}

fn refused(path: &str) -> String {
    let error = set_log_dir(path.to_owned()).expect_err("refused");
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert!(
        !error.message.contains("planted-folder"),
        "{}",
        error.message
    );
    error.message
}

#[test]
fn log_dir_child() {
    let Ok(case) = std::env::var(DIR_CASE) else {
        return;
    };
    let folder = |name: &str| {
        let path = std::env::current_dir().unwrap().join(name);
        path.into_os_string().into_string().unwrap()
    };
    match case.as_str() {
        "writes" => {
            set_log_dir(folder("planted-folder")).expect("the first folder is taken");
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_case("agent:on"));
        }
        "empty" => assert!(refused("").contains("empty")),
        "second" => {
            set_log_dir(folder("planted-folder")).expect("the first folder is taken");
            set_log_dir(folder("planted-folder")).expect("the same folder again");
            refused(&folder("planted-folder-other"));
        }
        other => panic!("unknown case {other}"),
    }
    std::fs::write("ran", "").unwrap();
}

fn log_dir_case(case: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "trace::log_dir_child", "--test-threads=1"])
        .current_dir(dir.path())
        .env(DIR_CASE, case)
        .env_remove("TROUPEKIT_LOG_DIR")
        .env_remove("TROUPEKIT_LOG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{case}: {stdout}");
    assert!(
        dir.path().join("ran").exists(),
        "{case}: the child did not run"
    );
    dir
}

#[test]
fn set_log_dir_names_the_folder_of_the_log() {
    let dir = log_dir_case("writes");
    let log: String = std::fs::read_dir(dir.path().join("planted-folder"))
        .expect("the named folder is written")
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(log.contains("agent.run\""), "{log}");
    assert!(!dir.path().join("logs").exists());
}

#[test]
fn set_log_dir_refuses_an_empty_path() {
    log_dir_case("empty");
}

#[test]
fn set_log_dir_refuses_a_second_folder() {
    log_dir_case("second");
}
