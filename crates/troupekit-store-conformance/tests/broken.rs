use async_trait::async_trait;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::{Checkpoint, CheckpointStore, UsageLedger};
use troupekit_store_conformance::{run, Cap, Cases, Opened, StoreFactory, Stores, START_MS};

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
