use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use troupekit_agent::run::{AgentRun, StepOutcome};
use troupekit_agent::{InMemoryLedger, Limits, PeriodLimit};
use troupekit_core::error::CoreError;
use troupekit_core::event::{PauseReason, Usage};
use troupekit_core::store::{Hold, UsageLedger};
use troupekit_core::tool::ToolSpec;
use troupekit_tools::{Tool, ToolContext, ToolError, ToolOutput, typed_tool};

use crate::run::{PRICE, Q, ask, calls, persona, run_to_end, setup, step_to_end, text};

const CAP: u64 = 1_000_000;

fn user_cap() -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: CAP,
        }),
        ..Limits::default()
    }
}

/// A ledger with store holds kept as SQLite keeps them: a hold checks every
/// cap against its total and live holds, and `record_held` records a key
/// once per hold and ends the hold on that key, so a second record under
/// the same hold and key adds nothing.
#[derive(Default)]
struct HoldsLedger {
    inner: InMemoryLedger,
    holds: Mutex<BTreeMap<u64, (Vec<String>, u64)>>,
    next: AtomicU64,
    refuse: AtomicBool,
}

impl HoldsLedger {
    fn held_now(&self, key: &str) -> u64 {
        let holds = self.holds.lock().unwrap();
        holds
            .values()
            .filter(|(keys, _)| keys.iter().any(|k| k == key))
            .map(|(_, a)| a)
            .sum()
    }
}

#[async_trait]
impl UsageLedger for HoldsLedger {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(CoreError::Store("the ledger refuses records".into()));
        }
        self.inner.record(key, usage).await
    }

    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        let mut totals = Vec::with_capacity(caps.len());
        for (key, _) in caps {
            totals.push(self.inner.period_total(key).await?);
        }
        for (at, ((key, cap), total)) in caps.iter().zip(totals).enumerate() {
            if total + self.held_now(key) + amount > *cap {
                return Ok(Hold::Crossed(at));
            }
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let keys = caps.iter().map(|(k, _)| k.to_string()).collect();
        self.holds.lock().unwrap().insert(id, (keys, amount));
        Ok(Hold::Held(id))
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        Ok(self.held_now(key))
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.holds.lock().unwrap().remove(&id);
        Ok(())
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(CoreError::Store("the ledger refuses records".into()));
        }
        let holds_key = {
            let mut holds = self.holds.lock().unwrap();
            match holds.get_mut(&hold) {
                Some((keys, _)) if keys.iter().any(|k| k == key) => {
                    keys.retain(|k| k != key);
                    Some(true)
                }
                Some(_) => Some(false),
                None => None,
            }
        };
        match holds_key {
            Some(false) => Ok(()),
            _ => self.inner.record(key, usage).await,
        }
    }
}

/// A tool that spends its whole cap once both runs are inside it, or after
/// 300 ms, so two runs of one user overlap their tool steps.
fn spends_its_cap(gate: Arc<tokio::sync::Barrier>) -> Arc<dyn Tool> {
    Arc::new(typed_tool(
        "spend",
        "spends its cap",
        move |_: Q, ctx: ToolContext| {
            let gate = gate.clone();
            async move {
                let _ = tokio::time::timeout(Duration::from_millis(300), gate.wait()).await;
                let cost = ctx.max_usd_micros.unwrap_or(0);
                Ok(ToolOutput::text("spent").with_usage(Usage {
                    cost_usd_micros: cost,
                    ..Default::default()
                }))
            }
        },
    ))
}

#[tokio::test]
async fn two_runs_of_one_user_never_both_spend_the_room_in_tools() {
    let mut s = setup(
        vec![
            calls(&[("c1", "spend")]),
            calls(&[("c2", "spend")]),
            text("a"),
            text("b"),
        ],
        PRICE,
    );
    s.io.tools
        .register(spends_its_cap(Arc::new(tokio::sync::Barrier::new(2))))
        .unwrap();
    let mut a = AgentRun::new(&persona("tools = ['spend']"), ask(), user_cap(), &s.io)
        .await
        .unwrap();
    let mut b = AgentRun::new(&persona("tools = ['spend']"), ask(), user_cap(), &s.io)
        .await
        .unwrap();
    let _ = tokio::join!(run_to_end(&mut a, &s.io), run_to_end(&mut b, &s.io));
    let total = s.ledger.period_total("user:u").await.unwrap();
    assert!(total > 0, "the tools spent nothing");
    assert!(
        total <= CAP,
        "two runs of one user spent {total} under a cap of {CAP}"
    );
}

