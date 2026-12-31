use crate::harness::{Mode, Spend, ready};
use crate::row;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use troupekit::prelude::*;
use troupekit::providers::model::{Endpoint, HttpModel, Model};
use troupekit::providers::reqwest_transport::ReqwestTransport;
use troupekit::providers::wire::{AuthStyle, Protocol, Quirks};
use troupekit::providers::{CompletionRequest, Delta, RetryModel, RetryPolicy};

const OLLAMA_MODEL: &str = "E2E_OLLAMA_MODEL";
const OLLAMA: &str = "127.0.0.1:11434";
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;
const RETRY_AFTER_S: u64 = 1;

/// What the proxy does with one request, in arrival order.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// Answers 429 with `retry-after: 1`, as a rate-limited server does.
    TooMany,
    /// Answers 200 with stream headers and closes before any byte of body.
    CutBeforeBody,
    /// Forwards to Ollama and closes right after the first chunk that
    /// carries non-empty `"content"`, so a text delta reached the caller.
    CutAfterFirstDelta,
    /// Forwards to Ollama and copies the whole reply.
    Forward,
}

/// A plain-HTTP proxy on 127.0.0.1 in front of the real Ollama server: it
/// plays `script` one step per request, then forwards every later one, and
/// keeps the arrival time of each request.
struct Proxy {
    port: u16,
    arrivals: Arc<Mutex<Vec<Instant>>>,
}

