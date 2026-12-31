use crate::common::*;
use serde_json::Value;
use std::sync::Arc;
use troupekit::prelude::Trace;
use troupekit::{Agent, Graph};
use troupekit_core::message::Message;
use troupekit_trace::MemorySink;

fn echo(name: &str) -> Agent {
    Agent::new(name)
        .instructions("Echo the user.")
        .model("fake/m")
        .model_client(echo_model())
}

fn records(lines: &[String]) -> Vec<Value> {
    lines
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn file_lines(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn names(records: &[Value], t: &str) -> Vec<String> {
    records
        .iter()
        .filter(|r| r["t"] == t)
        .map(|r| r["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn tracing_true_writes_jsonl_with_all_categories_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("echo.jsonl");
    let outcome = echo("echo")
        .tracing(true)
        .trace_file(&path)
        .run_with("hi")
        .await
        .unwrap();
    assert_eq!(outcome.trace_path(), Some(path.as_path()));
    let records = records(&file_lines(&path));
    let header = &records[0];
    assert_eq!(header["t"], "header");
    assert_eq!(header["name"], "echo");
    assert_eq!(header["content"], false);
    let categories: Vec<&str> = header["categories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert_eq!(categories.len(), 11);
    for t in Trace::ALL {
        assert!(categories.contains(&t.as_str()), "missing {}", t.as_str());
    }
    let run = records
        .iter()
        .find(|r| r["t"] == "start" && r["name"] == "agent.run")
        .expect("an agent.run root span");
    assert_eq!(run["parent"], 0);
    assert_eq!(run["cat"], "agents");
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == run["span"])
        .expect("the run span ends");
    assert!(end["fields"]["run_id"].as_str().unwrap().len() > 8);
    assert!(names(&records, "start").contains(&"model.call".to_owned()));
}

#[tokio::test]
async fn a_streamed_run_that_does_not_start_records_a_reason() {
    let sink = Arc::new(MemorySink::default());
    let built = echo("echo")
        .tracing(true)
        .trace_to(sink.clone())
        .build()
        .await
        .unwrap();
    assert!(built.stream(Vec::<Message>::new()).await.is_err());
    drop(built);
    let records = records(&sink.lines());
    let reasons: Vec<&Value> = records
        .iter()
        .filter_map(|record| record["fields"].get("reason"))
        .collect();
    assert_eq!(reasons, ["agent"], "{records:#?}");
}

#[tokio::test]
async fn build_spans_are_inside_the_trace() {
    let sink = Arc::new(MemorySink::default());
    let built = echo("echo")
        .law("forall x: x == x")
        .tracing(true)
        .trace_to(sink.clone())
        .build()
        .await
        .unwrap();
    built.run("hi").await.unwrap();
    built.run("again").await.unwrap();
    drop(built);
    let records = records(&sink.lines());
    let trace = records[0]["trace"].clone();
    assert!(records.iter().all(|r| r["trace"] == trace), "one trace");
    let load = records
        .iter()
        .position(|r| r["t"] == "event" && r["name"] == "law.load")
        .expect("a law.load event at build");
    assert_eq!(records[load]["fields"]["source"], "inline");
    let first_run = records
        .iter()
        .position(|r| r["t"] == "start" && r["name"] == "agent.run")
        .unwrap();
    assert!(load < first_run, "build records come before the first run");
    let runs = names(&records, "start")
        .iter()
        .filter(|n| *n == "agent.run")
        .count();
    assert_eq!(runs, 2, "one root span per run");
}

#[tokio::test]
async fn trace_list_limits_categories() {
    let sink = Arc::new(MemorySink::default());
    echo("echo")
        .trace([Trace::Agents])
        .trace_to(sink.clone())
        .run("hi")
        .await
        .unwrap();
    let records = records(&sink.lines());
    assert_eq!(records[0]["categories"], serde_json::json!(["agents"]));
    let named = records
        .iter()
        .filter(|r| r["t"] == "start" || r["t"] == "event");
    assert!(named.clone().count() > 0);
    assert!(named.into_iter().all(|r| r["cat"] == "agents"));
    assert!(names(&records, "start").contains(&"agent.run".to_owned()));

    let none = Arc::new(MemorySink::default());
    echo("echo")
        .trace([])
        .trace_to(none.clone())
        .run("hi")
        .await
        .unwrap();
    assert!(none.lines().is_empty(), "an empty list is tracing off");
}

#[tokio::test]
async fn trace_content_off_by_default() {
    let canary = "content-canary-4417";
    let off = Arc::new(MemorySink::default());
    echo("echo")
        .tracing(true)
        .trace_to(off.clone())
        .run(canary)
        .await
        .unwrap();
    assert!(!off.lines().is_empty());
    assert!(off.lines().iter().all(|l| !l.contains(canary)));

    let on = Arc::new(MemorySink::default());
    echo("echo")
        .tracing(true)
        .trace_content(true)
        .trace_to(on.clone())
        .run(canary)
        .await
        .unwrap();
    assert!(on.lines().iter().any(|l| l.contains(canary)));
}

#[tokio::test]
async fn api_key_is_scrubbed_from_spans() {
    let key = "sk-kit-trace-canary-5521";
    let sink = Arc::new(MemorySink::default());
    echo("echo")
        .api_key(secret(key))
        .tracing(true)
        .trace_content(true)
        .trace_to(sink.clone())
        .run(format!("my key is {key}"))
        .await
        .unwrap();
    let lines = sink.lines();
    assert!(lines.iter().all(|l| !l.contains(key)), "key leaked");
    assert!(lines.iter().any(|l| l.contains("[redacted]")));
}

#[tokio::test]
async fn graph_tracing_covers_agent_nodes() {
    let sink = Arc::new(MemorySink::default());
    Graph::new("pipe")
        .agent("first", echo("first"))
        .agent("second", echo("second"))
        .edge("first", "second")
        .tracing(true)
        .trace_to(sink.clone())
        .run("hi")
        .await
        .unwrap();
    let records = records(&sink.lines());
    assert_eq!(records[0]["name"], "pipe");
    let starts = names(&records, "start");
    assert_eq!(starts.iter().filter(|n| *n == "graph.run").count(), 1);
    assert!(starts.contains(&"graph.step".to_owned()));
    assert!(starts.contains(&"model.call".to_owned()));
    let root = records
        .iter()
        .find(|r| r["t"] == "start" && r["name"] == "graph.run")
        .unwrap();
    assert_eq!(root["parent"], 0);

    let err = Graph::new("pipe")
        .agent("first", echo("first").tracing(true))
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("tracing"), "{err}");
}

#[tokio::test]
async fn trace_path_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("t.jsonl");
    let built = echo("echo")
        .tracing(true)
        .trace_file(&path)
        .build()
        .await
        .unwrap();
    assert_eq!(built.trace_path(), Some(path.as_path()));
    assert!(path.exists());

    let to_sink = echo("echo")
        .tracing(true)
        .trace_to(Arc::new(MemorySink::default()))
        .build()
        .await
        .unwrap();
    assert_eq!(to_sink.trace_path(), None);

    let off_path = dir.path().join("off.jsonl");
    let off = echo("echo").trace_file(&off_path).build().await.unwrap();
    assert_eq!(off.trace_path(), None);
    assert!(!off_path.exists(), "no file without tracing");
    let outcome = off.run_with("hi").await.unwrap();
    assert_eq!(outcome.trace_path(), None);

    let dir_graph = dir.path().join("g.jsonl");
    let graph = Graph::new("pipe")
        .agent("first", echo("first"))
        .tracing(true)
        .trace_file(&dir_graph)
        .build()
        .await
        .unwrap();
    assert_eq!(graph.trace_path(), Some(dir_graph.as_path()));
    let report = graph.run_with("hi").await.unwrap();
    assert_eq!(report.trace_path(), Some(dir_graph.as_path()));
}

fn root<'a>(records: &'a [Value], name: &str) -> &'a Value {
    records
        .iter()
        .find(|r| r["t"] == "start" && r["name"] == name)
        .unwrap_or_else(|| panic!("no {name} root span"))
}

