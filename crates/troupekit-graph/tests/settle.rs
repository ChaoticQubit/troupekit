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
    assert!(
        settle_lost(run, &ledger, vec![entry.clone()])
            .await
            .is_empty()
    );
    assert!(settle_lost(run, &ledger, vec![entry]).await.is_empty());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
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

/// A ledger whose `record_held` counts a hold on a key once when `once`
/// is set, and says so; without it, it records each call, as the default.
#[derive(Default)]
struct Holds {
    inner: InMemoryLedger,
    once: bool,
    ended: std::sync::Mutex<std::collections::BTreeSet<(u64, String)>>,
}

#[async_trait]
impl UsageLedger for Holds {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.inner.record(key, usage).await
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        let first = self.ended.lock().unwrap().insert((hold, key.to_string()));
        match first || !self.once {
            true => self.inner.record(key, usage).await,
            false => Ok(()),
        }
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.inner.record_once(key, usage, op).await
    }

    fn records_held_once(&self) -> bool {
        self.once
    }
}

/// Two holders settling one held entry on a ledger that records a hold
/// once record it once.
#[tokio::test]
async fn two_holders_settling_one_hold_record_it_once() {
    let ledger = Holds {
        once: true,
        ..Default::default()
    };
    let run = RunId::new();
    let entry = OwedEntry::new("user-1", spend(), Some(7), None);
    assert!(
        settle_lost(run, &ledger, vec![entry.clone()])
            .await
            .is_empty()
    );
    assert!(settle_lost(run, &ledger, vec![entry]).await.is_empty());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
}

/// An entry with neither a hold nor an op, a form only an old checkpoint
/// holds, is recorded plainly by the one holder that settles it: a run
/// that lost its lease never drops spend.
#[tokio::test]
async fn a_legacy_entry_is_recorded_plainly() {
    let ledger = InMemoryLedger::default();
    let run = RunId::new();
    let entry = OwedEntry::new("user-1", spend(), None, None);
    assert!(settle_lost(run, &ledger, vec![entry]).await.is_empty());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
}

/// A held entry without an op on a ledger that cannot record a hold once
/// is still recorded by its hold, once on a single holder.
#[tokio::test]
async fn a_held_entry_without_an_op_is_recorded_on_any_ledger() {
    let ledger = Holds::default();
    let run = RunId::new();
    let entry = OwedEntry::new("user-1", spend(), Some(7), None);
    assert!(settle_lost(run, &ledger, vec![entry]).await.is_empty());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), COST);
}

/// One budget trace of a settle names the run and, for each entry, its
/// key, cost, op or hold and how it was recorded, so a reader can match
/// the records to the lost run.
#[tokio::test]
async fn a_settle_traces_each_entry_and_how_it_was_recorded() {
    let ledger = Holds::default();
    let run = RunId::new();
    let sink = std::sync::Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .sink(sink.clone())
        .build()
        .unwrap();
    let entries = vec![
        with_op("run-a@1#0"),
        with_op("run-a@1#1"),
        OwedEntry::new("user-1", spend(), Some(7), None),
        OwedEntry::new("user-1", spend(), None, None),
    ];
    let unsettled = tracer.in_scope(settle_lost(run, &ledger, entries)).await;
    drop(tracer);
    assert!(unsettled.is_empty());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 4 * COST);
    let settled: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|r| r["name"] == "budget.settled")
        .collect();
    assert_eq!(settled.len(), 1, "{settled:?}");
    assert_eq!(settled[0]["fields"]["run"], run.to_string());
    let listed = settled[0]["fields"]["entries"].as_str().unwrap();
    for part in [
        "record_once user-1 700 micro-USD op run-a@1#0",
        "record_once user-1 700 micro-USD op run-a@1#1",
        "record_held user-1 700 micro-USD hold 7",
        "record user-1 700 micro-USD with no op or hold",
    ] {
        assert!(listed.contains(part), "{part} missing from: {listed}");
    }
}
