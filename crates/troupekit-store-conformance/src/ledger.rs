//! Usage ledger cases: totals per key and racing recorders. Holds and
//! `settle` join when the 0.4 ledger line merges into 0.5.

use crate::{ensure, ok, slot, Cap, Case, CaseFuture, Opened};
use std::sync::Arc;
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
            name: "eight_recorders_lose_no_spend",
            needs: &[Cap::Ledger],
            body: eight_recorders,
        },
    ]
}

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
