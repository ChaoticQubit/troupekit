use crate::run::{PRICE, ask, persona, text};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit_agent::budget::{estimate_calls, reserved_in_process};
use troupekit_agent::io::SimpleIo;
use troupekit_agent::run::{AgentRun, StepOutcome};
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
    released: Mutex<Vec<u64>>,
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

    fn assert_each_hold_released_once(&self) {
        let made = self.next.load(Ordering::SeqCst);
        if self.store_holds {
            assert!(made > 0, "a store-hold run takes at least one hold");
        }
        let released = self.released.lock().unwrap().clone();
        for id in 1..=made {
            let count = released.iter().filter(|r| **r == id).count();
            assert_eq!(count, 1, "hold {id} released {count} times: {released:?}");
        }
        assert_eq!(released.len() as u64, made, "{released:?}");
    }

    async fn maybe_hang(&self) {
        if self.hang_after_commit.swap(false, Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }
}

#[async_trait]
impl UsageLedger for Ledger {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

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

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.released.lock().unwrap().push(id);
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
    capped(1_000_000)
}

fn capped(max_usd_micros: u64) -> Limits {
    Limits {
        scope: Some(PeriodLimit {
            key: KEY.into(),
            max_usd_micros,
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
    ledger.assert_each_hold_released_once();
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
    ledger.assert_each_hold_released_once();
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
    ledger.assert_each_hold_released_once();
}

#[tokio::test]
async fn a_step_dropped_after_the_model_returned_but_before_the_bill_landed_bills_once() {
    dropped_after_return_bills_once(Ledger::plain()).await;
}

#[tokio::test]
async fn a_step_dropped_after_the_model_returned_on_a_store_hold_bills_once() {
    dropped_after_return_bills_once(Ledger::holding()).await;
}

#[tokio::test]
async fn a_dropped_step_is_owed_and_settled_by_owes_then_settle() {
    let ledger = Ledger::plain();
    let model = HangsFirst::new();
    let io = io_with(model.clone(), ledger.clone());
    let mut run = new_run(&io).await;
    drop_step(&mut run, &io).await;
    let estimate = estimate_calls(&model.request(), &PRICE, 0);
    assert!(run.owes(), "the dropped call is owed");
    let owed = run.owed();
    assert_eq!(owed.len(), 1, "{owed:?}");
    assert_eq!(owed[0].1.cost_usd_micros, estimate);
    let entries = run.owed_entries();
    assert_eq!(entries.len(), 1);
    assert!(run.owes(), "reading the debt leaves it owed");
    assert_eq!(ledger.cost(), 0);
    if run.owes() {
        run.settle_owed(&io).await.unwrap();
    }
    assert_eq!(ledger.cost(), estimate);
    assert!(!run.owes());
    assert_eq!(reserved_in_process(&*ledger, KEY), 0);
}

#[tokio::test]
async fn taking_the_debt_of_a_dropped_step_hands_on_the_estimate() {
    for with_holds in [false, true] {
        let ledger = Ledger::plain();
        let model = HangsFirst::new();
        let io = io_with(model.clone(), ledger.clone());
        let mut run = new_run(&io).await;
        drop_step(&mut run, &io).await;
        let estimate = estimate_calls(&model.request(), &PRICE, 0);
        let taken = if with_holds {
            let (owed, holds) = run.take_owed_with_holds();
            assert_eq!(
                reserved_in_process(&*ledger, KEY),
                estimate,
                "the taken debt stays held"
            );
            drop(holds);
            owed
        } else {
            run.take_owed()
        };
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(taken[0].1.cost_usd_micros, estimate);
        assert!(!run.owes());
    }
    let ledger = Ledger::plain();
    let model = HangsFirst::new();
    let io = io_with(model.clone(), ledger.clone());
    let mut run = new_run(&io).await;
    drop_step(&mut run, &io).await;
    let estimate = estimate_calls(&model.request(), &PRICE, 0);
    let (entries, _holds) = run.take_owed_entries_with_holds();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].usage.cost_usd_micros, estimate);
    assert!(!run.owes());
}

#[tokio::test]
async fn a_dropped_steps_reservation_still_counts_against_a_shared_cap() {
    let ledger = Ledger::plain();
    let model_a = HangsFirst::new();
    let io_a = io_with(model_a.clone(), ledger.clone());
    let mut probe = new_run(&io_a).await;
    drop_step(&mut probe, &io_a).await;
    let estimate = estimate_calls(&model_a.request(), &PRICE, 0);
    assert!(estimate > 0);
    drop(probe);
    let ledger = Ledger::plain();
    let model_a = HangsFirst::new();
    let io_a = io_with(model_a.clone(), ledger.clone());
    let cap = estimate + estimate / 2;
    let mut a = AgentRun::new(&persona(""), ask(), capped(cap), &io_a)
        .await
        .unwrap();
    drop_step(&mut a, &io_a).await;
    assert_eq!(
        reserved_in_process(&*ledger, KEY),
        estimate,
        "the dropped call is still held"
    );
    let io_b = io_with(HangsFirst::new(), ledger.clone());
    let mut b = AgentRun::new(&persona(""), ask(), capped(cap), &io_b)
        .await
        .unwrap();
    assert!(
        matches!(b.step(&io_b).await, StepOutcome::Paused(_)),
        "the second run sees the first run's estimate as held"
    );
    a.settle_owed(&io_a).await.unwrap();
    assert_eq!(reserved_in_process(&*ledger, KEY), 0);
    assert_eq!(ledger.cost(), estimate);
}

const OTHER_KEY: &str = "goal:2";

async fn dropped_call_billed_under_admission_keys(ledger: Arc<Ledger>) {
    let model = HangsFirst::new();
    let io = io_with(model.clone(), ledger.clone());
    let mut run = new_run(&io).await;
    drop_step(&mut run, &io).await;
    let estimate = estimate_calls(&model.request(), &PRICE, 0);
    assert!(estimate > 0);
    run.tighten(&Limits {
        scope: Some(PeriodLimit {
            key: OTHER_KEY.into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    });
    let owed = run.owed();
    assert_eq!(owed.len(), 1, "{owed:?}");
    assert_eq!(owed[0].0, KEY, "the debt names the admission key");
    run.settle_owed(&io).await.unwrap();
    assert_eq!(ledger.inner.usage(KEY).cost_usd_micros, estimate);
    assert_eq!(ledger.inner.usage(OTHER_KEY).cost_usd_micros, 0);
    assert_eq!(reserved_in_process(&*ledger, KEY), 0);
    assert_eq!(reserved_in_process(&*ledger, OTHER_KEY), 0);
    ledger.assert_each_hold_released_once();
}

#[tokio::test]
async fn a_dropped_call_is_billed_under_the_keys_it_was_admitted_with() {
    dropped_call_billed_under_admission_keys(Ledger::plain()).await;
}

#[tokio::test]
async fn a_dropped_call_is_billed_under_its_admission_keys_on_a_store_hold() {
    dropped_call_billed_under_admission_keys(Ledger::holding()).await;
}

#[tokio::test]
async fn a_fork_of_a_run_with_a_dropped_call_keeps_its_cost_in_the_child_usage() {
    for ledger in [Ledger::plain(), Ledger::holding()] {
        let model = HangsFirst::new();
        let io = io_with(model.clone(), ledger.clone());
        let mut run = new_run(&io).await;
        drop_step(&mut run, &io).await;
        let estimate = estimate_calls(&model.request(), &PRICE, 0);
        assert!(estimate > 0);
        let child = run.fork();
        let from_checkpoint = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
        assert_eq!(child.usage().cost_usd_micros, estimate);
        assert_eq!(child.usage(), from_checkpoint.usage());
        assert!(!child.owes(), "the child owes nothing");
        assert!(run.owes(), "the parent still owes the call");
        run.settle_owed(&io).await.unwrap();
        assert!(!run.owes());
        assert_eq!(run.usage().cost_usd_micros, estimate);
        assert_eq!(ledger.cost(), estimate, "the ledger took one estimate");
        ledger.assert_each_hold_released_once();
    }
}

#[tokio::test]
async fn a_fork_of_a_run_with_a_dropped_call_is_refused_past_the_run_cap() {
    let model = HangsFirst::new();
    let io = io_with(model.clone(), Ledger::plain());
    let mut probe = new_run(&io).await;
    drop_step(&mut probe, &io).await;
    let estimate = estimate_calls(&model.request(), &PRICE, 0);
    drop(probe);
    let model = HangsFirst::new();
    let io = io_with(model.clone(), Ledger::plain());
    let limits = Limits {
        run: Some(estimate + estimate / 2),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(""), ask(), limits, &io)
        .await
        .unwrap();
    drop_step(&mut run, &io).await;
    let mut child = run.fork();
    assert!(
        matches!(child.step(&io).await, StepOutcome::Paused(_)),
        "the dropped call's estimate counts against the child's run cap"
    );
}
