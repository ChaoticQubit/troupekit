use crate::harness::{nonce, Mode, Spend, ANTHROPIC};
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
