use crate::harness::{LOCAL_MAX_TOKENS, Mode, greedy, model_turns, ready};
use crate::row;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use troupekit::agent::VecSink;
use troupekit::core::event::EventBody;
use troupekit::prelude::*;
use troupekit::trace::MemorySink;
use troupekit::trace::view::{TermOptions, ViewLimits, read_jsonl, render_html, render_terminal};
use troupekit::{Progress, SqliteStore};

const CHAT: &str = "TROUPEKIT_TEST_GGUF";

static TWIN_CLOSURE_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Returns the chat GGUF path, or `None` after the skip message.
/// Output: the model file when this machine has one.
fn gguf() -> Option<PathBuf> {
    let path = std::env::var_os(CHAT)
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    ready(
        "gguf",
        path.is_some(),
        &format!("{CHAT} is not set: run cargo xtask fetch-test-model"),
    )
    .then(|| path.expect("checked above"))
}

/// The agent every twin row starts from: a short greeter on the device.
/// Input: the model file. Output: the builder.
fn pocket(path: &Path) -> Agent {
    Agent::new("pocket")
        .instructions("Reply with one short greeting. /no_think")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path.to_path_buf())
        .local_settings(greedy())
}

#[tokio::test]
async fn failing_eval_fails_the_local_run() {
    let row = row!(
        "agent.evals",
        "twins::failing_eval_fails_the_local_run",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let strict: troupekit::agent::EvalFn = Arc::new(|_out, _args| Err("never good enough".into()));
    let failed = pocket(&path)
        .eval_fn("strict", strict)
        .eval("strict()")
        .run("Hello!")
        .await;
    assert!(matches!(failed, Err(KitError::Failed { .. })), "{failed:?}");
}

#[tokio::test]
async fn local_start_then_resume_for_finishes() {
    let row = row!(
        "agent.start.resume_for",
        "twins::local_start_then_resume_for_finishes",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let (built, run_id) = pocket(&path)
        .checkpoints(Storage::sqlite(dir.path().join("runs.db")))
        .start("Hello!")
        .await
        .expect("start saves a run");
    let mut answer = None;
    for _ in 0..10 {
        match built
            .resume_for(run_id, Duration::from_secs(120))
            .await
            .expect("window")
        {
            Progress::Done(text) => {
                answer = Some(text);
                break;
            }
            Progress::Pending { .. } => continue,
            other => panic!("unexpected progress {other:?}"),
        }
    }
    let answer = answer.expect("the run finished within ten windows");
    assert!(!answer.trim().is_empty());
}

#[tokio::test]
async fn local_agent_keeps_its_inline_law() {
    let row = row!(
        "laws.inline",
        "twins::local_agent_keeps_its_inline_law",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let law = "def law_greets() -> Bool:\n  return True\n";
    let built = pocket(&path).law(law).build().await.expect("build");
    assert_eq!(built.laws().inline(), [law.to_string()]);
}

const PERSONA: &str = "name = 'librarian'\ndisplay_name = 'Librarian'\nrole = 'Finds books.'\ngoal = 'One short answer.'\ninstructions_file = 'librarian.md'\nmodel = 'anthropic/claude-haiku-5-5'\n";

#[tokio::test]
async fn persona_file_runs_on_the_device() {
    let row = row!(
        "agent.persona.dir",
        "twins::persona_file_runs_on_the_device",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("librarian.toml"), PERSONA).expect("persona");
    std::fs::write(
        dir.path().join("librarian.md"),
        "Suggest one book in one short sentence.\n",
    )
    .expect("instructions");
    let built = Agent::from_toml_file(dir.path().join("librarian.toml"))
        .api_key_env("E2E_KEY_THAT_IS_NEVER_SET")
        .max_tokens(LOCAL_MAX_TOKENS)
        .local(path)
        .private(true)
        .build()
        .await
        .expect("build from the file");
    assert_eq!(built.persona().display_name, "Librarian");
    let outcome = built.run_with("Suggest a novel.").await.expect("answer");
    assert!(!outcome.text().trim().is_empty());
    assert_eq!(outcome.usage().cost_usd_micros, 0);
}

#[tokio::test]
async fn event_sink_sees_the_local_run() {
    let row = row!(
        "agent.events",
        "twins::event_sink_sees_the_local_run",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let sink = Arc::new(VecSink::default());
    let outcome = pocket(&path)
        .events(sink.clone())
        .run_with("Hello!")
        .await
        .expect("answer");
    let events = sink.events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::RunStarted { .. })),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::RunFinished { .. })),
        "{events:?}"
    );
    assert!(
        events.iter().all(|e| e.run_id == outcome.run_id()),
        "{outcome:?}; {events:?}"
    );
}

