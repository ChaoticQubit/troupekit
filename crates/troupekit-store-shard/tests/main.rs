use async_trait::async_trait;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_agent::{PersonaLoader, SimpleIo};
use troupekit_core::clock::{Clock, FixedClock};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory};
use troupekit_core::message::{Message, Role};
use troupekit_core::store::{
    BlobStore, BranchWrite, Checkpoint, CheckpointStore, ForkLink, JobQueue, Lease, MemoryLog,
};
use troupekit_graph::SimpleGraphIo;
use troupekit_host::{InMemQueue, Runner, TickOptions, WorkOptions};
use troupekit_store_conformance::{Cap, Cases, Opened, START_MS, StoreFactory, Stores, run};
use troupekit_store_shard::{Directory, Router, Shard, ShardOpener, Sharded};
use troupekit_tools::ToolRegistry;

/// The one suite case that assumes a single queue: it expects due jobs
/// earliest first across runs, while shards are visited in rotation.
const CROSS_RUN_ORDER: &str = "claims_due_jobs_earliest_first";

/// Builds `n` in-memory shards named `s0`, `s1`, ... on one clock.
fn shards(n: usize, clock: &Arc<FixedClock>) -> Vec<Shard> {
    (0..n)
        .map(|i| {
            Shard::from_parts(
                format!("s{i}"),
                Arc::new(InMemCheckpoints::with_history()),
                Arc::new(InMemMemory::default()),
                Arc::new(InMemBlobs::default()),
                Arc::new(InMemQueue::new(clock.clone())),
            )
        })
        .collect()
}

struct Factory {
    name: &'static str,
    count: usize,
    router: fn() -> Router,
}

struct Open {
    clock: Arc<FixedClock>,
    shards: Vec<Shard>,
    router: Router,
}

#[async_trait]
impl Opened for Open {
    async fn handle(&self) -> Result<Stores, CoreError> {
        let store = Arc::new(Sharded::open(self.shards.clone(), self.router.clone()).await?);
        Ok(Stores {
            checkpoints: Some(store.clone()),
            memory: Some(store.clone()),
            blobs: Some(store.clone()),
            queue: Some(store),
            ..Stores::default()
        })
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
    }

    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }
}

#[async_trait]
impl StoreFactory for Factory {
    fn name(&self) -> &str {
        self.name
    }

    fn caps(&self) -> BTreeSet<Cap> {
        BTreeSet::from([
            Cap::Checkpoints,
            Cap::History,
            Cap::BranchWrites,
            Cap::Forks,
            Cap::Memory,
            Cap::Blobs,
            Cap::Queue,
        ])
    }

    async fn open(&self) -> Result<Box<dyn Opened>, CoreError> {
        let clock = Arc::new(FixedClock::new(START_MS));
        Ok(Box::new(Open {
            shards: shards(self.count, &clock),
            clock,
            router: (self.router)(),
        }))
    }
}

/// The cases a sharded store skips: it declares no ledger, vector,
/// keyword, blob-cap or multi-process capability.
const SKIPPED: [&str; 24] = [
    "blob_above_the_cap_is_too_large",
    "ledger_sums_spend_per_key",
    "ledger_refuses_a_total_above_i64_max",
    "eight_recorders_lose_no_spend",
    "ledger_record_against_a_live_hold_counts_once",
    "ledger_record_retried_after_its_hold_was_released_counts_once",
    "ledger_record_retried_after_its_hold_expired_counts_once",
    "ledger_keeps_a_released_hold_30_days_from_its_first_release",
    "ledger_release_within_ends_a_hold_whose_keys_are_all_in_scope",
    "ledger_release_within_leaves_a_hold_with_a_key_outside_scope",
    "ledger_release_within_ignores_an_unknown_expired_or_released_hold",
    "ledger_release_within_checks_only_the_keys_a_hold_still_holds",
    "ledger_that_records_held_once_counts_a_key_once_per_hold",
    "ledger_release_within_never_ends_a_debt_hold",
    "ledger_hold_ids_are_not_sequential",
    "ledger_records_an_op_once_per_key",
    "ledger_refuses_a_record_once_op_outside_1_to_512_characters",
    "ledger_keeps_an_op_for_thirty_days",
    "vectors_refuse_other_dims",
    "vector_search_matches_a_brute_force_scan",
    "vector_filter_and_k_bound_the_hits",
    "keyword_search_ranks_by_bm25",
    "processes_record_spend_without_loss",
    "processes_lease_each_job_once",
];