#[tokio::test]
async fn streamed_agent_run_writes_its_spans() {
    let sink = Arc::new(MemorySink::default());
    let built = echo("echo")
        .tracing(true)
        .trace_to(sink.clone())
        .build()
        .await
        .unwrap();
    let stream = built.stream("hi").await.unwrap();
    let outcome = stream.finish().await.unwrap();
    drop(stream);
    drop(built);
    let records = records(&sink.lines());
    let run = root(&records, "agent.run");
    assert_eq!(run["parent"], 0);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == run["span"])
        .expect("the run span ends");
    assert_eq!(end["fields"]["run_id"], outcome.run_id().to_string());
    assert_eq!(end["ok"], true, "{end}");
    assert!(names(&records, "start").contains(&"model.call".to_owned()));
}

#[tokio::test]
async fn streamed_run_that_fails_to_start_writes_a_failed_root_span() {
    let sink = Arc::new(MemorySink::default());
    let built = echo("echo")
        .tracing(true)
        .trace_to(sink.clone())
        .build()
        .await
        .unwrap();
    let no_input: Vec<troupekit_core::message::Message> = Vec::new();
    assert!(built.stream(no_input).await.is_err());
    drop(built);
    let records = records(&sink.lines());
    let run = root(&records, "agent.run");
    assert_eq!(run["parent"], 0);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == run["span"])
        .expect("the run span ends");
    assert_eq!(end["ok"], false);
}

