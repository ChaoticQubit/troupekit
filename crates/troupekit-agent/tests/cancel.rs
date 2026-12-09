use crate::run::{PRICE, ask, persona, text};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit_agent::budget::estimate_calls;
use troupekit_agent::io::SimpleIo;
use troupekit_agent::run::AgentRun;
use troupekit_agent::{InMemoryLedger, Limits, PeriodLimit, UsageLedger};
use troupekit_core::clock::FixedClock;
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::store::Hold;
use troupekit_providers::{CompletionRequest, CompletionResponse, Model};
use troupekit_tools::ToolRegistry;

const KEY: &str = "goal:1";

/// A model whose first call never returns and whose later calls are
/// refused with a bad request, which bills nothing; `seen` keeps the
/// first request.
struct HangsFirst {
    first: AtomicBool,
    seen: Mutex<Option<CompletionRequest>>,
}

impl HangsFirst {
    fn new() -> Arc<HangsFirst> {
        Arc::new(HangsFirst {
            first: AtomicBool::new(true),
            seen: Mutex::new(None),
        })
    }

    fn request(&self) -> CompletionRequest {
        self.seen.lock().unwrap().clone().expect("a call was made")
    }
}

#[async_trait]
impl Model for HangsFirst {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if self.first.swap(false, Ordering::SeqCst) {
            *self.seen.lock().unwrap() = Some(req.clone());
            std::future::pending::<()>().await;
        }
        Err(ProviderError::new(ProviderErrorKind::BadRequest, "refused"))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d troupekit_providers::Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

/// A ledger that keeps its holds in a store, as SQLite does: `hold` gives
/// an id and `record_held` counts a key once per hold, released or not.
/// With `hang_after_commit`, the first write of either kind lands and then
/// never returns, as a commit whose caller was cancelled.
#[derive(Default)]
struct Ledger {
    inner: InMemoryLedger,
    store_holds: bool,
    hang_after_commit: AtomicBool,
    next: AtomicU64,
    open: Mutex<HashMap<u64, Vec<String>>>,
}

impl Ledger {
    fn plain() -> Arc<Ledger> {
        Arc::new(Ledger::default())
    }

    fn holding() -> Arc<Ledger> {
        Arc::new(Ledger {
            store_holds: true,
            ..Ledger::default()
        })
    }

    fn cost(&self) -> u64 {
        self.inner.usage(KEY).cost_usd_micros
    }

