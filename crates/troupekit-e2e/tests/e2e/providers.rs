use crate::harness::{ready, Mode, Spend};
use crate::row;
use std::sync::{Mutex, OnceLock};
use troupekit::core::event::EventBody;
use troupekit::prelude::*;

const OLLAMA_MODEL: &str = "E2E_OLLAMA_MODEL";

static LOCKER_CODE: OnceLock<String> = OnceLock::new();
static LOCKER_CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The code `locker_code` returns, unique to this process and moment, so
/// the model can only say it after calling the tool. Output: six digits.
fn expected_code() -> &'static str {
    LOCKER_CODE.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .subsec_nanos();
        format!("{:06}", (nanos ^ std::process::id()) % 1_000_000)
    })
}

/// Returns the code that opens a locker.
#[tool]
fn locker_code(locker: String) -> String {
    LOCKER_CALLS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(locker);
    expected_code().to_string()
}

#[tokio::test]
async fn ollama_streams_a_tool_answer_at_no_cost() {
    let row = row!(
        "provider.ollama",
        "providers::ollama_streams_a_tool_answer_at_no_cost",
        Mode::Offline
    );
    let model = std::env::var(OLLAMA_MODEL).unwrap_or_default();
    if !ready(
        "ollama",
        !model.trim().is_empty(),
        "start Ollama with a pulled model and set E2E_OLLAMA_MODEL to its name",
    ) {
        return row.skip();
    }
    let spend = Spend::open().await;
    let agent = Agent::new("locker-keeper")
        .instructions(
            "You look up locker codes with the locker_code tool and reply with the code only. /no_think",
        )
        .tool(locker_code);
    let built = spend
        .cap(agent)
        .model(format!("ollama/{}", model.trim()))
        .build()
        .await
        .expect("build an agent on the Ollama server");
    let stream = built
        .stream("What is the code of locker blue?")
        .await
        .expect("stream");
    let mut streamed = String::new();
    let mut tools = Vec::new();
    while let Some(event) = stream.next().await {
        match &event.body {
            EventBody::TextDelta { text, .. } => streamed.push_str(text),
            EventBody::ToolCallStarted { name, .. } => tools.push(name.clone()),
            _ => {}
        }
    }
    let outcome = stream.finish().await.expect("finish");
    row.spent(outcome.usage().cost_usd_micros);
    let calls = LOCKER_CALLS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    assert!(
        tools.iter().any(|t| t == "locker_code") && !calls.is_empty(),
        "the model never called locker_code: events {tools:?}, calls {calls:?}"
    );
    assert!(!streamed.is_empty(), "no text delta arrived");
    assert!(
        outcome.text().contains(expected_code()),
        "the answer lacks the tool's code {}: {}",
        expected_code(),
        outcome.text()
    );
    assert!(
        outcome.model_calls() >= 2,
        "a call, the tool, then the answer"
    );
    assert!(
        outcome.usage().input_tokens > 0,
        "the server reported the tokens it read"
    );
    assert_eq!(
        outcome.usage().cost_usd_micros,
        0,
        "a local Ollama model is billed nothing"
    );
}
