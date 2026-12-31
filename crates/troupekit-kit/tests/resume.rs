use crate::common::*;
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit::{Agent, BuiltAgent, KitError, Progress, Storage};
use troupekit_agent::{InMemoryLedger, Limits, PeriodLimit};
use troupekit_core::error::{CoreError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::{Checkpoint, CheckpointStore, UsageLedger};
use troupekit_graph::testing::{FnModel, text_reply};

const WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Kept {
    inner: InMemCheckpoints,
    saves: AtomicUsize,
    reads_left: Mutex<Option<usize>>,
    broken: AtomicBool,
}

#[async_trait]
impl CheckpointStore for Kept {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        self.inner.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        if let Some(left) = self.reads_left.lock().unwrap().as_mut() {
            if *left == 0 {
                return Ok(None);
            }
            *left -= 1;
        }
        let found = self.inner.latest(run_id).await?;
        Ok(found.map(|mut cp| {
            if self.broken.load(Ordering::SeqCst) {
                cp.state = serde_json::json!({});
            }
            cp
        }))
    }
}

#[derive(Default)]
struct Refusing {
    inner: InMemoryLedger,
    down: AtomicBool,
}

#[async_trait]
impl UsageLedger for Refusing {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }
}

fn counting() -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", |_req| text_reply("counted", 10)))
}

fn named(name: &str, store: &Arc<Kept>, model: &Arc<FnModel>) -> Agent {
    Agent::new(name)
        .instructions("Answer.")
        .model("fake/m")
        .model_client(model.clone())
        .checkpoints(Storage::custom(store.clone()))
}

fn priced(agent: Agent) -> Agent {
    agent.price(troupekit_providers::Price {
        input_usd_micros_per_mtok: 1_000_000,
        ..troupekit_providers::Price::FREE
    })
}

fn user_cap(max_usd_micros: u64) -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: "user-1".into(),
            max_usd_micros,
        }),
        ..Default::default()
    }
}

async fn under_persona_budget(store: &Arc<Kept>, model: &Arc<FnModel>) -> BuiltAgent {
    let persona = "name = \"counter\"\ndisplay_name = \"Counter\"\nrole = \"Counts.\"\ngoal = \"Count.\"\nmodel = \"fake/m\"\ninstructions = \"Answer.\"\n\
                   [budget]\nrun_usd = 0.000001\n";
    priced(
        Agent::from_toml(persona)
            .model_client(model.clone())
            .checkpoints(Storage::custom(store.clone())),
    )
    .build()
    .await
    .unwrap()
}

async fn both_errors(agent: &BuiltAgent, run_id: RunId) -> [KitError; 2] {
    let resumed = agent.resume(run_id).await.unwrap_err();
    let windowed = agent.resume_for(run_id, WINDOW).await.unwrap_err();
    [resumed, windowed]
}

#[tokio::test]
async fn another_agents_run_is_refused_before_anything_of_it_is_used() {
    let store = Arc::new(Kept::default());
    let ledger = Arc::new(Refusing::default());
    let payer = priced(named("payer", &store, &counting()))
        .limits(user_cap(1_000_000))
        .ledger(ledger.clone())
        .retries(0)
        .build()
        .await
        .unwrap();
    let run_id = payer.start("hello").await.unwrap();
    ledger.down.store(true, Ordering::SeqCst);
    let owing = payer.resume(run_id).await.unwrap_err();
    assert!(matches!(owing, KitError::Retries { .. }), "{owing:?}");
    let saves = store.saves.load(Ordering::SeqCst);
    let model = counting();
    let others = Arc::new(InMemoryLedger::default());
    let other = named("other", &store, &model)
        .limits(user_cap(1_000_000))
        .ledger(others.clone())
        .retries(0)
        .build()
        .await
        .unwrap();
    for err in both_errors(&other, run_id).await {
        assert!(matches!(err, KitError::Config { .. }), "{err:?}");
        assert_eq!(
            err.to_string(),
            format!(
                "agent `other`: run {run_id} was started by agent `payer`; resume it with that agent"
            )
        );
    }
    assert_eq!(model.calls(), 0);
    assert_eq!(store.saves.load(Ordering::SeqCst), saves);
    assert_eq!(others.period_total("user-1").await.unwrap(), 0);
}

