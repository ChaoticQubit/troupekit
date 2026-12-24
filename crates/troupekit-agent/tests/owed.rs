use crate::run::{DownLedger, FakeModel, PRICE, Q, calls, persona, setup, step_to_end, text};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_agent::io::SimpleIo;
use troupekit_agent::{
    AgentRun, AgentTool, DelegateSettings, InMemoryLedger, Limits, PeriodLimit, Persona,
};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::message::{Message, Role};
use troupekit_core::store::UsageLedger;
use troupekit_core::tool::ToolSpec;
use troupekit_tools::{
    OwedEntry, Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, typed_tool,
};

/// A ledger whose record number `fail_at`, counted from 1, fails once
/// with a store error; every other record reaches the in-memory totals.
struct FailsOnce {
    inner: InMemoryLedger,
    fail_at: usize,
    seen: AtomicUsize,
}

impl FailsOnce {
    fn new(fail_at: usize) -> Arc<FailsOnce> {
        Arc::new(FailsOnce {
            inner: InMemoryLedger::default(),
            fail_at,
            seen: AtomicUsize::new(0),
        })
    }

    fn cost(&self, key: &str) -> u64 {
        self.inner.usage(key).cost_usd_micros
    }
}

#[async_trait]
impl UsageLedger for FailsOnce {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_at {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }
}

/// A model reply that calls member tool `name` with call id `id` and the
/// `task` argument an `AgentTool` requires; `calls` sends only `q`, which
/// an `AgentTool` refuses, so its member would never run.
/// Input: the call id and tool name. Output: the reply.
fn ask_member(id: &str, name: &str) -> crate::run::Reply {
    crate::delegate::tool_call(id, name, json!({"task": "Go"}))
}

/// Checks that every saved owed entry carries its spend time, the timed
/// form a run saves since 82fa7103 when the time is known, and drops it.
/// Input: a saved `unrecorded` list. Output: the entries as (key, usage,
/// hold), for an exact comparison.
fn spent_at_known(saved: serde_json::Value) -> serde_json::Value {
    let entries = saved.as_array().expect("unrecorded is a list");
    let short: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            let e = e.as_array().expect("an owed entry is a list");
            assert_eq!(e.len(), 4, "the entry is saved with its spend time: {e:?}");
            assert!(
                e[3].as_i64().is_some_and(|ms| ms > 0),
                "the spend time is Unix ms: {e:?}"
            );
            serde_json::Value::Array(e[..3].to_vec())
        })
        .collect();
    serde_json::Value::Array(short)
}