/// A tool that takes no hold, wrapping `inner`.
struct Free(Arc<dyn Tool>);

#[async_trait]
impl Tool for Free {
    fn spec(&self) -> &ToolSpec {
        self.0.spec()
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.0.call(args, ctx).await
    }

    fn needs_held_room(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn a_step_of_free_tools_takes_no_hold() {
    let mut s = setup(vec![calls(&[("c1", "free")]), text("done")], PRICE);
    let ledger = s.ledger.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let looked = seen.clone();
    let inner = typed_tool("free", "reads the room", move |_: Q, _ctx: ToolContext| {
        let (ledger, looked) = (ledger.clone(), looked.clone());
        async move {
            let room = troupekit_agent::budget::period_room(&user_cap(), ledger.as_ref())
                .await
                .unwrap();
            let total = ledger.period_total("user:u").await.unwrap();
            looked.lock().unwrap().push((room, total));
            Ok(ToolOutput::text("free"))
        }
    });
    s.io.tools
        .register(Arc::new(Free(Arc::new(inner))))
        .unwrap();
    let mut run = AgentRun::new(&persona("tools = ['free']"), ask(), user_cap(), &s.io)
        .await
        .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(_)
    ));
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let (room, total) = seen[0];
    assert_eq!(
        room,
        Some(CAP - total),
        "a free tool's step held room: {seen:?}"
    );
}

async fn spend_the_rest_of_the_cap(s: &crate::run::Setup, key: &str) {
    let left = CAP - s.ledger.period_total(key).await.unwrap();
    s.ledger
        .record(
            key,
            Usage {
                cost_usd_micros: left,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(s.ledger.period_total(key).await.unwrap(), CAP);
}

async fn tool_step_at_a_spent_cap(needs_room: bool) -> (StepOutcome, usize, u64) {
    let mut s = setup(vec![calls(&[("c1", "pay")]), text("done")], PRICE);
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = ran.clone();
    let inner = typed_tool("pay", "pays 700", move |_: Q, _ctx: ToolContext| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text("paid").with_usage(Usage {
                cost_usd_micros: 700,
                ..Default::default()
            }))
        }
    });
    let tool: Arc<dyn Tool> = match needs_room {
        true => Arc::new(inner),
        false => Arc::new(Free(Arc::new(inner))),
    };
    s.io.tools.register(tool).unwrap();
    let mut run = AgentRun::new(&persona("tools = ['pay']"), ask(), user_cap(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    spend_the_rest_of_the_cap(&s, "user:u").await;
    let out = step_to_end(&mut run, &s.io).await;
    let total = s.ledger.period_total("user:u").await.unwrap();
    (out, ran.load(Ordering::SeqCst), total)
}

#[tokio::test]
async fn a_paid_tool_is_refused_when_the_period_cap_is_spent() {
    let (out, ran, total) = tool_step_at_a_spent_cap(true).await;
    assert!(
        matches!(out, StepOutcome::Paused(PauseReason::Budget { ref limit }) if limit == "user"),
        "a spent cap admitted the paid tool: {out:?}"
    );
    assert_eq!(ran, 0);
    assert_eq!(total, CAP);
}

#[tokio::test]
async fn a_tool_that_takes_no_hold_still_runs_at_a_spent_cap() {
    let (_, ran, _) = tool_step_at_a_spent_cap(false).await;
    assert_eq!(ran, 1);
}

#[tokio::test]
async fn two_paid_tools_in_one_step_are_each_held_and_recorded_once() {
    let mut s = setup(
        vec![calls(&[("c1", "pay"), ("c2", "pay")]), text("done")],
        PRICE,
    );
    let ledger = Arc::new(HoldsLedger::default());
    s.io.ledger = ledger.clone();
    let pay = typed_tool("pay", "spends 1000", |_: Q, ctx: ToolContext| async move {
        assert!(ctx.max_usd_micros.is_some_and(|max| max >= 1_000));
        Ok(ToolOutput::text("paid").with_usage(Usage {
            cost_usd_micros: 1_000,
            ..Default::default()
        }))
    });
    s.io.tools.register(Arc::new(pay)).unwrap();
    let mut run = AgentRun::new(&persona("tools = ['pay']"), ask(), user_cap(), &s.io)
        .await
        .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(_)
    ));
    assert!(run.usage().cost_usd_micros >= 2_000);
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        run.usage().cost_usd_micros,
        "both tools' spend is recorded once"
    );
    assert_eq!(ledger.held_now("user:u"), 0, "a hold outlived the step");
    assert_eq!(
        ledger.next.load(Ordering::SeqCst),
        4,
        "two model calls and one hold per paid tool"
    );
}

