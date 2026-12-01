use crate::run::{calls, persona, setup, step_to_end, text, FakeModel, PRICE, Q};
use async_trait::async_trait;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use troupekit_agent::io::SimpleIo;
use troupekit_agent::{
    AgentRun, AgentTool, DelegateSettings, InMemoryLedger, Limits, PeriodLimit, Persona,
};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::message::{Message, Role};
use troupekit_core::store::UsageLedger;
use troupekit_tools::{typed_tool, ToolContext, ToolOutput, ToolRegistry};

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

/// The member records its first call, the ledger refuses its second, and
/// the member stops owing that one. The caller must record only the owed
/// call under the shared key, never the member's whole usage again.
#[tokio::test]
async fn a_member_hands_over_only_what_it_owes_on_a_shared_key() {
    let ledger = FailsOnce::new(3);
    let mut leader = setup(vec![calls(&[("c1", "helper")]), text("done")], PRICE);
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

/// A stored member that owes hands its debt over and is saved without it,
/// so a later restore of the member never records it a second time.
#[tokio::test]
async fn a_stored_member_is_saved_without_the_debt_it_hands_over() {
    let ledger = FailsOnce::new(1);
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
        out.owed,
        [("goal:1".to_string(), out.usage)],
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
    assert_eq!(ledger.cost("goal:1"), 0);
}
