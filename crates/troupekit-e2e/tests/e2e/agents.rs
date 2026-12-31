use crate::harness::{ANTHROPIC, GEMINI, Mode, OPENAI, OPENAI_RESPONSES, Online, Spend, nonce};
use crate::row;
use serde::Deserialize;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use troupekit::context::embed::HashingEmbedder;
use troupekit::core::event::EventBody;
use troupekit::prelude::*;
use troupekit::providers::route::{DeviceState, NetworkState, RoutePolicy};
use troupekit::{Progress, RunOutcome};

static VAULT_NONCE: OnceLock<String> = OnceLock::new();
static VAULT_CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Returns the code a vault's door opens with.
#[tool]
fn vault_code(vault: String) -> String {
    VAULT_CALLS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(vault.clone());
    expected_code(&vault)
}

/// Returns the code `vault_code` gives for `vault`, unique to this run.
/// Input: the vault name. Output: the code the model must repeat.
fn expected_code(vault: &str) -> String {
    let base = VAULT_NONCE.get_or_init(|| nonce("v"));
    format!("{base}-{}", vault.trim().to_lowercase())
}

/// Greet the user by name in one short sentence.
#[agent(model = "anthropic/claude-haiku-5-5")]
fn greeter() {}

/// Adds `outcome`'s cost to `row`'s results line.
/// Input: the row and a finished run. Output: none.
fn charge(row: &crate::harness::Row, outcome: &RunOutcome) {
    row.spent(outcome.usage().cost_usd_micros);
}

