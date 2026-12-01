use crate::harness::{nonce, Mode, Spend, ANTHROPIC};
use crate::row;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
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
        .filter(|r| matches!(r, Err(KitError::Paused { reason: PauseReason::Budget { limit }, .. }) if limit == "user"))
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
