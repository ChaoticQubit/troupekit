use crate::common::*;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit::{Agent, KitError, Progress, Storage};
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::{Checkpoint, CheckpointStore};
use troupekit_graph::testing::{FnModel, text_reply};

const LONG: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Recording {
    inner: InMemCheckpoints,
    steps: Mutex<Vec<u64>>,
}

#[async_trait]
impl CheckpointStore for Recording {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        let step = cp.step;
        self.inner.save(cp).await?;
        self.steps.lock().unwrap().push(step);
        Ok(())
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.latest(run_id).await
    }
}

fn counting_model() -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", |_req| text_reply("counted", 10)))
}

#[tokio::test]
async fn start_returns_id_before_any_model_call() {
    let model = counting_model();
    let store = Arc::new(InMemCheckpoints::default());
    let built = Agent::new("counter")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let run_id = built.start("hello").await.unwrap();
    assert_eq!(model.calls(), 0);
    assert_eq!(store.latest(run_id).await.unwrap().unwrap().step, 0);
    assert_eq!(built.resume(run_id).await.unwrap(), "counted");
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn start_needs_durable_storage() {
    let built = greeter().build().await.unwrap();
    let err = built.start("hello").await.unwrap_err();
    assert!(matches!(err, KitError::Config { .. }), "{err:?}");
    assert_eq!(
        err.to_string(),
        "agent `greeter`: start needs Storage::sqlite(..) or Storage::custom(..) checkpoints"
    );
    let err = greeter().start("hello").await.unwrap_err();
    assert!(matches!(err, KitError::Config { .. }), "{err:?}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn started_run_resumes_in_new_process_shape() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let expected = greeter().run("I am Ada").await.unwrap();
    let (first, run_id) = greeter()
        .checkpoints(Storage::sqlite(&path))
        .start("I am Ada")
        .await
        .unwrap();
    drop(first);
    let second = greeter()
        .checkpoints(Storage::sqlite(&path))
        .build()
        .await
        .unwrap();
    assert_eq!(second.resume(run_id).await.unwrap(), expected);
}

#[tokio::test]
async fn resume_for_zero_budget_is_pending() {
    let model = counting_model();
    let store = Arc::new(Recording::default());
    let built = Agent::new("counter")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let run_id = built.start("hello").await.unwrap();
    let progress = built.resume_for(run_id, Duration::ZERO).await.unwrap();
    assert_eq!(progress, Progress::Pending { run_id });
    assert_eq!(*store.steps.lock().unwrap(), vec![0]);
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn resume_for_large_budget_is_done() {
    let built = greeter()
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())))
        .build()
        .await
        .unwrap();
    let run_id = built.start("I am Ada").await.unwrap();
    let progress = built.resume_for(run_id, LONG).await.unwrap();
    assert_eq!(progress, Progress::Done("Hello! You said: I am Ada".into()));
    let again = built.resume_for(run_id, Duration::ZERO).await.unwrap();
    assert_eq!(again, Progress::Done("Hello! You said: I am Ada".into()));
}

#[tokio::test]
async fn resume_for_saves_after_every_step() {
    let store = Arc::new(Recording::default());
    let built = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let run_id = built.start("What is 2 + 40?").await.unwrap();
    let progress = built.resume_for(run_id, LONG).await.unwrap();
    assert_eq!(progress, Progress::Done("The sum is 42".into()));
    let steps = store.steps.lock().unwrap().clone();
    assert!(steps.len() >= 3, "{steps:?}");
    let expected: Vec<u64> = (0..steps.len() as u64).collect();
    assert_eq!(steps, expected);
}

#[test]
fn defaults_are_the_safe_values() {
    assert_eq!(troupekit::MAX_STEPS_PER_WINDOW, 10_000);
    assert_eq!(troupekit::MAX_PERSONA_BYTES, 1024 * 1024);
}

fn rate_limited(retry_after_ms: u64) -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", move |_req| {
        Err(
            ProviderError::new(ProviderErrorKind::RateLimited, "slow down")
                .with_retry_after(retry_after_ms),
        )
    }))
}

