use async_trait::async_trait;
use troupekit_agent::InMemoryLedger;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::UsageLedger;
use troupekit_graph::settle::{lost_text, settle_lost};
use troupekit_tools::OwedEntry;

const COST: u64 = 700;

fn spend() -> Usage {
    Usage {
        cost_usd_micros: COST,
        ..Default::default()
    }
}

fn with_op(op: &str) -> OwedEntry {
    OwedEntry::new("user-1", spend(), None, None)
        .with_op(op)
        .unwrap()
}

/// A ledger that refuses every record.
struct Refusing;

#[async_trait]
impl UsageLedger for Refusing {
    async fn period_total(&self, _key: &str) -> Result<u64, CoreError> {
        Ok(0)
    }

    async fn record(&self, _key: &str, _usage: Usage) -> Result<(), CoreError> {
        Err(CoreError::Store("database is locked".into()))
    }
}

/// Two holders that settle the same entry of a lost run, a kit graph and
/// a host worker or two kit processes, record it once: each settles it
/// by its op.
#[tokio::test]
async fn two_holders_settling_one_op_record_it_once() {
    let ledger = InMemoryLedger::default();
    let run = RunId::new();
    let entry = with_op("run-a@1#0");
    assert!(settle_lost(run, &ledger, vec![entry.clone()])
        .await
        .is_empty());
    assert!(settle_lost(run, &ledger, vec![entry]).await.is_empty());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
}

/// An entry with neither a hold nor an op, a form only an old checkpoint
/// holds, is never recorded plainly, which could count it twice; it is
/// named instead.
#[tokio::test]
async fn an_entry_without_an_op_or_hold_is_named_not_recorded() {
    let ledger = InMemoryLedger::default();
    let run = RunId::new();
    let entry = OwedEntry::new("user-1", spend(), None, None);
    let unsettled = settle_lost(run, &ledger, vec![entry.clone()]).await;
    assert_eq!(unsettled.len(), 1);
    assert_eq!(unsettled[0].entry, entry);
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
}

/// An entry the ledger still refuses is named with its key, cost, op and
/// the ledger's error, and the text of the lost run says the rest of its
/// spend is in the ledger, not in its cap.
#[tokio::test]
async fn an_entry_the_ledger_refuses_is_named_in_the_text() {
    let run = RunId::new();
    let unsettled = settle_lost(run, &Refusing, vec![with_op("run-a@1#0")]).await;
    assert_eq!(unsettled.len(), 1);
    let text = lost_text(run, &unsettled);
    for part in [
        run.to_string().as_str(),
        "user-1",
        "700 micro-USD",
        "run-a@1#0",
        "database is locked",
    ] {
        assert!(text.contains(part), "{part} missing from: {text}");
    }
    let settled = lost_text(run, &[]);
    assert!(settled.contains("in the ledger"), "{settled}");
}
