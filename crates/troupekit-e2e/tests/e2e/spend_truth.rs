use crate::harness::{ANTHROPIC, Mode, Spend, nonce};
use crate::row;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use troupekit::agent::{Limits, PeriodLimit};
use troupekit::prelude::*;
use troupekit::providers::reqwest_transport::ReqwestTransport;
use troupekit::providers::transport::{Body, HttpError, HttpRequest, HttpResponse, Transport};

const BASE_INPUT: u128 = 100_000;
const CACHE_WRITE_5M: u128 = 125_000;
const CACHE_READ: u128 = 10_000;
const OUTPUT: u128 = 500_000;
const CACHE_PADDING_LINES: usize = 120;

/// What Anthropic reported for one reply, read from the raw body: plain
/// input, cache writes, cache reads and output tokens.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Reported {
    input: u64,
    cache_write: u64,
    cache_read: u64,
    output: u64,
}

impl Reported {
    /// Prices this reply with Claude Haiku 5.5's published prices for
    /// prompts up to 100 000 tokens (platform.claude.com prompt caching
    /// table): input 0.10, 5-minute cache write 0.125, cache read 0.01,
    /// output 0.50 USD per million tokens. Rounds up per call, as a
    /// budget must. Output: the cost in millionths of a dollar.
    fn cost_usd_micros(&self) -> u64 {
        assert!(
            self.input + self.cache_write + self.cache_read <= 100_000,
            "the long-context price would apply, which this test does not model"
        );
        let total = u128::from(self.input) * BASE_INPUT
            + u128::from(self.cache_write) * CACHE_WRITE_5M
            + u128::from(self.cache_read) * CACHE_READ
            + u128::from(self.output) * OUTPUT;
        u64::try_from(total.div_ceil(1_000_000)).expect("cost fits u64")
    }
}

/// Reads the usage Anthropic reported from one raw reply body, streamed
/// (server-sent events) or not. Each field keeps the largest value any
/// event carried, since the stream repeats and grows the counts.
/// Input: the body bytes. Output: the reported usage.
fn reported(body: &[u8]) -> Reported {
    let text = String::from_utf8_lossy(body);
    let mut out = Reported::default();
    let mut take = |usage: &Value| {
        let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
        out.input = out.input.max(field("input_tokens"));
        out.cache_write = out.cache_write.max(field("cache_creation_input_tokens"));
        out.cache_read = out.cache_read.max(field("cache_read_input_tokens"));
        out.output = out.output.max(field("output_tokens"));
    };
    let events: Vec<Value> = if text.trim_start().starts_with('{') {
        serde_json::from_str(&text).into_iter().collect()
    } else {
        text.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .filter_map(|d| serde_json::from_str(d.trim()).ok())
            .collect()
    };
    for event in &events {
        for pointer in ["/usage", "/message/usage"] {
            if let Some(usage) = event.pointer(pointer) {
                take(usage);
            }
        }
    }
    out
}

/// A body that hands every chunk on unchanged and keeps a copy in `seen`.
pub(crate) struct Tee {
    pub(crate) inner: Box<dyn Body>,
    pub(crate) seen: Arc<Mutex<Vec<u8>>>,
}

#[async_trait]
impl Body for Tee {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        let next = self.inner.chunk().await?;
        if let Some(bytes) = &next {
            self.seen.lock().expect("tee lock").extend_from_slice(bytes);
        }
        Ok(next)
    }
}

/// One reply the recorder saw: its HTTP status and the body bytes so far.
type Reply = (u16, Arc<Mutex<Vec<u8>>>);

/// The real reqwest transport with a recorder around it: every reply
/// body is kept as the provider sent it. With `cache` on, it adds the
/// documented top-level `cache_control` to each Anthropic request, so the
/// provider really writes and reads its prompt cache and bills for it.
struct Recording {
    inner: ReqwestTransport,
    cache: bool,
    replies: Mutex<Vec<Reply>>,
}

impl Recording {
    /// Builds the recorder. Input: whether to ask for prompt caching.
    /// Output: the shared transport.
    fn new(cache: bool) -> Arc<Recording> {
        Arc::new(Recording {
            inner: ReqwestTransport::new().expect("reqwest transport"),
            cache,
            replies: Mutex::new(Vec::new()),
        })
    }

    /// Returns what the provider reported for each 2xx reply so far, in
    /// order; a refused or retried request (429, 529) bills nothing.
    fn reported(&self) -> Vec<Reported> {
        self.replies
            .lock()
            .expect("replies lock")
            .iter()
            .filter(|(status, _)| (200..300).contains(status))
            .map(|(_, r)| reported(&r.lock().expect("reply lock")))
            .collect()
    }
}

#[async_trait]
impl Transport for Recording {
    async fn send(&self, mut req: HttpRequest) -> Result<HttpResponse, HttpError> {
        if self.cache && req.url.contains("anthropic.com") {
            let body = req.body.take().expect("a model request has a body");
            let mut json: Value = serde_json::from_slice(&body).expect("request is JSON");
            json["cache_control"] = serde_json::json!({ "type": "ephemeral" });
            req.body = Some(serde_json::to_vec(&json).expect("encode request"));
        }
        let mut reply = self.inner.send(req).await?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        self.replies
            .lock()
            .expect("replies lock")
            .push((reply.status, seen.clone()));
        reply.body = Box::new(Tee {
            inner: reply.body,
            seen,
        });
        Ok(reply)
    }
}