    async fn maybe_hang(&self) {
        if self.hang_after_commit.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl UsageLedger for Ledger {
    fn records_held_once(&self) -> bool {
        self.store_holds
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.inner.record(key, usage).await?;
        self.maybe_hang().await;
        Ok(())
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.inner.record_once(key, usage, op).await?;
        self.maybe_hang().await;
        Ok(())
    }

    async fn hold(&self, caps: &[(&str, u64)], _amount: u64) -> Result<Hold, CoreError> {
        if !self.store_holds {
            return Ok(Hold::Unsupported);
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let keys = caps.iter().map(|(k, _)| (*k).to_owned()).collect();
        self.open.lock().unwrap().insert(id, keys);
        Ok(Hold::Held(id))
    }

    async fn release(&self, _id: u64) -> Result<(), CoreError> {
        Ok(())
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        {
            let mut open = self.open.lock().unwrap();
            if let Some(keys) = open.get_mut(&hold) {
                let Some(at) = keys.iter().position(|k| k == key) else {
                    return Ok(());
                };
                keys.remove(at);
            }
        }
        self.record(key, usage).await
    }
}

fn limits() -> Limits {
    Limits {
        scope: Some(PeriodLimit {
            key: KEY.into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    }
}

fn io_with(model: Arc<dyn Model>, ledger: Arc<Ledger>) -> SimpleIo {
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    io.ledger = ledger;
    io.clock = Arc::new(FixedClock::new(1_000));
    io
}

async fn new_run(io: &SimpleIo) -> AgentRun {
    AgentRun::new(&persona(""), ask(), limits(), io)
        .await
        .unwrap()
}

/// Steps `run` once and drops the step future after 50 ms, as a host
/// timeout does.
async fn drop_step(run: &mut AgentRun, io: &SimpleIo) {
    let cut = tokio::time::timeout(Duration::from_millis(50), run.step(io)).await;
    assert!(cut.is_err(), "the step was cut, not finished");
}

fn saved_owed(run: &AgentRun) -> Vec<Vec<Value>> {
    let state = run.checkpoint().state;
    let owed = state["unrecorded"].as_array().cloned().unwrap_or_default();
    owed.into_iter()
        .map(|e| e.as_array().expect("an owed entry is a list").clone())
        .collect()
}

async fn dropped_in_model_call_bills_estimate_once(ledger: Arc<Ledger>) {
    let model = HangsFirst::new();
    let io = io_with(model.clone(), ledger.clone());
    let mut run = new_run(&io).await;
    drop_step(&mut run, &io).await;
    assert_eq!(ledger.cost(), 0, "nothing is recorded before the next step");
    let estimate = estimate_calls(&model.request(), &PRICE, 0);
    assert!(estimate > 0);
    for _ in 0..2 {
        let _ = run.step(&io).await;
    }
    assert_eq!(ledger.cost(), estimate);
    assert_eq!(run.usage().cost_usd_micros, estimate);
    assert!(!run.owes());
}

#[tokio::test]
async fn a_step_dropped_in_its_model_call_bills_the_estimate_exactly_once() {
    dropped_in_model_call_bills_estimate_once(Ledger::plain()).await;
}

#[tokio::test]
async fn a_step_dropped_in_its_model_call_bills_the_estimate_exactly_once_on_a_store_hold() {
    dropped_in_model_call_bills_estimate_once(Ledger::holding()).await;
}

async fn checkpoint_saves_the_estimate(ledger: Arc<Ledger>, entry_len: usize) {
    let model = HangsFirst::new();
    let io = io_with(model.clone(), ledger.clone());
    let mut run = new_run(&io).await;
    drop_step(&mut run, &io).await;
    let estimate = estimate_calls(&model.request(), &PRICE, 0);
    let saved = saved_owed(&run);
    assert_eq!(saved.len(), 1, "one key, one owed entry: {saved:?}");
    assert_eq!(saved[0].len(), entry_len, "{saved:?}");
    assert_eq!(saved[0][0], KEY);
    assert_eq!(saved[0][1]["cost_usd_micros"], estimate);
    let mut restored = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert!(restored.owes());
    assert_eq!(restored.usage().cost_usd_micros, estimate);
    restored.settle_owed(&io).await.unwrap();
    assert_eq!(ledger.cost(), estimate);
    let _ = run.step(&io).await;
    let _ = run.step(&io).await;
    assert_eq!(ledger.cost(), estimate, "the original adds nothing more");
}

#[tokio::test]
async fn a_checkpoint_after_a_dropped_model_call_saves_the_estimate() {
    checkpoint_saves_the_estimate(Ledger::plain(), 5).await;
}

#[tokio::test]
async fn a_checkpoint_after_a_dropped_model_call_saves_the_estimate_on_a_store_hold() {
    checkpoint_saves_the_estimate(Ledger::holding(), 4).await;
}

async fn dropped_after_return_bills_once(ledger: Arc<Ledger>) {
    let model = crate::run::FakeModel::new(vec![text("hello")]);
    let io = io_with(model, ledger.clone());
    let mut run = new_run(&io).await;
    ledger.hang_after_commit.store(true, Ordering::SeqCst);
    drop_step(&mut run, &io).await;
    assert_eq!(ledger.cost(), 20, "the reply's bill landed before the cut");
    let _ = run.step(&io).await;
    let _ = run.step(&io).await;
    assert_eq!(ledger.cost(), 20, "the estimate is not billed on top");
    assert_eq!(run.usage().cost_usd_micros, 20);
}

#[tokio::test]
async fn a_step_dropped_after_the_model_returned_but_before_the_bill_landed_bills_once() {
    dropped_after_return_bills_once(Ledger::plain()).await;
}

#[tokio::test]
async fn a_step_dropped_after_the_model_returned_on_a_store_hold_bills_once() {
    dropped_after_return_bills_once(Ledger::holding()).await;
}