/// A run with the record on that asked for one paid tool, restored from
/// its checkpoint with a record pattern that no longer compiles, on a
/// ledger with store holds. Output: the run at its tool step, the ledger
/// and how many times the tool ran.
async fn restored_with_a_bad_record(
    refuse: bool,
) -> (
    AgentRun,
    Arc<HoldsLedger>,
    crate::run::Setup,
    Arc<AtomicU64>,
) {
    let mut s = setup(vec![calls(&[("c1", "pay")]), text("done")], PRICE);
    let ledger = Arc::new(HoldsLedger::default());
    s.io.ledger = ledger.clone();
    s.io.interactions = Some(Arc::new(troupekit_core::inmem::InMemInteractions::default()));
    let ran = Arc::new(AtomicU64::new(0));
    let count = ran.clone();
    let pay = typed_tool("pay", "spends 30", move |_: Q, _ctx: ToolContext| {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text("paid").with_usage(Usage {
                cost_usd_micros: 30,
                ..Default::default()
            }))
        }
    });
    s.io.tools.register(Arc::new(pay)).unwrap();
    let p =
        persona("tools = ['pay']\n[record]\nenabled = true\n[record.redact]\nkinds = ['email']");
    let mut run = AgentRun::new(&p, ask(), user_cap(), &s.io).await.unwrap();
    assert!(matches!(run.step(&s.io).await, StepOutcome::Continue));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "the first step only asks for the tool"
    );
    let mut cp = run.checkpoint();
    cp.state["spec"]["record"]["pattern"] =
        serde_json::json!([{"name": "order", "regex": "ORD-("}]);
    let run = AgentRun::from_checkpoint(&cp).unwrap();
    ledger.refuse.store(refuse, Ordering::SeqCst);
    (run, ledger, s, ran)
}

/// The record's redaction fails after the paid tool ran. Its 30 micros
/// must still reach the run and the ledger once, and its hold must end;
/// before, the step returned `Failed` first and released the hold, so
/// the run and the ledger both missed the spend.
#[tokio::test]
async fn a_failed_tool_record_keeps_the_paid_tool_spend() {
    let (mut run, ledger, s, ran) = restored_with_a_bad_record(false).await;
    let (before, total) = (
        run.usage().cost_usd_micros,
        ledger.period_total("user:u").await.unwrap(),
    );
    assert_eq!(before, total, "the model call was recorded");
    let StepOutcome::Failed(error) = run.step(&s.io).await else {
        panic!("a record that cannot redact fails the run");
    };
    assert!(error.contains("record.redact"), "{error}");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert_eq!(
        run.usage().cost_usd_micros,
        before + 30,
        "the run dropped the paid tool spend"
    );
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        total + 30,
        "the ledger did not count the paid tool spend exactly once"
    );
    assert!(!run.owes());
    assert_eq!(
        ledger.held_now("user:u"),
        0,
        "the tool's hold outlived its record"
    );
}

/// As above, but the ledger refuses the record. The spend must stay owed
/// under the tool's store hold, and the hold must keep counting it; before,
/// the step released the hold and owed nothing, so no cap counted it. The
/// failed run reports `Retry` while it owes, then `Failed` on the step that
/// records the spend once.
#[tokio::test]
async fn a_failed_tool_record_keeps_refused_spend_owed_under_its_hold() {
    let (mut run, ledger, s, _) = restored_with_a_bad_record(true).await;
    let total = ledger.period_total("user:u").await.unwrap();
    assert!(matches!(run.step(&s.io).await, StepOutcome::Retry { .. }));
    assert!(matches!(
        run.state(),
        troupekit_agent::run::RunState::Failed { .. }
    ));
    let owed = run.owed();
    assert_eq!(owed.len(), 1, "{owed:?}");
    let (key, usage, hold) = &owed[0];
    assert_eq!(key, "user:u");
    assert_eq!(usage.cost_usd_micros, 30);
    assert!(hold.is_some(), "the owed spend lost its store hold id");
    assert!(
        ledger.held_now("user:u") >= 30,
        "no hold counts the owed spend"
    );
    assert_eq!(ledger.period_total("user:u").await.unwrap(), total);
    ledger.refuse.store(false, Ordering::SeqCst);
    assert!(matches!(run.step(&s.io).await, StepOutcome::Failed(_)));
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        total + 30,
        "the owed tool spend was not counted exactly once"
    );
    assert_eq!(
        ledger.held_now("user:u"),
        0,
        "the recorded spend is still held"
    );
}

