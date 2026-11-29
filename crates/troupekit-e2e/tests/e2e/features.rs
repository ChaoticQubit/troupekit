use crate::harness::{Mode, Spend, ANTHROPIC};
use crate::row;
use serde::Deserialize;
use std::io::BufReader;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use troupekit::agent::VecSink;
use troupekit::core::event::EventBody;
use troupekit::prelude::*;
use troupekit::trace::view::{read_jsonl, render_html, render_terminal, TermOptions, ViewLimits};
use troupekit::trace::MemorySink;

static CLOSURE_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Greet the user by name in one short sentence.
#[agent(model = "anthropic/claude-haiku-5-5")]
fn host() {}

/// The arguments of the closure tool row.
#[derive(Deserialize, schemars::JsonSchema)]
struct Station {
    city: String,
}

#[tokio::test]
async fn closure_tool_round_trip() {
    let row = row!("tool.fn", "features::closure_tool_round_trip", Mode::Online);
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let platform = troupekit::tool(
        "platform_for",
        "Returns the departure platform for trains to a city.",
        |s: Station| async move {
            CLOSURE_CALLS.fetch_add(1, Ordering::SeqCst);
            if s.city.trim().is_empty() {
                Err("name a city")
            } else {
                Ok(format!(
                    "Platform 9{} for {}",
                    s.city.trim().len(),
                    s.city.trim()
                ))
            }
        },
    );
    let agent = Agent::new("station")
        .instructions("Use platform_for to answer platform questions. Reply with the platform.")
        .tool(platform);
    let outcome = ANTHROPIC
        .agent(agent, &spend)
        .run_with("Which platform do trains to Lyon leave from?")
        .await
        .expect("answer");
    row.spent(outcome.usage().cost_usd_micros);
    assert!(
        CLOSURE_CALLS.load(Ordering::SeqCst) >= 1,
        "the closure tool never ran"
    );
    assert!(outcome.text().contains("94"), "{}", outcome.text());
}

#[tokio::test]
async fn trace_sink_never_holds_the_api_key() {
    let row = row!(
        "trace.sink",
        "features::trace_sink_never_holds_the_api_key",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let sink = Arc::new(MemorySink::new(10_000));
    let outcome = spend
        .cap(host().trace_to(sink.clone()).trace_content(true))
        .run_with("Hi, I am Ada.")
        .await
        .expect("answer");
    row.spent(outcome.usage().cost_usd_micros);
    let lines = sink.lines();
    assert!(lines.iter().any(|l| l.contains("model.call")), "{lines:?}");
    let key = std::env::var(ANTHROPIC.key_env).expect("key");
    assert!(
        lines.iter().all(|l| !l.contains(key.trim())),
        "the API key reached the trace"
    );
}

#[tokio::test]
async fn trace_file_renders_in_terminal_and_html() {
    let row = row!(
        "trace.view",
        "features::trace_file_renders_in_terminal_and_html",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("run.jsonl");
    let outcome = spend
        .cap(host().trace_file(&path))
        .run_with("Hi, I am Ada.")
        .await
        .expect("answer");
    row.spent(outcome.usage().cost_usd_micros);
    let file = std::fs::File::open(&path).expect("the trace file");
    let tree = read_jsonl(BufReader::new(file), ViewLimits::default()).expect("parse the trace");
    let terminal = render_terminal(&tree, &TermOptions::default());
    assert!(terminal.contains("model.call"), "{terminal}");
    let html = render_html(&tree);
    assert!(html.contains("<html") && html.contains("model.call"));
}

#[tokio::test]
async fn event_sink_sees_the_run() {
    let row = row!(
        "agent.events",
        "features::event_sink_sees_the_run",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let sink = Arc::new(VecSink::default());
    let outcome = spend
        .cap(host().events(sink.clone()))
        .run_with("Hi, I am Ada.")
        .await
        .expect("answer");
    row.spent(outcome.usage().cost_usd_micros);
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
            .any(|e| matches!(e.body, EventBody::TextDelta { .. })),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::RunFinished { .. })),
        "{events:?}"
    );
    assert!(events.iter().all(|e| e.run_id == outcome.run_id()));
}

const PERSONA: &str = "name = 'librarian'\ndisplay_name = 'Librarian'\nrole = 'Finds books.'\ngoal = 'One short answer.'\ninstructions_file = 'librarian.md'\nmodel = 'anthropic/claude-haiku-5-5'\n";

#[tokio::test]
async fn persona_file_with_instructions_file_answers() {
    let row = row!(
        "agent.persona.dir",
        "features::persona_file_with_instructions_file_answers",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("librarian.toml"), PERSONA).expect("persona");
    std::fs::write(
        dir.path().join("librarian.md"),
        "Always end your answer with the word SHELVED in capitals.\n",
    )
    .expect("instructions");
    let built = spend
        .cap(Agent::from_toml_file(dir.path().join("librarian.toml")))
        .build()
        .await
        .expect("build from the file");
    assert_eq!(built.persona().display_name, "Librarian");
    let outcome = built
        .run_with("Suggest one classic novel.")
        .await
        .expect("answer");
    row.spent(outcome.usage().cost_usd_micros);
    assert!(outcome.text().contains("SHELVED"), "{}", outcome.text());
}
