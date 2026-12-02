#[cfg(feature = "sqlite")]
use crate::common::{finish, graph_io, start, tools};
use std::sync::Arc;
#[cfg(feature = "sqlite")]
use troupekit::SqliteStore;
use troupekit::Troupe;
#[cfg(feature = "sqlite")]
use troupekit::core::clock::SystemClock;
use troupekit::core::clock::{Clock, FixedClock};
#[cfg(feature = "sqlite")]
use troupekit::core::error::CoreError;
use troupekit::core::event::Usage;
use troupekit::core::ids::RunId;
#[cfg(feature = "sqlite")]
use troupekit::core::message::{Message, Role};
use troupekit::core::store::Checkpoint;
#[cfg(feature = "sqlite")]
use troupekit::core::store::JobState;

#[cfg(feature = "sqlite")]
fn system() -> Arc<dyn Clock> {
    Arc::new(SystemClock)
}

#[tokio::test]
async fn builder_without_sqlite_uses_memory_stores() {
    let troupe = Troupe::builder().build().await.unwrap();
    let run = RunId::new();
    let cp = Checkpoint {
        run_id: run,
        step: 0,
        state: serde_json::json!(1),
    };
    troupe.checkpoints().save(cp.clone()).await.unwrap();
    assert_eq!(troupe.checkpoints().latest(run).await.unwrap(), Some(cp));
    troupe.blobs().put("p", vec![1]).await.unwrap();
    assert_eq!(troupe.memory().read("none").await.unwrap(), Vec::new());
    troupe
        .ledger()
        .record(
            "k",
            Usage {
                input_tokens: 0,
                output_tokens: 0,
                cost_usd_micros: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(troupe.ledger().period_total("k").await.unwrap(), 5);
    let other = Troupe::builder().build().await.unwrap();
    assert!(other.checkpoints().latest(run).await.unwrap().is_none());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_data_survives_a_rebuild_on_the_same_path() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("troupe.db");
    let run = RunId::new();
    {
        let troupe = Troupe::builder().sqlite(&path).build().await.unwrap();
        troupe
            .checkpoints()
            .save(Checkpoint {
                run_id: run,
                step: 0,
                state: serde_json::json!("s"),
            })
            .await
            .unwrap();
        troupe
            .memory()
            .append("log", 0, vec![Message::text(Role::User, "hi")])
            .await
            .unwrap();
        troupe.blobs().put("b", vec![4, 2]).await.unwrap();
        troupe.queue().enqueue(run, 0).await.unwrap();
    }
    let troupe = Troupe::builder().sqlite(&path).build().await.unwrap();
    assert_eq!(
        troupe
            .checkpoints()
            .latest(run)
            .await
            .unwrap()
            .unwrap()
            .step,
        0
    );
    assert_eq!(troupe.memory().read("log").await.unwrap().len(), 1);
    assert_eq!(troupe.blobs().get("b").await.unwrap(), vec![4, 2]);
    assert_eq!(troupe.queue().claim_due(10, 1_000).await.unwrap().len(), 1);
    let direct = SqliteStore::open(&path).await.unwrap();
    assert!(matches!(
        direct.job(run).await.unwrap(),
        Some(JobState::Leased { .. })
    ));
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runner_on_sqlite_matches_the_in_memory_run() {
    let dir = tempfile::tempdir().unwrap();
    let memory = Troupe::builder().build().await.unwrap();
    let io = graph_io(&memory, tools(None), system());
    let id = start(&memory, io.clone(), "goal").await;
    let reference = finish(&memory, io, id).await;
    let sqlite = Troupe::builder()
        .sqlite(dir.path().join("run.db"))
        .build()
        .await
        .unwrap();
    let io = graph_io(&sqlite, tools(None), system());
    let id = start(&sqlite, io.clone(), "goal").await;
    let done = finish(&sqlite, io, id).await;
    assert_eq!(done.state(), reference.state());
    assert_eq!(done.steps(), reference.steps());
    assert_eq!(done.usage(), reference.usage());
    assert_eq!(
        done.state()["c"],
        serde_json::json!("goal>first>second>third")
    );
    let history = sqlite.checkpoints().history(id).await.unwrap();
    assert_eq!(
        history.iter().map(|c| c.step).collect::<Vec<_>>(),
        (0..=done.steps()).collect::<Vec<_>>()
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn unwritable_path_is_a_store_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing").join("dir").join("troupe.db");
    let err = Troupe::builder().sqlite(&path).build().await.err().unwrap();
    assert!(matches!(err, CoreError::Store(_)), "{err:?}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn troupe_ledger_plugged_into_the_io_is_durable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.db");
    let usage = Usage {
        input_tokens: 10,
        output_tokens: 20,
        cost_usd_micros: 30,
        ..Default::default()
    };
    {
        let troupe = Troupe::builder().sqlite(&path).build().await.unwrap();
        let mut io = troupekit::agent::SimpleIo::new(tools(None));
        io.ledger = troupe.ledger();
        io.ledger.record("user:1", usage).await.unwrap();
    }
    let troupe = Troupe::builder().sqlite(&path).build().await.unwrap();
    assert_eq!(troupe.ledger().period_total("user:1").await.unwrap(), 30);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn store_settings_pass_through_sqlite_with() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::builder(dir.path().join("small.db")).max_blob_bytes(8);
    let troupe = Troupe::builder().sqlite_with(store).build().await.unwrap();
    assert!(matches!(
        troupe.blobs().put("big", vec![0; 9]).await,
        Err(CoreError::TooLarge(m)) if m.contains("max_blob_bytes")
    ));
    troupe.blobs().put("fits", vec![0; 8]).await.unwrap();
}

async fn clock_drives_queue(troupe: Troupe, clock: Arc<FixedClock>) {
    let run = RunId::new();
    troupe
        .queue()
        .enqueue(run, clock.now_ms() + 1_000)
        .await
        .unwrap();
    assert!(troupe.queue().claim_due(10, 500).await.unwrap().is_empty());
    clock.advance(999);
    assert!(troupe.queue().claim_due(10, 500).await.unwrap().is_empty());
    clock.advance(1);
    let leases = troupe.queue().claim_due(10, 500).await.unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].run_id, run);
}

#[tokio::test]
async fn clock_setting_drives_the_memory_queue() {
    let clock = Arc::new(FixedClock::new(5_000));
    let troupe = Troupe::builder()
        .clock(clock.clone())
        .build()
        .await
        .unwrap();
    clock_drives_queue(troupe, clock).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn clock_setting_drives_the_sqlite_queue() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(FixedClock::new(5_000));
    let store = SqliteStore::builder(dir.path().join("clock.db"));
    let troupe = Troupe::builder()
        .sqlite_with(store)
        .clock(clock.clone())
        .build()
        .await
        .unwrap();
    clock_drives_queue(troupe, clock).await;
}

#[test]
fn trace_is_reexported() {
    let all: troupekit::trace::TraceSet = troupekit::trace::Trace::ALL.into_iter().collect();
    assert_eq!(all, troupekit::trace::TraceSet::all());
    assert_eq!(troupekit::trace::Trace::Routing.as_str(), "routing");
    let sink = troupekit::trace::MemorySink::default();
    assert!(sink.lines().is_empty());
}

#[tokio::test]
async fn slot_setters_replace_the_shortcut_store() {
    let checkpoints = Arc::new(troupekit::core::inmem::InMemCheckpoints::default());
    let ledger = Arc::new(troupekit::agent::InMemoryLedger::default());
    let troupe = Troupe::builder()
        .checkpoints(checkpoints.clone())
        .ledger(ledger.clone())
        .build()
        .await
        .unwrap();
    let run = RunId::new();
    let cp = Checkpoint {
        run_id: run,
        step: 0,
        state: serde_json::json!("slot"),
    };
    troupe.checkpoints().save(cp.clone()).await.unwrap();
    use troupekit::core::store::{CheckpointStore, UsageLedger};
    assert_eq!(checkpoints.latest(run).await.unwrap(), Some(cp));
    let usage = Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros: 7,
        ..Default::default()
    };
    troupe.ledger().record("k", usage).await.unwrap();
    assert_eq!(ledger.period_total("k").await.unwrap(), 7);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_slots_survive_a_rebuild_on_the_same_schema() {
    use std::io::Write;
    use troupekit::PgStore;
    use troupekit::core::secret::Secret;
    let Ok(url) = std::env::var("TROUPEKIT_PG_URL") else {
        assert!(
            std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
            "TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not"
        );
        std::io::stderr()
            .write_all(b"skipped: TROUPEKIT_PG_URL is not set\n")
            .unwrap();
        return;
    };
    let schema = format!(
        "f_{}_{}",
        std::process::id(),
        RunId::new().to_string().replace('-', "")
    );
    let open = || async {
        let pg = PgStore::builder()
            .url(Secret::new(url.clone()).unwrap())
            .schema(&schema)
            .open()
            .await
            .unwrap();
        Troupe::builder()
            .checkpoints(Arc::new(pg.clone()))
            .memory(Arc::new(pg.clone()))
            .blobs(Arc::new(pg.clone()))
            .queue(Arc::new(pg.clone()))
            .ledger(Arc::new(pg))
            .build()
            .await
            .unwrap()
    };
    let run = RunId::new();
    let cp = Checkpoint {
        run_id: run,
        step: 0,
        state: serde_json::json!("pg"),
    };
    let usage = Usage {
        input_tokens: 1,
        output_tokens: 1,
        cost_usd_micros: 9,
        ..Default::default()
    };
    {
        let troupe = open().await;
        troupe.checkpoints().save(cp.clone()).await.unwrap();
        troupe.blobs().put("b", vec![1, 2]).await.unwrap();
        troupe.queue().enqueue(run, 0).await.unwrap();
        troupe.ledger().record("k", usage).await.unwrap();
    }
    let troupe = open().await;
    assert_eq!(troupe.checkpoints().latest(run).await.unwrap(), Some(cp));
    assert_eq!(troupe.blobs().get("b").await.unwrap(), vec![1, 2]);
    assert_eq!(troupe.ledger().period_total("k").await.unwrap(), 9);
    let leases = troupe.queue().claim_due(1, 60_000).await.unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].run_id, run);
}