/// Asserts that only `CROSS_RUN_ORDER` may fail and that exactly the
/// `SKIPPED` cases were skipped, so every other case of the suite ran.
fn assert_sharded(report: &troupekit_store_conformance::Report) {
    let unexpected: Vec<_> = report
        .failed
        .iter()
        .filter(|(name, _)| *name != CROSS_RUN_ORDER)
        .collect();
    assert!(unexpected.is_empty(), "failed cases: {unexpected:?}");
    let mut skipped = report.skipped.clone();
    skipped.sort_unstable();
    let mut expected = SKIPPED.to_vec();
    expected.sort_unstable();
    assert_eq!(skipped, expected, "skipped cases changed: {report:?}");
    assert!(!report.passed.is_empty(), "no case ran: {report:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hash_sharded_store_passes_the_suite() {
    let factory = Factory {
        name: "sharded-hash",
        count: 3,
        router: || Router::Hash,
    };
    assert_sharded(&run(&factory, Cases::all()).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn directory_sharded_store_passes_the_suite() {
    let factory = Factory {
        name: "sharded-directory",
        count: 2,
        router: || Router::Directory(Directory::new("s1").tenant("acme", "s0")),
    };
    assert_sharded(&run(&factory, Cases::all()).await);
}

fn cp(run_id: RunId, step: u64) -> Checkpoint {
    Checkpoint {
        run_id,
        step,
        state: serde_json::json!(step),
    }
}

#[tokio::test]
async fn shard_count_and_router_are_fixed_once_written() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let three = shards(3, &clock);
    Sharded::open(three.clone(), Router::Hash).await.unwrap();
    Sharded::open(three.clone(), Router::Hash).await.unwrap();
    let err = Sharded::open(three[..2].to_vec(), Router::Hash)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("count=3"), "{err}");
    let mut swapped = three.clone();
    swapped.swap(0, 1);
    assert!(Sharded::open(swapped, Router::Hash).await.is_err());
    let dir = Router::Directory(Directory::new("s0"));
    assert!(Sharded::open(three, dir).await.is_err());
    assert!(Sharded::open(Vec::new(), Router::Hash).await.is_err());
    let bad = Router::Directory(Directory::new("s0").tenant("Acme", "s0"));
    assert!(Sharded::open(shards(1, &clock), bad).await.is_err());
    let missing = Router::Directory(Directory::new("nope"));
    assert!(Sharded::open(shards(1, &clock), missing).await.is_err());
}

#[tokio::test]
async fn hash_spreads_runs_and_rotation_fills_the_limit() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let checkpoints: Vec<Arc<InMemCheckpoints>> = (0..4)
        .map(|_| Arc::new(InMemCheckpoints::with_history()))
        .collect();
    let parts = checkpoints
        .iter()
        .enumerate()
        .map(|(i, c)| {
            Shard::from_parts(
                format!("s{i}"),
                c.clone(),
                Arc::new(InMemMemory::default()),
                Arc::new(InMemBlobs::default()),
                Arc::new(InMemQueue::new(clock.clone())),
            )
        })
        .collect();
    let store = Sharded::open(parts, Router::Hash).await.unwrap();
    let mut used = BTreeSet::new();
    for _ in 0..100 {
        let run = RunId::new();
        store.save(cp(run, 0)).await.unwrap();
        store.enqueue(run, START_MS).await.unwrap();
        let mut homes = 0;
        for (i, c) in checkpoints.iter().enumerate() {
            if c.latest(run).await.unwrap().is_some() {
                used.insert(i);
                homes += 1;
            }
        }
        assert_eq!(homes, 1, "a run lives on exactly one shard");
    }
    assert_eq!(used.len(), 4, "100 runs reached only shards {used:?}");
    let mut tokens = BTreeSet::new();
    let mut claimed = 0;
    for _ in 0..4 {
        let leases = store.claim_due(7, 60_000).await.unwrap();
        assert_eq!(leases.len(), 7, "the rotation leaves the limit unfilled");
        for lease in &leases {
            assert!(tokens.insert(lease.token), "two leases share a token");
        }
        claimed += leases.len();
    }
    let rest = store.claim_due(100, 60_000).await.unwrap();
    assert_eq!(claimed + rest.len(), 100);
    let lease = &rest[0];
    let forged = Lease {
        token: lease.token + 1,
        ..lease.clone()
    };
    assert!(matches!(
        store.complete(&forged).await,
        Err(CoreError::Conflict { .. })
    ));
    store.complete(lease).await.unwrap();
}

#[tokio::test]
async fn directory_routes_tenants_and_refuses_what_would_leak() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let acme = Arc::new(InMemCheckpoints::with_history());
    let main = Arc::new(InMemCheckpoints::with_history());
    let acme_memory = Arc::new(InMemMemory::default());
    let parts = vec![
        Shard::from_parts(
            "main",
            main.clone(),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        ),
        Shard::from_parts(
            "acme-db",
            acme.clone(),
            acme_memory.clone(),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        ),
    ];
    let router = Router::Directory(Directory::new("main").tenant("acme", "acme-db"));
    let store = Sharded::open(parts.clone(), router.clone()).await.unwrap();
    let other_host = Sharded::open(parts, router).await.unwrap();

    let run = RunId::new();
    store.assign(run, "acme").await.unwrap();
    store.assign(run, "acme").await.unwrap();
    store.save(cp(run, 0)).await.unwrap();
    assert!(acme.latest(run).await.unwrap().is_some());
    assert!(main.latest(run).await.unwrap().is_none());
    assert!(
        other_host.latest(run).await.unwrap().is_some(),
        "a second host finds the tenant"
    );
    assert!(store.assign(run, "globex").await.is_err(), "unknown tenant");

    let plain = RunId::new();
    store.save(cp(plain, 0)).await.unwrap();
    assert!(main.latest(plain).await.unwrap().is_some());
    let late = store.assign(plain, "acme").await.unwrap_err();
    assert!(late.to_string().contains("before the first save"), "{late}");

    let child = RunId::new();
    store.save(cp(child, 0)).await.unwrap();
    let err = store
        .link_fork(ForkLink::new(child, run, 0))
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("link the fork before its first save"),
        "{err}"
    );
    let assigned = RunId::new();
    store.assign(assigned, "acme").await.unwrap();
    store.save(cp(assigned, 0)).await.unwrap();
    assert!(
        store
            .link_fork(ForkLink::new(assigned, run, 0))
            .await
            .unwrap()
    );

    let note = vec![Message::text(Role::User, "hi")];
    store
        .append("tenant:acme:notes", 0, note.clone())
        .await
        .unwrap();
    assert_eq!(acme_memory.read("tenant:acme:notes").await.unwrap(), note);
    assert!(
        store
            .append("tenant:globex:notes", 0, note.clone())
            .await
            .is_err()
    );
    assert!(store.append("tenant:acme", 0, note.clone()).await.is_err());
    assert!(store.append("troupekit:shard", 1, note).await.is_err());
    store.put("tenant:acme:blob", vec![1]).await.unwrap();
    assert_eq!(store.get("tenant:acme:blob").await.unwrap(), vec![1]);
    assert!(store.put("tenant:globex:blob", vec![1]).await.is_err());

    let hash = Sharded::open(shards(1, &clock), Router::Hash)
        .await
        .unwrap();
    assert!(hash.assign(RunId::new(), "acme").await.is_err());
}

/// Checkpoints whose first `latest` after `armed` is set reads, then
/// parks until `release` is notified, telling `entered` once parked, and
/// returns the read from before the park, so a test can land a write
/// inside `assign`'s data check. Every call forwards.
struct ParkedLatest {
    inner: Arc<InMemCheckpoints>,
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl CheckpointStore for ParkedLatest {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.inner.save(cp).await
    }
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let read = self.inner.latest(run_id).await;
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        read
    }
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.inner.history(run_id).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.inner.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.inner.branch_writes(run_id, step).await
    }
    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        self.inner.link_fork(link).await
    }
    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        self.inner.forks(parent).await
    }
}