#[tokio::test]
async fn macro_agent_greets_by_name() {
    let row = row!(
        "agent.macro",
        "agents::macro_agent_greets_by_name",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let outcome = spend
        .cap(greeter())
        .run_with("Hi, I am Ada.")
        .await
        .expect("the greeter answers");
    charge(&row, &outcome);
    assert!(outcome.text().contains("Ada"), "{}", outcome.text());
    assert!(outcome.model_calls() >= 1);
    assert!(
        outcome.usage().cost_usd_micros > 0,
        "a real call is metered"
    );
    let run_total = spend
        .ledger
        .period_total(&spend.key)
        .await
        .expect("read the run ledger");
    assert!(
        run_total >= outcome.usage().cost_usd_micros,
        "the run cap ledger must record this call under {}: {run_total}",
        spend.key
    );
}

/// Runs the tool row on provider `p`: the model must call `vault_code`
/// and repeat a code only that tool can know.
/// Input: the provider and its results row.
async fn tool_round_trip(p: Online, row: &crate::harness::Row) {
    if !p.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let sink = Arc::new(troupekit::trace::MemorySink::new(512));
    let agent = Agent::new(format!("keeper-{}", p.need))
        .tracing(true)
        .trace_to(sink.clone())
        .trace_content(false)
        .instructions(
            "You look up vault codes with the vault_code tool and reply with the code only.",
        )
        .tool(vault_code);
    let question = format!("What is the access code of the vault named {}?", p.need);
    let outcome = p
        .agent(agent, &spend)
        .run_with(question)
        .await
        .unwrap_or_else(|error| {
            let statuses = crate::harness::http_statuses(&sink);
            panic!(
                "{} tool call failed with HTTP statuses {statuses:?}: {error}",
                p.model
            );
        });
    charge(row, &outcome);
    let calls = VAULT_CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert!(
        calls.iter().any(|v| v.trim().eq_ignore_ascii_case(p.need)),
        "the model never called vault_code for {}: {calls:?}",
        p.need
    );
    assert!(
        outcome.text().contains(&expected_code(p.need)),
        "the answer lacks the tool's code: {}",
        outcome.text()
    );
}

#[tokio::test]
async fn tool_call_anthropic() {
    let row = row!(
        "tool.macro.anthropic",
        "agents::tool_call_anthropic",
        Mode::Online
    );
    tool_round_trip(ANTHROPIC, &row).await;
}

#[tokio::test]
async fn tool_call_openai() {
    let row = row!(
        "tool.macro.openai",
        "agents::tool_call_openai",
        Mode::Online
    );
    tool_round_trip(OPENAI, &row).await;
}

#[tokio::test]
async fn tool_call_openai_responses() {
    let row = row!(
        "tool.macro.openai_responses",
        "agents::tool_call_openai_responses",
        Mode::Online
    );
    tool_round_trip(OPENAI_RESPONSES, &row).await;
}

#[tokio::test]
async fn tool_call_gemini() {
    let row = row!(
        "tool.macro.gemini",
        "agents::tool_call_gemini",
        Mode::Online
    );
    tool_round_trip(GEMINI, &row).await;
}

#[tokio::test]
async fn builder_agent_keeps_its_persona() {
    let row = row!(
        "agent.builder",
        "agents::builder_agent_keeps_its_persona",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let agent = Agent::new("concierge")
        .display_name("Concierge")
        .role("A hotel concierge.")
        .goal("One short, correct sentence.")
        .instructions("Answer in one sentence.");
    let built = ANTHROPIC.agent(agent, &spend).build().await.expect("build");
    assert_eq!(built.persona().display_name, "Concierge");
    let outcome = built
        .run_with("Name one color of the French flag.")
        .await
        .expect("answer");
    charge(&row, &outcome);
    let text = outcome.text().to_lowercase();
    assert!(
        ["blue", "white", "red"].iter().any(|c| text.contains(c)),
        "{text}"
    );
}

/// The typed answer the structured output row asks for.
#[derive(Debug, Deserialize)]
struct Capital {
    capital: String,
    country: String,
}

const CAPITAL_TOML: &str = r#"
name = "geo"
display_name = "Geo"
role = "Geography helper."
goal = "Name a capital and its country."
instructions = "Answer geography questions with the capital and its country."
model = "anthropic/claude-haiku-5-5"

[output]
capital = "string"
country = "string"
"#;

#[tokio::test]
async fn toml_agent_returns_typed_output() {
    let row = row!(
        "agent.toml.output",
        "agents::toml_agent_returns_typed_output",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let outcome = spend
        .cap(Agent::from_toml(CAPITAL_TOML))
        .run_with("Which country has Paris as its capital?")
        .await
        .expect("typed answer");
    charge(&row, &outcome);
    let typed: Capital =
        serde_json::from_value(outcome.output().clone()).expect("output matches the schema");
    assert!(typed.country.to_lowercase().contains("france"), "{typed:?}");
    assert!(typed.capital.to_lowercase().contains("paris"), "{typed:?}");
}

const LIST_TOML: &str = r#"
name = "lister"
display_name = "Lister"
role = "List maker."
goal = "List what the user asks for."
instructions = "List what the user asks for, one item per entry."
model = "anthropic/claude-haiku-5-5"
evals = ["min_items(items, 3)"]

[output]
items = "list"
"#;

#[tokio::test]
async fn evals_pass_and_fail_a_run() {
    let row = row!(
        "agent.evals",
        "agents::evals_pass_and_fail_a_run",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let outcome = spend
        .cap(Agent::from_toml(LIST_TOML))
        .run_with("List the three primary colors of light.")
        .await
        .expect("min_items(items, 3) passes on three colors");
    charge(&row, &outcome);
    assert!(
        outcome.output()["items"]
            .as_array()
            .is_some_and(|a| a.len() >= 3)
    );
    let strict: troupekit::agent::EvalFn = Arc::new(|_out, _args| Err("never good enough".into()));
    let failed = spend
        .cap(
            Agent::from_toml(LIST_TOML)
                .eval_fn("strict", strict)
                .eval("strict()"),
        )
        .run("List the three primary colors of light.")
        .await;
    assert!(matches!(failed, Err(KitError::Failed { .. })), "{failed:?}");
}

#[tokio::test]
async fn memory_recalls_across_runs() {
    let row = row!(
        "memory.sqlite",
        "agents::memory_recalls_across_runs",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("memory.db");
    let agent = || {
        ANTHROPIC.agent(
            Agent::new("buddy")
                .instructions("You are a friendly assistant. Keep answers short.")
                .memory(AgentMemory::new("ada", "chat").sqlite(&db)),
            &spend,
        )
    };
    let first = agent()
        .run_with("Please remember this: my favorite color is teal.")
        .await
        .expect("first run");
    charge(&row, &first);
    let second = agent()
        .run_with("What is my favorite color? Answer with one word.")
        .await
        .expect("second run");
    charge(&row, &second);
    assert!(
        second.text().to_lowercase().contains("teal"),
        "{}",
        second.text()
    );
}

#[tokio::test]
async fn knowledge_answers_from_documents() {
    let row = row!(
        "knowledge.dir",
        "agents::knowledge_answers_from_documents",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let docs = dir.path().join("docs");
    std::fs::create_dir(&docs).expect("docs dir");
    std::fs::write(
        docs.join("refunds.md"),
        "# Refunds\n\nLarkspur Outfitters accepts refunds for 47 days after delivery.\n",
    )
    .expect("write a doc");
    std::fs::write(
        docs.join("shipping.md"),
        "# Shipping\n\nOrders ship within two days.\n",
    )
    .expect("write a doc");
    let knowledge = Knowledge::dir(&docs)
        .store(dir.path().join("kb.db"))
        .embedder(Arc::new(HashingEmbedder::new(256)));
    let agent = Agent::new("support")
        .instructions("Answer from the documents you are given. Keep it short.")
        .knowledge(knowledge);
    let outcome = ANTHROPIC
        .agent(agent, &spend)
        .run_with("For how many days does Larkspur Outfitters accept refunds?")
        .await
        .expect("answer");
    charge(&row, &outcome);
    assert!(outcome.text().contains("47"), "{}", outcome.text());
}

#[tokio::test]
async fn stream_delivers_text_deltas() {
    let row = row!(
        "agent.stream",
        "agents::stream_delivers_text_deltas",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let built = spend.cap(greeter()).build().await.expect("build");
    let stream = built.stream("Hi, I am Grace.").await.expect("stream");
    let mut streamed = String::new();
    while let Some(event) = stream.next().await {
        if let EventBody::TextDelta { text, .. } = &event.body {
            streamed.push_str(text);
        }
    }
    let outcome = stream.finish().await.expect("finish");
    charge(&row, &outcome);
    assert!(!streamed.is_empty(), "no text delta arrived");
    assert!(outcome.text().contains("Grace"), "{}", outcome.text());
}

#[tokio::test]
async fn tracing_writes_a_trace_file() {
    let row = row!(
        "trace.file",
        "agents::tracing_writes_a_trace_file",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("run.jsonl");
    let outcome = spend
        .cap(greeter().tracing(true).trace_file(&path))
        .run_with("Hi, I am Alan.")
        .await
        .expect("answer");
    charge(&row, &outcome);
    let text = std::fs::read_to_string(&path).expect("the trace file exists");
    assert!(text.lines().count() >= 2, "{text}");
    assert!(
        text.contains("model"),
        "the trace names the model call: {text}"
    );
}

#[tokio::test]
async fn route_policy_sends_to_cloud_when_online() {
    let row = row!(
        "route.cloud",
        "agents::route_policy_sends_to_cloud_when_online",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let policy = RoutePolicy::parse(
        "route.toml",
        "name = \"office\"\n[[target]]\nid = \"cloud\"\n",
    )
    .expect("policy");
    let network = NetworkState::new();
    network.set(Some(true));
    let outcome = spend
        .cap(
            greeter()
                .route(policy)
                .network(network)
                .device(DeviceState::new()),
        )
        .run_with("Hi, I am Edsger.")
        .await
        .expect("answer");
    charge(&row, &outcome);
    assert!(outcome.text().contains("Edsger"), "{}", outcome.text());
}

#[tokio::test]
async fn inline_law_is_kept_on_the_built_agent() {
    let row = row!(
        "laws.inline",
        "agents::inline_law_is_kept_on_the_built_agent",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let law = "def law_greets() -> Bool:\n  return True\n";
    let built = spend.cap(greeter().law(law)).build().await.expect("build");
    assert_eq!(built.laws().inline(), [law.to_string()]);
}

#[tokio::test]
async fn start_then_resume_for_finishes() {
    let row = row!(
        "agent.start.resume_for",
        "agents::start_then_resume_for_finishes",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let (built, run_id) = spend
        .cap(greeter().checkpoints(Storage::sqlite(dir.path().join("runs.db"))))
        .start("Hi, I am Barbara.")
        .await
        .expect("start saves a run");
    let mut answer = None;
    for _ in 0..10 {
        match built
            .resume_for(run_id, Duration::from_secs(60))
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
    assert!(answer.contains("Barbara"), "{answer}");
}

/// Trims the run input.
#[tool]
fn trim_input(input: String) -> String {
    input.trim().to_string()
}

#[tokio::test]
async fn graph_pipeline_runs_step_then_agent() {
    let row = row!(
        "graph.pipeline",
        "agents::graph_pipeline_runs_step_then_agent",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let writer = ANTHROPIC.node(
        Agent::new("writer")
            .instructions(
                "You receive the workflow state as JSON. Reply with the value of its \"clean\" key in upper case and nothing else.",
            ),
    );
    let report = Graph::new("pipeline")
        .step("clean", trim_input)
        .agent("writer", writer)
        .edge("clean", "writer")
        .checkpoints(Storage::sqlite(dir.path().join("graph.db")))
        .ledger(spend.ledger.clone())
        .limits(spend.limits.clone())
        .run_with("   quiet words   ")
        .await
        .expect("the pipeline finishes");
    row.spent(report.usage().cost_usd_micros);
    let out = report.output().as_str().unwrap_or_default().to_string();
    assert!(out.contains("QUIET WORDS"), "{out}");
    assert!(report.steps() >= 2, "both nodes ran");
}