#[tokio::test]
async fn streamed_graph_run_writes_its_spans() {
    let sink = Arc::new(MemorySink::default());
    let built = Graph::new("pipe")
        .agent("first", echo("first"))
        .agent("second", echo("second"))
        .edge("first", "second")
        .tracing(true)
        .trace_to(sink.clone())
        .build()
        .await
        .unwrap();
    let stream = built.stream("hi").await.unwrap();
    stream.finish().await.unwrap();
    drop(stream);
    drop(built);
    let records = records(&sink.lines());
    let run = root(&records, "graph.run");
    assert_eq!(run["parent"], 0);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == run["span"])
        .expect("the run span ends");
    assert_eq!(end["ok"], true, "{end}");
    let starts = names(&records, "start");
    assert!(starts.contains(&"graph.step".to_owned()));
    assert!(starts.contains(&"model.call".to_owned()));
}

#[tokio::test]
async fn graph_answer_is_traced() {
    let sink = Arc::new(MemorySink::default());
    let built = Graph::new("gate")
        .agent("first", echo("first"))
        .approval("ok", "Ship it?")
        .agent("second", echo("second"))
        .edge("first", "ok")
        .edge("ok", "second")
        .tracing(true)
        .trace_to(sink.clone())
        .build()
        .await
        .unwrap();
    let id = match built.run_with("hi").await.unwrap_err() {
        troupekit::KitError::Paused { run_id, .. } => run_id,
        other => panic!("expected a pause, got {other}"),
    };
    let before = names(&records(&sink.lines()), "start");
    let steps_before = before.iter().filter(|n| *n == "graph.step").count();
    assert_eq!(before.iter().filter(|n| *n == "graph.run").count(), 1);
    built
        .answer(id, "ok", serde_json::json!(true))
        .await
        .unwrap();
    let after = names(&records(&sink.lines()), "start");
    assert_eq!(
        after.iter().filter(|n| *n == "graph.run").count(),
        2,
        "answer opens its own root span"
    );
    assert!(
        after.iter().filter(|n| *n == "graph.step").count() > steps_before,
        "the steps after the answer are traced"
    );
}