/// A run's first save that lands while `assign` is inside its data check
/// claims the default shard first, so `assign` refuses and the run's data
/// stays on one shard that every later read routes to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_save_inside_assign_s_check_keeps_the_run_on_one_shard() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let main = Arc::new(InMemCheckpoints::with_history());
    let acme = Arc::new(InMemCheckpoints::with_history());
    let parked = Arc::new(ParkedLatest {
        inner: main.clone(),
        armed: std::sync::atomic::AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let parts = vec![
        Shard::from_parts(
            "main",
            parked.clone(),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        ),
        Shard::from_parts(
            "acme-db",
            acme.clone(),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        ),
    ];
    let router = Router::Directory(Directory::new("main").tenant("acme", "acme-db"));
    let store = Sharded::open(parts.clone(), router.clone()).await.unwrap();
    let other_host = Sharded::open(parts, router).await.unwrap();
    let run = RunId::new();
    parked
        .armed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let assigning = tokio::spawn(async move { store.assign(run, "acme").await });
    parked.entered.notified().await;
    other_host.save(cp(run, 0)).await.unwrap();
    parked.release.notify_one();
    let err = assigning.await.unwrap().unwrap_err();
    assert!(err.to_string().contains("before the first save"), "{err}");
    assert!(main.latest(run).await.unwrap().is_some());
    assert!(
        acme.latest(run).await.unwrap().is_none(),
        "no data on the tenant shard"
    );
    assert_eq!(other_host.latest(run).await.unwrap().unwrap().step, 0);
    other_host.save(cp(run, 1)).await.unwrap();
    assert_eq!(
        main.latest(run).await.unwrap().unwrap().step,
        1,
        "later writes stay on one shard"
    );
}

/// A fork child with no owner yet takes its parent's tenant at
/// `link_fork`, never a fresh default claim, so its first save lands on
/// the tenant's shard and the tenant reads it.
#[tokio::test]
async fn a_tenant_run_s_fork_routes_to_the_tenant_shard() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let main = Arc::new(InMemCheckpoints::with_history());
    let acme = Arc::new(InMemCheckpoints::with_history());
    let parts = vec![
        Shard::from_parts(
            "main",
            main.clone(),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        ),
        Shard::from_parts(
            "acme-db",
            acme.clone(),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        ),
    ];
    let router = Router::Directory(Directory::new("main").tenant("acme", "acme-db"));
    let store = Sharded::open(parts, router).await.unwrap();
    let parent = RunId::new();
    store.assign(parent, "acme").await.unwrap();
    store.save(cp(parent, 0)).await.unwrap();
    let child = RunId::new();
    assert!(
        store
            .link_fork(ForkLink::new(child, parent, 0))
            .await
            .unwrap()
    );
    store.save(cp(child, 0)).await.unwrap();
    assert!(acme.latest(child).await.unwrap().is_some());
    assert!(main.latest(child).await.unwrap().is_none());
    let tenant = store.tenant("acme").unwrap();
    assert!(
        tenant.latest(child).await.unwrap().is_some(),
        "the child is the tenant's"
    );
    assert_eq!(
        store.forks(parent).await.unwrap(),
        vec![ForkLink::new(child, parent, 0)]
    );
}

/// A tenant whose directory entry is the default shard cannot adopt a
/// run saved there with no tenant, so it never reads that run's history.
#[tokio::test]
async fn a_default_shard_tenant_cannot_claim_an_untenanted_run() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let main = Arc::new(InMemCheckpoints::with_history());
    let parts = vec![Shard::from_parts(
        "main",
        main.clone(),
        Arc::new(InMemMemory::default()),
        Arc::new(InMemBlobs::default()),
        Arc::new(InMemQueue::new(clock.clone())),
    )];
    let router = Router::Directory(Directory::new("main").tenant("hooli", "main"));
    let store = Sharded::open(parts, router).await.unwrap();
    let plain = RunId::new();
    store.save(cp(plain, 0)).await.unwrap();
    let hooli = store.tenant("hooli").unwrap();
    let err = hooli.save(cp(plain, 1)).await.unwrap_err();
    assert!(err.to_string().contains("before the first save"), "{err}");
    assert!(
        hooli.latest(plain).await.unwrap().is_none(),
        "the run stays outside the tenant"
    );
    assert_eq!(main.latest(plain).await.unwrap().unwrap().step, 0);
    let own = RunId::new();
    hooli.save(cp(own, 0)).await.unwrap();
    assert!(hooli.latest(own).await.unwrap().is_some());
}

/// A default-shard tenant cannot adopt an untenanted run that has only
/// branch writes or fork links so far, so it never reads them.
#[tokio::test]
async fn a_default_shard_tenant_cannot_claim_a_run_with_only_branch_writes_or_forks() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let parts = vec![Shard::from_parts(
        "main",
        Arc::new(InMemCheckpoints::with_history()),
        Arc::new(InMemMemory::default()),
        Arc::new(InMemBlobs::default()),
        Arc::new(InMemQueue::new(clock.clone())),
    )];
    let router = Router::Directory(Directory::new("main").tenant("hooli", "main"));
    let store = Sharded::open(parts, router).await.unwrap();
    let hooli = store.tenant("hooli").unwrap();

    let branched = RunId::new();
    let write = BranchWrite::new(0, "left", serde_json::json!({"secret": 1}));
    assert!(store.save_branch(branched, 1, write).await.unwrap());
    let err = hooli.save(cp(branched, 0)).await.unwrap_err();
    assert!(err.to_string().contains("before the first save"), "{err}");
    assert!(hooli.branch_writes(branched, 1).await.unwrap().is_empty());
    assert_eq!(store.branch_writes(branched, 1).await.unwrap().len(), 1);

    let parent = RunId::new();
    let child = RunId::new();
    store.save(cp(child, 0)).await.unwrap();
    assert!(
        store
            .link_fork(ForkLink::new(child, parent, 0))
            .await
            .unwrap()
    );
    let err = hooli.save(cp(parent, 0)).await.unwrap_err();
    assert!(err.to_string().contains("before the first save"), "{err}");
    assert!(hooli.forks(parent).await.unwrap().is_empty());
    assert_eq!(store.forks(parent).await.unwrap().len(), 1);
}

/// Another tenant's run reads as an unknown, empty run, and a write to it
/// fails with an error that does not name its tenant.
#[tokio::test]
async fn a_tenant_view_neither_confirms_nor_names_another_tenant_s_run() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let router = Router::Directory(
        Directory::new("s0")
            .tenant("acme", "s0")
            .tenant("globex", "s1"),
    );
    let store = Sharded::open(shards(2, &clock), router).await.unwrap();
    let acme = store.tenant("acme").unwrap();
    let globex = store.tenant("globex").unwrap();
    let run = RunId::new();
    acme.save(cp(run, 0)).await.unwrap();
    acme.enqueue(run, START_MS).await.unwrap();
    let own = RunId::new();
    globex.save(cp(own, 0)).await.unwrap();

    assert!(globex.latest(run).await.unwrap().is_none());
    assert!(globex.history(run).await.unwrap().is_empty());
    assert!(globex.at(run, 0).await.unwrap().is_none());
    assert_eq!(globex.prune(run, 1).await.unwrap(), 0);
    assert!(globex.branch_writes(run, 1).await.unwrap().is_empty());
    assert_eq!(globex.drop_branch_writes(run, 1).await.unwrap(), 0);
    assert!(globex.forks(run).await.unwrap().is_empty());

    let write = BranchWrite::new(0, "left", serde_json::json!(1));
    let errors = [
        globex.save(cp(run, 1)).await.unwrap_err(),
        globex.save_branch(run, 1, write).await.unwrap_err(),
        globex
            .link_fork(ForkLink::new(RunId::new(), run, 0))
            .await
            .unwrap_err(),
        globex
            .link_fork(ForkLink::new(run, own, 0))
            .await
            .unwrap_err(),
        globex.enqueue(run, START_MS).await.unwrap_err(),
        JobQueue::claim(&globex, run, 60_000).await.unwrap_err(),
    ];
    for err in errors {
        let text = err.to_string();
        assert!(!text.contains("acme"), "{text}");
        assert!(text.contains("globex"), "{text}");
    }
    assert!(acme.latest(run).await.unwrap().is_some());
}

