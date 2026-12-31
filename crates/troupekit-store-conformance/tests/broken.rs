use async_trait::async_trait;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::{Checkpoint, CheckpointStore, UsageLedger};
use troupekit_store_conformance::{Cap, Cases, Opened, START_MS, StoreFactory, Stores, run};

/// A checkpoint store that accepts every save, breaking the next-step rule.
#[derive(Default)]
struct AcceptsAll(Mutex<Option<Checkpoint>>);

#[async_trait]
impl CheckpointStore for AcceptsAll {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        *self.0.lock().unwrap() = Some(cp);
        Ok(())
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .clone()
            .filter(|cp| cp.run_id == run_id))
    }
}

/// A ledger that keeps only the first record of each key, losing spend.
#[derive(Default)]
struct DropsSpend(Mutex<std::collections::HashMap<String, u64>>);

#[async_trait]
impl UsageLedger for DropsSpend {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        Ok(self.0.lock().unwrap().get(key).copied().unwrap_or(0))
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.0
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_insert(usage.cost_usd_micros);
        Ok(())
    }
}

struct Broken;

struct BrokenStore(Stores);

#[async_trait]
impl Opened for BrokenStore {
    async fn handle(&self) -> Result<Stores, CoreError> {
        Ok(self.0.clone())
    }

    fn advance(&self, _ms: i64) {}

    fn now_ms(&self) -> i64 {
        START_MS
    }
}

#[async_trait]
impl StoreFactory for Broken {
    fn name(&self) -> &str {
        "broken"
    }

    fn caps(&self) -> BTreeSet<Cap> {
        BTreeSet::from([Cap::Checkpoints, Cap::Ledger])
    }

    async fn open(&self) -> Result<Box<dyn Opened>, CoreError> {
        let stores = Stores {
            checkpoints: Some(Arc::new(AcceptsAll::default())),
            ledger: Some(Arc::new(DropsSpend::default())),
            ..Stores::default()
        };
        Ok(Box::new(BrokenStore(stores)))
    }
}

/// A store that breaks the next-step rule or loses spend fails those
/// cases, and the cases needing capabilities it lacks are skipped by name,
/// not passed. Input: the suite against `AcceptsAll` and `DropsSpend`.
/// Output: passes when the next-step and ledger cases fail and the
/// history cases are reported skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_that_breaks_the_next_step_rule_fails_the_suite() {
    let report = run(&Broken, Cases::all()).await;
    let failed: Vec<&str> = report.failed.iter().map(|(name, _)| *name).collect();
    assert!(
        failed.contains(&"checkpoints_take_the_next_step_only"),
        "{report:?}"
    );
    assert!(
        failed.contains(&"eight_writers_one_wins_per_step"),
        "{report:?}"
    );
    assert!(failed.contains(&"ledger_sums_spend_per_key"), "{report:?}");
    assert!(
        failed.contains(&"eight_recorders_lose_no_spend"),
        "{report:?}"
    );
    assert!(
        report
            .skipped
            .contains(&"history_and_at_read_every_kept_step"),
        "{report:?}"
    );
    let only = run(
        &Broken,
        Cases::only(&["checkpoints_take_the_next_step_only"]),
    )
    .await;
    assert_eq!(only.failed.len(), 1);
    assert!(only.passed.is_empty() && only.skipped.is_empty());
}

/// A ledger that says `records_held_once` and keeps holds but leaves
/// `record_held` at its default, which records every call.
#[derive(Default)]
struct ClaimsOnce {
    totals: Mutex<std::collections::HashMap<String, u64>>,
    next: std::sync::atomic::AtomicU64,
}

#[async_trait]
impl UsageLedger for ClaimsOnce {
    fn records_held_once(&self) -> bool {
        true
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        Ok(self.totals.lock().unwrap().get(key).copied().unwrap_or(0))
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        *self
            .totals
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_default() += usage.cost_usd_micros;
        Ok(())
    }

    async fn hold(
        &self,
        _caps: &[(&str, u64)],
        _amount: u64,
    ) -> Result<troupekit_core::store::Hold, CoreError> {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(troupekit_core::store::Hold::Held(id))
    }
}

struct Claims;

#[async_trait]
impl StoreFactory for Claims {
    fn name(&self) -> &str {
        "claims-once"
    }

    fn caps(&self) -> BTreeSet<Cap> {
        BTreeSet::from([Cap::Ledger])
    }

    async fn open(&self) -> Result<Box<dyn Opened>, CoreError> {
        let stores = Stores {
            ledger: Some(Arc::new(ClaimsOnce::default())),
            ..Stores::default()
        };
        Ok(Box::new(BrokenStore(stores)))
    }
}

/// A ledger that claims `records_held_once` without overriding
/// `record_held` counts a key twice under one hold and fails the row.
#[tokio::test]
async fn a_ledger_claiming_records_held_once_without_record_held_fails() {
    let name = "ledger_that_records_held_once_counts_a_key_once_per_hold";
    let report = run(&Claims, Cases::only(&[name])).await;
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(report.failed[0].0, name);
    assert!(
        report.failed[0]
            .1
            .contains("counted twice under one live hold"),
        "{report:?}"
    );
}