#[tokio::test]
async fn a_paid_tool_is_refused_when_the_run_cap_is_spent() {
    let mut s = setup(vec![calls(&[("c1", "pay")]), text("done")], PRICE);
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = ran.clone();
    let pay = typed_tool("pay", "pays 700", move |_: Q, _ctx: ToolContext| {
        let seen = seen.clone();
        async move {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text("paid").with_usage(Usage {
                cost_usd_micros: 700,
                ..Default::default()
            }))
        }
    });
    s.io.tools.register(Arc::new(pay)).unwrap();
    let mut run = AgentRun::new(&persona("tools = ['pay']"), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let tight = Limits {
        run: Some(run.usage().cost_usd_micros),
        ..Limits::default()
    };
    let mut cp = run.checkpoint();
    cp.state["limits"] = serde_json::to_value(&tight).unwrap();
    let mut run = AgentRun::from_checkpoint(&cp).unwrap();
    let out = step_to_end(&mut run, &s.io).await;
    assert!(
        matches!(out, StepOutcome::Paused(PauseReason::Budget { ref limit }) if limit == "run"),
        "a spent run cap admitted the paid tool: {out:?}"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0, "a paid tool ran at cap 0");
}

/// Another run holding all the room left in a user's period keeps it: a
/// tool step whose tool honours its cap adds nothing beside that hold, with
/// store holds and with holds kept in process.
#[tokio::test]
async fn a_tool_step_beside_a_full_hold_adds_nothing_to_the_period() {
    let ledgers: [Arc<dyn UsageLedger>; 2] = [
        Arc::new(HoldsLedger::default()),
        Arc::new(InMemoryLedger::default()),
    ];
    for ledger in ledgers {
        let r = tool_step_beside_a_full_hold(ledger, true).await;
        assert!(
            r.after_tool + r.held <= CAP,
            "total {} and held {} pass the cap; told {:?}, {:?}",
            r.after_tool,
            r.held,
            r.told,
            r.out
        );
        assert_eq!(r.settled, CAP);
    }
}

struct HeldByAnother {
    out: StepOutcome,
    told: Vec<Option<u64>>,
    after_tool: u64,
    held: u64,
    settled: u64,
}

type Told = Arc<Mutex<Vec<Option<u64>>>>;

/// A tool costing `price` that notes the cap it is told. One that honours
/// the cap spends at most it and errors at a cap of 0, else it spends
/// `price` whatever it is told. A `price` of `None` spends the whole cap.
fn priced(price: Option<u64>, honours: bool, told: Told) -> Arc<dyn Tool> {
    Arc::new(typed_tool("pay", "pays", move |_: Q, ctx: ToolContext| {
        let cap = ctx.max_usd_micros;
        told.lock().unwrap().push(cap);
        async move {
            if honours && cap == Some(0) {
                return Ok(ToolOutput::error("no room"));
            }
            let price = price.or(cap).unwrap_or(0);
            let cost_usd_micros = match cap {
                Some(cap) if honours => price.min(cap),
                _ => price,
            };
            Ok(ToolOutput::text("paid").with_usage(Usage {
                cost_usd_micros,
                ..Default::default()
            }))
        }
    }))
}