/// One `SqliteShards` folder: every handle is a new `Sharded` over new
/// connections to the same files, as a second host is.
struct ShardFiles {
    dir: tempfile::TempDir,
    clock: Arc<FixedClock>,
}

impl ShardFiles {
    fn shards(&self) -> troupekit_store_shard::SqliteShards {
        let clock = self.clock.clone();
        troupekit_store_shard::SqliteShards::new(self.dir.path())
            .max_open(2)
            .configure(move |b| b.clock(clock.clone()))
    }
}

#[async_trait]
impl Opened for ShardFiles {
    async fn handle(&self) -> Result<Stores, CoreError> {
        let store = Arc::new(self.shards().hash(3).await?);
        Ok(Stores {
            checkpoints: Some(store.clone()),
            memory: Some(store.clone()),
            blobs: Some(store.clone()),
            queue: Some(store),
            ..Stores::default()
        })
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
    }

    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }
}

struct SqliteFactory;

#[async_trait]
impl StoreFactory for SqliteFactory {
    fn name(&self) -> &str {
        "sharded-sqlite"
    }

    fn caps(&self) -> BTreeSet<Cap> {
        BTreeSet::from([
            Cap::Checkpoints,
            Cap::History,
            Cap::BranchWrites,
            Cap::Forks,
            Cap::Memory,
            Cap::Blobs,
            Cap::Queue,
        ])
    }

