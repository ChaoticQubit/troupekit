use crate::harness::{ANTHROPIC, Mode, Spend, child, is_role, nonce};
use crate::row;
use troupekit::agent::{Limits, PeriodLimit};
use troupekit::core::event::{PauseReason, Usage};
use troupekit::prelude::*;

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