#[tokio::test]
async fn resume_for_keeps_the_retry_wait_across_windows() {
    let model = rate_limited(20_000);
    let built = Agent::new("limited")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .retries(5)
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())))
        .build()
        .await
        .unwrap();
    let run_id = built.start("hello").await.unwrap();
    for _ in 0..3 {
        let progress = built
            .resume_for(run_id, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(progress, Progress::Pending { run_id });
    }
    assert_eq!(model.calls(), 1, "a saved retry wait is not skipped");
}

#[tokio::test]
async fn retry_cap_holds_across_resume_for_windows() {
    let model = rate_limited(150);
    let built = Agent::new("limited")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .retries(2)
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())))
        .build()
        .await
        .unwrap();
    let run_id = built.start("hello").await.unwrap();
    let window = Duration::from_millis(100);
    for _ in 0..2 {
        let progress = built.resume_for(run_id, window).await.unwrap();
        assert_eq!(progress, Progress::Pending { run_id });
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let err = built.resume_for(run_id, window).await.unwrap_err();
    assert!(
        matches!(err, KitError::Retries { attempts: 2, .. }),
        "{err:?}"
    );
    assert_eq!(model.calls(), 3);
}

#[tokio::test]
async fn resume_keeps_retries_counted_by_resume_for() {
    let model = rate_limited(300);
    let built = Agent::new("limited")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .retries(1)
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())))
        .build()
        .await
        .unwrap();
    let run_id = built.start("hello").await.unwrap();
    let progress = built
        .resume_for(run_id, Duration::from_millis(100))
        .await
        .unwrap();
    assert_eq!(progress, Progress::Pending { run_id });
    let waited = std::time::Instant::now();
    let err = built.resume(run_id).await.unwrap_err();
    assert!(
        waited.elapsed() >= Duration::from_millis(150),
        "resume waits out the saved retry wait"
    );
    assert!(
        matches!(err, KitError::Retries { attempts: 1, .. }),
        "{err:?}"
    );
    assert_eq!(model.calls(), 2);
}

#[tokio::test]
async fn exhausted_checkpoint_is_refused_before_another_step() {
    let failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = failures.clone();
    let model = Arc::new(FnModel::new("fake/m", move |_req| {
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
            return Err(
                ProviderError::new(ProviderErrorKind::RateLimited, "slow down").with_retry_after(1),
            );
        }
        text_reply("late", 10)
    }));
    let built = Agent::new("limited")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .retries(1)
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())))
        .build()
        .await
        .unwrap();
    let run_id = built.start("hello").await.unwrap();
    let err = built.resume_for(run_id, LONG).await.unwrap_err();
    assert!(
        matches!(err, KitError::Retries { attempts: 1, .. }),
        "{err:?}"
    );
    assert_eq!(model.calls(), 2);
    let err = built.resume_for(run_id, LONG).await.unwrap_err();
    assert!(
        matches!(err, KitError::Retries { attempts: 1, .. }),
        "{err:?}"
    );
    let err = built.resume(run_id).await.unwrap_err();
    assert!(
        matches!(err, KitError::Retries { attempts: 1, .. }),
        "{err:?}"
    );
    assert_eq!(model.calls(), 2);
}

#[derive(Default)]
struct FailingSaves {
    seen: Mutex<Vec<RunId>>,
}

#[async_trait]
impl CheckpointStore for FailingSaves {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.seen.lock().unwrap().push(cp.run_id);
        Err(CoreError::InvalidMessage("disk full".into()))
    }

    async fn latest(&self, _run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        Ok(None)
    }
}

#[tokio::test]
async fn save_failure_during_run_keeps_the_run_id() {
    let store = Arc::new(FailingSaves::default());
    let built = Agent::new("saver")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(counting_model())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let err = built.run("hello").await.unwrap_err();
    assert_in_run(err, &store);
    let err = built.run_with("hello").await.unwrap_err();
    assert_in_run(err, &store);
}

fn assert_in_run(err: KitError, store: &FailingSaves) {
    let seen = *store.seen.lock().unwrap().last().unwrap();
    match err {
        KitError::InRun { run_id, source } => {
            assert_eq!(run_id, seen);
            assert!(!matches!(*source, KitError::InRun { .. }), "{source:?}");
        }
        other => panic!("expected InRun, got {other:?}"),
    }
}

