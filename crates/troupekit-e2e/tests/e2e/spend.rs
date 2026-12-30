use crate::harness::{ANTHROPIC, Mode, Spend, child, is_role, nonce};
use crate::row;
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit::AsTool;
use troupekit::agent::{Limits, PeriodLimit};
use troupekit::core::event::{PauseReason, Usage};
use troupekit::prelude::*;
use troupekit::providers::reqwest_transport::ReqwestTransport;
use troupekit::providers::transport::{Body, HttpError, HttpRequest, HttpResponse, Transport};

/// Answer in one short sentence.
#[agent(model = "anthropic/claude-haiku-5-5")]
fn brief() {}

/// Reports whether `result` is the budget stop a developer expects.
/// Input: a run result. Output: true for a `Paused` budget stop.
fn budget_stop<T: std::fmt::Debug>(result: &Result<T, KitError>) -> bool {
    matches!(
        result,
        Err(KitError::Paused {
            reason: PauseReason::Budget { .. },
            ..
        })
    )
}

#[tokio::test]
async fn run_limit_stops_before_the_call() {
    let row = row!(
        "spend.run_limit",
        "spend::run_limit_stops_before_the_call",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let tiny = Limits {
        run: Some(1),
        ..spend.limits.clone()
    };
    let result = spend.cap(brief()).limits(tiny).run_with("Say hi.").await;
    assert!(
        budget_stop(&result),
        "a 1 micro-USD run limit must stop the run: {result:?}"
    );
}

#[tokio::test]
async fn scope_limit_on_a_shared_ledger_stops_new_runs() {
    let row = row!(
        "spend.scope_cap",
        "spend::scope_limit_on_a_shared_ledger_stops_new_runs",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let key = nonce("cap");
    let cap = 1_000;
    spend
        .ledger
        .record(
            &key,
            Usage {
                cost_usd_micros: cap,
                ..Usage::default()
            },
        )
        .await
        .expect("record spend");
    let spent = Limits {
        scope: Some(PeriodLimit {
            key: key.clone(),
            max_usd_micros: cap,
        }),
        ..spend.limits.clone()
    };
    let result = spend.cap(brief()).limits(spent).run_with("Say hi.").await;
    assert!(
        budget_stop(&result),
        "a spent scope must stop the run: {result:?}"
    );
    assert_eq!(
        spend.ledger.period_total(&key).await.expect("read"),
        cap,
        "no call was charged"
    );
}

#[tokio::test]
async fn every_row_shares_one_spend_ledger() {
    let (a, b) = tokio::join!(Spend::open(), Spend::open());
    assert!(
        std::sync::Arc::ptr_eq(&a.ledger, &b.ledger),
        "two rows got separate ledger values, so their reservations never meet"
    );
    assert_eq!(a.key, b.key);
}

const WIDE_OUTPUT: u32 = 2_000;

/// Returns the budget limit a run paused on, or panics with the result.
/// Input: a run result. Output: the limit name, such as `run` or `user`.
fn paused_on<T: std::fmt::Debug>(result: &Result<T, KitError>) -> String {
    match result {
        Err(KitError::Paused {
            reason: PauseReason::Budget { limit },
            ..
        }) => limit.clone(),
        other => panic!("expected a budget pause: {other:?}"),
    }
}

/// Builds a one-sentence agent on the suite ledger with `limits` added on
/// top of the suite caps and room for `max_tokens` output tokens, which
/// is what the pre-call estimate charges. Output: the agent.
fn capped(spend: &Spend, limits: Limits, max_tokens: u32) -> Agent {
    ANTHROPIC
        .agent(
            Agent::new("capped").instructions("Answer in one short sentence."),
            spend,
        )
        .limits(limits)
        .max_tokens(max_tokens)
}

/// A user period limit of `max` micro-USD on `key`, on top of the suite
/// limits. Output: the limits.
fn user_cap(spend: &Spend, key: &str, max: u64) -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: key.to_string(),
            max_usd_micros: max,
        }),
        ..spend.limits.clone()
    }
}

static HUNT_CALLS: AtomicUsize = AtomicUsize::new(0);

/// Returns the next clue of a hunt that never ends.
#[tool]
fn next_hint() -> String {
    let n = HUNT_CALLS.fetch_add(1, Ordering::SeqCst) + 1;
    format!("Hint {n}: not done yet, call next_hint again.")
}