fn goal() -> Limits {
    Limits {
        scope: Some(PeriodLimit {
            key: "goal:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    }
}

fn helper() -> Persona {
    let text = "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
                instructions = 'Answer it.'\nmodel = 'fake/m'\n";
    Persona::parse("test/helper.toml", text).unwrap()
}

/// Steps `run` through one tool turn: the model call that asks for the
/// tools, then the step that runs them, since a run starts at its model
/// call and runs tools on the next step. Both steps continue.
/// Input: the run and its io. Output: none.
async fn tool_turn(run: &mut AgentRun, io: &dyn troupekit_agent::io::AgentIo) {
    for _ in 0..2 {
        assert_eq!(run.step(io).await, troupekit_agent::StepOutcome::Continue);
    }
}

/// The member records its first call, the ledger refuses its second, and
/// the member stops owing that one. The caller must record only the owed
/// call under the shared key, never the member's whole usage again.
#[tokio::test]
async fn a_member_hands_over_only_what_it_owes_on_a_shared_key() {
    let ledger = FailsOnce::new(3);
    let mut leader = setup(vec![ask_member("c1", "helper"), text("done")], PRICE);
    leader.io.ledger = ledger.clone();
    let member_model = FakeModel::new(vec![calls(&[("m1", "nope")]), text("member answer")]);
    let mut member_io =
        SimpleIo::new(ToolRegistry::new()).with_model("fake/m", member_model, PRICE);
    member_io.ledger = ledger.clone();
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default(),
    )
    .unwrap();
    leader.io.tools.register(Arc::new(tool)).unwrap();
    let mut run = AgentRun::new(
        &persona("tools = ['helper']"),
        vec![Message::text(Role::User, "Plan it")],
        goal(),
        &leader.io,
    )
    .await
    .unwrap();
    step_to_end(&mut run, &leader.io).await;
    assert!(!run.owes());
    assert_eq!(
        ledger.cost("goal:1"),
        run.usage().cost_usd_micros,
        "the member's recorded call was charged to the shared key twice"
    );
}

/// A ledger whose `fail_at`-th write of either kind, counted from 1, lands
/// and then returns a store error, as a commit whose reply was lost does;
/// `record_once` keeps the inner dedupe per op and key, or with `dedupe`
/// off is the trait default, which records again.
struct LandsThenFails {
    inner: InMemoryLedger,
    fail_at: usize,
    seen: AtomicUsize,
    dedupe: bool,
}

impl LandsThenFails {
    fn lost(&self) -> Result<(), CoreError> {
        if self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_at {
            return Err(CoreError::Store("connection reset".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl UsageLedger for LandsThenFails {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.inner.record(key, usage).await?;
        self.lost()
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        if !self.dedupe {
            return self.record(key, usage).await;
        }
        self.inner.record_once(key, usage, op).await?;
        self.lost()
    }
}

/// The member's second call is recorded but the ledger's reply is lost, so
/// the member still owes it and hands it over. The caller records it under
/// the member's call op, so the ledger counts it once, never twice.
#[tokio::test]
async fn a_handed_debt_whose_record_landed_counts_once() {
    let ledger = Arc::new(LandsThenFails {
        inner: InMemoryLedger::default(),
        fail_at: 3,
        seen: AtomicUsize::new(0),
        dedupe: true,
    });
    let mut leader = setup(vec![ask_member("c1", "helper"), text("done")], PRICE);
    leader.io.ledger = ledger.clone();
    let member_model = FakeModel::new(vec![calls(&[("m1", "nope")]), text("member answer")]);
    let mut member_io =
        SimpleIo::new(ToolRegistry::new()).with_model("fake/m", member_model, PRICE);
    member_io.ledger = ledger.clone();
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default(),
    )
    .unwrap();
    leader.io.tools.register(Arc::new(tool)).unwrap();
    let mut run = AgentRun::new(
        &persona("tools = ['helper']"),
        vec![Message::text(Role::User, "Plan it")],
        goal(),
        &leader.io,
    )
    .await
    .unwrap();
    step_to_end(&mut run, &leader.io).await;
    assert!(!run.owes());
    assert!(
        ledger.seen.load(Ordering::SeqCst) > 3,
        "the lost write was retried"
    );
    assert_eq!(
        ledger.inner.usage("goal:1").cost_usd_micros,
        run.usage().cost_usd_micros,
        "the member's landed call was recorded again by the caller"
    );
}

/// A tool reports spend and the ledger refuses it once. The run keeps the
/// spend owed and records it on its next step, instead of failing and
/// losing it.
#[tokio::test]
async fn tool_spend_the_ledger_refuses_is_kept_owed() {
    let ledger = FailsOnce::new(2);
    let mut s = setup(vec![calls(&[("c1", "spend")]), text("done")], PRICE);
    s.io.ledger = ledger.clone();
    let spend = Usage {
        cost_usd_micros: 30,
        ..Usage::default()
    };
    s.io.tools
        .register(Arc::new(typed_tool(
            "spend",
            "test tool",
            move |_: Q, _: ToolContext| async move { Ok(ToolOutput::text("ok").with_usage(spend)) },
        )))
        .unwrap();
    let mut run = AgentRun::new(
        &persona("tools = ['spend']"),
        vec![Message::text(Role::User, "Go")],
        goal(),
        &s.io,
    )
    .await
    .unwrap();
    let out = step_to_end(&mut run, &s.io).await;
    assert_eq!(
        out,
        troupekit_agent::StepOutcome::Done(json!("done")),
        "{out:?}"
    );
    assert!(!run.owes());
    assert_eq!(
        ledger.cost("goal:1"),
        run.usage().cost_usd_micros,
        "the refused tool spend never reached the ledger"
    );
}

/// A stored member whose ledger refuses every record still owes when it
/// returns, hands its debt over and is saved without it, so a later
/// restore of the member never records it a second time.
#[tokio::test]
async fn a_stored_member_is_saved_without_the_debt_it_hands_over() {
    let ledger = Arc::new(DownLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    let model = FakeModel::new(vec![text("member answer")]);
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    let store = Arc::new(troupekit_core::inmem::InMemCheckpoints::default());
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default().with_store(store.clone()),
    )
    .unwrap();
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0)
        .with_ledger(
            troupekit_core::store::LedgerId::of(ledger.as_ref()),
            vec!["goal:1".into()],
        )
        .with_periods(goal().scope, None);
    let out = troupekit_tools::Tool::call(&tool, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    assert_eq!(out.recorded_keys, ["goal:1"]);
    assert_eq!(
        owed_tuples(&out),
        [("goal:1".to_string(), out.usage, None)],
        "the stored member kept the debt instead of handing it over"
    );
    let body: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    let id = body["member_run_id"].as_str().unwrap().parse().unwrap();
    let cp = troupekit_core::store::CheckpointStore::latest(store.as_ref(), id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !AgentRun::from_checkpoint(&cp).unwrap().owes(),
        "the saved member still owes what it handed over"
    );
    assert_eq!(ledger.inner.usage("goal:1").cost_usd_micros, 0);
}

/// A ledger with store holds that refuses every record while `down` is set,
/// which taking hold number `down_at_hold` sets, and every record under a
/// key in `refused`, and logs each hold it is asked to release, so a test
/// sees which holds a run ends. Holds behave as the SQLite store's:
/// `record_held` ends the key's hold and counts at most once per key, and
/// a released hold keeps what it recorded.
#[derive(Default)]
struct Holding {
    inner: InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
    refused: std::sync::Mutex<Vec<String>>,
    next: std::sync::atomic::AtomicU64,
    down_at_hold: std::sync::atomic::AtomicU64,
    released: std::sync::Mutex<Vec<u64>>,
    holds: std::sync::Mutex<std::collections::HashMap<u64, HeldRow>>,
}

/// One hold of `Holding`: its amount, the keys it still holds, and
/// whether it was released.
struct HeldRow {
    amount: u64,
    keys: Vec<String>,
    ended: bool,
}

impl Holding {
    fn released(&self) -> Vec<u64> {
        self.released.lock().unwrap().clone()
    }

    fn cost(&self, key: &str) -> u64 {
        self.inner.usage(key).cost_usd_micros
    }

    /// Ends every hold as its expiry would: the rows stay, holding
    /// nothing, and still remember the keys they recorded.
    fn expire_all(&self) {
        for h in self.holds.lock().unwrap().values_mut() {
            h.ended = true;
        }
    }

    fn refuses(&self, key: &str) -> bool {
        let refused = self.refused.lock().unwrap().iter().any(|k| k == key);
        refused || self.down.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl UsageLedger for Holding {
    fn records_held_once(&self) -> bool {
        true
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.refuses(key) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, CoreError> {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        if id == self.down_at_hold.load(Ordering::SeqCst) {
            self.down.store(true, Ordering::SeqCst);
        }
        let keys = caps.iter().map(|(k, _)| k.to_string()).collect();
        let row = HeldRow {
            amount,
            keys,
            ended: false,
        };
        self.holds.lock().unwrap().insert(id, row);
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        let holds = self.holds.lock().unwrap();
        let live = holds
            .values()
            .filter(|h| !h.ended && h.keys.iter().any(|k| k == key));
        Ok(live.map(|h| h.amount).sum())
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.released.lock().unwrap().push(id);
        if let Some(h) = self.holds.lock().unwrap().get_mut(&id) {
            h.ended = true;
        }
        Ok(())
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        if self.refuses(key) {
            return Err(CoreError::Store("database is locked".into()));
        }
        if let Some(h) = self.holds.lock().unwrap().get_mut(&hold) {
            let Some(at) = h.keys.iter().position(|k| k == key) else {
                return Ok(());
            };
            h.keys.remove(at);
        }
        self.inner.record(key, usage).await
    }
}

/// A checkpoint store that keeps the last checkpoint per run, lets a test
/// replace it, refuses every save while `down` is set and the next
/// `refuse` saves, and with `strict` answers a save that is not the next
/// step of the stored run with a conflict, as the real stores do.
#[derive(Default)]
struct Saves {
    refuse: std::sync::atomic::AtomicUsize,
    heal: std::sync::Mutex<Option<Arc<Holding>>>,
    strict: std::sync::atomic::AtomicBool,
    latest: std::sync::Mutex<
        std::collections::HashMap<troupekit_core::ids::RunId, troupekit_core::store::Checkpoint>,
    >,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl troupekit_core::store::CheckpointStore for Saves {
    async fn save(&self, cp: troupekit_core::store::Checkpoint) -> Result<(), CoreError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(CoreError::Store("disk full".into()));
        }
        let handing_over = cp.state["unrecorded"]
            .as_array()
            .is_some_and(|o| o.len() == 1);
        if let Some(ledger) = self.heal.lock().unwrap().as_ref()
            && (handing_over || !ledger.down.load(Ordering::SeqCst))
        {
            ledger.down.store(false, Ordering::SeqCst);
            if self.refuse.load(Ordering::SeqCst) > 0 {
                self.refuse.fetch_sub(1, Ordering::SeqCst);
                return Err(CoreError::Store("disk full".into()));
            }
        }
        let mut latest = self.latest.lock().unwrap();
        if self.strict.load(Ordering::SeqCst)
            && let Some(last) = latest.get(&cp.run_id)
            && cp.step != last.step + 1
        {
            return Err(CoreError::Conflict {
                expected: last.step + 1,
                actual: cp.step,
            });
        }
        latest.insert(cp.run_id, cp);
        Ok(())
    }

    async fn latest(
        &self,
        run_id: troupekit_core::ids::RunId,
    ) -> Result<Option<troupekit_core::store::Checkpoint>, CoreError> {
        Ok(self.latest.lock().unwrap().get(&run_id).cloned())
    }
}

/// A stored member on a holding ledger, and a call context for it whose
/// caller writes `goal:1` and `user:1`. The first call, with no shared
/// caller key, leaves the member done and owing both keys under hold 1,
/// saved with that id; later calls with `shared` restore it from the store.
struct Restored {
    ledger: Arc<Holding>,
    store: Arc<Saves>,
    tool: AgentTool,
    caller: troupekit_core::ids::RunId,
    member: troupekit_core::ids::RunId,
}

impl Restored {
    async fn new() -> Restored {
        let mut r = Restored::live();
        r.ledger.down.store(true, Ordering::SeqCst);
        let out = r.call(&[]).await;
        assert!(out.owed.is_empty() && out.recorded_keys.is_empty());
        r.member = member_of(&out);
        assert_eq!(
            spent_at_known(r.unrecorded()),
            json!([["goal:1", out.usage, 1], ["user:1", out.usage, 1]]),
            "the member saves its owed cost with the hold id"
        );
        assert!(r.ledger.released().is_empty());
        r
    }

    /// The same member and context before any call, so the first call runs
    /// the member live, with its hold kept in memory.
    fn live() -> Restored {
        let ledger = Arc::new(Holding::default());
        let model = FakeModel::new(vec![text("member answer")]);
        let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
        member_io.ledger = ledger.clone();
        let store = Arc::new(Saves::default());
        let tool = AgentTool::new(
            "helper",
            "Asks the helper.",
            helper(),
            Arc::new(member_io),
            DelegateSettings::default().with_store(store.clone()),
        )
        .unwrap();
        let caller = troupekit_core::ids::RunId::new();
        Restored {
            ledger,
            store,
            tool,
            caller,
            member: caller,
        }
    }

    async fn call(&self, shared: &[&str]) -> ToolOutput {
        let ctx = ToolContext::for_call(self.caller, 3, 0)
            .with_ledger(
                troupekit_core::store::LedgerId::of(self.ledger.as_ref()),
                shared.iter().map(|k| k.to_string()).collect(),
            )
            .with_periods(
                goal().scope,
                Some(PeriodLimit {
                    key: "user:1".into(),
                    max_usd_micros: 1_000_000,
                }),
            );
        troupekit_tools::Tool::call(&self.tool, json!({"task": "Go"}), &ctx)
            .await
            .unwrap()
    }

    /// Brings the ledger back at the save that hands `goal:1` over, which
    /// saves the member owing only `user:1`.
    fn heal_at_hand_over(&self) {
        *self.store.heal.lock().unwrap() = Some(self.ledger.clone());
    }

    fn unrecorded(&self) -> serde_json::Value {
        let saved = self.store.latest.lock().unwrap();
        saved[&self.member].state["unrecorded"].clone()
    }

    fn saved(&self, field: &str) -> serde_json::Value {
        let saved = self.store.latest.lock().unwrap();
        saved[&self.member].state[field].clone()
    }

    fn set_unrecorded(&self, value: serde_json::Value) {
        let mut saved = self.store.latest.lock().unwrap();
        saved.get_mut(&self.member).unwrap().state["unrecorded"] = value;
    }
}

/// Returns the member run id a delegate tool reply names.
fn member_of(out: &ToolOutput) -> troupekit_core::ids::RunId {
    let body: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    body["member_run_id"].as_str().unwrap().parse().unwrap()
}

/// A live member records `goal:1`, the ledger refuses `user:1`, and the
/// member hands `user:1` over with its hold, kept in memory, still live:
/// the member releases nothing, and the caller's `record_held` ends it.
#[tokio::test]
async fn a_live_member_hands_its_kept_hold_over_with_its_debt() {
    let mut r = Restored::live();
    r.ledger.refused.lock().unwrap().push("user:1".into());
    let out = r.call(&["goal:1", "user:1"]).await;
    r.member = member_of(&out);
    assert_eq!(out.recorded_keys, ["goal:1", "user:1"]);
    assert_eq!(
        owed_tuples(&out),
        [("user:1".to_string(), out.usage, Some(1))]
    );
    assert!(
        r.ledger.released().is_empty(),
        "the member released the hold it handed over"
    );
    assert!(
        r.unrecorded().is_null(),
        "the member was saved without the debt"
    );
    assert_eq!(
        r.ledger.held("goal:1").await.unwrap(),
        0,
        "the member's record ended goal:1"
    );
    assert!(
        r.ledger.held("user:1").await.unwrap() > 0,
        "the handed debt lost its hold"
    );
    r.ledger.refused.lock().unwrap().clear();
    r.ledger.record_held("user:1", out.usage, 1).await.unwrap();
    assert_eq!(r.ledger.held("user:1").await.unwrap(), 0);
    assert_eq!(r.ledger.cost("user:1"), out.usage.cost_usd_micros);
}

/// A member hands `user:1` over with its hold and its caller never records
/// it. Called again, the restored member records the handed entry under
/// that hold before it steps and drops it, so the hold stops taking the
/// call's room share and the entry is never handed again; the caller's
/// late `record_held` and a rerun add nothing.
#[tokio::test]
async fn a_restored_member_records_what_it_handed_before_it_steps() {
    let mut r = Restored::live();
    r.ledger.refused.lock().unwrap().push("user:1".into());
    let first = r.call(&["goal:1", "user:1"]).await;
    r.member = member_of(&first);
    assert_eq!(
        owed_tuples(&first),
        [("user:1".to_string(), first.usage, Some(1))]
    );
    let share = r.ledger.held("user:1").await.unwrap();
    assert!(share > 0, "the handed debt lost its hold");
    assert_eq!(r.ledger.cost("user:1"), 0);
    r.ledger.refused.lock().unwrap().clear();
    let again = r.call(&["goal:1", "user:1"]).await;
    assert_eq!(
        r.ledger.cost("user:1"),
        first.usage.cost_usd_micros,
        "the restored member did not record what it handed over"
    );
    assert_eq!(
        r.ledger.held("user:1").await.unwrap(),
        0,
        "the handed hold still takes its room share of {share}"
    );
    assert!(
        again.owed.is_empty(),
        "a recorded entry was handed again: {:?}",
        again.owed
    );
    for (key, usage, id) in &owed_tuples(&first) {
        r.ledger
            .record_held(key, *usage, id.unwrap())
            .await
            .unwrap();
    }
    r.call(&["goal:1", "user:1"]).await;
    assert_eq!(
        r.ledger.cost("user:1"),
        first.usage.cost_usd_micros,
        "the handed debt was counted twice"
    );
    assert!(r.ledger.released().is_empty());
}

/// A live member owes `goal:1` and `user:1` under its one hold and hands
/// over `user:1` only. The hold is marked handed in the saved member, so
/// neither this call nor the later one that hands `goal:1` over ends it;
/// the restored member records the `user:1` it handed before itself.
#[tokio::test]
async fn a_live_member_never_releases_a_hold_it_shares_with_its_caller() {
    let mut r = Restored::live();
    r.ledger.refused.lock().unwrap().push("goal:1".into());
    let out = r.call(&["user:1"]).await;
    r.member = member_of(&out);
    assert_eq!(
        owed_tuples(&out),
        [("user:1".to_string(), out.usage, Some(1))]
    );
    assert!(
        r.ledger.released().is_empty(),
        "hold 1 ended while goal:1 owes under it"
    );
    assert_eq!(
        spent_at_known(r.unrecorded()),
        json!([["goal:1", out.usage, 1]])
    );
    assert_eq!(
        r.saved("handed"),
        json!([1]),
        "the shared hold is not marked handed"
    );
    let first = out.usage;
    let out = r.call(&["goal:1", "user:1"]).await;
    assert_eq!(
        r.ledger.cost("user:1"),
        first.cost_usd_micros,
        "the restored member did not record the user:1 it handed before"
    );
    assert_eq!(
        owed_tuples(&out),
        [("goal:1".to_string(), out.usage, Some(1))],
        "the second call hands goal:1 and never again the user:1 it recorded"
    );
    assert!(
        r.ledger.released().is_empty(),
        "the member released a hold it handed over"
    );
    assert!(r.unrecorded().is_null());
    assert!(r.saved("handed").is_null(), "a passed-on id stayed listed");
}

/// A restored member, with no hold of its own in memory, hands its whole
/// debt over with the store hold its saved entries name. It releases
/// nothing: the hold keeps both keys' room until the caller records them.
#[tokio::test]
async fn a_restored_member_hands_the_store_hold_over_with_its_debt() {
    let r = Restored::new().await;
    let held = r.ledger.held("goal:1").await.unwrap();
    assert!(held > 0);
    let out = r.call(&["goal:1", "user:1"]).await;
    assert_eq!(out.recorded_keys, ["goal:1", "user:1"]);
    assert_eq!(out.owed.len(), 2, "the member hands over both keys");
    assert!(owed_tuples(&out).iter().all(|(_, _, h)| *h == Some(1)));
    assert!(
        r.ledger.released().is_empty(),
        "the member released the hold it handed over"
    );
    assert_eq!(
        r.ledger.held("goal:1").await.unwrap(),
        held,
        "goal:1 lost its hold"
    );
    assert_eq!(
        r.ledger.held("user:1").await.unwrap(),
        held,
        "user:1 lost its hold"
    );
    assert!(
        r.unrecorded().is_null(),
        "the member was saved without the debt"
    );
}

/// The member cannot be saved without the debt, so it keeps the debt and
/// the hold it is recorded against: nothing is released, and the caller
/// is told the shared key is not recorded, so it records the cost itself.
#[tokio::test]
async fn a_member_that_cannot_save_keeps_its_debt_and_its_hold() {
    let r = Restored::new().await;
    r.store.down.store(true, Ordering::SeqCst);
    let out = r.call(&["goal:1", "user:1"]).await;
    assert!(out.recorded_keys.is_empty(), "{:?}", out.recorded_keys);
    assert!(out.owed.is_empty());
    assert!(
        r.ledger.released().is_empty(),
        "a hold the member still owes under was released"
    );
    assert_eq!(
        r.unrecorded().as_array().unwrap().len(),
        2,
        "the saved member still owes"
    );
}

/// A restored member hands over `goal:1` and still owes `user:1`. It
/// releases no hold either debt names; a hold both name is marked handed
/// in the saved member, and both keys stay held until each is recorded.
#[tokio::test]
async fn a_partial_hand_over_releases_no_hold() {
    let r = Restored::new().await;
    let usage = r.unrecorded()[0][1].clone();
    r.set_unrecorded(json!([["goal:1", usage, 7], ["user:1", usage, 9]]));
    let out = r.call(&["goal:1"]).await;
    assert_eq!(out.recorded_keys, ["goal:1"]);
    assert_eq!(out.owed.len(), 1);
    assert!(
        r.ledger.released().is_empty(),
        "the member released the hold it handed over"
    );
    assert_eq!(r.unrecorded(), json!([["user:1", usage, 9]]));
    assert!(
        r.saved("handed").is_null(),
        "an unshared hold was marked handed"
    );

    let r = Restored::new().await;
    let usage = r.unrecorded()[0][1].clone();
    let held = r.ledger.held("user:1").await.unwrap();
    let out = r.call(&["goal:1"]).await;
    assert_eq!(out.owed.len(), 1);
    assert!(
        r.ledger.released().is_empty(),
        "hold 1 was released while user:1 still owes under it"
    );
    assert_eq!(
        spent_at_known(r.unrecorded()),
        json!([["user:1", usage, 1]])
    );
    assert_eq!(r.saved("handed"), json!([1]));
    assert_eq!(
        r.ledger.held("user:1").await.unwrap(),
        held,
        "user:1 lost its hold"
    );
    assert_eq!(
        r.ledger.held("goal:1").await.unwrap(),
        held,
        "goal:1 lost its hold"
    );
}

/// A tool hands its caller a debt on `goal:1` under its own store hold on
/// `goal:1` and `user:1`. The caller records it with `record_held`, so a
/// settle retried from a checkpoint taken before the write counts it once,
/// and never releases the tool's hold, which still holds `user:1`.
#[tokio::test]
async fn a_caller_settle_retried_after_the_write_counts_a_handed_debt_once() {
    let ledger = Arc::new(Holding::default());
    let mut s = setup(
        vec![calls(&[("c1", "member")]), text("done"), text("done")],
        PRICE,
    );
    s.io.ledger = ledger.clone();
    let owed = Usage {
        cost_usd_micros: 300,
        ..Usage::default()
    };
    let tool_hold = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (l, held_id) = (ledger.clone(), tool_hold.clone());
    s.io.tools
        .register(Arc::new(typed_tool(
            "member",
            "test tool",
            move |_: Q, _: ToolContext| {
                let (l, held_id) = (l.clone(), held_id.clone());
                async move {
                    let caps = [("goal:1", 1_000_000), ("user:1", 1_000_000)];
                    let troupekit_core::store::Hold::Held(id) = l.hold(&caps, 100).await.unwrap()
                    else {
                        panic!("the hold fits");
                    };
                    held_id.store(id, Ordering::SeqCst);
                    l.refused.lock().unwrap().push("goal:1".into());
                    Ok(ToolOutput::text("ok")
                        .with_usage(owed)
                        .with_recorded_keys(vec!["goal:1".into()])
                        .with_owed(vec![OwedEntry::new("goal:1", owed, Some(id), None)]))
                }
            },
        )))
        .unwrap();
    let mut run = AgentRun::new(
        &persona("tools = ['member']"),
        vec![Message::text(Role::User, "Go")],
        goal(),
        &s.io,
    )
    .await
    .unwrap();
    tool_turn(&mut run, &s.io).await;
    assert!(run.owes(), "the refused handed debt stays owed");
    let cut = run.checkpoint();
    let at_cut = run.usage().cost_usd_micros;
    let id = tool_hold.load(Ordering::SeqCst);
    ledger.refused.lock().unwrap().clear();
    step_to_end(&mut run, &s.io).await;
    assert!(!run.owes());
    assert_eq!(ledger.cost("goal:1"), run.usage().cost_usd_micros);
    assert_eq!(
        ledger.held("goal:1").await.unwrap(),
        0,
        "the record ended goal:1's hold"
    );
    assert_eq!(
        ledger.held("user:1").await.unwrap(),
        100,
        "the caller released a hold it was only handed"
    );
    assert!(!ledger.released().contains(&id));
    let mut retried = AgentRun::from_checkpoint(&cut).unwrap();
    step_to_end(&mut retried, &s.io).await;
    assert!(!retried.owes());
    assert_eq!(
        ledger.cost("goal:1"),
        run.usage().cost_usd_micros + retried.usage().cost_usd_micros - at_cut,
        "a settle retried after the ledger wrote counted the handed debt twice"
    );
    assert_eq!(ledger.held("user:1").await.unwrap(), 100);
}

/// Three levels: P and C record their own calls under holds 1 and 2, then
/// the ledger goes down as M takes hold X, number 3. M hands its refused
/// debt to C with X; C's record is refused too, so C hands it on to P.
/// P lists X alone as handed: C settles first on every step, so it never
/// owes its own call and M's debt at once. No run releases X, C is saved
/// owing nothing and listing no handed id, and P's `record_held(X)` counts
/// once.
#[tokio::test]
async fn a_debt_handed_on_through_two_members_keeps_its_hold_and_counts_once() {
    let ledger = Arc::new(Holding::default());
    let m_model = FakeModel::new(vec![text("member answer")]);
    let mut m_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", m_model, PRICE);
    m_io.ledger = ledger.clone();
    let inner = AgentTool::new(
        "inner",
        "Asks the inner helper.",
        helper(),
        Arc::new(m_io),
        DelegateSettings::default(),
    )
    .unwrap();
    let mut c_tools = ToolRegistry::new();
    c_tools.register(Arc::new(inner)).unwrap();
    let c_model = FakeModel::new(vec![ask_member("m1", "inner"), text("middle answer")]);
    let mut c_io = SimpleIo::new(c_tools).with_model("fake/m", c_model, PRICE);
    c_io.ledger = ledger.clone();
    let store = Arc::new(Saves::default());
    let c_persona = Persona::parse(
        "test/middle.toml",
        "name = 'middle'\ndisplay_name = 'middle'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
         instructions = 'Answer it.'\nmodel = 'fake/m'\ntools = ['inner']\n",
    )
    .unwrap();
    let middle = AgentTool::new(
        "helper",
        "Asks the helper.",
        c_persona,
        Arc::new(c_io),
        DelegateSettings::default().with_store(store.clone()),
    )
    .unwrap();
    let mut p = setup(vec![ask_member("c1", "helper"), text("done")], PRICE);
    p.io.ledger = ledger.clone();
    p.io.tools.register(Arc::new(middle)).unwrap();
    let mut run = AgentRun::new(
        &persona("tools = ['helper']"),
        vec![Message::text(Role::User, "Plan it")],
        goal(),
        &p.io,
    )
    .await
    .unwrap();
    ledger.down_at_hold.store(3, Ordering::SeqCst);
    tool_turn(&mut run, &p.io).await;
    assert!(run.owes(), "the caller keeps the refused debt");
    let handed: Vec<u64> =
        serde_json::from_value(run.checkpoint().state["handed"].clone()).unwrap();
    assert_eq!(handed, [3], "P lists M's hold X alone as handed");
    {
        let saved = store.latest.lock().unwrap();
        assert_eq!(saved.len(), 1, "only C is stored");
        let c = saved.values().next().unwrap();
        assert!(c.state["unrecorded"].is_null(), "C was saved still owing");
        assert!(
            c.state["handed"].is_null(),
            "C was saved listing a passed-on hold"
        );
    }
    ledger.down.store(false, Ordering::SeqCst);
    step_to_end(&mut run, &p.io).await;
    assert!(!run.owes());
    assert_eq!(
        ledger.cost("goal:1"),
        run.usage().cost_usd_micros,
        "a debt handed through two members was not counted exactly once"
    );
    assert_eq!(
        ledger.held("goal:1").await.unwrap(),
        0,
        "a recorded key is still held"
    );
    let released = ledger.released();
    assert!(
        released.iter().all(|id| !handed.contains(id)),
        "a handed hold was released: {released:?}"
    );
}

/// Returns a delegate tool named `name` around a member on `ledger` whose
/// one reply costs 20 micros and whose worst case is above 20,000, so it
/// fits a 30,000 user cap alone but not next to another member's hold.
fn big_member(name: &str, ledger: Arc<DownLedger>, model: Arc<FakeModel>) -> Arc<AgentTool> {
    let text = "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
                instructions = 'Answer it.'\nmodel = 'fake/m'\nmax_tokens = 10000\n";
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    io.ledger = ledger;
    let persona = Persona::parse("test/big.toml", text).unwrap();
    Arc::new(
        AgentTool::new(
            name,
            "Asks a helper.",
            persona,
            Arc::new(io),
            DelegateSettings::default(),
        )
        .unwrap(),
    )
}

/// Two members run in one caller turn on a ledger without store holds,
/// under the caller's 30,000 user cap. The ledger refuses every record
/// while A runs, so A hands its debt over; B starts only after A returned
/// and before the caller records. A's in-process room must stay held until
/// the caller records, so B, whose worst case fits only alone, pauses with
/// no model call.
#[tokio::test]
async fn a_parallel_member_is_not_admitted_into_room_a_handed_debt_still_needs() {
    let ledger = Arc::new(DownLedger::default());
    let a_model = FakeModel::new(vec![text("member answer")]);
    let b_model = FakeModel::new(vec![text("member answer")]);
    let a = big_member("inner_a", ledger.clone(), a_model.clone());
    let b = big_member("inner_b", ledger.clone(), b_model.clone());
    let a_done = Arc::new(tokio::sync::Notify::new());
    let mut s = setup(
        vec![calls(&[("c1", "a"), ("c2", "b")]), text("done")],
        PRICE,
    );
    s.io.ledger = ledger.clone();
    let (signal, down) = (a_done.clone(), ledger.clone());
    s.io.tools
        .register(Arc::new(
            typed_tool("a", "member a", move |_: Q, ctx: ToolContext| {
                let (a, signal, down) = (a.clone(), signal.clone(), down.clone());
                async move {
                    down.down.store(true, Ordering::SeqCst);
                    let out =
                        troupekit_tools::Tool::call(a.as_ref(), json!({"task": "Go"}), &ctx).await;
                    down.down.store(false, Ordering::SeqCst);
                    signal.notify_one();
                    out
                }
            })
            .without_held_room(),
        ))
        .unwrap();
    s.io.tools
        .register(Arc::new(
            typed_tool("b", "member b", move |_: Q, ctx: ToolContext| {
                let (b, wait) = (b.clone(), a_done.clone());
                async move {
                    wait.notified().await;
                    troupekit_tools::Tool::call(b.as_ref(), json!({"task": "Go"}), &ctx).await
                }
            })
            .without_held_room(),
        ))
        .unwrap();
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "user:1".into(),
            max_usd_micros: 30_000,
        }),
        ..Limits::default()
    };
    let mut run = AgentRun::new(
        &persona("tools = ['a', 'b']"),
        vec![Message::text(Role::User, "Go")],
        limits,
        &s.io,
    )
    .await
    .unwrap();
    tool_turn(&mut run, &s.io).await;
    assert_eq!(a_model.seen().len(), 1, "member A ran");
    assert!(
        b_model.seen().is_empty(),
        "member B was admitted into room A's handed debt still needs"
    );
    assert!(!run.owes(), "the caller recorded A's handed debt");
    step_to_end(&mut run, &s.io).await;
    assert_eq!(
        ledger.inner.usage("user:1").cost_usd_micros,
        run.usage().cost_usd_micros,
        "A's handed debt was not counted exactly once"
    );
}

/// A model price of zero, so a caller's own calls add nothing to the
/// ledger and a total shows only what its member handed over.
const FREE: troupekit_providers::Price = troupekit_providers::Price {
    input_usd_micros_per_mtok: 0,
    output_usd_micros_per_mtok: 0,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

/// A free caller whose one call asks a stored member on a holding
/// ledger. The member's own record is refused, so it hands its 20 micros
/// to the caller with its hold id and saves. `keep_refused` leaves the
/// ledger refusing after the member returns, so the caller's settle fails.
struct Rerun {
    ledger: Arc<Holding>,
    io: SimpleIo,
    keep_refused: Arc<std::sync::atomic::AtomicBool>,
    start: troupekit_core::store::Checkpoint,
}

impl Rerun {
    async fn new() -> Rerun {
        let ledger = Arc::new(Holding::default());
        let model = FakeModel::new(vec![text("member answer")]);
        let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
        member_io.ledger = ledger.clone();
        let member = Arc::new(
            AgentTool::new(
                "inner",
                "Asks the helper.",
                helper(),
                Arc::new(member_io),
                DelegateSettings::default().with_store(Arc::new(Saves::default())),
            )
            .unwrap(),
        );
        let replies = (0..4).map(|_| calls(&[("c1", "helper")])).collect();
        let mut s = setup(replies, FREE);
        s.io.ledger = ledger.clone();
        let keep_refused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (l, keep) = (ledger.clone(), keep_refused.clone());
        s.io.tools
            .register(Arc::new(
                typed_tool(
                    "helper",
                    "asks the member",
                    move |_: Q, ctx: ToolContext| {
                        let (member, l, keep) = (member.clone(), l.clone(), keep.clone());
                        async move {
                            l.refused.lock().unwrap().push("goal:1".into());
                            let out = troupekit_tools::Tool::call(
                                member.as_ref(),
                                json!({"task": "Go"}),
                                &ctx,
                            )
                            .await;
                            if !keep.load(Ordering::SeqCst) {
                                l.refused.lock().unwrap().clear();
                            }
                            out
                        }
                    },
                )
                .without_held_room(),
            ))
            .unwrap();
        let run = AgentRun::new(
            &persona("tools = ['helper']"),
            vec![Message::text(Role::User, "Plan it")],
            goal(),
            &s.io,
        )
        .await
        .unwrap();
        let start = run.checkpoint();
        Rerun {
            ledger,
            io: s.io,
            keep_refused,
            start,
        }
    }

    /// Runs the caller's tool turn from its saved start and drops it
    /// unsaved, as a crash before the tool step's save does. Output: none.
    async fn crash_after_step(&self) {
        let mut run = AgentRun::from_checkpoint(&self.start).unwrap();
        tool_turn(&mut run, &self.io).await;
    }
}

/// The caller records the member's handed debt and crashes before saving
/// its step. Its rerun restores the same done member, which hands the debt
/// again with its hold id; `record_held` adds nothing, before and after
/// the hold ends, so the debt counts once.
#[tokio::test]
async fn a_rerun_after_the_caller_recorded_counts_a_handed_debt_once() {
    let r = Rerun::new().await;
    r.crash_after_step().await;
    assert_eq!(r.ledger.cost("goal:1"), 20);
    r.crash_after_step().await;
    assert_eq!(
        r.ledger.cost("goal:1"),
        20,
        "the rerun counted the debt twice"
    );
    r.ledger.expire_all();
    r.crash_after_step().await;
    assert_eq!(
        r.ledger.cost("goal:1"),
        20,
        "a rerun after the hold ended counted it twice"
    );
}

/// The caller crashes before its settle could record the member's handed
/// debt. The rerun restores the done member, which must hand the debt
/// again, or the saved member, cleared of it, reports the key recorded
/// and the cost is lost; it counts once though the hold already ended.
#[tokio::test]
async fn a_rerun_after_the_caller_crashed_before_its_settle_counts_a_handed_debt_once() {
    let r = Rerun::new().await;
    r.keep_refused.store(true, Ordering::SeqCst);
    r.crash_after_step().await;
    assert_eq!(r.ledger.cost("goal:1"), 0);
    r.ledger.refused.lock().unwrap().clear();
    r.keep_refused.store(false, Ordering::SeqCst);
    r.ledger.expire_all();
    r.crash_after_step().await;
    assert_eq!(
        r.ledger.cost("goal:1"),
        20,
        "the handed debt was lost with the caller's step"
    );
    r.crash_after_step().await;
    assert_eq!(
        r.ledger.cost("goal:1"),
        20,
        "a second rerun counted the debt twice"
    );
}

/// The real SQLite ledger, refusing every record, held or not, under a
/// key listed in `refused`; everything else reaches the store.
struct RefusingSqlite {
    inner: troupekit_store_sqlite::SqliteStore,
    refused: std::sync::Mutex<Vec<String>>,
}

impl RefusingSqlite {
    fn refuses(&self, key: &str) -> bool {
        self.refused.lock().unwrap().iter().any(|k| k == key)
    }
}

#[async_trait]
impl UsageLedger for RefusingSqlite {
    fn records_held_once(&self) -> bool {
        self.inner.records_held_once()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.refuses(key) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.inner.release(id).await
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        if self.refuses(key) {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record_held(key, usage, hold).await
    }

    async fn hold_debt(&self, keys: &[&str], amount: u64) -> Result<Option<u64>, CoreError> {
        self.inner.hold_debt(keys, amount).await
    }
}

/// rev-01 RH1-a on SQLite: a stored member's paid tool spends 500, the
/// ledger refuses that record, the member hands the debt over and saves,
/// and its caller crashes before saving its step, its own record refused
/// too. Each rerun restores the member, which hands the debt again with
/// the tool call's hold id, so the 500 counts once and no hold is left.
#[tokio::test]
async fn a_members_refused_tool_spend_survives_a_caller_crash_once() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(RefusingSqlite {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        refused: std::sync::Mutex::new(Vec::new()),
    });
    let mut member_tools = ToolRegistry::new();
    let refusing = ledger.clone();
    member_tools
        .register(Arc::new(typed_tool(
            "pay",
            "spends 500",
            move |_: Q, _ctx: ToolContext| {
                let refusing = refusing.clone();
                async move {
                    refusing.refused.lock().unwrap().push("goal:1".into());
                    Ok(ToolOutput::text("paid").with_usage(Usage {
                        cost_usd_micros: 500,
                        ..Default::default()
                    }))
                }
            },
        )))
        .unwrap();
    let model = FakeModel::new(vec![calls(&[("m1", "pay")]), text("member answer")]);
    let mut member_io = SimpleIo::new(member_tools).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    let text = "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
                instructions = 'Answer it.'\nmodel = 'fake/m'\ntools = ['pay']\n";
    let member = Arc::new(
        AgentTool::new(
            "inner",
            "Asks the helper.",
            Persona::parse("test/helper.toml", text).unwrap(),
            Arc::new(member_io),
            DelegateSettings::default().with_store(Arc::new(Saves::default())),
        )
        .unwrap(),
    );
    let replies = (0..4).map(|_| calls(&[("c1", "helper")])).collect();
    let mut s = setup(replies, FREE);
    s.io.ledger = ledger.clone();
    let keep_refused = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (l, keep) = (ledger.clone(), keep_refused.clone());
    s.io.tools
        .register(Arc::new(
            typed_tool(
                "helper",
                "asks the member",
                move |_: Q, ctx: ToolContext| {
                    let (member, l, keep) = (member.clone(), l.clone(), keep.clone());
                    async move {
                        let out = troupekit_tools::Tool::call(
                            member.as_ref(),
                            json!({"task": "Go"}),
                            &ctx,
                        )
                        .await;
                        if !keep.load(Ordering::SeqCst) {
                            l.refused.lock().unwrap().clear();
                        }
                        out
                    }
                },
            )
            .without_held_room(),
        ))
        .unwrap();
    let start = AgentRun::new(
        &persona("tools = ['helper']"),
        vec![Message::text(Role::User, "Plan it")],
        goal(),
        &s.io,
    )
    .await
    .unwrap()
    .checkpoint();
    let crash_after_step = || async {
        let mut run = AgentRun::from_checkpoint(&start).unwrap();
        tool_turn(&mut run, &s.io).await;
    };
    crash_after_step().await;
    assert_eq!(
        ledger.period_total("goal:1").await.unwrap(),
        20,
        "only the member's first call was recorded"
    );
    assert!(
        ledger.held("goal:1").await.unwrap() >= 500,
        "the refused tool spend lost its hold"
    );
    ledger.refused.lock().unwrap().clear();
    keep_refused.store(false, Ordering::SeqCst);
    crash_after_step().await;
    assert_eq!(
        ledger.period_total("goal:1").await.unwrap(),
        540,
        "the member's tool spend was lost with the caller's step"
    );
    crash_after_step().await;
    assert_eq!(
        ledger.period_total("goal:1").await.unwrap(),
        540,
        "a second rerun counted it twice"
    );
    assert_eq!(
        ledger.held("goal:1").await.unwrap(),
        0,
        "a hold outlived the recorded spend"
    );
}

/// sec-02 G6-1 on SQLite: a stored member hands `user:1` over under hold H
/// and its caller records it. Past H's expiry, the store's hold retention
/// and a sweep, two restores of the member drop the stale entry, report it
/// once with a `budget.handed` trace and never record the spend again.
#[tokio::test]
async fn a_member_restored_past_the_hold_retention_never_records_its_handed_debt_again() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_700_000_000_000));
    let ledger = Arc::new(RefusingSqlite {
        inner: troupekit_store_sqlite::SqliteStore::builder(dir.path().join("ledger.db"))
            .clock(clock.clone())
            .hold_ms(60_000)
            .open()
            .await
            .unwrap(),
        refused: std::sync::Mutex::new(vec!["user:1".into()]),
    });
    let model = FakeModel::new(vec![text("member answer")]);
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    member_io.clock = clock.clone();
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default().with_store(Arc::new(Saves::default())),
    )
    .unwrap();
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0)
        .with_ledger(
            troupekit_core::store::LedgerId::of(ledger.as_ref()),
            vec!["user:1".into()],
        )
        .with_periods(
            None,
            Some(PeriodLimit {
                key: "user:1".into(),
                max_usd_micros: 1_000_000,
            }),
        );
    let call = || troupekit_tools::Tool::call(&tool, json!({"task": "Go"}), &ctx);
    let first = call().await.unwrap();
    let handed = owed_tuples(&first);
    let [(key, usage, Some(hold))] = handed.as_slice() else {
        panic!("the member hands one entry with its hold: {:?}", first.owed);
    };
    let spend = usage.cost_usd_micros;
    assert!(spend > 0);
    ledger.refused.lock().unwrap().clear();
    ledger.record_held(key, *usage, *hold).await.unwrap();
    assert_eq!(ledger.period_total("user:1").await.unwrap(), spend);
    clock.advance(60_000 + 30 * 24 * 3_600_000 + 1);
    let troupekit_core::store::Hold::Held(sweep) =
        ledger.hold(&[("user:1", 1_000_000)], 1).await.unwrap()
    else {
        panic!("the sweeping hold fits");
    };
    ledger.release(sweep).await.unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .content(true)
        .sink(sink.clone())
        .build()
        .unwrap();
    for _ in 0..2 {
        let out = tracer.in_scope(call()).await.unwrap();
        for (k, u, h) in &owed_tuples(&out) {
            ledger.record_held(k, *u, h.unwrap()).await.unwrap();
        }
    }
    drop(tracer);
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        spend,
        "a handed entry whose hold was swept was recorded again"
    );
    let reports: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|r| r["name"] == "budget.handed")
        .collect();
    assert_eq!(
        reports.len(),
        1,
        "the stale entry is reported once: {reports:?}"
    );
    assert_eq!(reports[0]["fields"]["ok"], false);
    assert_eq!(reports[0]["fields"]["hold"], *hold);
    assert_eq!(reports[0]["fields"]["cost_usd_micros"], spend);
}

