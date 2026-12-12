use async_trait::async_trait;
use std::collections::BTreeSet;
use std::sync::Arc;
use troupekit_agent::InMemoryLedger;
use troupekit_core::clock::FixedClock;
use troupekit_core::error::CoreError;
use troupekit_core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory, InMemVectors};
use troupekit_host::InMemQueue;
use troupekit_store_conformance::{
    BLOB_CAP, Cap, Cases, DIMS, Opened, START_MS, StoreFactory, Stores, run,
};

/// The in-memory backends of core, host and agent as one backend.
struct Memory;

/// One in-memory store: every handle shares the same objects, as every
/// caller in one process does.
struct MemoryStore {
    clock: Arc<FixedClock>,
    stores: Stores,
}

#[async_trait]
impl Opened for MemoryStore {
    async fn handle(&self) -> Result<Stores, CoreError> {
        Ok(self.stores.clone())
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
    }

    fn now_ms(&self) -> i64 {
        troupekit_core::clock::Clock::now_ms(self.clock.as_ref())
    }
}

#[async_trait]
impl StoreFactory for Memory {
    fn name(&self) -> &str {
        "memory"
    }

    fn caps(&self) -> BTreeSet<Cap> {
        BTreeSet::from([
            Cap::Checkpoints,
            Cap::History,
            Cap::BranchWrites,
            Cap::Forks,
            Cap::Memory,
            Cap::Blobs,
            Cap::BlobCap,
            Cap::Queue,
            Cap::Ledger,
            Cap::Vectors,
        ])
    }

    async fn open(&self) -> Result<Box<dyn Opened>, CoreError> {
        let clock = Arc::new(FixedClock::new(START_MS));
        let stores = Stores {
            checkpoints: Some(Arc::new(InMemCheckpoints::with_history())),
            memory: Some(Arc::new(InMemMemory::default())),
            blobs: Some(Arc::new(InMemBlobs::with_max(BLOB_CAP))),
            queue: Some(Arc::new(InMemQueue::new(clock.clone()))),
            ledger: Some(Arc::new(InMemoryLedger::default())),
            vectors: Some(Arc::new(InMemVectors::new(DIMS))),
            keyword: None,
        };
        Ok(Box::new(MemoryStore { clock, stores }))
    }
}

/// The in-memory backend passes every case it declares the capability for.
/// Input: the suite. Output: passes when nothing fails and only the cases
/// that need a missing capability are skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_backend_passes_the_suite() {
    let report = run(&Memory, Cases::all()).await;
    report.assert_clean(&[
        "ledger_record_against_a_live_hold_counts_once",
        "ledger_record_retried_after_its_hold_was_released_counts_once",
        "ledger_record_retried_after_its_hold_expired_counts_once",
        "ledger_keeps_a_released_hold_30_days_from_its_first_release",
        "ledger_release_within_ends_a_hold_whose_keys_are_all_in_scope",
        "ledger_release_within_leaves_a_hold_with_a_key_outside_scope",
        "ledger_release_within_ignores_an_unknown_expired_or_released_hold",
        "ledger_release_within_checks_only_the_keys_a_hold_still_holds",
        "ledger_release_within_never_ends_a_debt_hold",
        "ledger_hold_ids_are_not_sequential",
        "keyword_search_ranks_by_bm25",
        "processes_record_spend_without_loss",
        "processes_lease_each_job_once",
    ]);
}