fn user_capped() -> (
    Arc<troupekit_agent::InMemoryLedger>,
    troupekit_agent::Limits,
) {
    let ledger = Arc::new(troupekit_agent::InMemoryLedger::default());
    let limits = troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 10,
        }),
        ..Default::default()
    };
    (ledger, limits)
}

async fn spend_past_the_cap(ledger: &troupekit_agent::InMemoryLedger) {
    use troupekit_core::store::UsageLedger;
    let spent = troupekit_core::event::Usage {
        input_tokens: 0,
        output_tokens: 0,
        cost_usd_micros: 1_000,
        ..Default::default()
    };
    ledger.record("user-1", spent).await.unwrap();
}

#[tokio::test]
async fn resume_for_refuses_a_run_of_another_agent() {
    let store = Arc::new(InMemCheckpoints::default());
    let model = counting_model();
    let first = Agent::new("counter")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let run_id = first.start("hello").await.unwrap();
    let other = Agent::new("other")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let err = other.resume_for(run_id, LONG).await.unwrap_err();
    assert!(matches!(err, KitError::Config { .. }), "{err:?}");
    assert!(
        err.to_string().contains("was started by agent `counter`"),
        "{err}"
    );
    assert_eq!(model.calls(), 0, "a refused run makes no model call");
}

#[tokio::test]
async fn resume_for_applies_the_stricter_current_limits() {
    let store = Arc::new(InMemCheckpoints::default());
    let model = counting_model();
    let loose = Agent::new("counter")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let run_id = loose.start("hello").await.unwrap();
    let (ledger, limits) = user_capped();
    spend_past_the_cap(&ledger).await;
    let strict = Agent::new("counter")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .limits(limits)
        .ledger(ledger)
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let resumed = strict.resume_for(run_id, LONG).await;
    assert!(
        matches!(resumed, Err(KitError::Paused { .. })),
        "{resumed:?}"
    );
    assert_eq!(
        model.calls(),
        0,
        "a user past the current cap gets no model call"
    );
}

#[tokio::test]
async fn graph_resume_for_applies_the_stricter_current_limits() {
    let store = Arc::new(InMemCheckpoints::default());
    let model = counting_model();
    let node = || {
        Agent::new("drafter")
            .instructions("Draft.")
            .model("fake/m")
            .model_client(model.clone())
    };
    let loose = troupekit::Graph::new("g")
        .agent("draft", node())
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let run_id = loose.start("hi").await.unwrap();
    let (ledger, limits) = user_capped();
    spend_past_the_cap(&ledger).await;
    let strict = troupekit::Graph::new("g")
        .agent("draft", node())
        .limits(limits)
        .ledger(ledger)
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let resumed = strict.resume_for(run_id, LONG).await;
    assert!(
        matches!(resumed, Err(KitError::Paused { .. })),
        "{resumed:?}"
    );
    assert_eq!(
        model.calls(),
        0,
        "a user past the current cap gets no model call"
    );
}

#[test]
fn successful_run_needs_no_timer() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let answer = runtime.block_on(async {
        let built = greeter().build().await.unwrap();
        built.run("I am Ada").await.unwrap()
    });
    assert_eq!(answer, "Hello! You said: I am Ada");
}

/// A model whose first call waits for `release` after signalling
/// `entered`; later calls answer at once. Counts every call.
#[derive(Default)]
struct FirstCallGated {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: std::sync::atomic::AtomicUsize,
}

impl FirstCallGated {
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl troupekit_providers::Model for FirstCallGated {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(
        &self,
        _req: &troupekit_providers::CompletionRequest,
    ) -> Result<troupekit_providers::CompletionResponse, ProviderError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        text_reply("answered", 10)
    }

    async fn stream(
        &self,
        req: &troupekit_providers::CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d troupekit_providers::Delta) + Send),
    ) -> Result<troupekit_providers::CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

async fn gated_agent(model: &Arc<FirstCallGated>) -> troupekit::BuiltAgent {
    Agent::new("gated")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())))
        .build()
        .await
        .unwrap()
}