    async fn open(&self) -> Result<Box<dyn Opened>, CoreError> {
        Ok(Box::new(ShardFiles {
            dir: tempfile::tempdir().map_err(|e| CoreError::Store(e.to_string()))?,
            clock: Arc::new(FixedClock::new(START_MS)),
        }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_shards_pass_the_suite() {
    assert_sharded(&run(&SqliteFactory, Cases::all()).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_shards_close_old_files_and_keep_their_data() {
    let dir = tempfile::tempdir().unwrap();
    let shards = || troupekit_store_shard::SqliteShards::new(dir.path()).max_open(2);
    let store = shards().hash(4).await.unwrap();
    assert_eq!(store.open_count(), 1, "only shard 0 opens at once");
    let runs: Vec<RunId> = (0..60).map(|_| RunId::new()).collect();
    for run in &runs {
        store.save(cp(*run, 0)).await.unwrap();
        assert!(store.open_count() <= 2);
    }
    for run in &runs {
        assert!(store.latest(*run).await.unwrap().is_some(), "lost {run}");
    }
    for i in 0..4 {
        assert!(dir.path().join(format!("s{i}.db")).exists(), "s{i}.db");
    }
    let other = shards().hash(4).await.unwrap();
    assert!(other.latest(runs[0]).await.unwrap().is_some());
    let err = shards().hash(3).await.unwrap_err();
    assert!(err.to_string().contains("count=4"), "{err}");
    assert!(shards().max_open(0).hash(4).await.is_err());
    assert!(shards().hash(0).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_shards_keep_each_tenant_in_its_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let directory = Directory::new("main")
        .tenant("acme", "acme")
        .tenant("globex", "globex");
    let store = troupekit_store_shard::SqliteShards::new(dir.path())
        .directory(directory)
        .await
        .unwrap();
    let run = RunId::new();
    store.assign(run, "acme").await.unwrap();
    store.save(cp(run, 0)).await.unwrap();
    store.put("tenant:globex:report", vec![7]).await.unwrap();
    let acme = troupekit_store_sqlite::SqliteStore::open(dir.path().join("acme.db"))
        .await
        .unwrap();
    assert!(acme.latest(run).await.unwrap().is_some());
    let globex = troupekit_store_sqlite::SqliteStore::open(dir.path().join("globex.db"))
        .await
        .unwrap();
    assert_eq!(globex.get("tenant:globex:report").await.unwrap(), vec![7]);
    let main = troupekit_store_sqlite::SqliteStore::open(dir.path().join("main.db"))
        .await
        .unwrap();
    assert!(main.latest(run).await.unwrap().is_none());
    let bad = Directory::new("main").tenant("x", "../escape");
    assert!(
        troupekit_store_shard::SqliteShards::new(dir.path())
            .directory(bad)
            .await
            .is_err()
    );
}

/// A checkpoint store that refuses every save: the default shard of the
/// tenant tests, so any run write that misses its tenant fails loudly.
struct RefuseSaves;

#[async_trait]
impl CheckpointStore for RefuseSaves {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        Err(CoreError::Store(format!(
            "run {} reached the default shard",
            cp.run_id
        )))
    }

    async fn latest(&self, _run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        Ok(None)
    }
}

/// A strict directory over a refusing default shard and two tenant
/// shards, with handles on each tenant shard's checkpoints and memory.
async fn tenants() -> (
    Sharded,
    Arc<InMemCheckpoints>,
    Arc<InMemCheckpoints>,
    Arc<InMemMemory>,
) {
    let clock = Arc::new(FixedClock::new(START_MS));
    let (acme, globex) = (
        Arc::new(InMemCheckpoints::with_history()),
        Arc::new(InMemCheckpoints::with_history()),
    );
    let acme_memory = Arc::new(InMemMemory::default());
    let shard = |name: &str, cps: Arc<dyn CheckpointStore>, memory: Arc<dyn MemoryLog>| {
        Shard::from_parts(
            name,
            cps,
            memory,
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        )
    };
    let parts = vec![
        shard(
            "main",
            Arc::new(RefuseSaves),
            Arc::new(InMemMemory::default()),
        ),
        shard("acme-db", acme.clone(), acme_memory.clone()),
        shard(
            "globex-db",
            globex.clone(),
            Arc::new(InMemMemory::default()),
        ),
    ];
    let dir = Directory::new("main")
        .tenant("acme", "acme-db")
        .tenant("globex", "globex-db")
        .strict();
    let store = Sharded::open(parts, Router::Directory(dir)).await.unwrap();
    (store, acme, globex, acme_memory)
}

#[tokio::test]
async fn a_tenant_view_places_every_run_it_writes_on_the_tenant_shard() {
    let (store, acme, globex, acme_memory) = tenants().await;
    let view = store.tenant("acme").unwrap();
    let run = RunId::new();
    view.save(cp(run, 0)).await.unwrap();
    view.save(cp(run, 1)).await.unwrap();
    let member = RunId::derived(run, "call-1");
    assert!(view.latest(member).await.unwrap().is_none());
    assert!(view.save(cp(member, 0)).await.is_err());
    view.adopt_child(run, Some("call-1"), member).await.unwrap();
    view.save(cp(member, 0)).await.unwrap();
    assert!(
        acme.latest(member).await.unwrap().is_some(),
        "a derived run follows the view"
    );
    let fork = RunId::new();
    view.save(cp(fork, 0)).await.unwrap();
    assert!(view.link_fork(ForkLink::new(fork, run, 1)).await.unwrap());
    assert_eq!(view.forks(run).await.unwrap().len(), 1);
    for id in [run, member, fork] {
        assert!(acme.latest(id).await.unwrap().is_some());
        assert!(globex.latest(id).await.unwrap().is_none());
        assert_eq!(
            store.latest(id).await.unwrap(),
            acme.latest(id).await.unwrap()
        );
    }
    view.enqueue(run, START_MS).await.unwrap();
    assert!(view.claim_due(10, 60_000).await.is_err());
    let leases = store.claim_due(10, 60_000).await.unwrap();
    assert!(
        store
            .tenant("globex")
            .unwrap()
            .complete(&leases[0])
            .await
            .is_err()
    );
    assert_eq!(leases.len(), 1);
    store.complete(&leases[0]).await.unwrap();

    let globex_view = store.tenant("globex").unwrap();
    assert!(globex_view.latest(run).await.unwrap().is_none());
    assert!(globex_view.save(cp(run, 2)).await.is_err());
    assert!(
        globex_view
            .link_fork(ForkLink::new(RunId::new(), run, 0))
            .await
            .is_err()
    );

    let note = vec![Message::text(Role::User, "hi")];
    view.append("notes", 0, note.clone()).await.unwrap();
    assert_eq!(acme_memory.read("tenant:acme:notes").await.unwrap(), note);
    assert_eq!(view.read("tenant:acme:notes").await.unwrap(), note);
    assert!(view.read("tenant:globex:notes").await.is_err());
    view.put("report", vec![3]).await.unwrap();
    assert_eq!(store.get("tenant:acme:report").await.unwrap(), vec![3]);
    assert!(store.tenant("initech").is_err());
    assert!(store.tenant("Acme").is_err());
}

#[tokio::test]
async fn a_strict_directory_refuses_writes_without_a_tenant() {
    let (store, ..) = tenants().await;
    let err = store.save(cp(RunId::new(), 0)).await.unwrap_err();
    assert!(err.to_string().contains("strict"), "{err}");
    assert!(store.append("plain", 0, Vec::new()).await.is_err());
    assert!(store.put("plain", vec![1]).await.is_err());
    assert!(store.enqueue(RunId::new(), START_MS).await.is_err());
    let hash = Sharded::open(
        shards(1, &Arc::new(FixedClock::new(START_MS))),
        Router::Hash,
    )
    .await
    .unwrap();
    assert!(hash.tenant("acme").is_err());
}

#[tokio::test]
async fn a_lease_naming_another_shard_reads_like_a_wrong_token() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let store = Sharded::open(shards(3, &clock), Router::Hash)
        .await
        .unwrap();
    let unknown = RunId::new();
    for token in 0..3 {
        let lease = Lease {
            run_id: unknown,
            token,
            attempts: 1,
        };
        assert!(
            matches!(store.complete(&lease).await, Err(CoreError::NotFound(_))),
            "token {token} of an unknown job"
        );
    }
    let run = RunId::new();
    store.enqueue(run, START_MS).await.unwrap();
    let lease = store.claim_due(1, 60_000).await.unwrap().remove(0);
    for token in [lease.token + 1, lease.token + 2] {
        let forged = Lease {
            run_id: run,
            token,
            attempts: lease.attempts,
        };
        assert!(
            matches!(
                store.complete(&forged).await,
                Err(CoreError::Conflict { .. })
            ),
            "token {token} completed the job"
        );
        assert!(matches!(
            store.reschedule(&forged, START_MS).await,
            Err(CoreError::Conflict { .. })
        ));
        assert!(matches!(
            store.fail(&forged, "x").await,
            Err(CoreError::Conflict { .. })
        ));
    }
    store.complete(&lease).await.unwrap();
}

/// Delegates to an in-memory queue and keeps the default `renew`, as a
/// third-party queue written before leases were renewed does.
struct NoRenewQueue(InMemQueue);

#[async_trait]
impl JobQueue for NoRenewQueue {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        self.0.enqueue(run_id, due_ms).await
    }
    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        self.0.claim_due(limit, lease_ms).await
    }
    async fn complete(&self, lease: &Lease) -> Result<(), CoreError> {
        self.0.complete(lease).await
    }
    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError> {
        self.0.fail(lease, error).await
    }
    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.0.reschedule(lease, due_ms).await
    }
    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.0.retry(lease, due_ms).await
    }
    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<troupekit_core::store::JobState>)>, CoreError> {
        self.0.claim(run_id, lease_ms).await
    }
}

/// Opens each shard in memory on `clock`; the shards named in `no_renew`
/// get a queue that cannot renew.
struct Opener {
    clock: Arc<FixedClock>,
    no_renew: &'static [&'static str],
}

#[async_trait]
impl ShardOpener for Opener {
    async fn open(&self, name: &str) -> Result<Shard, CoreError> {
        let inner = InMemQueue::new(self.clock.clone());
        let queue: Arc<dyn JobQueue> = if self.no_renew.contains(&name) {
            Arc::new(NoRenewQueue(inner))
        } else {
            Arc::new(inner)
        };
        Ok(Shard::from_parts(
            name,
            Arc::new(InMemCheckpoints::with_history()),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            queue,
        ))
    }
}

