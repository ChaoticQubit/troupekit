use crate::harness::{
    ANTHROPIC, LOCAL_MAX_TOKENS, Mode, Spend, child, greedy, is_role, nonce, ready,
};
use crate::row;
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use troupekit::core::event::Usage;
use troupekit::prelude::*;
use troupekit::providers::reqwest_transport::ReqwestTransport;
use troupekit::providers::route::{DeviceState, NetworkState, RoutePolicy};
use troupekit::providers::transport::{HttpError, HttpRequest, HttpResponse, Transport};
use troupekit::trace::MemorySink;

const CHAT: &str = "TROUPEKIT_TEST_GGUF";
const NAME: &str = "E2E_ROUTE_NAME";
const DIR: &str = "E2E_ROUTE_DIR";
const HOLDING: &str = "a-holding";
const RELEASE: &str = "a-release";
const DAY_CAP_USD: &str = "0.0005";
const WAIT: Duration = Duration::from_secs(300);
const DAY_MS: u128 = 86_400_000;

/// Returns the chat GGUF, or skips the row when it is not set.
/// Output: the path, or none to skip.
fn gguf() -> Option<PathBuf> {
    let path = std::env::var_os(CHAT)
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    ready("gguf", path.is_some(), &format!("{CHAT} is not set"))
        .then(|| path.expect("checked above"))
}

/// A route policy named `name` with a cloud and a local target, the
/// given default, and an optional daily cloud cap in dollars.
/// Output: the parsed policy.
fn policy(name: &str, default: &str, cap_usd: Option<&str>, local: bool) -> RoutePolicy {
    let mut text =
        format!("name = \"{name}\"\ndefault = \"{default}\"\n[[target]]\nid = \"cloud\"\n");
    if local {
        text.push_str("[[target]]\nid = \"local\"\n");
    }
    if let Some(cap) = cap_usd {
        text.push_str(&format!("[budget]\ncloud_usd_per_day = {cap}\n"));
    }
    RoutePolicy::parse("route.toml", &text).expect("policy")
}

/// The targets every `route.decide` span of a traced run chose, in order.
/// Input: the sink the run traced to. Output: the target ids.
fn chosen(sink: &MemorySink) -> Vec<String> {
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
    records
        .iter()
        .filter(|r| r["t"] == "end" && decide.contains(&(&r["trace"], &r["span"])))
        .filter_map(|r| r["fields"]["chosen"].as_str().map(str::to_string))
        .collect()
}

/// Builds a routed one-sentence agent on the suite ledger, which is also
/// the store the route's daily cap reads, with the network up.
/// Input: spend, policy, local model. Output: the agent and its sink.
fn routed(spend: &Spend, policy: RoutePolicy, local: Option<&Path>) -> (Agent, Arc<MemorySink>) {
    let network = NetworkState::new();
    network.set(Some(true));
    let sink = Arc::new(MemorySink::new(10_000));
    let mut agent = ANTHROPIC
        .agent(
            Agent::new("router").instructions("Reply with one short greeting. /no_think"),
            spend,
        )
        .max_tokens(LOCAL_MAX_TOKENS)
        .route(policy)
        .network(network)
        .device(DeviceState::new())
        .tracing(true)
        .trace_to(sink.clone());
    if let Some(path) = local {
        agent = agent.local(path).local_settings(greedy());
    }
    (agent, sink)
}