/// The model asks for a tool costing 700, another run then holds all the
/// room left, the tool step runs, and the other run spends what it held.
async fn tool_step_beside_a_full_hold(
    ledger: Arc<dyn UsageLedger>,
    honours: bool,
) -> HeldByAnother {
    let mut s = setup(vec![calls(&[("c1", "pay")]), text("done")], PRICE);
    s.io.ledger = ledger.clone();
    let told = Told::default();
    s.io.tools
        .register(priced(Some(700), honours, told.clone()))
        .unwrap();
    let mut run = AgentRun::new(&persona("tools = ['pay']"), ask(), user_cap(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let other = troupekit_agent::budget::hold_period_room(&user_cap(), ledger.as_ref())
        .await
        .unwrap()
        .expect("a period cap is set");
    let held = other.amount();
    let before = ledger.period_total("user:u").await.unwrap();
    assert_eq!(held, CAP - before, "the other run holds all that is left");
    let out = run.step(&s.io).await;
    let after_tool = ledger.period_total("user:u").await.unwrap();
    let spend = Usage {
        cost_usd_micros: held,
        ..Default::default()
    };
    ledger.record("user:u", spend).await.unwrap();
    other.release(ledger.as_ref()).await.unwrap();
    let told = told.lock().unwrap().clone();
    HeldByAnother {
        out,
        told,
        after_tool,
        held,
        settled: ledger.period_total("user:u").await.unwrap(),
    }
}

/// While a tool's spend is owed, the run starts no further tool: it retries
/// the record first, and once that fills the cap it pauses.
#[tokio::test]
async fn a_run_starts_no_further_tool_while_a_tools_spend_is_owed() {
    let mut s = setup(
        vec![
            calls(&[("c1", "pay")]),
            calls(&[("c2", "pay")]),
            text("done"),
        ],
        PRICE,
    );
    let ledger = Arc::new(HoldsLedger::default());
    s.io.ledger = ledger.clone();
    let told = Told::default();
    s.io.tools
        .register(priced(None, true, told.clone()))
        .unwrap();
    let mut run = AgentRun::new(&persona("tools = ['pay']"), ask(), user_cap(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    ledger.refuse.store(true, Ordering::SeqCst);
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let total = ledger.period_total("user:u").await.unwrap();
    assert!(run.owes(), "the refused spend is owed");
    assert!(total + ledger.held_now("user:u") <= CAP);
    assert!(matches!(run.step(&s.io).await, StepOutcome::Retry { .. }));
    assert_eq!(told.lock().unwrap().len(), 1, "a tool ran while one owed");
    ledger.refuse.store(false, Ordering::SeqCst);
    let out = step_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Paused(_)), "{out:?}");
    assert_eq!(told.lock().unwrap().len(), 1);
    assert_eq!(ledger.period_total("user:u").await.unwrap(), CAP);
    assert_eq!(ledger.held_now("user:u"), 0);
}

fn user_cap_below_tight_call_and_run() -> Limits {
    Limits {
        call: Some(1),
        run: Some(1),
        ..user_cap()
    }
}

#[tokio::test]
async fn a_hold_outside_a_call_ignores_the_call_and_run_caps() {
    let ledger = InMemoryLedger::default();
    let limits = user_cap_below_tight_call_and_run();
    let held = troupekit_agent::budget::hold_room(&limits, 100, &ledger)
        .await
        .unwrap()
        .expect("a period cap is set")
        .expect("only the period caps bound this hold");
    assert_eq!(held.amount(), 100);
    held.release(&ledger).await.unwrap();
    let all = troupekit_agent::budget::hold_period_room(&limits, &ledger)
        .await
        .unwrap()
        .expect("a period cap is set");
    assert_eq!(all.amount(), CAP);
    all.release(&ledger).await.unwrap();
}

#[tokio::test]
async fn a_tool_hold_above_the_call_cap_is_still_admitted() {
    let mut s = setup(vec![calls(&[("c1", "pay")]), text("done")], PRICE);
    let pay = typed_tool("pay", "spends 1000", |_: Q, ctx: ToolContext| async move {
        assert!(ctx.max_usd_micros.is_some_and(|max| max > 100_000));
        Ok(ToolOutput::text("paid").with_usage(Usage {
            cost_usd_micros: 1_000,
            ..Default::default()
        }))
    });
    s.io.tools.register(Arc::new(pay)).unwrap();
    let limits = Limits {
        call: Some(100_000),
        ..user_cap()
    };
    let mut run = AgentRun::new(&persona("tools = ['pay']"), ask(), limits, &s.io)
        .await
        .unwrap();
    let out = run_to_end(&mut run, &s.io).await;
    assert!(matches!(out, StepOutcome::Done(_)), "{out:?}");
}