/// A lazy store says it renews only when its shards' queues do, so a
/// host fails a job on queues that cannot renew instead of leaving it
/// leased to be refused every lease.
#[tokio::test]
async fn a_lazy_store_renews_only_when_its_shard_queues_do() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let names = vec!["s0".to_string(), "s1".to_string()];
    let opener = |no_renew| {
        Arc::new(Opener {
            clock: clock.clone(),
            no_renew,
        })
    };
    let renewing = Sharded::open_lazy(names.clone(), opener(&[]), 2, Router::Hash)
        .await
        .unwrap();
    assert!(renewing.renews());
    let stuck = Sharded::open_lazy(names, opener(&["s0", "s1"]), 2, Router::Hash)
        .await
        .unwrap();
    assert!(
        !stuck.renews(),
        "a lazy store over queues that cannot renew said it renews"
    );
}

/// A lazy shard whose queue renews unlike the first shard's is refused
/// when it opens, naming it, so the store never says it renews for a
/// shard that cannot.
#[tokio::test]
async fn a_lazy_shard_that_renews_unlike_the_first_is_refused() {
    let clock = Arc::new(FixedClock::new(START_MS));
    let names = vec!["s0".to_string(), "s1".to_string()];
    let opener = Arc::new(Opener {
        clock: clock.clone(),
        no_renew: &["s1"],
    });
    let store = Sharded::open_lazy(names, opener, 2, Router::Hash)
        .await
        .unwrap();
    assert!(store.renews());
    let mut refused = None;
    for _ in 0..64 {
        if let Err(e) = store.enqueue(RunId::new(), START_MS).await {
            refused = Some(e.to_string());
            break;
        }
    }
    let refused = refused.expect("no run reached shard s1");
    assert!(
        refused.contains("s1") && refused.contains("renew"),
        "{refused}"
    );
}

struct Dir {
    store: Sharded,
    main: Arc<InMemCheckpoints>,
    a: Arc<InMemCheckpoints>,
    b: Arc<InMemCheckpoints>,
}

async fn dir(strict: bool) -> Dir {
    let clock = Arc::new(FixedClock::new(START_MS));
    let (main, a, b) = (
        Arc::new(InMemCheckpoints::with_history()),
        Arc::new(InMemCheckpoints::with_history()),
        Arc::new(InMemCheckpoints::with_history()),
    );
    let part = |name: &str, cps: &Arc<InMemCheckpoints>| {
        Shard::from_parts(
            name,
            cps.clone() as Arc<dyn CheckpointStore>,
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        )
    };
    let parts = vec![part("main", &main), part("a-db", &a), part("b-db", &b)];
    let mut directory = Directory::new("main")
        .tenant("a", "a-db")
        .tenant("b", "b-db");
    if strict {
        directory = directory.strict();
    }
    let store = Sharded::open(parts, Router::Directory(directory))
        .await
        .unwrap();
    Dir { store, main, a, b }
}

async fn holds(cps: &InMemCheckpoints, run: RunId) -> bool {
    cps.latest(run).await.unwrap().is_some()
}

#[tokio::test]
async fn adopting_a_derived_child_puts_it_on_the_parent_tenant_shard() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let view = d.store.tenant("a").unwrap();
        let parent = RunId::new();
        view.save(cp(parent, 0)).await.unwrap();
        let child = RunId::derived(parent, "f:child:0");
        d.store
            .adopt_child(parent, Some("f:child:0"), child)
            .await
            .unwrap();
        d.store
            .adopt_child(parent, Some("f:child:0"), child)
            .await
            .unwrap();
        d.store.save(cp(child, 0)).await.unwrap();
        assert!(holds(&d.a, child).await, "strict={strict}");
        assert!(!holds(&d.main, child).await, "strict={strict}");
        assert!(!holds(&d.b, child).await, "strict={strict}");
        assert!(view.latest(child).await.unwrap().is_some());
        let other = d.store.tenant("b").unwrap();
        assert!(other.latest(child).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn a_tenant_cannot_claim_a_derived_run_before_its_parent_adopts_it() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let (va, vb) = (d.store.tenant("a").unwrap(), d.store.tenant("b").unwrap());
        let parent = RunId::new();
        va.save(cp(parent, 0)).await.unwrap();
        let child = RunId::derived(parent, "f:child:0");
        assert!(vb.save(cp(child, 0)).await.is_err(), "strict={strict}");
        assert!(
            vb.save_branch(child, 1, BranchWrite::new(0, "x", serde_json::json!({})))
                .await
                .is_err(),
            "strict={strict}"
        );
        assert!(
            vb.adopt_child(parent, Some("f:child:0"), child)
                .await
                .is_err(),
            "strict={strict}"
        );
        assert!(
            va.save(cp(child, 0)).await.is_err(),
            "a view saves a derived run only once adopted"
        );
        va.adopt_child(parent, Some("f:child:0"), child)
            .await
            .unwrap();
        va.save(cp(child, 0)).await.unwrap();
        assert!(holds(&d.a, child).await, "strict={strict}");
        assert!(!holds(&d.b, child).await, "strict={strict}");
        assert!(vb.latest(child).await.unwrap().is_none());
        assert!(vb.branch_writes(child, 1).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn adopting_refuses_a_child_that_belongs_to_another_owner() {
    let d = dir(false).await;
    let parent = RunId::new();
    d.store
        .tenant("a")
        .unwrap()
        .save(cp(parent, 0))
        .await
        .unwrap();
    let squatted = RunId::derived(parent, "f:child:0");
    d.store.assign(squatted, "b").await.unwrap();
    assert!(
        d.store
            .adopt_child(parent, Some("f:child:0"), squatted)
            .await
            .is_err()
    );
    let on_default = RunId::derived(parent, "f:child:1");
    d.store.save(cp(on_default, 0)).await.unwrap();
    assert!(holds(&d.main, on_default).await);
    assert!(
        d.store
            .adopt_child(parent, Some("f:child:1"), on_default)
            .await
            .is_err()
    );
    assert!(!holds(&d.a, on_default).await);
}

#[tokio::test]
async fn a_tenant_cannot_adopt_another_tenants_child_under_its_own_parent() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let (va, vb) = (d.store.tenant("a").unwrap(), d.store.tenant("b").unwrap());
        let (parent_a, parent_b) = (RunId::new(), RunId::new());
        va.save(cp(parent_a, 0)).await.unwrap();
        vb.save(cp(parent_b, 0)).await.unwrap();
        let child = RunId::derived(parent_a, "f:child:0");
        assert!(
            vb.adopt_child(parent_b, Some("f:child:0"), child)
                .await
                .is_err(),
            "strict={strict}"
        );
        assert!(
            d.store
                .adopt_child(parent_b, Some("f:child:0"), child)
                .await
                .is_err(),
            "strict={strict}"
        );
        va.adopt_child(parent_a, Some("f:child:0"), child)
            .await
            .unwrap();
        va.save(cp(child, 0)).await.unwrap();
        va.save(cp(child, 1)).await.unwrap();
        assert!(holds(&d.a, child).await, "strict={strict}");
        assert!(!holds(&d.b, child).await, "strict={strict}");
        assert!(vb.latest(child).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn adopting_a_keyless_run_binds_it_to_the_parent_owner() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let (va, vb) = (d.store.tenant("a").unwrap(), d.store.tenant("b").unwrap());
        let parent = RunId::new();
        va.save(cp(parent, 0)).await.unwrap();
        let legacy = RunId::new();
        assert!(
            vb.adopt_child(parent, None, legacy).await.is_err(),
            "strict={strict}"
        );
        va.adopt_child(parent, None, legacy).await.unwrap();
        d.store.adopt_child(parent, None, legacy).await.unwrap();
        d.store.save(cp(legacy, 0)).await.unwrap();
        assert!(holds(&d.a, legacy).await, "strict={strict}");
        assert!(!holds(&d.main, legacy).await, "strict={strict}");
        assert!(!holds(&d.b, legacy).await, "strict={strict}");
        assert!(vb.latest(legacy).await.unwrap().is_none());
        assert!(va.latest(legacy).await.unwrap().is_some());
    }
}

#[tokio::test]
async fn adopting_a_keyless_run_refuses_another_owners_run_and_an_untenanted_one() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let (va, vb) = (d.store.tenant("a").unwrap(), d.store.tenant("b").unwrap());
        let (parent_a, theirs) = (RunId::new(), RunId::new());
        va.save(cp(parent_a, 0)).await.unwrap();
        vb.save(cp(theirs, 0)).await.unwrap();
        for store in [&d.store as &dyn CheckpointStore, &va] {
            assert!(
                store.adopt_child(parent_a, None, theirs).await.is_err(),
                "strict={strict}"
            );
        }
        let untenanted = RunId::new();
        d.main.save(cp(untenanted, 0)).await.unwrap();
        for store in [&d.store as &dyn CheckpointStore, &va] {
            assert!(
                store.adopt_child(parent_a, None, untenanted).await.is_err(),
                "strict={strict}"
            );
        }
        assert!(vb.latest(theirs).await.unwrap().is_some());
        assert!(!holds(&d.a, untenanted).await, "strict={strict}");
        assert!(va.latest(untenanted).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn a_default_shard_run_taken_on_a_raw_save_is_not_adopted_without_a_key() {
    let d = dir(false).await;
    let va = d.store.tenant("a").unwrap();
    let parent = RunId::new();
    va.save(cp(parent, 0)).await.unwrap();
    let plain = RunId::new();
    d.store.save(cp(plain, 0)).await.unwrap();
    assert!(d.store.adopt_child(parent, None, plain).await.is_err());
    assert!(!holds(&d.a, plain).await);
}

#[tokio::test]
async fn adopting_a_derived_run_without_its_key_is_refused_by_the_store() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let va = d.store.tenant("a").unwrap();
        let parent = RunId::new();
        va.save(cp(parent, 0)).await.unwrap();
        let derived = RunId::derived(parent, "f:child:0");
        for store in [&d.store as &dyn CheckpointStore, &va] {
            assert!(
                store.adopt_child(parent, None, derived).await.is_err(),
                "strict={strict}"
            );
        }
        assert!(!holds(&d.a, derived).await, "strict={strict}");
        assert!(!holds(&d.main, derived).await, "strict={strict}");
    }
}

