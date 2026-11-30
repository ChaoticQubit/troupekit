use crate::harness::{
    child, greedy, is_role, model_turns, ready, Mode, Spend, ANTHROPIC, LOCAL_MAX_TOKENS,
};
use crate::row;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use troupekit::core::event::EventBody;
use troupekit::prelude::*;
use troupekit::providers::route::{DeviceState, NetworkState, RoutePolicy};
use troupekit::trace::MemorySink;

const CHAT: &str = "TROUPEKIT_TEST_GGUF";
const EMBED: &str = "TROUPEKIT_TEST_EMBED_GGUF";
const FETCH: &str = "run cargo xtask fetch-test-model (chat) or cargo xtask fetch-test-model embed and set the printed path";

static LOCAL_TOOL_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Returns a model file named by `env`, or skips the row when unset.
/// Panics when unset and `gguf` is listed in `E2E_REQUIRE`.
/// Output: the GGUF path, or none to skip.
fn gguf(env: &str) -> Option<PathBuf> {
    let path = std::env::var_os(env)
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    ready(
        "gguf",
        path.is_some(),
        &format!("{env} is not set: {FETCH}"),
    )
    .then(|| path.expect("checked above"))
}

/// Returns today's weather for a city.
#[tool]
fn local_weather(city: String) -> String {
    LOCAL_TOOL_CALLS.fetch_add(1, Ordering::SeqCst);
    format!("Sunny in {}. /no_think", city.trim())
}

/// Trims the run input.
#[tool]
fn tidy(input: String) -> String {
    input.trim().to_string()
}

