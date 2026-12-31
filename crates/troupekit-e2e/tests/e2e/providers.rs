use crate::harness::{Mode, Spend, ready};
use crate::row;
use crate::spend_truth::Tee;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{Arc, Mutex, OnceLock};
use troupekit::core::event::EventBody;
use troupekit::prelude::*;
use troupekit::providers::reqwest_transport::ReqwestTransport;
use troupekit::providers::transport::{HttpError, HttpRequest, HttpResponse, Transport};

const OLLAMA_MODEL: &str = "E2E_OLLAMA_MODEL";
const OLLAMA_SEED: u64 = 0x4532_4531;

/// The real reqwest transport with two changes for the Ollama row: every
/// request asks for greedy sampling (temperature 0) and a fixed seed, so
/// the small model makes the same choice on every run, and every reply
/// body is kept so a failure shows what the model said.
struct Greedy {
    inner: ReqwestTransport,
    replies: Mutex<Vec<Arc<Mutex<Vec<u8>>>>>,
}

impl Greedy {
    /// Returns every reply body so far, in order, as text.
    fn replies(&self) -> Vec<String> {
        self.replies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|r| {
                String::from_utf8_lossy(&r.lock().unwrap_or_else(|p| p.into_inner())).into_owned()
            })
            .collect()
    }
}

#[async_trait]
impl Transport for Greedy {
    async fn send(&self, mut req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let body = req.body.take().expect("a model request has a body");
        let mut json: Value = serde_json::from_slice(&body).expect("request is JSON");
        json["temperature"] = serde_json::json!(0.0);
        json["seed"] = serde_json::json!(OLLAMA_SEED);
        req.body = Some(serde_json::to_vec(&json).expect("encode request"));
        let mut reply = self.inner.send(req).await?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        self.replies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(seen.clone());
        reply.body = Box::new(Tee {
            inner: reply.body,
            seen,
        });
        Ok(reply)
    }
}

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
    let transport = Arc::new(Greedy {
        inner: ReqwestTransport::new().expect("reqwest transport"),
        replies: Mutex::new(Vec::new()),
    });
    let agent = Agent::new("locker-keeper")
        .instructions(
            "Always call locker_code to get the code. After the tool returns, reply with just the six digits. /no_think",
        )
        .tool(locker_code);
    let built = spend
        .cap(agent)
        .model(format!("ollama/{}", model.trim()))
        .transport(transport.clone())
        .build()
        .await
        .expect("build an agent on the Ollama server");
    let stream = built
        .stream("Call locker_code with locker=\"blue\". What code does it return? /no_think")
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
        tools.iter().any(|t| t == "locker_code")
            && calls
                .iter()
                .any(|name| name.trim().eq_ignore_ascii_case("blue")),
        "the model never called locker_code: events {tools:?}, calls {calls:?}, replies {:?}",
        transport.replies()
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