/// A ledger that refuses every record while `down` is set, and the next
/// `refusals` records after that, as a SQLite ledger does when another
/// process holds the lock past its timeout.
#[derive(Default)]
struct Downable {
    inner: troupekit_agent::InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
    refusals: Mutex<usize>,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for Downable {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
    ) -> Result<(), CoreError> {
        let refused = {
            let mut left = self.refusals.lock().unwrap();
            let refused = *left > 0;
            *left = left.saturating_sub(1);
            refused
        };
        if self.down.load(std::sync::atomic::Ordering::SeqCst) || refused {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }
}

/// An agent paying 10 micro-dollars a reply, recording under `user-1` in
/// `ledger` and saving to `store`, with no retries, so a failed record
/// ends the first call with `KitError::Retries`.
async fn owing_agent(store: Arc<InMemCheckpoints>, ledger: Arc<Downable>) -> troupekit::BuiltAgent {
    Agent::new("payer")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(Arc::new(FnModel::new("fake/m", |_req| {
            text_reply("paid", 10)
        })))
        .price(troupekit_providers::Price {
            input_usd_micros_per_mtok: 1_000_000,
            ..troupekit_providers::Price::FREE
        })
        .limits(troupekit_agent::Limits {
            user: Some(troupekit_agent::PeriodLimit {
                key: "user-1".into(),
                max_usd_micros: 1_000_000,
            }),
            ..Default::default()
        })
        .ledger(ledger)
        .retries(0)
        .checkpoints(Storage::custom(store))
        .build()
        .await
        .unwrap()
}

/// An agent on `Storage::sqlite_store` leases its run on the file's job
/// queue while a step is in flight, as on `Storage::sqlite`: another store
/// of the same file sees the lease, so a second worker is refused.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_sqlite_store_builder_run_holds_the_queue_lease() {
    use troupekit_core::store::JobQueue;
    use troupekit_store_sqlite::SqliteStore;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("leased.db");
    let model = Arc::new(FirstCallGated::default());
    let built = Agent::new("gated")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::sqlite_store(SqliteStore::builder(&path)))
        .build()
        .await
        .unwrap();
    let run_id = built.start("hello").await.unwrap();
    let running = tokio::spawn({
        let built = built.clone();
        async move { built.resume(run_id).await }
    });
    model.entered.notified().await;
    let other = SqliteStore::open(&path).await.unwrap();
    let left = other.lease_left_ms(run_id).await.unwrap();
    assert!(
        left.is_some_and(|ms| ms > 0),
        "the run holds no lease on the file's queue: {left:?}"
    );
    model.release.notify_one();
    assert_eq!(running.await.unwrap().unwrap(), "answered");
}

#[tokio::test]
async fn a_second_resume_for_on_a_run_in_flight_is_pending() {
    let model = Arc::new(FirstCallGated::default());
    let built = gated_agent(&model).await;
    let run_id = built.start("hello").await.unwrap();
    let first = tokio::spawn({
        let built = built.clone();
        async move { built.resume_for(run_id, LONG).await }
    });
    model.entered.notified().await;
    let second = tokio::time::timeout(Duration::from_secs(5), built.resume_for(run_id, LONG))
        .await
        .expect("a second resume_for waited for the first");
    assert_eq!(second.unwrap(), Progress::Pending { run_id });
    assert_eq!(
        model.calls(),
        1,
        "the second window made the same step's call"
    );
    model.release.notify_one();
    assert_eq!(
        first.await.unwrap().unwrap(),
        Progress::Done("answered".into())
    );
    let third = built.resume_for(run_id, LONG).await.unwrap();
    assert_eq!(
        third,
        Progress::Done("answered".into()),
        "the claim stayed held"
    );
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn a_dropped_resume_for_keeps_the_run_claimed_until_its_step_ends() {
    let model = Arc::new(FirstCallGated::default());
    let built = gated_agent(&model).await;
    let run_id = built.start("hello").await.unwrap();
    let first = tokio::spawn({
        let built = built.clone();
        async move { built.resume_for(run_id, LONG).await }
    });
    model.entered.notified().await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let second = built.resume_for(run_id, LONG).await.unwrap();
    assert_eq!(
        second,
        Progress::Pending { run_id },
        "a dropped caller freed the run mid-step"
    );
    assert_eq!(model.calls(), 1);
    model.release.notify_one();
    let done = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match built.resume_for(run_id, LONG).await.unwrap() {
                Progress::Pending { .. } => tokio::time::sleep(Duration::from_millis(10)).await,
                done => return done,
            }
        }
    })
    .await
    .expect("the claim was never released");
    assert_eq!(done, Progress::Done("answered".into()));
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn resume_waits_for_a_resume_for_in_flight() {
    let model = Arc::new(FirstCallGated::default());
    let built = gated_agent(&model).await;
    let run_id = built.start("hello").await.unwrap();
    let window = tokio::spawn({
        let built = built.clone();
        async move { built.resume_for(run_id, LONG).await }
    });
    model.entered.notified().await;
    let resumed = tokio::spawn({
        let built = built.clone();
        async move { built.resume(run_id).await }
    });
    tokio::task::yield_now().await;
    model.release.notify_one();
    assert_eq!(
        window.await.unwrap().unwrap(),
        Progress::Done("answered".into())
    );
    assert_eq!(resumed.await.unwrap().unwrap(), "answered");
    assert_eq!(
        model.calls(),
        1,
        "resume made the step's call a second time"
    );
}