/// A host ledger with store holds whose `record_held` is the default
/// `record`, so it may count a key twice under one hold.
struct PlainHolds(Arc<Holding>);

#[async_trait]
impl UsageLedger for PlainHolds {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.0.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.0.record(key, usage).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, CoreError> {
        self.0.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.0.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.0.release(id).await
    }
}

/// G10: on a ledger that does not record held debt once, a stored member
/// ends its handed hold at hand-over and keeps no handed entry, so its
/// caller's record is the only one and a later call adds nothing.
#[tokio::test]
async fn a_member_on_a_ledger_without_held_once_leaves_its_handed_debt_to_the_caller() {
    let holding = Arc::new(Holding::default());
    holding.refused.lock().unwrap().push("user:1".into());
    let ledger = Arc::new(PlainHolds(holding.clone()));
    let model = FakeModel::new(vec![text("member answer")]);
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default().with_store(Arc::new(Saves::default())),
    )
    .unwrap();
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0)
        .with_ledger(
            troupekit_core::store::LedgerId::of(ledger.as_ref()),
            vec!["user:1".into()],
        )
        .with_periods(
            None,
            Some(PeriodLimit {
                key: "user:1".into(),
                max_usd_micros: 1_000_000,
            }),
        );
    let call = || troupekit_tools::Tool::call(&tool, json!({"task": "Go"}), &ctx);
    let first = call().await.unwrap();
    let handed = owed_tuples(&first);
    let [(key, usage, Some(hold))] = handed.as_slice() else {
        panic!("the member hands one entry with its hold: {:?}", first.owed);
    };
    assert!(
        holding.released().contains(hold),
        "the handed hold was not ended at hand-over"
    );
    holding.refused.lock().unwrap().clear();
    ledger.record_held(key, *usage, *hold).await.unwrap();
    let again = call().await.unwrap();
    assert!(again.owed.is_empty(), "handed again: {:?}", again.owed);
    assert_eq!(
        holding.cost("user:1"),
        usage.cost_usd_micros,
        "the handed debt was counted twice"
    );
}