#[tokio::test]
async fn local_agent_answers_offline() {
    let row = row!(
        "local.agent",
        "offline::local_agent_answers_offline",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    let outcome = Agent::new("pocket")
        .instructions("Reply with one short greeting. /no_think")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .local_settings(greedy())
        .run_with("Hello!")
        .await
        .expect("the local model answers");
    assert!(
        !outcome.text().trim().is_empty(),
        "an empty local answer: {outcome:?}"
    );
    assert_eq!(
        outcome.usage().cost_usd_micros,
        0,
        "on-device runs cost nothing: {outcome:?}"
    );
}

#[tokio::test]
async fn private_agent_stays_on_device_without_a_key() {
    let row = row!(
        "local.private",
        "offline::private_agent_stays_on_device_without_a_key",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    let text = Agent::new("vault")
        .instructions("Reply with one short greeting. /no_think")
        .model("anthropic/claude-haiku-5-5")
        .api_key_env("E2E_KEY_THAT_IS_NEVER_SET")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .local_settings(greedy())
        .private(true)
        .run("Hello!")
        .await
        .expect("a private agent runs on the device with no cloud key");
    assert!(!text.trim().is_empty(), "an empty private answer: {text:?}");
}

#[tokio::test]
async fn local_tool_call_runs_the_tool() {
    let row = row!(
        "local.tool",
        "offline::local_tool_call_runs_the_tool",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    let sink = Arc::new(MemorySink::new(10_000));
    let outcome = Agent::new("forecaster")
        .instructions("Call local_weather for the city the user names, then answer. /no_think")
        .tool(local_weather)
        .max_tokens(LOCAL_MAX_TOKENS)
        .max_turns(3)
        .local(path)
        .local_settings(greedy())
        .tracing(true)
        .trace_to(sink.clone())
        .trace_content(true)
        .run_with("What is the weather in Oslo?")
        .await
        .unwrap_or_else(|e| {
            panic!(
                "the local tool run finishes: {e:?}; turns: {:#?}",
                model_turns(&sink)
            )
        });
    assert!(
        LOCAL_TOOL_CALLS.load(Ordering::SeqCst) >= 1,
        "the local model never called the tool: {outcome:?}; turns: {:#?}",
        model_turns(&sink)
    );
    assert!(
        outcome.model_calls() >= 2,
        "the model never saw the tool result: {outcome:?}; turns: {:#?}",
        model_turns(&sink)
    );
}

#[tokio::test]
async fn local_stream_delivers_deltas() {
    let row = row!(
        "local.stream",
        "offline::local_stream_delivers_deltas",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    let built = Agent::new("pocket")
        .instructions("Reply with one short greeting.")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .build()
        .await
        .expect("build");
    let stream = built.stream("Hello!").await.expect("stream");
    let mut deltas = 0usize;
    while let Some(event) = stream.next().await {
        if matches!(event.body, EventBody::TextDelta { .. }) {
            deltas += 1;
        }
    }
    let outcome = stream.finish().await.expect("finish");
    assert!(deltas >= 1, "no delta from the local model");
    assert!(!outcome.text().trim().is_empty());
}

#[tokio::test]
async fn route_falls_back_to_local_when_offline() {
    let row = row!(
        "route.offline",
        "offline::route_falls_back_to_local_when_offline",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let policy = RoutePolicy::parse(
        "office.toml",
        "name = \"office\"\ndefault = \"cloud\"\n[[target]]\nid = \"cloud\"\n[[target]]\nid = \"local\"\n",
    )
    .expect("policy");
    let network = NetworkState::new();
    network.set(Some(false));
    let router = Agent::new("router").instructions("Reply with one short greeting. /no_think");
    let sink = Arc::new(MemorySink::new(10_000));
    let outcome = ANTHROPIC
        .agent(router, &spend)
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .local_settings(greedy())
        .route(policy)
        .network(network)
        .device(DeviceState::new())
        .tracing(true)
        .trace_to(sink.clone())
        .run_with("Hello!")
        .await
        .expect("with the network down the run goes to the device");
    assert!(
        !outcome.text().trim().is_empty(),
        "an empty routed answer: {outcome:?}"
    );
    let records: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let decide: Vec<(&serde_json::Value, &serde_json::Value)> = records
        .iter()
        .filter(|r| r["t"] == "start" && r["name"] == "route.decide")
        .map(|r| (&r["trace"], &r["span"]))
        .collect();
    let chosen: Vec<String> = records
        .iter()
        .filter(|r| r["t"] == "end" && decide.contains(&(&r["trace"], &r["span"])))
        .filter_map(|r| r["fields"]["chosen"].as_str().map(str::to_string))
        .collect();
    assert!(!chosen.is_empty(), "no route.decide span named a target");
    assert!(
        chosen.iter().all(|c| c == "local"),
        "a call left the device while offline: {chosen:?}"
    );
}

#[tokio::test]
#[ignore = "backlog 0.3 E2E2: a routed run reports the highest reachable price, not the serving target's"]
async fn offline_routed_run_reports_no_cost() {
    let row = row!(
        "route.offline.cost",
        "offline::offline_routed_run_reports_no_cost",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let policy = RoutePolicy::parse(
        "office.toml",
        "name = \"office\"\ndefault = \"cloud\"\n[[target]]\nid = \"cloud\"\n[[target]]\nid = \"local\"\n",
    )
    .expect("policy");
    let network = NetworkState::new();
    network.set(Some(false));
    let outcome = ANTHROPIC
        .agent(
            Agent::new("router").instructions("Reply with one short greeting. /no_think"),
            &spend,
        )
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .local_settings(greedy())
        .route(policy)
        .network(network)
        .device(DeviceState::new())
        .run_with("Hello!")
        .await
        .expect("with the network down the run goes to the device");
    assert_eq!(outcome.usage().cost_usd_micros, 0, "{outcome:?}");
}

#[tokio::test]
async fn local_graph_pipeline_finishes() {
    let row = row!(
        "local.graph",
        "offline::local_graph_pipeline_finishes",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    let writer = Agent::new("writer")
        .instructions("Repeat the text back. /no_think")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .local_settings(greedy());
    let dir = tempfile::tempdir().expect("temp dir");
    let report = Graph::new("offline")
        .step("clean", tidy)
        .agent("writer", writer)
        .edge("clean", "writer")
        .checkpoints(Storage::sqlite(dir.path().join("graph.db")))
        .run_with("   hello there   ")
        .await
        .expect("the offline pipeline finishes");
    assert!(
        report
            .output()
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
        "{:?}",
        report.output()
    );
    assert!(report.steps() >= 2, "{report:?}");
}

#[tokio::test]
async fn local_knowledge_agent_answers() {
    let row = row!(
        "local.knowledge",
        "offline::local_knowledge_agent_answers",
        Mode::Offline
    );
    let Some(chat) = gguf(CHAT) else {
        return row.skip();
    };
    let Some(embed) = gguf(EMBED) else {
        return row.skip();
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let docs = dir.path().join("docs");
    std::fs::create_dir(&docs).expect("docs dir");
    std::fs::write(
        docs.join("hours.md"),
        "# Hours\n\nThe shop opens at nine.\n",
    )
    .expect("write a doc");
    let knowledge = Knowledge::dir(&docs)
        .store(dir.path().join("kb.db"))
        .local_embedder(embed);
    let text = Agent::new("clerk")
        .instructions("Answer from the documents. /no_think")
        .max_tokens(LOCAL_MAX_TOKENS)
        .knowledge(knowledge)
        .local(chat)
        .local_settings(greedy())
        .run("When does the shop open?")
        .await
        .expect("the offline knowledge agent answers");
    assert!(
        !text.trim().is_empty(),
        "an empty knowledge answer: {text:?}"
    );
}

/// The typed answer the offline structured output row reads back.
#[derive(Debug, serde::Deserialize)]
struct Place {
    capital: String,
    country: String,
}

const PLACE_TOML: &str = r#"
name = "atlas"
display_name = "Atlas"
role = "Geography helper."
goal = "Name a capital and its country."
instructions = "Answer with the capital city and its country."
model = "anthropic/claude-haiku-5-5"

[output]
capital = "string"
country = "string"
"#;

#[tokio::test]
async fn toml_agent_returns_typed_output_on_the_device() {
    let row = row!(
        "agent.toml.output",
        "offline::toml_agent_returns_typed_output_on_the_device",
        Mode::Offline
    );
    let Some(path) = gguf(CHAT) else {
        return row.skip();
    };
    let outcome = Agent::from_toml(PLACE_TOML)
        .api_key_env("E2E_KEY_THAT_IS_NEVER_SET")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .private(true)
        .run_with("What is the capital of France?")
        .await
        .expect("a typed answer from the device");
    let typed: Place =
        serde_json::from_value(outcome.output().clone()).expect("the output matches the schema");
    assert!(!typed.capital.trim().is_empty(), "{typed:?}");
    assert!(!typed.country.trim().is_empty(), "{typed:?}");
    assert_eq!(outcome.usage().cost_usd_micros, 0);
}

const CATALOG_ID: &str = "smollm2-135m-instruct-q2k";
const CATALOG_BYTES: u64 = 88_202_080;
const ANSWER_FILE: &str = "E2E_CATALOG_ANSWER";

#[tokio::test]
async fn catalog_model_downloads_and_answers() {
    let row = row!(
        "local.catalog",
        "offline::catalog_model_downloads_and_answers",
        Mode::Offline
    );
    if gguf(CHAT).is_none() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let models = dir.path().join("models");
    let answer = dir.path().join("answer");
    let mut worker = child("offline::catalog_worker", "catalog", &spend);
    worker
        .env("TROUPEKIT_MODEL_DIR", &models)
        .env(ANSWER_FILE, &answer);
    let status = tokio::task::spawn_blocking(move || worker.status())
        .await
        .expect("the worker thread")
        .expect("run the worker");
    assert!(status.success(), "the catalog worker failed: {status}");
    let text = std::fs::read_to_string(&answer).expect("the worker wrote the answer");
    assert!(!text.trim().is_empty(), "empty answer");
    let fetched: Vec<u64> = std::fs::read_dir(&models)
        .expect("the model folder was created")
        .filter_map(|e| e.ok()?.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .collect();
    assert!(
        fetched.contains(&CATALOG_BYTES),
        "no {CATALOG_BYTES}-byte model in {fetched:?}"
    );
}

/// Worker for `catalog_model_downloads_and_answers`: with an empty model
/// folder, builds an agent on a catalog id with downloads on, so `build`
/// fetches and verifies the model, then writes the answer to a file.
#[tokio::test]
#[ignore]
async fn catalog_worker() {
    if !is_role("catalog") {
        return;
    }
    let text = Agent::new("pocket")
        .instructions("Reply with one short greeting. /no_think")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(CATALOG_ID)
        .local_settings(greedy())
        .download(true)
        .run("Hello!")
        .await
        .expect("the catalog model downloads and answers");
    std::fs::write(std::env::var(ANSWER_FILE).expect("answer path"), text)
        .expect("write the answer");
}