#[tokio::test]
async fn a_tenant_view_adopts_a_keyless_run_only_under_its_own_parent() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let (va, vb) = (d.store.tenant("a").unwrap(), d.store.tenant("b").unwrap());
        let (parent_a, parent_b) = (RunId::new(), RunId::new());
        va.save(cp(parent_a, 0)).await.unwrap();
        vb.save(cp(parent_b, 0)).await.unwrap();
        let legacy = RunId::new();
        assert!(
            va.adopt_child(parent_b, None, legacy).await.is_err(),
            "strict={strict}"
        );
        assert!(
            va.adopt_child(RunId::new(), None, legacy).await.is_err(),
            "strict={strict}"
        );
        va.adopt_child(parent_a, None, legacy).await.unwrap();
        va.adopt_child(parent_a, None, legacy).await.unwrap();
        assert!(
            vb.adopt_child(parent_b, None, legacy).await.is_err(),
            "strict={strict}"
        );
        va.save(cp(legacy, 0)).await.unwrap();
        assert!(holds(&d.a, legacy).await, "strict={strict}");
    }
}

#[tokio::test]
async fn adopting_with_a_key_refuses_a_child_with_unowned_default_shard_data() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let va = d.store.tenant("a").unwrap();
        let parent = RunId::new();
        va.save(cp(parent, 0)).await.unwrap();
        let child = RunId::derived(parent, "f:child:0");
        d.main.save(cp(child, 0)).await.unwrap();
        for store in [&d.store as &dyn CheckpointStore, &va] {
            assert!(
                store
                    .adopt_child(parent, Some("f:child:0"), child)
                    .await
                    .is_err(),
                "strict={strict}"
            );
        }
        assert!(holds(&d.main, child).await, "strict={strict}");
        if !strict {
            assert!(d.store.latest(child).await.unwrap().is_some());
        }
        assert!(!holds(&d.a, child).await, "strict={strict}");
    }
}

#[tokio::test]
async fn a_tenant_view_refuses_a_keyless_adoption_of_a_derived_child_it_owns() {
    for strict in [false, true] {
        let d = dir(strict).await;
        let va = d.store.tenant("a").unwrap();
        let parent = RunId::new();
        va.save(cp(parent, 0)).await.unwrap();
        let child = RunId::derived(parent, "f:child:0");
        va.adopt_child(parent, Some("f:child:0"), child)
            .await
            .unwrap();
        assert!(
            va.adopt_child(parent, None, child).await.is_err(),
            "strict={strict}"
        );
        va.adopt_child(parent, Some("f:child:0"), child)
            .await
            .unwrap();
    }
}

const PLANTED: [&str; 2] = ["/home/planted/secrets.db", "sk-planted-0000"];
const LOG_CHILD: &str = "TROUPEKIT_TEST_LOG_CHILD";

/// Opens every shard but `s1`, which fails with the planted text.
struct DeadShard(Opener);

#[async_trait]
impl ShardOpener for DeadShard {
    async fn open(&self, name: &str) -> Result<Shard, CoreError> {
        if name == "s1" {
            return Err(CoreError::Store(PLANTED.join(" ")));
        }
        self.0.open(name).await
    }
}