/// A checkpoint store that refuses every save, for the default shard of
/// the tenant case: a run write that misses its tenant fails there.
#[cfg(feature = "sqlite")]
struct RefuseSaves;

#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl troupekit::core::store::CheckpointStore for RefuseSaves {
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

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tenant_runs_start_fork_and_finish_on_the_tenant_shard() {
    use troupekit::core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory};
    use troupekit::core::store::CheckpointStore;
    use troupekit::host::{InMemQueue, TickOptions};
    use troupekit_store_shard::{Directory, Router, Shard, Sharded};
    let clock = system();
    let acme = Arc::new(InMemCheckpoints::with_history());
    let shard = |name: &str, cps: Arc<dyn CheckpointStore>| {
        Shard::from_parts(
            name,
            cps,
            Arc::new(InMemMemory::default()),
            Arc::new(InMemBlobs::default()),
            Arc::new(InMemQueue::new(clock.clone())),
        )
    };
    let dir = Directory::new("main").tenant("acme", "acme-db").strict();
    let sharded = Sharded::open(
        vec![
            shard("main", Arc::new(RefuseSaves)),
            shard("acme-db", acme.clone()),
        ],
        Router::Directory(dir),
    )
    .await
    .unwrap();
    let view = Arc::new(sharded.tenant("acme").unwrap());
    let tenant = Troupe::builder()
        .checkpoints(view.clone())
        .memory(view.clone())
        .blobs(view.clone())
        .queue(view)
        .build()
        .await
        .unwrap();
    let sharded = Arc::new(sharded);
    let worker = Troupe::builder()
        .checkpoints(sharded.clone())
        .memory(sharded.clone())
        .blobs(sharded.clone())
        .queue(sharded)
        .build()
        .await
        .unwrap();
    let io = graph_io(&tenant, tools(None), clock.clone());
    let id = start(&tenant, io.clone(), "goal").await;
    assert!(acme.latest(id).await.unwrap().is_some());
    assert!(
        tenant
            .runner(io.clone())
            .tick(TickOptions::default())
            .await
            .is_err()
    );
    let done = finish(&worker, io.clone(), id).await;
    assert_eq!(
        done.state()["c"],
        serde_json::json!("goal>first>second>third")
    );
    assert_eq!(acme.latest(id).await.unwrap().unwrap().step, done.steps());
    let child = tenant.runner(io.clone()).fork(id, 1).await.unwrap();
    assert!(acme.latest(child).await.unwrap().is_some());
    let forked = finish(&worker, io, child).await;
    assert_eq!(
        forked.state()["c"],
        serde_json::json!("goal>first>second>third")
    );
    assert_eq!(tenant.checkpoints().forks(id).await.unwrap().len(), 1);
}