/// Residual-1 on SQLite: a member spends while `user:1` is down and hands
/// the debt over two days later. Its caller records it; past the hold's
/// expiry, the store's retention and a sweep, two restores drop the entry
/// by its spend time, report it once and never record it again.
#[tokio::test]
async fn a_debt_handed_days_after_its_spend_ages_from_the_spend() {
    const DAY_MS: i64 = 24 * 3_600_000;
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_700_000_000_000));
    let ledger = Arc::new(RefusingSqlite {
        inner: troupekit_store_sqlite::SqliteStore::builder(dir.path().join("ledger.db"))
            .clock(clock.clone())
            .hold_ms(60_000)
            .open()
            .await
            .unwrap(),
        refused: std::sync::Mutex::new(vec!["user:1".into()]),
    });
    let model = FakeModel::new(vec![text("member answer")]);
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    member_io.clock = clock.clone();
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default().with_store(Arc::new(Saves::default())),
    )
    .unwrap();
    let caller = troupekit_core::ids::RunId::new();
    let ctx = |shared: &[&str]| {
        ToolContext::for_call(caller, 3, 0)
            .with_ledger(
                troupekit_core::store::LedgerId::of(ledger.as_ref()),
                shared.iter().map(|k| k.to_string()).collect(),
            )
            .with_periods(
                None,
                Some(PeriodLimit {
                    key: "user:1".into(),
                    max_usd_micros: 1_000_000,
                }),
            )
    };
    let kept = troupekit_tools::Tool::call(&tool, json!({"task": "Go"}), &ctx(&[]))
        .await
        .unwrap();
    assert!(
        kept.owed.is_empty(),
        "nothing is handed without a shared key"
    );
    clock.advance(2 * DAY_MS);
    let first = troupekit_tools::Tool::call(&tool, json!({"task": "Go"}), &ctx(&["user:1"]))
        .await
        .unwrap();
    let handed = owed_tuples(&first);
    let [(key, usage, Some(hold))] = handed.as_slice() else {
        panic!("the member hands one entry with its hold: {:?}", first.owed);
    };
    let spend = usage.cost_usd_micros;
    assert!(spend > 0);
    ledger.refused.lock().unwrap().clear();
    ledger.record_held(key, *usage, *hold).await.unwrap();
    assert_eq!(ledger.period_total("user:1").await.unwrap(), spend);
    clock.advance(28 * DAY_MS + 120_000);
    let troupekit_core::store::Hold::Held(sweep) =
        ledger.hold(&[("user:1", 1_000_000)], 1).await.unwrap()
    else {
        panic!("the sweeping hold fits");
    };
    ledger.release(sweep).await.unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .content(true)
        .sink(sink.clone())
        .build()
        .unwrap();
    for _ in 0..2 {
        let shared = ctx(&["user:1"]);
        let call = troupekit_tools::Tool::call(&tool, json!({"task": "Go"}), &shared);
        let out = tracer.in_scope(call).await.unwrap();
        for (k, u, h) in &owed_tuples(&out) {
            ledger.record_held(k, *u, h.unwrap()).await.unwrap();
        }
    }
    drop(tracer);
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        spend,
        "an entry aged from its hand-over outlived its swept hold"
    );
    let reports: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|r| r["name"] == "budget.handed")
        .collect();
    assert_eq!(
        reports.len(),
        1,
        "the stale entry is reported once: {reports:?}"
    );
    assert_eq!(reports[0]["fields"]["hold"], *hold);
    assert!(reports[0]["fields"]["age_ms"].as_i64().unwrap() >= 30 * DAY_MS);
}