impl Proxy {
    /// Starts the proxy. Input: the steps for the first requests.
    /// Output: the running proxy.
    async fn start(script: Vec<Step>) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        let arrivals = Arc::new(Mutex::new(Vec::new()));
        let seen = arrivals.clone();
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    return;
                };
                let step = {
                    let mut seen = seen.lock().unwrap_or_else(|p| p.into_inner());
                    let step = script.get(seen.len()).copied().unwrap_or(Step::Forward);
                    seen.push(Instant::now());
                    step
                };
                tokio::spawn(serve(client, step));
            }
        });
        Proxy { port, arrivals }
    }

    /// The requests seen so far, by arrival time. Output: the times.
    fn arrivals(&self) -> Vec<Instant> {
        self.arrivals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// Reads one HTTP/1.1 request: the head up to the blank line and a body
/// of its `content-length`. Input: the client. Output: the request bytes
/// with `connection: close` set, so the upstream ends its reply.
async fn read_request(client: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        let n = client.read(&mut chunk).await.expect("read the request");
        assert!(n > 0, "the client closed before its request ended");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        assert!(buf.len() <= MAX_HEAD, "request head past {MAX_HEAD} bytes");
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let length: usize = head
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    assert!(length <= MAX_BODY, "request body past {MAX_BODY} bytes");
    while buf.len() < head_end + length {
        let n = client.read(&mut chunk).await.expect("read the body");
        assert!(n > 0, "the client closed inside its body");
        buf.extend_from_slice(&chunk[..n]);
    }
    let kept: Vec<&str> = head
        .trim_end()
        .lines()
        .filter(|l| {
            let l = l.to_ascii_lowercase();
            !l.starts_with("connection:") && !l.starts_with("host:")
        })
        .collect();
    let mut out = format!(
        "{}\r\nhost: {OLLAMA}\r\nconnection: close\r\n\r\n",
        kept.join("\r\n")
    )
    .into_bytes();
    out.extend_from_slice(&buf[head_end..head_end + length]);
    out
}

/// Whether an OpenAI-style stream so far holds a non-empty `"content"`
/// string. Input: the bytes. Output: true once text was sent.
fn has_text(seen: &[u8]) -> bool {
    let key = b"\"content\":\"";
    seen.windows(key.len() + 1)
        .any(|w| w[..key.len()] == key[..] && w[key.len()] != b'"')
}

/// Plays one step for one connection. Input: the client and the step.
async fn serve(mut client: TcpStream, step: Step) {
    let request = read_request(&mut client).await;
    match step {
        Step::TooMany => {
            let body = r#"{"error":{"message":"slow down","type":"rate_limit"}}"#;
            let reply = format!(
                "HTTP/1.1 429 Too Many Requests\r\nretry-after: {RETRY_AFTER_S}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = client.write_all(reply.as_bytes()).await;
        }
        Step::CutBeforeBody => {
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            let _ = client.write_all(head.as_bytes()).await;
        }
        Step::CutAfterFirstDelta | Step::Forward => {
            let mut upstream = TcpStream::connect(OLLAMA).await.expect("reach Ollama");
            upstream.write_all(&request).await.expect("forward");
            let mut seen = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let n = upstream.read(&mut chunk).await.expect("read Ollama");
                if n == 0 {
                    break;
                }
                if client.write_all(&chunk[..n]).await.is_err() {
                    return;
                }
                seen.extend_from_slice(&chunk[..n]);
                if matches!(step, Step::CutAfterFirstDelta) && has_text(&seen) {
                    let _ = client.flush().await;
                    return;
                }
            }
        }
    }
}

/// An agent on the model named by `E2E_OLLAMA_MODEL`, sent through the
/// proxy on `port` by a catalog vendor of the same shape as `ollama`.
/// Input: the spend, the model and the port. Output: the agent.
fn through(spend: &Spend, model: &str, port: u16) -> Agent {
    let catalog = troupekit::providers::Catalog::load(&format!(
        "[[vendor]]\nid = \"proxied\"\nname = \"Ollama behind a test proxy\"\nprotocol = \"openai_compatible\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nauth = \"none\"\nopen_models = true\n"
    ))
    .expect("proxy catalog");
    spend
        .cap(Agent::new("echo").instructions("Reply with one short greeting. /no_think"))
        .catalog(catalog)
        .model(format!("proxied/{model}"))
}

/// The Ollama model name, or a skip. Output: the name, or none to skip.
fn ollama() -> Option<String> {
    let model = std::env::var(OLLAMA_MODEL).unwrap_or_default();
    ready(
        "ollama",
        !model.trim().is_empty(),
        "start Ollama with a pulled model and set E2E_OLLAMA_MODEL to its name",
    )
    .then(|| model.trim().to_string())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limited_call_waits_the_server_delay_then_answers() {
    let row = row!(
        "provider.retry_after",
        "retry::a_rate_limited_call_waits_the_server_delay_then_answers",
        Mode::Offline
    );
    let Some(model) = ollama() else {
        return row.skip();
    };
    let spend = Spend::open().await;
    let proxy = Proxy::start(vec![Step::TooMany]).await;
    let sink = Arc::new(troupekit::trace::MemorySink::new(512));
    let text = through(&spend, &model, proxy.port)
        .tracing(true)
        .trace_to(sink.clone())
        .trace_content(false)
        .run("Hello!")
        .await
        .expect("the retried call answers");
    assert!(!text.trim().is_empty(), "an empty answer");
    assert_eq!(crate::harness::http_statuses(&sink), [429, 200]);
    let at = proxy.arrivals();
    assert!(
        at.len() >= 2,
        "the 429 was not retried: {} requests",
        at.len()
    );
    let waited = at[1].duration_since(at[0]);
    assert!(
        waited >= Duration::from_secs(RETRY_AFTER_S),
        "the retry came {waited:?} after a 429 asking for {RETRY_AFTER_S} s"
    );
}

/// `RetryModel`, as documented in concepts/models.md, around a real
/// `HttpModel` sent through the proxy on `port` to the Ollama `model`.
/// Output: the model.
fn retrying(model: &str, port: u16) -> RetryModel {
    let endpoint = Endpoint {
        protocol: Protocol::OpenAiCompatible,
        base_url: format!("http://127.0.0.1:{port}/v1"),
        auth: AuthStyle::NoKey,
        quirks: Quirks::default(),
    };
    let transport = Arc::new(ReqwestTransport::new().expect("reqwest transport"));
    let inner = HttpModel::new(format!("proxied/{model}"), model, endpoint, None, transport)
        .expect("an Ollama model id");
    RetryModel::new(Box::new(inner), RetryPolicy::default()).expect("the default policy")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_model_resends_a_stream_cut_before_its_first_delta() {
    let row = row!(
        "provider.retry_stream",
        "retry::retry_model_resends_a_stream_cut_before_its_first_delta",
        Mode::Offline
    );
    let Some(model) = ollama() else {
        return row.skip();
    };
    let proxy = Proxy::start(vec![Step::CutBeforeBody]).await;
    let req = CompletionRequest::user("Reply with one short greeting. /no_think", 200);
    let mut deltas = 0usize;
    let reply = retrying(&model, proxy.port)
        .stream_billed(&req, &mut |_: &Delta| deltas += 1)
        .await
        .expect("the resent stream answers");
    assert!(deltas >= 1 && reply.usage.output_tokens > 0, "{reply:?}");
    assert_eq!(
        proxy.arrivals().len(),
        2,
        "a stream cut before any delta was not sent exactly once more"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_model_never_resends_a_stream_after_a_delta() {
    let row = row!(
        "provider.no_retry_after_delta",
        "retry::retry_model_never_resends_a_stream_after_a_delta",
        Mode::Offline
    );
    let Some(model) = ollama() else {
        return row.skip();
    };
    let proxy = Proxy::start(vec![Step::CutAfterFirstDelta]).await;
    let req = CompletionRequest::user("Write three sentences about the sea. /no_think", 200);
    let mut texts = 0usize;
    let result = retrying(&model, proxy.port)
        .stream_billed(&req, &mut |d: &Delta| {
            if matches!(d, Delta::TextDelta { .. }) {
                texts += 1;
            }
        })
        .await;
    assert!(
        texts >= 1,
        "the cut came before any text reached the caller, so it proves nothing"
    );
    assert!(
        result.is_err(),
        "a stream cut mid-reply finished: {result:?}"
    );
    assert_eq!(
        proxy.arrivals().len(),
        1,
        "a stream that had shown text was sent again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_never_resends_a_stream_after_text_reached_the_caller() {
    let row = row!(
        "agent.no_retry_after_delta",
        "retry::an_agent_never_resends_a_stream_after_text_reached_the_caller",
        Mode::Offline
    );
    let Some(model) = ollama() else {
        return row.skip();
    };
    let spend = Spend::open().await;
    let proxy = Proxy::start(vec![Step::CutAfterFirstDelta]).await;
    let built = through(&spend, &model, proxy.port)
        .instructions("Write three sentences about the sea. /no_think")
        .build()
        .await
        .expect("build");
    let stream = built
        .stream("Tell me about the sea.")
        .await
        .expect("stream");
    let mut texts = 0usize;
    while let Some(event) = stream.next().await {
        if matches!(
            event.body,
            troupekit::core::event::EventBody::TextDelta { .. }
        ) {
            texts += 1;
        }
    }
    let result = stream.finish().await;
    assert!(
        texts >= 1,
        "the cut came before any text reached the caller, so it proves nothing"
    );
    assert_eq!(
        proxy.arrivals().len(),
        1,
        "the agent sent a stream again after its text reached the caller, so a UI shows the reply's start twice: {result:?}"
    );
    assert!(
        result.is_err(),
        "a stream cut after its text was shown finished: {result:?}"
    );
}
