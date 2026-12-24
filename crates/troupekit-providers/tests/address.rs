use crate::common::golden_text;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use troupekit_providers::model::{Endpoint, HttpModel, Model};
use troupekit_providers::request::{CompletionRequest, Delta};
use troupekit_providers::transport::{Scripted, ScriptedTransport};
use troupekit_providers::wire::{AuthStyle, Protocol, Quirks};
use troupekit_trace::{JsonlSink, LogLevel, MemorySink, TraceSink, Tracer};

const CASE: &str = "TROUPEKIT_TEST_ADDRESS_CASE";
const DIR: &str = "TROUPEKIT_TEST_ADDRESS_DIR";
const PATH_KEY: &str = "planted-path-key-Qz7";

#[derive(Clone, Copy, PartialEq)]
enum Call {
    Complete,
    Stream,
    Failed,
}

async fn send(base_url: &str, call: Call, tracer: &Tracer) {
    let (status, body) = match call {
        Call::Complete => (200, golden_text("openai_reply.json")),
        Call::Stream => (200, golden_text("openai_stream.sse")),
        Call::Failed => (500, "upstream failed".to_owned()),
    };
    let transport = Arc::new(ScriptedTransport::new(vec![Scripted::body(status, body)]));
    let endpoint = Endpoint {
        protocol: Protocol::OpenAi,
        base_url: base_url.to_owned(),
        auth: AuthStyle::Bearer,
        quirks: Quirks::default(),
    };
    let key = troupekit_core::secret::Secret::new("planted-header-key".into()).unwrap();
    let model = HttpModel::new("vendor/m-1", "m-1", endpoint, Some(key), transport).unwrap();
    let req = CompletionRequest::user("hi", 10);
    let reply = if call == Call::Stream {
        tracer
            .in_scope(model.stream(&req, &mut |_: &Delta| {}))
            .await
    } else {
        tracer.in_scope(model.complete(&req)).await
    };
    assert_eq!(reply.is_err(), call == Call::Failed, "{reply:?}");
}

fn read_all(dir: &Path) -> String {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect()
}

#[tokio::test]
async fn log_child() {
    let Some(case) = std::env::var(CASE).ok() else {
        return;
    };
    let dir = PathBuf::from(std::env::var_os(DIR).unwrap());
    let (call, content) = case.split_once(':').unwrap();
    let call = match call {
        "complete" => Call::Complete,
        "stream" => Call::Stream,
        _ => Call::Failed,
    };
    let level = if call == Call::Failed {
        LogLevel::Info
    } else {
        LogLevel::Debug
    };
    let sink = JsonlSink::create(dir.join("trace.jsonl")).unwrap();
    let tracer = Tracer::builder()
        .content(content == "on")
        .sink(Arc::new(sink))
        .log(level)
        .build()
        .unwrap();
    let base_url = format!("https://gw.test:8443/{PATH_KEY}/v1");
    send(&base_url, call, &tracer).await;
}

/// Runs `case` in a child process, because the process log takes its folder
/// from the environment. The child logs a successful call at debug level,
/// since the default level writes only a failed one. Returns the trace file text and the log text.
fn run_case(case: &str) -> (String, String) {
    let name = format!(
        "troupekit-address-{}-{}",
        std::process::id(),
        case.replace(':', "-")
    );
    let dir = std::env::temp_dir().join(name);
    let log_dir = dir.join("log");
    std::fs::create_dir_all(&dir).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "address::log_child", "--test-threads=1"])
        .env(CASE, case)
        .env(DIR, &dir)
        .env("TROUPEKIT_LOG_DIR", &log_dir)
        .env_remove("TROUPEKIT_LOG")
        .status()
        .unwrap();
    assert!(status.success(), "{case}");
    let trace = std::fs::read_to_string(dir.join("trace.jsonl")).unwrap();
    let log = read_all(&log_dir);
    std::fs::remove_dir_all(&dir).unwrap();
    (trace, log)
}

#[test]
fn a_key_in_the_address_path_stays_out_of_the_log_and_a_trace_without_content() {
    for call in ["complete", "stream", "failed"] {
        let (trace, log) = run_case(&format!("{call}:off"));
        assert!(
            trace.contains("\"url\":\"https://gw.test:8443\""),
            "{trace}"
        );
        assert!(!trace.contains(PATH_KEY), "{call} trace: {trace}");
        assert!(!log.contains(PATH_KEY), "{call} log: {log}");
        assert!(
            log.contains("\"url\":\"https://gw.test:8443\""),
            "{call}: {log}"
        );
    }
}

#[test]
fn a_trace_with_content_keeps_the_address_path_and_the_log_does_not() {
    for call in ["complete", "stream", "failed"] {
        let (trace, log) = run_case(&format!("{call}:on"));
        assert!(
            trace.contains(&format!("/{PATH_KEY}/v1")),
            "{call}: {trace}"
        );
        assert!(!log.contains(PATH_KEY), "{call} log: {log}");
    }
}

#[tokio::test]
async fn model_http_splits_the_address_into_origin_and_path() {
    let cases = [
        ("https://h.test", "https://h.test", None),
        ("https://h.test/", "https://h.test", None),
        (
            "https://h.test:8443/a/v1",
            "https://h.test:8443",
            Some("/a/v1"),
        ),
        (
            "http://[::1]:8080/a/v1/",
            "http://[::1]:8080",
            Some("/a/v1/"),
        ),
        ("http://[::1]", "http://[::1]", None),
        (
            "https://user:pw@h.test/a?key=q#f",
            "https://h.test",
            Some("/a"),
        ),
    ];
    for (base_url, origin, path) in cases {
        let sink = Arc::new(MemorySink::default());
        let tracer = Tracer::builder()
            .content(true)
            .sink(sink.clone() as Arc<dyn TraceSink>)
            .log(LogLevel::Off)
            .build()
            .unwrap();
        send(base_url, Call::Complete, &tracer).await;
        drop(tracer);
        let start = sink
            .lines()
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|r| r["t"] == "start" && r["name"] == "model.http")
            .expect("a model.http span");
        assert_eq!(start["fields"]["url"], origin, "{base_url}");
        assert_eq!(start["fields"]["path"].as_str(), path, "{base_url}");
    }
}