/// The owed entries of `out` as key, usage and hold id, for asserts that
/// do not check spend times. Output: the entries in order.
fn owed_tuples(out: &ToolOutput) -> Vec<(String, Usage, Option<u64>)> {
    out.owed
        .iter()
        .map(|e| (e.key.clone(), e.usage, e.hold))
        .collect()
}

/// A member tool in C's registry that, on its first call, copies C's saved
/// checkpoint from before the tool step and then refuses `user:1`, so the
/// member's record and C's settle after it are refused. Never holds room.
struct LosesStep {
    member: Arc<dyn Tool>,
    c_store: Arc<Saves>,
    ledger: Arc<RefusingSqlite>,
    before: std::sync::Mutex<Option<troupekit_core::store::Checkpoint>>,
}

#[async_trait]
impl Tool for LosesStep {
    fn spec(&self) -> &ToolSpec {
        self.member.spec()
    }

    async fn call(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        {
            let mut before = self.before.lock().unwrap();
            if before.is_none() {
                let saved = self.c_store.latest.lock().unwrap();
                assert_eq!(saved.len(), 1, "only C saves to its store");
                *before = saved.values().next().cloned();
            }
        }
        self.ledger.refused.lock().unwrap().push("user:1".into());
        self.member.call(args, ctx).await
    }