#[tokio::test]
async fn run_limit_stops_a_tool_loop_after_real_spend() {
    let row = row!(
        "spend.run_limit_after_spend",
        "spend::run_limit_stops_a_tool_loop_after_real_spend",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("loop");
    let cap = 1_300;
    let hunter = Agent::new("hunter")
        .instructions(
            "Call next_hint. Whenever it says not done, call it again. Never stop on your own.",
        )
        .tool(next_hint);
    let limits = Limits {
        run: Some(cap),
        ..user_cap(&spend, &user, 100_000)
    };
    let result = ANTHROPIC
        .agent(hunter, &spend)
        .limits(limits)
        .max_tokens(WIDE_OUTPUT)
        .max_turns(30)
        .run_with("Start the hunt.")
        .await;
    assert_eq!(paused_on(&result), "run", "{result:?}");
    let hints = HUNT_CALLS.load(Ordering::SeqCst);
    assert!(
        hints >= 1,
        "the run paused before any real call, so it proves nothing about real spend"
    );
    let spent = spend.ledger.period_total(&user).await.expect("read");
    assert!(spent > 0, "the calls before the pause were not recorded");
    assert!(
        spent <= cap,
        "the run spent {spent} micro-USD past its {cap} cap"
    );
    assert!(
        hints < 30,
        "the turn limit, not the spend limit, ended the loop"
    );
    row.spent(spent);
}

#[tokio::test]
async fn call_limit_pauses_a_call_whose_estimate_is_over_it() {
    let row = row!(
        "spend.call_limit",
        "spend::call_limit_pauses_a_call_whose_estimate_is_over_it",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("call");
    let limits = Limits {
        call: Some(500),
        ..user_cap(&spend, &user, 100_000)
    };
    let result = capped(&spend, limits, WIDE_OUTPUT)
        .run_with("Say hi.")
        .await;
    assert_eq!(paused_on(&result), "call", "{result:?}");
    assert_eq!(
        spend.ledger.period_total(&user).await.expect("read"),
        0,
        "a paused call was charged"
    );
}

#[tokio::test]
async fn user_limit_stops_the_next_run_after_real_spend() {
    let row = row!(
        "spend.user_limit",
        "spend::user_limit_stops_the_next_run_after_real_spend",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("user");
    capped(&spend, user_cap(&spend, &user, 100_000), 200)
        .run_with("Say hi.")
        .await
        .expect("the first run answers");
    let spent = spend.ledger.period_total(&user).await.expect("read");
    assert!(spent > 0, "the first run recorded no spend");
    let result = capped(&spend, user_cap(&spend, &user, spent), 200)
        .run_with("Say hi again.")
        .await;
    assert_eq!(paused_on(&result), "user", "{result:?}");
    assert_eq!(
        spend.ledger.period_total(&user).await.expect("read"),
        spent,
        "the paused run was charged"
    );
    row.spent(spent);
}

#[tokio::test]
async fn concurrent_runs_never_share_the_last_room() {
    let row = row!(
        "spend.last_room",
        "spend::concurrent_runs_never_share_the_last_room",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("room");
    let cap = 1_500;
    let gauge = InFlight::new();
    let mut set = tokio::task::JoinSet::new();
    for i in 0..8 {
        let agent =
            capped(&spend, user_cap(&spend, &user, cap), WIDE_OUTPUT).transport(gauge.clone());
        set.spawn(async move { agent.run_with(format!("Say the number {i}.")).await });
    }
    let results = set.join_all().await;
    let answered = results.iter().filter(|r| r.is_ok()).count();
    let paused = results
        .iter()
        .filter(|r| {
            matches!(
                r,
                Err(KitError::Paused { reason: PauseReason::Budget { limit }, .. })
                    if matches!(limit.as_str(), "user" | "user_held")
            )
        })
        .count();
    assert_eq!(answered + paused, 8, "a run ended another way: {results:?}");
    assert!(answered >= 1, "no run got the room: {results:?}");
    assert!(paused >= 1, "every run took the room: {results:?}");
    let most = gauge.most.load(Ordering::SeqCst);
    assert_eq!(
        most, 1,
        "{most} model requests were in flight at once under a cap with room for one (#184)"
    );
    let spent = spend.ledger.period_total(&user).await.expect("read");
    assert!(
        spent <= cap,
        "8 concurrent runs spent {spent} micro-USD past the {cap} cap"
    );
    row.spent(spent);
}

/// The real reqwest transport with a gauge: `now` counts requests whose
/// reply body is still open and `most` keeps the highest count seen.
struct InFlight {
    inner: ReqwestTransport,
    now: Arc<AtomicUsize>,
    most: AtomicUsize,
}

impl InFlight {
    /// Builds the gauge transport. Output: the shared transport.
    fn new() -> Arc<InFlight> {
        Arc::new(InFlight {
            inner: ReqwestTransport::new().expect("reqwest transport"),
            now: Arc::new(AtomicUsize::new(0)),
            most: AtomicUsize::new(0),
        })
    }
}

/// A reply body that lowers the gauge once it is dropped.
struct Counted {
    inner: Box<dyn Body>,
    now: Arc<AtomicUsize>,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.now.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Body for Counted {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        self.inner.chunk().await
    }
}

#[async_trait]
impl Transport for InFlight {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let open = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(open, Ordering::SeqCst);
        match self.inner.send(req).await {
            Ok(mut reply) => {
                reply.body = Box::new(Counted {
                    inner: reply.body,
                    now: self.now.clone(),
                });
                Ok(reply)
            }
            Err(e) => {
                self.now.fetch_sub(1, Ordering::SeqCst);
                Err(e)
            }
        }
    }
}

/// A stand-in named `web_search`; the hosted vendor runs its own search,
/// so this body never runs on Anthropic.
#[tool]
fn web_search(query: String) -> String {
    format!("no results for {query}")
}

const OUTPUT_ONLY: u64 = 1_000;
const INPUT_ROOM: u64 = 500;

#[tokio::test]
async fn estimate_counts_the_full_max_tokens_before_the_call() {
    let row = row!(
        "spend.estimate_output",
        "spend::estimate_counts_the_full_max_tokens_before_the_call",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("output");
    let at = |call: u64| Limits {
        call: Some(call),
        ..user_cap(&spend, &user, 100_000)
    };
    let paused = capped(&spend, at(OUTPUT_ONLY), WIDE_OUTPUT)
        .run_with("Say hi.")
        .await;
    assert_eq!(
        paused_on(&paused),
        "call",
        "2000 output tokens at 0.50 USD/MTok fill a {OUTPUT_ONLY} micro-USD call cap on their own: {paused:?}"
    );
    assert_eq!(spend.ledger.period_total(&user).await.expect("read"), 0);
    capped(&spend, at(OUTPUT_ONLY + INPUT_ROOM), WIDE_OUTPUT)
        .run_with("Say hi.")
        .await
        .expect("the same call with room for its input answers");
    let spent = spend.ledger.period_total(&user).await.expect("read");
    assert!(
        spent > 0 && spent <= OUTPUT_ONLY + INPUT_ROOM,
        "the admitted call cost {spent} micro-USD, past its estimate"
    );
    row.spent(spent);
}

#[tokio::test]
async fn estimate_counts_every_allowed_web_search() {
    let row = row!(
        "spend.estimate_search",
        "spend::estimate_counts_every_allowed_web_search",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("search");
    let cap = Limits {
        call: Some(25_000),
        ..user_cap(&spend, &user, 100_000)
    };
    let searching = troupekit::tools::tool::hosted(
        web_search.into_arc(),
        troupekit::core::tool::HostedTool::WebSearch { max_uses: 3 },
    );
    let result = capped(&spend, cap, 200)
        .tool_arc(searching)
        .run_with("Say hi.")
        .await;
    assert_eq!(
        paused_on(&result),
        "call",
        "three allowed searches at 0.01 USD each must not fit a 25000 micro-USD call cap, two would: {result:?}"
    );
    assert_eq!(
        spend.ledger.period_total(&user).await.expect("read"),
        0,
        "a paused call was charged"
    );
}

const USER: &str = "E2E_SPEND_USER";
const CAP: &str = "E2E_SPEND_CAP";

#[tokio::test]
async fn user_cap_on_the_sqlite_ledger_holds_after_a_restart() {
    let row = row!(
        "spend.cap_after_restart",
        "spend::user_cap_on_the_sqlite_ledger_holds_after_a_restart",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let user = nonce("restart");
    let first = crate::harness::child("spend::spend_worker", "spend-first", &spend)
        .env(USER, &user)
        .status()
        .expect("run the first process");
    assert!(first.success(), "the first process did not answer: {first}");
    let spent = spend.ledger.period_total(&user).await.expect("read");
    assert!(spent > 0, "the first process recorded no spend");
    let second = crate::harness::child("spend::spend_worker", "spend-capped", &spend)
        .env(USER, &user)
        .env(CAP, spent.to_string())
        .status()
        .expect("run the second process");
    assert!(
        second.success(),
        "a new process with the user cap at the recorded total did not pause on it: {second}"
    );
    assert_eq!(
        spend.ledger.period_total(&user).await.expect("read"),
        spent,
        "the process after the restart was charged past the cap"
    );
    row.spent(spent);
}

#[tokio::test]
async fn suite_cap_stops_a_new_process_on_its_run_key() {
    let row = row!(
        "spend.suite_cap",
        "spend::suite_cap_stops_a_new_process_on_its_run_key",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let run_key = nonce("suite");
    spend
        .ledger
        .record(
            &run_key,
            Usage {
                cost_usd_micros: crate::harness::RUN_CAP_USD_MICROS - 50,
                ..Usage::default()
            },
        )
        .await
        .expect("fill the run key to just under the suite cap");
    let status = crate::harness::child("spend::spend_worker", "spend-suite", &spend)
        .env(crate::harness::RUN_KEY, &run_key)
        .status()
        .expect("run the worker");
    assert!(
        status.success(),
        "a process on a run key 50 micro-USD under the 5 USD cap was not paused by the harness limits: {status}"
    );
    assert_eq!(
        spend.ledger.period_total(&run_key).await.expect("read"),
        crate::harness::RUN_CAP_USD_MICROS - 50,
        "the capped process was charged"
    );
}

#[tokio::test]
#[ignore = "worker process of the restart and suite cap rows"]
async fn spend_worker() {
    let spend = Spend::open().await;
    if crate::harness::is_role("spend-suite") {
        assert_eq!(
            spend.limits.run,
            Some(crate::harness::AGENT_RUN_CAP_USD_MICROS)
        );
        let result = ANTHROPIC
            .agent(Agent::new("suite").instructions("Say hi."), &spend)
            .run_with("Say hi.")
            .await;
        assert_eq!(paused_on(&result), "scope", "{result:?}");
        return;
    }
    let Ok(user) = std::env::var(USER) else {
        return;
    };
    if crate::harness::is_role("spend-first") {
        capped(&spend, user_cap(&spend, &user, 100_000), 200)
            .run_with("Say hi.")
            .await
            .expect("the first run answers");
    } else if crate::harness::is_role("spend-capped") {
        let cap: u64 = std::env::var(CAP).expect("cap").parse().expect("a number");
        let result = capped(&spend, user_cap(&spend, &user, cap), 200)
            .run_with("Say hi again.")
            .await;
        assert_eq!(paused_on(&result), "user", "{result:?}");
    }
}

const HOLD_KEY: &str = "E2E_HOLD_KEY";
const HOLD_MARKER: &str = "E2E_HOLD_MARKER";
const HOLD_USD_MICROS: u64 = 1_000;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hold_in_another_process_stops_a_run() {
    let row = row!(
        "spend.cross_process_hold",
        "spend::a_hold_in_another_process_stops_a_run",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let key = nonce("hold");
    let dir = tempfile::tempdir().expect("temp dir");
    let marker = dir.path().join("held");
    let mut holder = child("spend::spend_hold_worker", "spend-holder", &spend)
        .env(HOLD_KEY, &key)
        .env(HOLD_MARKER, &marker)
        .spawn()
        .expect("spawn the holding worker");
    let start = std::time::Instant::now();
    while !marker.exists() && start.elapsed() < std::time::Duration::from_secs(120) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let held = marker.exists();
    let capped = Limits {
        user: Some(PeriodLimit {
            key: key.clone(),
            max_usd_micros: HOLD_USD_MICROS,
        }),
        ..spend.limits.clone()
    };
    let result = if held {
        Some(spend.cap(brief()).limits(capped).run_with("Say hi.").await)
    } else {
        None
    };
    holder.kill().expect("kill the holding worker");
    let _ = holder.wait();
    assert!(held, "the worker never held the room");
    let result = result.expect("ran once the room was held");
    assert!(
        budget_stop(&result),
        "a hold taken by another process must stop the run: {result:?}"
    );
    assert_eq!(
        spend.ledger.period_total(&key).await.expect("read"),
        0,
        "no call was charged"
    );
    assert_eq!(
        spend.ledger.held(&key).await.expect("read"),
        HOLD_USD_MICROS,
        "a killed process keeps its hold until it expires"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of a_hold_in_another_process_stops_a_run"]
async fn spend_hold_worker() {
    if !is_role("spend-holder") {
        return;
    }
    let spend = Spend::open().await;
    let key = std::env::var(HOLD_KEY).expect("hold key");
    let marker = std::env::var(HOLD_MARKER).expect("marker path");
    let held = spend
        .ledger
        .hold(&[(key.as_str(), HOLD_USD_MICROS)], HOLD_USD_MICROS)
        .await
        .expect("hold");
    assert!(
        matches!(held, troupekit::core::store::Hold::Held(_)),
        "{held:?}"
    );
    std::fs::write(&marker, "held").expect("write the marker");
    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
}