/// Builds an agent on the recorder with the suite caps, plus a `user`
/// layer on a fresh key so this row's ledger total can be read alone.
/// Input: spend, recorder, instructions, output budget, user key.
/// Output: the agent, ready to build.
fn priced(
    spend: &Spend,
    transport: Arc<Recording>,
    instructions: &str,
    max_tokens: u32,
    user: &str,
) -> Agent {
    let limits = Limits {
        user: Some(PeriodLimit {
            key: user.to_string(),
            max_usd_micros: 100_000,
        }),
        ..spend.limits.clone()
    };
    ANTHROPIC
        .agent(Agent::new("priced"), spend)
        .instructions(instructions)
        .transport(transport)
        .limits(limits)
        .max_tokens(max_tokens)
        .max_turns(2)
}

/// Runs `prompts` in order on one built agent and checks that what the
/// run reported, and what the ledger recorded under `user`, equal the
/// cost recomputed from the provider's raw usage.
/// Output: the total, for the results row.
async fn check(
    agent: Agent,
    transport: Arc<Recording>,
    spend: &Spend,
    user: &str,
    prompts: &[&str],
) -> (u64, Vec<Reported>) {
    let built = agent.build().await.expect("build the priced agent");
    let mut recorded = 0;
    for prompt in prompts.iter().copied() {
        let outcome = built.run_with(prompt).await.expect("the call answers");
        recorded += outcome.usage().cost_usd_micros;
    }
    let calls = transport.reported();
    assert_eq!(
        calls.len(),
        prompts.len(),
        "one model request per run: {calls:?}"
    );
    let truth: u64 = calls.iter().map(Reported::cost_usd_micros).sum();
    assert!(truth > 0, "the provider reported no usage: {calls:?}");
    assert_eq!(
        recorded, truth,
        "the runs reported {recorded} micro-USD, the provider's usage prices at {truth}: {calls:?}"
    );
    let ledger = spend
        .ledger
        .period_total(user)
        .await
        .expect("read the ledger");
    assert_eq!(
        ledger, truth,
        "the ledger recorded {ledger} micro-USD, the provider's usage prices at {truth}: {calls:?}"
    );
    (truth, calls)
}

#[tokio::test]
async fn recorded_cost_matches_the_provider_usage() {
    let row = row!(
        "spend.truth_plain",
        "spend_truth::recorded_cost_matches_the_provider_usage",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("truth");
    let transport = Recording::new(false);
    let agent = priced(
        &spend,
        transport.clone(),
        "Answer in one short sentence.",
        200,
        &user,
    );
    let (cost, _) = check(agent, transport, &spend, &user, &["Why is the sky blue?"]).await;
    row.spent(cost);
}

#[tokio::test]
async fn cut_off_reply_is_billed_what_the_provider_reported() {
    let row = row!(
        "spend.truth_cut_off",
        "spend_truth::cut_off_reply_is_billed_what_the_provider_reported",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("cut");
    let transport = Recording::new(false);
    let agent = priced(&spend, transport.clone(), "Answer at length.", 16, &user);
    let (cost, calls) = check(
        agent,
        transport,
        &spend,
        &user,
        &["Explain how a compiler turns source code into machine code."],
    )
    .await;
    assert_eq!(
        calls[0].output, 16,
        "the reply was cut at max_tokens: {calls:?}"
    );
    row.spent(cost);
}

#[tokio::test]
async fn cache_writes_and_reads_are_billed_at_their_own_price() {
    let row = row!(
        "spend.truth_cache",
        "spend_truth::cache_writes_and_reads_are_billed_at_their_own_price",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("cache");
    let padding: String = (0..CACHE_PADDING_LINES)
        .map(|i| {
            format!("Store policy {i}: returns are accepted within thirty days with a receipt.\n")
        })
        .collect();
    let instructions = format!("{padding}Answer in one short sentence.");
    let transport = Recording::new(true);
    let agent = priced(&spend, transport.clone(), &instructions, 60, &user);
    let (cost, calls) = check(
        agent,
        transport,
        &spend,
        &user,
        &[
            "How long do I have to return a lamp?",
            "How long do I have to return a lamp?",
        ],
    )
    .await;
    assert!(
        calls.iter().any(|c| c.cache_write > 0),
        "the provider wrote no cache, so this row proves nothing about cache prices: {calls:?}"
    );
    assert!(
        calls.iter().any(|c| c.cache_read > 0),
        "the provider read no cache on the second call: {calls:?}"
    );
    row.spent(cost);
}

#[test]
fn reported_reads_stream_and_json_usage() {
    let stream = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_creation_input_tokens\":700,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\n";
    assert_eq!(
        reported(stream),
        Reported {
            input: 10,
            cache_write: 700,
            cache_read: 0,
            output: 42
        }
    );
    let json = br#"{"usage":{"input_tokens":5,"cache_read_input_tokens":600,"output_tokens":7}}"#;
    let r = reported(json);
    assert_eq!((r.input, r.cache_read, r.output), (5, 600, 7));
    assert_eq!(
        r.cost_usd_micros(),
        (5 * 100_000u64 + 600 * 10_000 + 7 * 500_000).div_ceil(1_000_000)
    );
}