    fn needs_held_room(&self) -> bool {
        false
    }
}

/// Residual-1 nested, P to C to M on SQLite, one fake clock. M spends at
/// t0 while `user:1` is refused and hands the debt to C, which loses that
/// step. Two days later C reruns it: M hands the debt again, C hands it
/// to P, and P records it. Past the hold's retention and a sweep, two
/// restores of C drop the entry by M's spend time and never count it again.
#[tokio::test]
async fn a_debt_handed_through_two_members_days_late_ages_from_the_spend() {
    const DAY_MS: i64 = 24 * 3_600_000;
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_700_000_000_000));
    let ledger = Arc::new(RefusingSqlite {
        inner: troupekit_store_sqlite::SqliteStore::builder(dir.path().join("ledger.db"))
            .clock(clock.clone())
            .hold_ms(60_000)
            .open()
            .await
            .unwrap(),
        refused: std::sync::Mutex::new(Vec::new()),
    });
    let m_model = FakeModel::new(vec![text("member answer")]);
    let mut m_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", m_model, PRICE);
    m_io.ledger = ledger.clone();
    m_io.clock = clock.clone();
    let member = AgentTool::new(
        "inner",
        "Asks the inner helper.",
        helper(),
        Arc::new(m_io),
        DelegateSettings::default().with_store(Arc::new(Saves::default())),
    )
    .unwrap();
    let c_store = Arc::new(Saves::default());
    let loses = Arc::new(LosesStep {
        member: Arc::new(member),
        c_store: c_store.clone(),
        ledger: ledger.clone(),
        before: std::sync::Mutex::new(None),
    });
    let mut c_tools = ToolRegistry::new();
    c_tools.register(loses.clone()).unwrap();
    let c_model = FakeModel::new(vec![ask_member("m1", "inner"), text("middle answer")]);
    let mut c_io = SimpleIo::new(c_tools).with_model("fake/m", c_model, PRICE);
    c_io.ledger = ledger.clone();
    c_io.clock = clock.clone();
    let c_persona = Persona::parse(
        "test/middle.toml",
        "name = 'middle'\ndisplay_name = 'middle'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
         instructions = 'Answer it.'\nmodel = 'fake/m'\ntools = ['inner']\n",
    )
    .unwrap();
    let middle = AgentTool::new(
        "helper",
        "Asks the helper.",
        c_persona,
        Arc::new(c_io),
        DelegateSettings::default().with_store(c_store.clone()),
    )
    .unwrap();
    let caller = troupekit_core::ids::RunId::new();
    let ctx = ToolContext::for_call(caller, 3, 0)
        .with_ledger(
            troupekit_core::store::LedgerId::of(ledger.as_ref()),
            vec!["user:1".into()],
        )
        .with_periods(
            None,
            Some(PeriodLimit {
                key: "user:1".into(),
                max_usd_micros: 1_000_000,
            }),
        );
    let lost = troupekit_tools::Tool::call(&middle, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    assert_eq!(lost.owed.len(), 1, "C hands M's debt: {:?}", lost.owed);
    let before = loses.before.lock().unwrap().clone().unwrap();
    c_store.latest.lock().unwrap().insert(before.run_id, before);
    clock.advance(2 * DAY_MS);
    let out = troupekit_tools::Tool::call(&middle, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    let [entry] = out.owed.as_slice() else {
        panic!("C hands M's debt once: {:?}", out.owed);
    };
    let hold = entry.hold.expect("M's debt keeps its hold");
    ledger.refused.lock().unwrap().clear();
    ledger
        .record_held(&entry.key, entry.usage, hold)
        .await
        .unwrap();
    let recorded = ledger.period_total("user:1").await.unwrap();
    clock.advance(28 * DAY_MS + 120_000);
    let troupekit_core::store::Hold::Held(sweep) =
        ledger.hold(&[("user:1", 1_000_000)], 1).await.unwrap()
    else {
        panic!("the sweeping hold fits");
    };
    ledger.release(sweep).await.unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .content(true)
        .sink(sink.clone())
        .build()
        .unwrap();
    let mut finished = Usage::default();
    for _ in 0..2 {
        let call = troupekit_tools::Tool::call(&middle, json!({"task": "Go"}), &ctx);
        let again = tracer.in_scope(call).await.unwrap();
        for e in &again.owed {
            ledger
                .record_held(&e.key, e.usage, e.hold.unwrap())
                .await
                .unwrap();
        }
        finished = again.usage;
    }
    drop(tracer);
    let c_last = finished.cost_usd_micros - out.usage.cost_usd_micros;
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        recorded + c_last,
        "M's debt, aged from C's take-over, outlived its swept hold"
    );
    let reports: Vec<serde_json::Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|r| r["name"] == "budget.handed" && r["fields"]["hold"] == hold)
        .collect();
    assert_eq!(
        reports.len(),
        1,
        "M's stale entry is reported once: {reports:?}"
    );
    assert!(reports[0]["fields"]["age_ms"].as_i64().unwrap() >= 30 * DAY_MS);
}

/// R3-6: a member whose clock runs 2 days ahead of its caller hands a debt
/// stamped in the caller's future. C caps the stamp at its take-over time,
/// so past the hold's retention and a sweep, the restored C drops the
/// entry by its own clock and never counts it again; unclamped, it would
/// look 28 days old, be recorded again on the swept hold and count twice.
#[tokio::test]
async fn a_debt_from_a_member_clock_ahead_of_its_caller_counts_once() {
    const DAY_MS: i64 = 24 * 3_600_000;
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_700_000_000_000));
    let ahead = Arc::new(troupekit_core::clock::FixedClock::new(
        1_700_000_000_000 + 2 * DAY_MS,
    ));
    let ledger = Arc::new(RefusingSqlite {
        inner: troupekit_store_sqlite::SqliteStore::builder(dir.path().join("ledger.db"))
            .clock(clock.clone())
            .hold_ms(60_000)
            .open()
            .await
            .unwrap(),
        refused: std::sync::Mutex::new(Vec::new()),
    });
    let m_model = FakeModel::new(vec![text("member answer")]);
    let mut m_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", m_model, PRICE);
    m_io.ledger = ledger.clone();
    m_io.clock = ahead.clone();
    let member = AgentTool::new(
        "inner",
        "Asks the inner helper.",
        helper(),
        Arc::new(m_io),
        DelegateSettings::default(),
    )
    .unwrap();
    let c_store = Arc::new(Saves::default());
    let refusing = Arc::new(LosesStep {
        member: Arc::new(member),
        c_store: c_store.clone(),
        ledger: ledger.clone(),
        before: std::sync::Mutex::new(None),
    });
    let mut c_tools = ToolRegistry::new();
    c_tools.register(refusing).unwrap();
    let c_model = FakeModel::new(vec![ask_member("m1", "inner"), text("middle answer")]);
    let mut c_io = SimpleIo::new(c_tools).with_model("fake/m", c_model, PRICE);
    c_io.ledger = ledger.clone();
    c_io.clock = clock.clone();
    let c_persona = Persona::parse(
        "test/middle.toml",
        "name = 'middle'\ndisplay_name = 'middle'\nrole = 'Helps.'\ngoal = 'An answer.'\n\
         instructions = 'Answer it.'\nmodel = 'fake/m'\ntools = ['inner']\n",
    )
    .unwrap();
    let middle = AgentTool::new(
        "helper",
        "Asks the helper.",
        c_persona,
        Arc::new(c_io),
        DelegateSettings::default().with_store(c_store.clone()),
    )
    .unwrap();
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0)
        .with_ledger(
            troupekit_core::store::LedgerId::of(ledger.as_ref()),
            vec!["user:1".into()],
        )
        .with_periods(
            None,
            Some(PeriodLimit {
                key: "user:1".into(),
                max_usd_micros: 1_000_000,
            }),
        );
    let first = troupekit_tools::Tool::call(&middle, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    let [entry] = first.owed.as_slice() else {
        panic!("C hands M's debt once: {:?}", first.owed);
    };
    assert_eq!(
        entry.spent_at_ms,
        Some(troupekit_core::clock::Clock::now_ms(clock.as_ref())),
        "C caps M's future stamp at its own take-over time"
    );
    let hold = entry.hold.expect("M's debt keeps its hold");
    ledger.refused.lock().unwrap().clear();
    ledger
        .record_held(&entry.key, entry.usage, hold)
        .await
        .unwrap();
    let recorded = ledger.period_total("user:1").await.unwrap();
    clock.advance(30 * DAY_MS + 120_000);
    ahead.advance(30 * DAY_MS + 120_000);
    let troupekit_core::store::Hold::Held(sweep) =
        ledger.hold(&[("user:1", 1_000_000)], 1).await.unwrap()
    else {
        panic!("the sweeping hold fits");
    };
    ledger.release(sweep).await.unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .content(true)
        .sink(sink.clone())
        .build()
        .unwrap();
    let mut finished = Usage::default();
    for _ in 0..2 {
        let call = troupekit_tools::Tool::call(&middle, json!({"task": "Go"}), &ctx);
        let again = tracer.in_scope(call).await.unwrap();
        assert!(again.owed.is_empty(), "{:?}", again.owed);
        finished = again.usage;
    }
    drop(tracer);
    let c_last = finished.cost_usd_micros - first.usage.cost_usd_micros;
    assert_eq!(
        ledger.period_total("user:1").await.unwrap(),
        recorded + c_last,
        "a debt stamped by a member clock ahead of its caller counted twice"
    );
    let reports = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|r| r["name"] == "budget.handed" && r["fields"]["hold"] == hold)
        .count();
    assert_eq!(reports, 1, "the swept entry is reported once");
}

