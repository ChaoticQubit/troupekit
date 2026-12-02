//! Usage ledger cases: totals per key, racing recorders and record-once
//! ops. Holds and `settle` join when the 0.4 ledger line merges into 0.5.

use crate::{ensure, ok, slot, Cap, Case, CaseFuture, Opened};
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::store::UsageLedger;

/// Recorders racing on one key in `eight_recorders_lose_no_spend`.
const RECORDERS: u64 = 8;

/// Records each racing recorder adds.
const RECORDS_EACH: u64 = 25;

/// The ledger cases. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "ledger_sums_spend_per_key",
            needs: &[Cap::Ledger],
            body: sums_per_key,
        },
        Case {
            name: "ledger_refuses_a_total_above_i64_max",
            needs: &[Cap::Ledger],
            body: refuses_overflow,
        },
        Case {
            name: "eight_recorders_lose_no_spend",
            needs: &[Cap::Ledger],
            body: eight_recorders,
        },
        Case {
            name: "ledger_records_an_op_once_per_key",
            needs: &[Cap::Ledger],
            body: records_once,
        },
        Case {
            name: "ledger_keeps_an_op_for_thirty_days",
            needs: &[Cap::Ledger],
            body: keeps_ops,
        },
    ]
}

/// The shortest time a ledger keeps a record-once op: 30 days.
const OP_HORIZON_MS: i64 = 30 * 24 * 3_600_000;

fn spend(micros: u64) -> Usage {
    Usage {
        input_tokens: 10,
        output_tokens: 2,
        cost_usd_micros: micros,
    }
}

async fn ledger(opened: &dyn Opened) -> Result<Arc<dyn UsageLedger>, String> {
    let stores = ok(opened.handle().await, "handle")?;
    slot(&stores.ledger, "Ledger")
}

fn sums_per_key(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 0,
            "an unknown key has spend"
        );
        ok(l.record("user:ada", spend(300)).await, "record")?;
        ok(l.record("user:ada", spend(45)).await, "record")?;
        ok(l.record("scope:team", spend(7)).await, "record")?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 345,
            "user:ada does not total 345"
        );
        ensure!(
            ok(l.period_total("scope:team").await, "period_total")? == 7,
            "scope:team does not total 7"
        );
        let other = ledger(opened).await?;
        ensure!(
            ok(other.period_total("user:ada").await, "period_total")? == 345,
            "another handle reads another total"
        );
        Ok(())
    })
}

fn refuses_overflow(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        let most = u64::try_from(i64::MAX).map_err(|e| e.to_string())?;
        ok(
            l.record("user:big", spend(most)).await,
            "record up to i64::MAX",
        )?;
        ensure!(
            matches!(
                l.record("user:big", spend(1)).await,
                Err(CoreError::Store(_))
            ),
            "a spend past i64::MAX was accepted"
        );
        let total = ok(l.period_total("user:big").await, "period_total")?;
        ensure!(
            total == most,
            "a refused spend changed the total to {total}"
        );
        let huge = Usage {
            input_tokens: u64::MAX,
            output_tokens: 0,
            cost_usd_micros: 5,
        };
        ensure!(
            matches!(l.record("user:other", huge).await, Err(CoreError::Store(_))),
            "a token count past i64::MAX was accepted"
        );
        let other = ok(l.period_total("user:other").await, "period_total")?;
        ensure!(other == 0, "a refused record kept spend {other}");
        Ok(())
    })
}

fn eight_recorders(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let mut tasks = Vec::new();
        for i in 0..RECORDERS {
            let l = ledger(opened).await?;
            tasks.push(tokio::spawn(async move {
                for _ in 0..RECORDS_EACH {
                    l.record("user:race", spend(i + 1)).await?;
                }
                Ok::<_, troupekit_core::error::CoreError>(())
            }));
        }
        for task in tasks {
            ok(
                task.await.map_err(|e| format!("recorder task: {e}"))?,
                "record",
            )?;
        }
        let expected: u64 = (1..=RECORDERS).sum::<u64>() * RECORDS_EACH;
        let total = ok(
            ledger(opened).await?.period_total("user:race").await,
            "period_total",
        )?;
        ensure!(
            total == expected,
            "racing recorders total {total}, not {expected}"
        );
        Ok(())
    })
}

fn records_once(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("scope:team", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("user:ada", spend(50), "run:1:0@8").await,
            "record_once",
        )?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 750,
            "a repeated op added again on user:ada"
        );
        ensure!(
            ok(l.period_total("scope:team").await, "period_total")? == 700,
            "one op on another key was not recorded"
        );
        let other = ledger(opened).await?;
        ok(
            other.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 750,
            "another handle recorded a kept op again"
        );
        Ok(())
    })
}

fn keeps_ops(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let l = ledger(opened).await?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        opened.advance(OP_HORIZON_MS - 1);
        ok(
            l.record_once("user:bea", spend(1), "run:2:0@7").await,
            "record_once",
        )?;
        ok(
            l.record_once("user:ada", spend(700), "run:1:0@7").await,
            "record_once",
        )?;
        ensure!(
            ok(l.period_total("user:ada").await, "period_total")? == 700,
            "an op younger than 30 days was dropped and recorded again"
        );
        Ok(())
    })
}