/// Ends a run whose final reply's cost the ledger refused, past the retry
/// cap, then brings the ledger back. Output: the agent, the run id and the
/// ledger, with the run saved done and still owing.
async fn run_that_owes() -> (troupekit::BuiltAgent, RunId, Arc<Downable>) {
    let store = Arc::new(InMemCheckpoints::default());
    let ledger = Arc::new(Downable::default());
    let built = owing_agent(store.clone(), ledger.clone()).await;
    let run_id = built.start("hi").await.unwrap();
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = built.resume(run_id).await.unwrap_err();
    assert!(matches!(err, KitError::Retries { .. }), "{err}");
    use troupekit_core::store::UsageLedger;
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    (built, run_id, ledger)
}

#[tokio::test]
async fn resume_records_the_cost_a_run_still_owes_after_its_retries_ran_out() {
    use troupekit_core::store::UsageLedger;
    let (built, run_id, ledger) = run_that_owes().await;
    let err = built.resume(run_id).await.unwrap_err();
    assert!(
        matches!(err, KitError::Retries { .. }),
        "an exhausted run is not stepped: {err}"
    );
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        10,
        "the owed reply is charged"
    );
    let err = built.resume(run_id).await.unwrap_err();
    assert!(matches!(err, KitError::Retries { .. }), "{err}");
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        10,
        "and charged once"
    );
}

#[tokio::test]
async fn a_second_graph_resume_for_on_a_run_in_flight_is_pending() {
    let model = Arc::new(FirstCallGated::default());
    let graph = troupekit::Graph::new("g")
        .agent(
            "draft",
            Agent::new("drafter")
                .instructions("Draft.")
                .model("fake/m")
                .model_client(model.clone()),
        )
        .checkpoints(Storage::custom(Arc::new(InMemCheckpoints::default())))
        .build()
        .await
        .unwrap();
    let run_id = graph.start("hi").await.unwrap();
    let first = tokio::spawn({
        let graph = graph.clone();
        async move { graph.resume_for(run_id, LONG).await }
    });
    model.entered.notified().await;
    let second = tokio::time::timeout(Duration::from_secs(5), graph.resume_for(run_id, LONG))
        .await
        .expect("a second graph resume_for waited for the first");
    assert_eq!(second.unwrap(), Progress::Pending { run_id });
    assert_eq!(
        model.calls(),
        1,
        "the second window made the same node's call"
    );
    model.release.notify_one();
    assert_eq!(
        first.await.unwrap().unwrap(),
        Progress::Done("answered".into())
    );
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn resume_for_records_the_cost_a_run_still_owes() {
    use troupekit_core::store::UsageLedger;
    let (built, run_id, ledger) = run_that_owes().await;
    let err = built.resume_for(run_id, LONG).await.unwrap_err();
    assert!(
        matches!(err, KitError::Retries { .. }),
        "an exhausted run is not stepped: {err}"
    );
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        10,
        "the owed reply is charged"
    );
}

#[derive(serde::Deserialize, troupekit::JsonSchema)]
struct PayIn {
    input: String,
}