#[tokio::test]
async fn graph_refuses_a_persona_that_turns_on_its_own_tracing() {
    let traced = Agent::from_toml(
        "name = \"echo\"\ndisplay_name = \"Echo\"\nrole = \"Echoes.\"\ngoal = \"Echo.\"\n\
         instructions = \"Echo the user.\"\nmodel = \"fake/m\"\n\
         trace = true\ntrace_content = true\ntrace_file = \"x.jsonl\"\n",
    )
    .model_client(echo_model());
    let err = Graph::new("pipe")
        .agent("first", traced)
        .build()
        .await
        .expect_err("a graph took a persona that turns on its own tracing");
    assert!(
        err.to_string().contains("turns on tracing in its persona"),
        "{err}"
    );
}

#[tokio::test]
async fn an_agent_with_members_writes_one_trace_file() {
    let dir = tempfile::tempdir().unwrap();
    let shapes = [
        ("tool", echo("lead").agent_tool(echo("helper"))),
        ("delegate", echo("lead").delegates([echo("helper")])),
        ("team", echo("lead").manages([echo("helper")])),
        (
            "both",
            echo("lead")
                .agent_tool(echo("helper"))
                .manages([echo("worker")]),
        ),
    ];
    for (shape, agent) in shapes {
        let path = dir.path().join(format!("{shape}.jsonl"));
        let built = agent.tracing(true).trace_file(&path).build().await;
        let built = built.unwrap_or_else(|e| panic!("{shape}: {e}"));
        assert_eq!(built.trace_path(), Some(path.as_path()), "{shape}");
        drop(built);
        let headers = records(&file_lines(&path))
            .iter()
            .filter(|r| r["t"] == "header")
            .count();
        assert_eq!(headers, 1, "{shape}");
    }
}

struct Hangs;

#[async_trait::async_trait]
impl troupekit_core::store::CheckpointStore for Hangs {
    async fn save(
        &self,
        _cp: troupekit_core::store::Checkpoint,
    ) -> Result<(), troupekit_core::error::CoreError> {
        std::future::pending().await
    }

    async fn latest(
        &self,
        _run_id: troupekit_core::ids::RunId,
    ) -> Result<Option<troupekit_core::store::Checkpoint>, troupekit_core::error::CoreError> {
        Ok(None)
    }
}

fn assert_root_failed(sink: &MemorySink, name: &str) {
    let records = records(&sink.lines());
    let run = root(&records, name);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == run["span"])
        .expect("the run span ends");
    assert_eq!(end["ok"], false, "{end}");
}

#[tokio::test]
async fn agent_run_dropped_during_setup_writes_a_failed_root_span() {
    let sink = Arc::new(MemorySink::default());
    let built = echo("echo")
        .tracing(true)
        .trace_to(sink.clone())
        .checkpoints(troupekit::Storage::custom(Arc::new(Hangs)))
        .build()
        .await
        .unwrap();
    let timed = tokio::time::timeout(std::time::Duration::from_millis(100), built.stream("hi"));
    assert!(timed.await.is_err(), "setup should hang");
    drop(built);
    assert_root_failed(&sink, "agent.run");
}

#[tokio::test]
async fn graph_run_dropped_during_setup_writes_a_failed_root_span() {
    let sink = Arc::new(MemorySink::default());
    let built = Graph::new("pipe")
        .agent("first", echo("first"))
        .tracing(true)
        .trace_to(sink.clone())
        .checkpoints(troupekit::Storage::custom(Arc::new(Hangs)))
        .build()
        .await
        .unwrap();
    let timed = tokio::time::timeout(std::time::Duration::from_millis(100), built.stream("hi"));
    assert!(timed.await.is_err(), "setup should hang");
    drop(built);
    assert_root_failed(&sink, "graph.run");
}