#[tokio::test]
async fn an_unknown_or_vanished_run_is_refused_by_name() {
    let store = Arc::new(Kept::default());
    let model = counting();
    let agent = named("counter", &store, &model).build().await.unwrap();
    let missing = |id| format!("agent `counter`: no checkpoint for run {id}");
    let unknown = RunId::new();
    for err in both_errors(&agent, unknown).await {
        assert_eq!(err.to_string(), missing(unknown));
    }
    let run_id = agent.start("hello").await.unwrap();
    *store.reads_left.lock().unwrap() = Some(1);
    let err = agent.resume(run_id).await.unwrap_err();
    assert_eq!(err.to_string(), missing(run_id));
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn a_checkpoint_that_cannot_be_restored_is_an_agent_error() {
    let store = Arc::new(Kept::default());
    let model = counting();
    let agent = named("counter", &store, &model).build().await.unwrap();
    let run_id = agent.start("hello").await.unwrap();
    store.broken.store(true, Ordering::SeqCst);
    let [resumed, windowed] = both_errors(&agent, run_id).await;
    assert!(matches!(resumed, KitError::Agent(_)), "{resumed:?}");
    assert!(matches!(windowed, KitError::Agent(_)), "{windowed:?}");
    assert_eq!(resumed.to_string(), windowed.to_string());
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn the_persona_budget_caps_a_run_started_without_it() {
    let store = Arc::new(Kept::default());
    let model = counting();
    let loose = priced(named("counter", &store, &model))
        .build()
        .await
        .unwrap();
    let strict = under_persona_budget(&store, &model).await;
    let resumed = loose.start("hello").await.unwrap();
    let err = strict.resume(resumed).await.unwrap_err();
    assert!(matches!(err, KitError::Paused { .. }), "{err:?}");
    let windowed = loose.start("hello").await.unwrap();
    let err = strict.resume_for(windowed, WINDOW).await.unwrap_err();
    assert!(matches!(err, KitError::Paused { .. }), "{err:?}");
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn a_looser_agent_never_loosens_a_kept_run() {
    let store = Arc::new(Kept::default());
    let model = counting();
    let strict = under_persona_budget(&store, &model).await;
    let loose = priced(named("counter", &store, &model))
        .build()
        .await
        .unwrap();
    let resumed = strict.start("hello").await.unwrap();
    let err = loose.resume(resumed).await.unwrap_err();
    assert!(matches!(err, KitError::Paused { .. }), "{err:?}");
    let windowed = strict.start("hello").await.unwrap();
    let err = loose.resume_for(windowed, WINDOW).await.unwrap_err();
    assert!(matches!(err, KitError::Paused { .. }), "{err:?}");
    assert_eq!(model.calls(), 0);
}

#[tokio::test]
async fn a_done_run_repeats_its_answer_without_a_model_call() {
    let store = Arc::new(Kept::default());
    let model = counting();
    let agent = named("counter", &store, &model).build().await.unwrap();
    let run_id = agent.start("hello").await.unwrap();
    assert_eq!(agent.resume(run_id).await.unwrap(), "counted");
    assert_eq!(agent.resume(run_id).await.unwrap(), "counted");
    let windowed = agent.resume_for(run_id, Duration::ZERO).await.unwrap();
    assert!(
        matches!(&windowed, Progress::Done(text) if text == "counted"),
        "{windowed:?}"
    );
    assert_eq!(model.calls(), 1);
}

async fn assert_repeats_its_error(agent: &BuiltAgent, is_wanted: fn(&KitError) -> bool) {
    let run_id = agent.start("hello").await.unwrap();
    let first = agent.resume(run_id).await.unwrap_err();
    assert!(is_wanted(&first), "{first:?}");
    for again in both_errors(agent, run_id).await {
        assert!(is_wanted(&again), "{again:?}");
        assert_eq!(again.to_string(), first.to_string());
    }
}

#[tokio::test]
async fn a_failed_or_paused_run_repeats_its_error_without_a_model_call() {
    let store = Arc::new(Kept::default());
    let model = failing_model(ProviderErrorKind::Auth);
    let agent = named("counter", &store, &model).build().await.unwrap();
    assert_repeats_its_error(&agent, |e| matches!(e, KitError::Failed { .. })).await;
    assert_eq!(model.calls(), 1);
    let model = failing_model(ProviderErrorKind::Host);
    let agent = named("counter", &store, &model).build().await.unwrap();
    assert_repeats_its_error(&agent, |e| matches!(e, KitError::HostFailed { .. })).await;
    assert_eq!(model.calls(), 1);
    let model = counting();
    let agent = under_persona_budget(&store, &model).await;
    assert_repeats_its_error(&agent, |e| matches!(e, KitError::Paused { .. })).await;
    assert_eq!(model.calls(), 0);
}