/// A one-step graph whose tool reports 700 micro-dollars of spend, which
/// the graph records under `user-1` in `ledger`, saving to `store`.
/// Output: the built graph.
async fn paying_graph(
    store: Arc<InMemCheckpoints>,
    ledger: Arc<Downable>,
) -> troupekit::BuiltGraph {
    paying_graph_with(store, ledger, None).await
}

/// `paying_graph` with `retries` tries in a row, when given, in place of
/// the builder's default. Output: the built graph.
async fn paying_graph_with(
    store: Arc<InMemCheckpoints>,
    ledger: Arc<Downable>,
    retries: Option<u32>,
) -> troupekit::BuiltGraph {
    let pay = troupekit_tools::typed_tool(
        "pay",
        "pays for the input",
        |args: PayIn, _ctx| async move {
            let spend = troupekit_core::event::Usage {
                cost_usd_micros: 700,
                ..Default::default()
            };
            Ok(troupekit_tools::ToolOutput::text(args.input).with_usage(spend))
        },
    );
    let graph = troupekit::Graph::new("payer")
        .step("pay", pay)
        .limits(troupekit_agent::Limits {
            user: Some(troupekit_agent::PeriodLimit {
                key: "user-1".into(),
                max_usd_micros: 1_000_000,
            }),
            ..Default::default()
        })
        .ledger(ledger)
        .checkpoints(Storage::custom(store));
    let graph = match retries {
        Some(n) => graph.retries(n),
        None => graph,
    };
    graph.build().await.unwrap()
}

/// A graph run that ends while its tool's spend is refused is not
/// reported done: `resume_for` stays pending while the ledger is down,
/// and once it is back the next window records the spend once and
/// returns the output.
#[tokio::test]
async fn graph_resume_for_is_pending_while_its_spend_is_owed() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    let built = paying_graph(Arc::new(InMemCheckpoints::default()), ledger.clone()).await;
    let run_id = built.start("hi").await.unwrap();
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let progress = built
        .resume_for(run_id, Duration::from_millis(200))
        .await
        .unwrap();
    assert!(
        matches!(progress, Progress::Pending { .. }),
        "an owing run is not done: {progress:?}"
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let progress = built.resume_for(run_id, LONG).await.unwrap();
    assert!(matches!(progress, Progress::Done(_)), "{progress:?}");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    let again = built.resume_for(run_id, LONG).await.unwrap();
    assert!(matches!(again, Progress::Done(_)), "{again:?}");
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
}

/// A graph `run` whose ledger refuses the tool's spend, the retry at the
/// end of that step and the ending step's try returns only after a later
/// try records it, so the caller never gets an output whose cost is
/// outside the ledger.
#[tokio::test]
async fn graph_run_returns_after_its_owed_spend_is_recorded() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    *ledger.refusals.lock().unwrap() = 3;
    let built = paying_graph(Arc::new(InMemCheckpoints::default()), ledger.clone()).await;
    let report = built.run_with("hi").await.unwrap();
    assert_eq!(report.output(), &serde_json::json!("hi"));
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "the owed spend is recorded before the run returns"
    );
}
/// A graph `run_with` whose tool's 700 the ledger refuses past the retry
/// cap fails with `Retries` naming the run, the key and the amount, and a
/// later `resume_for`, once the ledger is back, records the 700 once.
#[tokio::test]
async fn graph_run_with_names_the_debt_it_still_owes_when_its_tries_run_out() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let built = paying_graph_with(
        Arc::new(InMemCheckpoints::default()),
        ledger.clone(),
        Some(0),
    )
    .await;
    let err = built.run_with("hi").await.unwrap_err();
    let KitError::Retries {
        run_id, last_error, ..
    } = err
    else {
        panic!("expected Retries, got {err}");
    };
    assert!(last_error.starts_with("usage ledger: "), "{last_error}");
    assert!(last_error.contains(&run_id.to_string()), "{last_error}");
    assert!(last_error.contains("user-1 700 micro-USD"), "{last_error}");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let progress = built.resume_for(run_id, LONG).await.unwrap();
    assert!(matches!(progress, Progress::Done(_)), "{progress:?}");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    let again = built.resume_for(run_id, LONG).await.unwrap();
    assert!(matches!(again, Progress::Done(_)), "{again:?}");
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
}