/// A ledger that refuses the record attempts numbered in `refuse`,
/// counted from 1 over `record` and `record_once`, and takes each
/// `record_once` op and key once, as the stores do.
struct Refuses {
    inner: InMemoryLedger,
    refuse: Vec<usize>,
    seen: AtomicUsize,
}

impl Refuses {
    fn new(refuse: &[usize]) -> Arc<Refuses> {
        Arc::new(Refuses {
            inner: InMemoryLedger::default(),
            refuse: refuse.to_vec(),
            seen: AtomicUsize::new(0),
        })
    }

    fn cost(&self, key: &str) -> u64 {
        self.inner.usage(key).cost_usd_micros
    }

    fn refused(&self) -> bool {
        let n = self.seen.fetch_add(1, Ordering::SeqCst) + 1;
        self.refuse.contains(&n)
    }
}

#[async_trait]
impl UsageLedger for Refuses {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.refused() {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        if self.refused() {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record_once(key, usage, op).await
    }
}

/// R4B-1: a member without a store owes its refused first reply at its
/// step 1 and records it at step 2 by its record-once op, on each of two
/// calls with one context. Each call is a new member run with a fresh id,
/// so its op is new and both calls' spend counts.
#[tokio::test]
async fn a_store_less_member_called_twice_with_one_context_counts_both_calls() {
    let ledger = Refuses::new(&[1, 4]);
    let model = FakeModel::new(vec![
        calls(&[("m1", "nope")]),
        text("first"),
        calls(&[("m2", "nope")]),
        text("second"),
    ]);
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default(),
    )
    .unwrap();
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0)
        .with_ledger(
            troupekit_core::store::LedgerId::of(ledger.as_ref()),
            vec!["goal:1".into()],
        )
        .with_periods(goal().scope, None);
    let first = Tool::call(&tool, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    let second = Tool::call(&tool, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    assert!(!first.is_error && !second.is_error, "{}", second.content);
    assert!(first.owed.is_empty() && second.owed.is_empty());
    assert_ne!(member_of(&first), member_of(&second));
    assert!(first.usage.cost_usd_micros > 0);
    assert_eq!(
        ledger.cost("goal:1"),
        first.usage.cost_usd_micros + second.usage.cost_usd_micros,
        "the second call's refused reply was dropped as a repeat of the first"
    );
}

/// A run with tool `spend`, which reports 30 micro-dollars, on `ledger`
/// under the `goal:1` cap, answering with `replies`. Output: the setup
/// and the run.
async fn spending_run(
    replies: Vec<crate::run::Reply>,
    ledger: Arc<Refuses>,
) -> (crate::run::Setup, AgentRun) {
    let mut s = setup(replies, PRICE);
    s.io.ledger = ledger;
    let spend = Usage {
        cost_usd_micros: 30,
        ..Usage::default()
    };
    s.io.tools
        .register(Arc::new(typed_tool(
            "spend",
            "test tool",
            move |_: Q, _: ToolContext| async move { Ok(ToolOutput::text("ok").with_usage(spend)) },
        )))
        .unwrap();
    let run = AgentRun::new(
        &persona("tools = ['spend']"),
        vec![Message::text(Role::User, "Go")],
        goal(),
        &s.io,
    )
    .await
    .unwrap();
    (s, run)
}

/// The model call's 20 is refused and saved owed at step 1; the next
/// step records it and its save is lost. Resumed from step 1, the settle
/// takes the same op and the 20 counts once: in the 0.5 shape, the call's
/// saved op; cut to the 0.4 three items, as a 0.4 build saved and settled
/// it, the step-index op, for the first settle and the resume alike.
async fn a_lost_save_after_a_settle_counts_once(as_0_4: bool) {
    let ledger = Refuses::new(&[1]);
    let (s, mut run) = spending_run(vec![text("done")], ledger.clone()).await;
    assert_eq!(
        run.step(&s.io).await,
        troupekit_agent::StepOutcome::Continue
    );
    assert!(run.owes());
    let mut saved = run.checkpoint();
    if as_0_4 {
        for e in saved.state["unrecorded"].as_array_mut().unwrap() {
            e.as_array_mut().unwrap().truncate(3);
        }
        run = AgentRun::from_checkpoint(&saved).unwrap();
    }
    let _ = run.step(&s.io).await;
    assert!(!run.owes());
    assert_eq!(ledger.cost("goal:1"), 20);
    let mut again = AgentRun::from_checkpoint(&saved).unwrap();
    assert!(again.owes());
    let _ = again.step(&s.io).await;
    assert!(!again.owes());
    assert_eq!(
        ledger.cost("goal:1"),
        20,
        "the resumed settle counted the cost again"
    );
}

#[tokio::test]
async fn a_settled_entry_whose_save_was_lost_counts_once_on_resume() {
    a_lost_save_after_a_settle_counts_once(false).await;
}

#[tokio::test]
async fn a_0_4_shaped_owed_entry_whose_save_was_lost_counts_once_on_0_5() {
    a_lost_save_after_a_settle_counts_once(true).await;
}

/// The model call's 20 is owed at step 1 (index 0), recorded at step 2,
/// and the tool's 30, billed mid-step 2 and refused, is saved owed at
/// step 2, index 0 too. The two ops differ by step, so both count.
#[tokio::test]
async fn an_entry_owed_at_one_step_start_and_one_billed_mid_step_both_count() {
    let ledger = Refuses::new(&[1, 3]);
    let (s, mut run) = spending_run(
        vec![calls(&[("c1", "spend")]), text("done")],
        ledger.clone(),
    )
    .await;
    assert_eq!(
        run.step(&s.io).await,
        troupekit_agent::StepOutcome::Continue
    );
    assert!(run.owes());
    assert_eq!(
        run.step(&s.io).await,
        troupekit_agent::StepOutcome::Continue
    );
    assert_eq!(ledger.cost("goal:1"), 20, "the step 1 entry was recorded");
    assert!(run.owes(), "the mid-step tool spend was refused");
    let out = step_to_end(&mut run, &s.io).await;
    assert_eq!(out, troupekit_agent::StepOutcome::Done(json!("done")));
    assert_eq!(
        ledger.cost("goal:1"),
        20 + 30 + 20,
        "an entry went uncounted"
    );
}

/// Two tool spends of 30 on one key are owed at step 2. `settle_owed`
/// records the first and the ledger refuses the second; that save is
/// lost. Resumed from step 2 through `step`, the first takes the same op
/// and counts once, the second counts once, and the step's model call adds 20.
#[tokio::test]
async fn a_partial_settle_owed_then_a_resume_through_step_counts_each_once() {
    let ledger = Refuses::new(&[2, 4]);
    let (s, mut run) = spending_run(
        vec![calls(&[("c1", "spend"), ("c2", "spend")]), text("done")],
        ledger.clone(),
    )
    .await;
    assert_eq!(
        run.step(&s.io).await,
        troupekit_agent::StepOutcome::Continue
    );
    assert_eq!(
        run.step(&s.io).await,
        troupekit_agent::StepOutcome::Continue
    );
    assert_eq!(run.owed().len(), 2, "both tool spends are owed");
    let saved = run.checkpoint();
    assert!(run.settle_owed(&s.io).await.is_err());
    assert_eq!(ledger.cost("goal:1"), 20 + 30);
    drop(run);
    let mut again = AgentRun::from_checkpoint(&saved).unwrap();
    assert_eq!(
        again.step(&s.io).await,
        troupekit_agent::StepOutcome::Continue,
        "the resumed step records both debts and makes the second model call"
    );
    assert!(!again.owes());
    assert_eq!(
        ledger.cost("goal:1"),
        20 + 30 + 30 + 20,
        "each owed tool spend counts once, then the second model call"
    );
}

/// A checkpoint whose saved owed entry carries an op outside 1 to 512
/// characters is refused at load with an error naming the run, never a
/// later panic; a well-formed op loads, one of 512 characters included.
#[tokio::test]
async fn a_saved_op_out_of_bounds_is_refused_at_load() {
    let leader = setup(vec![text("done")], PRICE);
    let run = AgentRun::new(
        &persona(""),
        vec![Message::text(Role::User, "Plan it")],
        goal(),
        &leader.io,
    )
    .await
    .unwrap();
    let with_op = |op: &str| {
        let mut cp = run.checkpoint();
        let usage = serde_json::to_value(Usage::default()).unwrap();
        cp.state["unrecorded"] = json!([["goal:1", usage, null, 0, op]]);
        cp
    };
    assert!(AgentRun::from_checkpoint(&with_op("op-1")).is_ok());
    assert!(
        AgentRun::from_checkpoint(&with_op(&"x".repeat(512))).is_ok(),
        "a saved op of 512 characters, the bound, was refused"
    );
    for op in ["x".repeat(513), String::new()] {
        let loaded = AgentRun::from_checkpoint(&with_op(&op));
        let Err(troupekit_agent::AgentError::Checkpoint(message)) = &loaded else {
            panic!(
                "a saved op of {} characters loaded: {:?}",
                op.len(),
                loaded.err()
            );
        };
        assert!(message.contains(&run.run_id().to_string()), "{message}");
    }
}

/// Runs one call whose first bill lands and then errs, steps the same run
/// on, and returns the ledger's total under the cap key next to the run's.
async fn lost_bill_then_step_on(dedupe: bool) -> (u64, u64) {
    let ledger = Arc::new(LandsThenFails {
        inner: InMemoryLedger::default(),
        fail_at: 1,
        seen: AtomicUsize::new(0),
        dedupe,
    });
    let mut s = setup(vec![text("done")], PRICE);
    s.io.ledger = ledger.clone();
    let mut run = AgentRun::new(&persona(""), crate::run::ask(), goal(), &s.io)
        .await
        .unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        troupekit_agent::StepOutcome::Done(json!("done"))
    );
    assert!(!run.owes());
    assert!(
        ledger.seen.load(Ordering::SeqCst) > 1,
        "the lost write was retried"
    );
    (
        ledger.inner.usage("goal:1").cost_usd_micros,
        run.usage().cost_usd_micros,
    )
}

