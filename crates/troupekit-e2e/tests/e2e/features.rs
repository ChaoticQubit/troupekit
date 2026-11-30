use crate::harness::{nonce, Mode, Spend, ANTHROPIC};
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
    let code = nonce("p");
    let shown = code.clone();
    let platform = troupekit::tool(
        "platform_for",
        "Returns the departure platform for trains to a city.",
        move |s: Station| {
            let shown = shown.clone();
            async move {
                CLOSURE_CALLS.fetch_add(1, Ordering::SeqCst);
                if s.city.trim().is_empty() {
                    Err("name a city")
                } else {
                    Ok(format!("Platform {shown} for {}", s.city.trim()))
                }
            }
        },
    );
    let agent = Agent::new("station")
        .instructions("Use platform_for to answer platform questions. Reply with the platform code exactly as the tool gives it.")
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
    assert!(outcome.text().contains(&code), "{}", outcome.text());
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
        .cap(
            host()
                .tracing(true)
                .trace_to(sink.clone())
                .trace_content(true),
        )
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
        .cap(host().tracing(true).trace_file(&path))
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

#[tokio::test]
async fn custom_storage_and_catalog_run_the_agent() {
    let rows = [
        row!(
            "storage.custom",
            "features::custom_storage_and_catalog_run_the_agent",
            Mode::Online
        ),
        row!(
            "agent.catalog.custom",
            "features::custom_storage_and_catalog_run_the_agent",
            Mode::Online
        ),
    ];
    if !ANTHROPIC.ready() {
        return rows.iter().for_each(|r| r.skip());
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let store = troupekit::SqliteStore::open(dir.path().join("own.db"))
        .await
        .expect("open my own store");
    let catalog = troupekit::providers::Catalog::load(include_str!(
        "../../../troupekit-providers/catalog/providers.toml"
    ))
    .expect("my catalog");
    let price = catalog.price(ANTHROPIC.model).expect("a priced model");
    let answer = spend
        .cap(
            host()
                .catalog(catalog)
                .price(price)
                .checkpoints(Storage::custom(Arc::new(store))),
        )
        .run("Hi, I am Ada.")
        .await
        .expect("run on my store");
    assert!(answer.contains("Ada"), "{answer}");
}

static CLUE_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Returns the next clue of an endless hunt.
#[tool]
fn next_clue() -> String {
    let n = CLUE_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
    format!("Clue {n}: not done yet, call next_clue again.")
}

#[tokio::test]
async fn max_turns_stops_an_endless_tool_loop() {
    let row = row!(
        "agent.limits.turns",
        "features::max_turns_stops_an_endless_tool_loop",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let hunter = Agent::new("hunter")
        .instructions(
            "Call next_clue. Whenever it says not done, call it again. Never stop on your own.",
        )
        .tool(next_clue);
    let failed = ANTHROPIC
        .agent(hunter, &spend)
        .max_turns(2)
        .run_with("Start the hunt.")
        .await;
    match failed {
        Err(KitError::Failed { reason, .. }) => {
            assert!(reason.contains("max_turns 2"), "{reason}")
        }
        other => panic!("the turn limit did not stop the run: {other:?}"),
    }
    assert!(CLUE_CALLS.load(Ordering::SeqCst) >= 1, "the tool never ran");
}

#[tokio::test]
async fn wrong_api_key_is_a_clear_error_without_the_key() {
    let _row = row!(
        "providers.errors",
        "features::wrong_api_key_is_a_clear_error_without_the_key",
        Mode::Online
    );
    let wrong = "sk-ant-e2e-wrong-key-0000000000000000";
    let failed = host()
        .api_key(troupekit::core::secret::Secret::new(wrong.to_string()).expect("key"))
        .retries(0)
        .run("Hi, I am Ada.")
        .await;
    let error = failed.expect_err("a wrong key never answers");
    let text = format!("{error} {error:?}");
    assert!(
        !text.contains(wrong),
        "the key leaked into the error: {text}"
    );
    assert!(
        text.contains("401") || text.to_lowercase().contains("auth"),
        "the error names the auth failure: {text}"
    );
}