/// The arguments of the offline closure tool row.
#[derive(serde::Deserialize, troupekit::JsonSchema)]
struct Town {
    city: String,
}

#[tokio::test]
async fn closure_tool_runs_on_the_device() {
    let row = row!(
        "tool.fn",
        "twins::closure_tool_runs_on_the_device",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let weather = troupekit::tool(
        "town_weather",
        "Returns today's weather for a city.",
        |t: Town| async move {
            TWIN_CLOSURE_CALLS.fetch_add(1, Ordering::SeqCst);
            format!("Sunny in {}. /no_think", t.city.trim())
        },
    );
    let sink = Arc::new(MemorySink::new(10_000));
    let outcome = Agent::new("forecaster")
        .instructions("Call town_weather for the city the user names, then answer. /no_think")
        .tool(weather)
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
        TWIN_CLOSURE_CALLS.load(Ordering::SeqCst) >= 1,
        "the local model never called the closure tool: {outcome:?}; turns: {:#?}",
        model_turns(&sink)
    );
    assert!(
        outcome.model_calls() >= 2,
        "the model never saw the tool result: {outcome:?}; turns: {:#?}",
        model_turns(&sink)
    );
}

#[tokio::test]
async fn memory_is_kept_on_the_device() {
    let row = row!(
        "memory.sqlite",
        "twins::memory_is_kept_on_the_device",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("memory.db");
    let agent = || {
        pocket(&path)
            .instructions("You are a friendly assistant. Keep answers short. /no_think")
            .max_tokens(LOCAL_MAX_TOKENS)
            .memory(AgentMemory::new("ada", "chat").sqlite(&db))
    };
    let first = Arc::new(MemorySink::new(10_000));
    agent()
        .tracing(true)
        .trace_to(first.clone())
        .trace_content(true)
        .run_with("Please remember this: my favorite color is teal.")
        .await
        .unwrap_or_else(|e| panic!("first run: {e:?}; turns: {:#?}", model_turns(&first)));
    let sink = Arc::new(MemorySink::new(10_000));
    let second = agent()
        .tracing(true)
        .trace_to(sink.clone())
        .trace_content(true)
        .run_with("What is my favorite color?")
        .await
        .unwrap_or_else(|e| panic!("second run: {e:?}; turns: {:#?}", model_turns(&sink)));
    assert!(
        !second.text().trim().is_empty(),
        "an empty second answer: {second:?}; turns: {:#?}",
        model_turns(&sink)
    );
    assert!(
        sink.lines()
            .iter()
            .any(|l| l.contains("model.call") && l.contains("teal")),
        "the second run's model call did not get the saved message: {second:?}; turns: {:#?}",
        model_turns(&sink)
    );
}

#[tokio::test]
async fn local_trace_file_and_sink_render() {
    let rows = [
        row!(
            "trace.file",
            "twins::local_trace_file_and_sink_render",
            Mode::Offline
        ),
        row!(
            "trace.sink",
            "twins::local_trace_file_and_sink_render",
            Mode::Offline
        ),
        row!(
            "trace.view",
            "twins::local_trace_file_and_sink_render",
            Mode::Offline
        ),
    ];
    let Some(path) = gguf() else {
        return rows.iter().for_each(|r| r.skip());
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let file = dir.path().join("run.jsonl");
    pocket(&path)
        .tracing(true)
        .trace_file(&file)
        .run_with("Hello!")
        .await
        .expect("answer");
    let tree = read_jsonl(
        BufReader::new(std::fs::File::open(&file).expect("the trace file")),
        ViewLimits::default(),
    )
    .expect("parse the trace");
    assert!(render_terminal(&tree, &TermOptions::default()).contains("model.call"));
    assert!(render_html(&tree).contains("<html"));
    let sink = Arc::new(MemorySink::new(10_000));
    pocket(&path)
        .tracing(true)
        .trace_to(sink.clone())
        .run_with("Hello!")
        .await
        .expect("answer");
    assert!(sink.lines().iter().any(|l| l.contains("model.call")));
}

/// Trims the run input.
#[tool]
fn twin_trim(input: String) -> String {
    input.trim().to_string()
}

#[tokio::test]
async fn local_graph_stream_sees_both_nodes() {
    let row = row!(
        "graph.stream",
        "twins::local_graph_stream_sees_both_nodes",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let built = Graph::new("streamed")
        .step("neat", twin_trim)
        .agent("writer", pocket(&path))
        .edge("neat", "writer")
        .build()
        .await
        .expect("build");
    let stream = built.stream("  Hello!  ").await.expect("stream");
    let mut steps = Vec::new();
    while let Some(event) = stream.next().await {
        if let EventBody::StepStarted { step, .. } = &event.body {
            steps.push(step.clone());
        }
    }
    let report = stream.finish().await.expect("finish");
    assert!(
        steps.iter().any(|n| n.starts_with("neat/"))
            && steps.iter().any(|n| n.starts_with("writer/")),
        "{steps:?}"
    );
    assert_eq!(report.usage().cost_usd_micros, 0);
}

#[tokio::test]
async fn local_run_on_custom_storage_finishes() {
    let row = row!(
        "storage.custom",
        "twins::local_run_on_custom_storage_finishes",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let store = SqliteStore::open(dir.path().join("own.db"))
        .await
        .expect("open my own store");
    let (built, run_id) = pocket(&path)
        .checkpoints(Storage::custom(Arc::new(store)))
        .start("Hello!")
        .await
        .expect("start on my store");
    let answer = built.resume(run_id).await.expect("resume to the answer");
    assert!(!answer.trim().is_empty(), "an empty answer: {answer:?}");
}

static TWIN_CLUES: AtomicUsize = AtomicUsize::new(0);

/// Returns the next clue of an endless hunt.
#[tool]
fn twin_clue() -> String {
    let n = TWIN_CLUES.fetch_add(1, Ordering::SeqCst) + 1;
    format!("Clue {n}: not done yet, call twin_clue again. /no_think")
}

/// Loads the GGUF at `path` behind a `LocalChat` whose grammar requires a
/// tool call on every turn, so a tool loop cannot end in text.
/// Input: the file. Output: the model client.
#[cfg(feature = "llama")]
fn calls_every_turn(path: &Path) -> Arc<dyn troupekit::providers::Model> {
    use troupekit::local::llama::{LlamaModel, LlamaSettings};
    use troupekit::local::{LocalChat, ToolMode};
    let model = LlamaModel::load(path, LlamaSettings::default()).expect("load the GGUF");
    let settings = greedy().with_tool_mode(ToolMode::Required);
    Arc::new(LocalChat::new(Arc::new(model), "local/hunter").with_settings(settings))
}

/// Without feature `llama` no GGUF can be loaded for the turn limit row.
/// Input: the path. Output: never returns.
#[cfg(not(feature = "llama"))]
fn calls_every_turn(_path: &Path) -> Arc<dyn troupekit::providers::Model> {
    panic!("the local turn limit row needs feature llama")
}

#[tokio::test]
async fn max_turns_stops_a_local_tool_loop() {
    let row = row!(
        "agent.limits.turns",
        "twins::max_turns_stops_a_local_tool_loop",
        Mode::Offline
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    let sink = Arc::new(MemorySink::new(10_000));
    let failed = Agent::new("hunter")
        .instructions("Call twin_clue. Whenever it says not done, call it again. /no_think")
        .tool(twin_clue)
        .max_tokens(LOCAL_MAX_TOKENS)
        .max_turns(2)
        .model("local/hunter")
        .model_client(calls_every_turn(&path))
        .tracing(true)
        .trace_to(sink.clone())
        .trace_content(true)
        .run_with("Start the hunt.")
        .await;
    let turns = model_turns(&sink);
    match &failed {
        Err(KitError::Failed { reason, .. }) => {
            assert!(
                reason.contains("max_turns 2"),
                "{failed:?}; turns: {turns:#?}"
            );
            assert!(
                TWIN_CLUES.load(Ordering::SeqCst) >= 1,
                "the run stopped before the tool ran: {failed:?}; turns: {turns:#?}"
            );
        }
        other => panic!("the turn limit did not stop the local run: {other:?}; turns: {turns:#?}"),
    }
}