#[tokio::test]
async fn daily_cloud_cap_holds_across_two_processes() {
    let row = row!(
        "route.cap.processes",
        "route_spend::daily_cloud_cap_holds_across_two_processes",
        Mode::Online
    );
    let Some(_) = gguf() else {
        return row.skip();
    };
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let name = nonce("route");
    let start = |role: &str| {
        child("route_spend::route_cap_worker", role, &spend)
            .env(NAME, &name)
            .env(DIR, dir.path())
            .spawn()
            .expect("start a worker")
    };
    let mut first = start("route-a");
    let started = Instant::now();
    while !dir.path().join(HOLDING).exists() {
        assert!(
            first.try_wait().expect("poll").is_none(),
            "worker a ended before its cloud call was in flight"
        );
        assert!(
            started.elapsed() < WAIT,
            "worker a never sent its cloud call"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let second = start("route-b").wait().expect("wait for worker b");
    std::fs::write(dir.path().join(RELEASE), b"go").expect("release worker a");
    assert!(
        first.wait().expect("wait for worker a").success(),
        "worker a failed"
    );
    assert!(second.success(), "worker b failed");
    let picked =
        |role: &str| std::fs::read_to_string(dir.path().join(role)).expect("worker result");
    assert_eq!(
        picked("route-a").trim(),
        "cloud",
        "worker a did not take the cloud call"
    );
    assert_eq!(
        picked("route-b").trim(),
        "local",
        "worker b took a cloud call while worker a held the day's last room (#183)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of daily_cloud_cap_holds_across_two_processes"]
async fn route_cap_worker() {
    let role = if is_role("route-a") {
        "route-a"
    } else if is_role("route-b") {
        "route-b"
    } else {
        return;
    };
    let dir = PathBuf::from(std::env::var(DIR).expect("route dir"));
    let name = std::env::var(NAME).expect("route name");
    let spend = Spend::open().await;
    let path = gguf().expect("the parent checked the model");
    let (mut agent, sink) = routed(
        &spend,
        policy(&name, "cloud", Some(DAY_CAP_USD), true),
        Some(&path),
    );
    if role == "route-a" {
        agent = agent.transport(Arc::new(Holding {
            inner: ReqwestTransport::new().expect("reqwest transport"),
            dir: dir.clone(),
        }));
    }
    agent
        .run_with("Hello!")
        .await
        .expect("the routed run answers");
    std::fs::write(dir.join(role), chosen(&sink).join("\n")).expect("write the result");
}

/// The real reqwest transport that, before it sends, marks the call as
/// in flight and waits until the parent releases it, so the cloud call
/// stays in flight while the other worker routes.
struct Holding {
    inner: ReqwestTransport,
    dir: PathBuf,
}

#[async_trait]
impl Transport for Holding {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        std::fs::write(self.dir.join(HOLDING), b"held").expect("mark the call in flight");
        let started = Instant::now();
        while !self.dir.join(RELEASE).exists() {
            assert!(
                started.elapsed() < WAIT,
                "the parent never released the call"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.inner.send(req).await
    }
}

#[tokio::test]
async fn refusal_at_the_daily_cap_is_a_budget_error() {
    let row = row!(
        "route.cap.refusal",
        "route_spend::refusal_at_the_daily_cap_is_a_budget_error",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let name = nonce("full");
    let day = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_millis()
        / DAY_MS;
    let key = format!("route/{name}/remote/{day}");
    spend
        .ledger
        .record(
            &key,
            Usage {
                cost_usd_micros: 1_000,
                ..Usage::default()
            },
        )
        .await
        .expect("record the day's spend");
    let (agent, sink) = routed(&spend, policy(&name, "cloud", Some("0.001"), false), None);
    let err = agent
        .run_with("Hello!")
        .await
        .expect_err("a spent daily cap with no local target refuses the call");
    assert!(
        !matches!(err, KitError::Retries { .. }),
        "a budget refusal was retried as a network error (#83): {err:?}"
    );
    let decided = sink
        .lines()
        .iter()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|r| r["t"] == "start" && r["name"] == "route.decide")
        .count();
    assert!(
        decided <= 1,
        "the refused call was routed {decided} times: a budget refusal was retried (#83)"
    );
    let text = err.to_string();
    assert!(
        text.contains("budget"),
        "the refusal does not name the budget: {text}"
    );
    assert_eq!(
        spend.ledger.period_total(&key).await.expect("read"),
        1_000,
        "a refused call was charged"
    );
}

#[tokio::test]
async fn device_served_call_costs_nothing_with_cloud_eligible() {
    let row = row!(
        "route.local.cost",
        "route_spend::device_served_call_costs_nothing_with_cloud_eligible",
        Mode::Online
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let (agent, sink) = routed(
        &spend,
        policy(&nonce("home"), "local", None, true),
        Some(&path),
    );
    let outcome = agent.run_with("Hello!").await.expect("answer");
    let picked = chosen(&sink);
    assert!(
        !picked.is_empty() && picked.iter().all(|c| c == "local"),
        "the default local target was not chosen: {picked:?}"
    );
    assert_eq!(
        outcome.usage().cost_usd_micros,
        0,
        "a call served on the device was billed (backlog 0.3 E2E2: a routed run reports the highest reachable price): {outcome:?}"
    );
}

#[tokio::test]
async fn cloud_served_call_is_billed_with_local_eligible() {
    let row = row!(
        "route.cloud.cost",
        "route_spend::cloud_served_call_is_billed_with_local_eligible",
        Mode::Online
    );
    let Some(path) = gguf() else {
        return row.skip();
    };
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let (agent, sink) = routed(
        &spend,
        policy(&nonce("away"), "cloud", None, true),
        Some(&path),
    );
    let outcome = agent.run_with("Hello!").await.expect("answer");
    let picked = chosen(&sink);
    assert!(
        !picked.is_empty() && picked.iter().all(|c| c == "cloud"),
        "the default cloud target was not chosen: {picked:?}"
    );
    let cost = outcome.usage().cost_usd_micros;
    assert!(cost > 0, "a cloud call was not billed: {outcome:?}");
    row.spent(cost);
}