/// The only bill lands and its reply is lost, so the run keeps it owed
/// under its call op and settles it on the next step; a ledger that
/// overrides `record_once` counts it once.
#[tokio::test]
async fn a_bill_whose_record_lands_then_errs_counts_once() {
    let (ledger, run) = lost_bill_then_step_on(true).await;
    assert!(run > 0);
    assert_eq!(ledger, run, "the landed bill was recorded again");
}

#[tokio::test]
async fn a_ledger_without_record_once_counts_a_landed_bill_twice() {
    let (ledger, run) = lost_bill_then_step_on(false).await;
    assert_eq!(ledger, 2 * run);
}

/// The in-memory ledger keeps a record-once op for 30 days, so a repeat
/// within them counts once, and forgets it after, so a long-lived ledger
/// does not grow without bound; ops taken later outlive earlier ones.
#[tokio::test]
async fn the_in_memory_ledger_forgets_a_record_once_op_after_30_days() {
    const DAY_MS: i64 = 24 * 3_600_000;
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_700_000_000_000));
    let ledger = InMemoryLedger::with_clock(clock.clone());
    let spend = Usage {
        cost_usd_micros: 10,
        ..Default::default()
    };
    ledger.record_once("user:1", spend, "old").await.unwrap();
    clock.advance(10 * DAY_MS);
    ledger.record_once("user:1", spend, "young").await.unwrap();
    clock.advance(20 * DAY_MS - 1);
    ledger.record_once("user:1", spend, "old").await.unwrap();
    ledger.record_once("user:1", spend, "young").await.unwrap();
    assert_eq!(
        ledger.usage("user:1").cost_usd_micros,
        20,
        "an op younger than 30 days counted again"
    );
    clock.advance(2);
    ledger.record_once("user:1", spend, "young").await.unwrap();
    assert_eq!(
        ledger.usage("user:1").cost_usd_micros,
        20,
        "an op 20 days old was forgotten"
    );
    ledger.record_once("user:1", spend, "old").await.unwrap();
    assert_eq!(
        ledger.usage("user:1").cost_usd_micros,
        30,
        "an op older than 30 days was kept for ever"
    );
}

/// A tool hands back debt with no hold and no op, and the only record lands
/// and then errs, so the run retries it. The entry takes an op of its own,
/// so a ledger that dedupes by op counts it once.
#[tokio::test]
async fn a_handed_debt_with_no_hold_or_op_counts_once_when_its_record_lands_then_errs() {
    let ledger = Arc::new(LandsThenFails {
        inner: InMemoryLedger::default(),
        fail_at: 2,
        seen: AtomicUsize::new(0),
        dedupe: true,
    });
    let mut s = setup(vec![calls(&[("c1", "member")]), text("done")], PRICE);
    s.io.ledger = ledger.clone();
    let owed = Usage {
        cost_usd_micros: 300,
        ..Usage::default()
    };
    s.io.tools
        .register(Arc::new(typed_tool(
            "member",
            "test tool",
            move |_: Q, _: ToolContext| async move {
                Ok(ToolOutput::text("ok")
                    .with_owed(vec![OwedEntry::new("goal:1", owed, None, None)]))
            },
        )))
        .unwrap();
    let mut run = AgentRun::new(
        &persona("tools = ['member']"),
        vec![Message::text(Role::User, "Go")],
        goal(),
        &s.io,
    )
    .await
    .unwrap();
    step_to_end(&mut run, &s.io).await;
    assert!(!run.owes());
    assert!(
        ledger.seen.load(Ordering::SeqCst) > 2,
        "the owed entry was recorded"
    );
    assert_eq!(
        ledger.inner.usage("goal:1").cost_usd_micros,
        run.usage().cost_usd_micros + 300,
        "a landed record was recorded again"
    );
}

fn own_key_member(ledger: Arc<dyn UsageLedger>, model: Arc<FakeModel>) -> AgentTool {
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    io.ledger = ledger;
    let own = Limits {
        scope: Some(PeriodLimit {
            key: "own:1".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(io),
        DelegateSettings::default().with_limits(own),
    )
    .unwrap()
}

/// A ledger whose first `fail` records fail with a store error; every later
/// record reaches the in-memory totals.
struct FailsFirst {
    inner: InMemoryLedger,
    fail: usize,
    seen: AtomicUsize,
}

#[async_trait]
impl UsageLedger for FailsFirst {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.seen.fetch_add(1, Ordering::SeqCst) < self.fail {
            return Err(CoreError::Store("database is locked".into()));
        }
        self.inner.record(key, usage).await
    }
}

/// A member with its own scope key that the caller does not share: the
/// ledger refuses its writes while it settles until its step returns
/// `Retry`, so the debt sits under `own:1`, a key the caller never
/// records. The member records it itself before it returns, then reports
/// the transient failure, so its answer is not lost: with a store it
/// resumes with no debt.
#[tokio::test]
async fn a_member_records_its_own_key_debt_before_it_returns() {
    let ledger = Arc::new(FailsFirst {
        inner: InMemoryLedger::default(),
        fail: 2,
        seen: AtomicUsize::new(0),
    });
    let tool = own_key_member(ledger.clone(), FakeModel::new(vec![text("member answer")]));
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0);
    let out = tool.call(json!({"task": "Go"}), &ctx).await.unwrap();
    assert!(out.content.contains("transient failure"), "{}", out.content);
    assert!(out.owed.is_empty() && out.recorded_keys.is_empty());
    assert_eq!(
        ledger.inner.usage("own:1").cost_usd_micros,
        out.usage.cost_usd_micros,
        "the member's debt under its own key was dropped"
    );
    assert!(out.usage.cost_usd_micros > 0);
}

/// The same member on a ledger that stays down: it refuses rather than drop
/// the debt, and says how much is unrecorded.
#[tokio::test]
async fn a_member_that_cannot_record_its_own_key_debt_fails_naming_it() {
    let ledger = Arc::new(DownLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    let tool = own_key_member(ledger.clone(), FakeModel::new(vec![text("member answer")]));
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0);
    let out = tool.call(json!({"task": "Go"}), &ctx).await.unwrap();
    assert!(out.is_error, "{}", out.content);
    let cost = out.usage.cost_usd_micros;
    assert!(cost > 0);
    assert!(
        out.content.contains(&format!("{cost} micro-USD")) && out.content.contains("not recorded"),
        "{}",
        out.content
    );
}

/// A member whose ledger refuses its step record and its first settle try
/// settles on the second try. Each save of the member is the next step, so
/// the stored member carries no debt and a later restore records nothing.
#[tokio::test]
async fn a_member_saved_after_a_retried_settle_carries_no_debt() {
    let ledger = Arc::new(FailsFirst {
        inner: InMemoryLedger::default(),
        fail: 3,
        seen: AtomicUsize::new(0),
    });
    let model = FakeModel::new(vec![text("member answer")]);
    let mut member_io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    member_io.ledger = ledger.clone();
    let store = Arc::new(troupekit_core::inmem::InMemCheckpoints::default());
    let tool = AgentTool::new(
        "helper",
        "Asks the helper.",
        helper(),
        Arc::new(member_io),
        DelegateSettings::default()
            .with_limits(goal())
            .with_store(store.clone()),
    )
    .unwrap();
    let ctx = ToolContext::for_call(troupekit_core::ids::RunId::new(), 3, 0);
    let out = Tool::call(&tool, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    let spent = out.usage.cost_usd_micros;
    assert!(spent > 0);
    assert_eq!(ledger.inner.usage("goal:1").cost_usd_micros, spent);
    let body: serde_json::Value = serde_json::from_str(&out.content).unwrap();
    let id = body["member_run_id"].as_str().unwrap().parse().unwrap();
    let cp = troupekit_core::store::CheckpointStore::latest(store.as_ref(), id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !AgentRun::from_checkpoint(&cp).unwrap().owes(),
        "the stored member keeps debt the ledger already took"
    );
    Tool::call(&tool, json!({"task": "Go"}), &ctx)
        .await
        .unwrap();
    assert_eq!(
        ledger.inner.usage("goal:1").cost_usd_micros,
        spent,
        "a restore recorded the debt again"
    );
}

/// A restored member hands over `goal:1` and owes `user:1`, and the store
/// refuses the hand-over save once. The member settles from the step it
/// was stored at, so each save is the next step: the debt is recorded once
/// per key and the member is saved with nothing owed.
#[tokio::test]
async fn a_member_settles_its_debt_after_one_refused_hand_over_save() {
    let r = Restored::new().await;
    let usage = r.unrecorded()[0][1].clone();
    let stored = r.store.latest.lock().unwrap()[&r.member].step;
    r.store.strict.store(true, Ordering::SeqCst);
    r.store.refuse.store(1, Ordering::SeqCst);
    r.heal_at_hand_over();
    let out = r.call(&["goal:1"]).await;
    assert!(
        !out.content.contains("checkpoint") && !out.content.contains("onflict"),
        "{}",
        out.content
    );
    assert!(out.owed.is_empty() && out.recorded_keys.is_empty());
    assert!(r.unrecorded().is_null(), "{}", r.unrecorded());
    assert!(r.store.latest.lock().unwrap()[&r.member].step > stored);
    let one = serde_json::from_value::<Usage>(usage)
        .unwrap()
        .cost_usd_micros;
    assert_eq!(r.ledger.cost("goal:1"), one);
    assert_eq!(r.ledger.cost("user:1"), one);
}

/// A store that keeps refusing the hand-over save ends the member as
/// failed naming the store error, not a step conflict.
#[tokio::test]
async fn a_member_whose_store_keeps_refusing_names_the_store_error() {
    let r = Restored::new().await;
    r.store.strict.store(true, Ordering::SeqCst);
    r.store.refuse.store(usize::MAX, Ordering::SeqCst);
    r.heal_at_hand_over();
    let out = r.call(&["goal:1"]).await;
    assert!(out.is_error, "{}", out.content);
    assert!(out.content.contains("disk full"), "{}", out.content);
    assert!(!out.content.contains("onflict"), "{}", out.content);
}