/// Runs test `name` again in a child process, where `work` runs with the log
/// on, and returns the log and the trace it left. `None` in the child.
async fn logged(name: &str, work: impl Future<Output = ()>) -> Option<[String; 2]> {
    use troupekit_trace::{LogLevel, MemorySink, Tracer};
    if let Some(dir) = std::env::var_os(LOG_CHILD).map(std::path::PathBuf::from) {
        let sink = Arc::new(MemorySink::default());
        let tracer = Tracer::builder()
            .log(LogLevel::Warn)
            .sink(sink.clone())
            .build()
            .unwrap();
        tracer.in_scope(work).await;
        drop(tracer);
        std::fs::write(dir.join("trace"), sink.lines().join("\n")).unwrap();
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(LOG_CHILD, dir.path())
        .env("TROUPEKIT_LOG_DIR", dir.path().join("logs"))
        .env_remove("TROUPEKIT_LOG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}"
    );
    let log = std::fs::read_dir(dir.path().join("logs"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
    Some([log, trace])
}

#[tokio::test]
async fn a_dead_shard_is_logged_while_a_healthy_one_gives_a_lease() {
    let work = async {
        let opener = DeadShard(Opener {
            clock: Arc::new(FixedClock::new(START_MS)),
            no_renew: &[],
        });
        let names = vec!["s0".to_string(), "s1".to_string()];
        let store = Sharded::open_lazy(names, Arc::new(opener), 2, Router::Hash)
            .await
            .unwrap();
        let mut queued = false;
        for _ in 0..64 {
            queued |= store.enqueue(RunId::new(), START_MS).await.is_ok();
        }
        assert!(queued, "no run reached shard s0");
        let leases = store.claim_due(100, 1_000).await.unwrap();
        assert!(!leases.is_empty());
    };
    let name = "a_dead_shard_is_logged_while_a_healthy_one_gives_a_lease";
    let Some(outputs) = logged(name, work).await else {
        return;
    };
    for out in &outputs {
        for needle in PLANTED {
            assert!(!out.contains(needle), "{needle} in {out}");
        }
        let failed: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|r: &serde_json::Value| r["name"] == "shard_claim_failed")
            .collect();
        assert_eq!(failed.len(), 1, "{out}");
        assert_eq!(failed[0]["level"], "error", "{out}");
        assert_eq!(failed[0]["fields"]["shard"], "s1", "{out}");
        assert_eq!(failed[0]["fields"]["reason"], "store", "{out}");
    }
}

/// A queue whose claims always fail with the planted text. It shuts the
/// worker down on its `rounds`th claim.
struct DeadQueue {
    claims: AtomicUsize,
    rounds: usize,
    shutdown: tokio::sync::watch::Sender<bool>,
}

#[async_trait]
impl JobQueue for DeadQueue {
    async fn enqueue(&self, _: RunId, _: i64) -> Result<(), CoreError> {
        Ok(())
    }
    async fn claim_due(&self, _: usize, _: i64) -> Result<Vec<Lease>, CoreError> {
        if self.claims.fetch_add(1, Ordering::SeqCst) + 1 >= self.rounds {
            let _ = self.shutdown.send(true);
        }
        Err(CoreError::Store(PLANTED.join(" ")))
    }
    async fn complete(&self, _: &Lease) -> Result<(), CoreError> {
        Ok(())
    }
    async fn fail(&self, _: &Lease, _: &str) -> Result<(), CoreError> {
        Ok(())
    }
    async fn retry(&self, _: &Lease, _: i64) -> Result<(), CoreError> {
        Ok(())
    }
    async fn reschedule(&self, _: &Lease, _: i64) -> Result<(), CoreError> {
        Ok(())
    }
    async fn claim(
        &self,
        _: RunId,
        _: i64,
    ) -> Result<Option<(Lease, Option<troupekit_host::JobState>)>, CoreError> {
        Ok(None)
    }
}

/// Runs a worker with no trace scope over two shards for 500 rounds, with
/// `s1` dead and `s0` dead too unless `healthy`.
async fn work_over_dead_shards(healthy: bool) {
    let (shutdown, stopped) = tokio::sync::watch::channel(false);
    let clock = Arc::new(FixedClock::new(START_MS));
    let shard = |name: &str, dead: bool| {
        let queue: Arc<dyn JobQueue> = if dead {
            Arc::new(DeadQueue {
                claims: AtomicUsize::new(0),
                rounds: 500,
                shutdown: shutdown.clone(),
            })
        } else {
            Arc::new(InMemQueue::new(clock.clone()))
        };
        Shard::from_parts(
            name,
            Arc::new(InMemCheckpoints::with_history()),
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            queue,
        )
    };
    let shards = vec![shard("s0", !healthy), shard("s1", true)];
    let store = Sharded::open(shards, Router::Hash).await.unwrap();
    let agent = SimpleIo::new(ToolRegistry::new());
    let io = SimpleGraphIo::new(Arc::new(agent), PersonaLoader::new(vec![]));
    let checkpoints = Arc::new(InMemCheckpoints::with_history());
    let runner = Runner::new(Arc::new(store), checkpoints, Arc::new(io));
    let opts = WorkOptions {
        tick: TickOptions::default(),
        idle_ms: 0,
    };
    runner.work(opts, stopped).await;
}

#[tokio::test]
async fn a_worker_records_dead_shards_once_each_not_every_round() {
    if std::env::var_os(LOG_CHILD).is_some() {
        work_over_dead_shards(true).await;
        work_over_dead_shards(false).await;
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let name = "a_worker_records_dead_shards_once_each_not_every_round";
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(LOG_CHILD, dir.path())
        .env("TROUPEKIT_LOG_DIR", dir.path().join("logs"))
        .env("TROUPEKIT_LOG", "info")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{stdout}{stderr}"
    );
    let log: String = std::fs::read_dir(dir.path().join("logs"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    for needle in PLANTED {
        assert!(
            !log.contains(needle) && !stderr.contains(needle),
            "{needle}"
        );
    }
    let mut said: Vec<String> = log
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|r| r["t"] == "event")
        .map(|r| {
            let shard = r["fields"]["shard"].as_str().unwrap_or("-");
            format!("{} {shard}", r["name"].as_str().unwrap())
        })
        .collect();
    said.sort();
    let expected = [
        "queue.claim_failed -",
        "queue.claim_failed -",
        "shard_claim_failed s0",
        "shard_claim_failed s1",
        "shard_claim_failed s1",
    ];
    assert_eq!(said, expected, "{log}");
}
