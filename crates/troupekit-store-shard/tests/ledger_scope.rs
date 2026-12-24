use async_trait::async_trait;
use serde_json::{Map, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;
use troupekit_agent::budget::{InMemoryLedger, hold_room};
use troupekit_agent::run::{AgentRun, StepOutcome};
use troupekit_agent::{
    Limits, MemorySource, PeriodLimit, Persona, PersonaLoader, SimpleIo, UsageLedger,
};
use troupekit_core::clock::FixedClock;
use troupekit_core::error::CoreError;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory};
use troupekit_core::message::{Message, Role};
use troupekit_core::store::{CheckpointStore, Hold, JobQueue, JobState, random_hold_id};
use troupekit_graph::testing::{FnModel, FnTool, text_reply};
use troupekit_graph::{GraphIo, GraphRun, GraphStatus, SimpleGraphIo, Workflow};
use troupekit_host::{InMemQueue, Runner, TickOptions, TickReport};
use troupekit_providers::route::{RoutePolicy, RoutedModel};
use troupekit_providers::{CompletionRequest, Model, Price};
use troupekit_store_conformance::{Cap, Cases, Opened, START_MS, StoreFactory, Stores, run};
use troupekit_store_shard::{Directory, Router, Shard, Sharded, TenantLedger};
use troupekit_store_sqlite::SqliteStore;
use troupekit_tools::{ToolOutput, ToolRegistry};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};
const COST: u64 = 700;
const PLAN_ONLY: &str = "name = 'p'\nstart = 'plan'\n[state]\ngoal = 'string'\nplan = '{steps: list}'\n[[nodes]]\nid = 'plan'\nkind = 'agent'\npersona = 'planner'\nprompt = 'Plan.'\nreads = ['goal']\nwrites = 'plan'\n[[nodes]]\nid = 'done'\nkind = 'end'\n[[edges]]\nfrom = 'plan'\nto = 'done'\n";
const ONE_TOOL: &str = "name = 'w'\nstart = 'a'\n[state]\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
const PERSONA: &str = "name = 'planner'\ndisplay_name = 'P'\nrole = 'Plans.'\ngoal = 'A plan.'\ninstructions = 'Plan it.'\nmodel = 'fake/m'\n[output]\nsteps = 'list'\n";

struct Env {
    sharded: Sharded,
    ledger: Arc<SqliteStore>,
    io: Arc<dyn GraphIo>,
    clock: Arc<FixedClock>,
    acme_queue: Arc<InMemQueue>,
    _dir: tempfile::TempDir,
}

fn shard(name: &str, queue: Arc<InMemQueue>) -> Shard {
    Shard::from_parts(
        name,
        Arc::new(InMemCheckpoints::with_history()),
        Arc::new(InMemMemory::default()),
        Arc::new(InMemBlobs::default()),
        queue,
    )
}

fn model() -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", |_| {
        text_reply(r#"{"steps": ["warm up", "run"]}"#, 10)
    }))
}

async fn env(tool_cost: u64) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(
        SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
    );
    let clock = Arc::new(FixedClock::new(1_000_000));
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("t", move |_, _| async move {
            Ok(ToolOutput::text("ok").with_usage(Usage {
                cost_usd_micros: tool_cost,
                ..Usage::default()
            }))
        }))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    agent.clock = clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("planner.toml".to_string(), PERSONA.to_string())],
    ))]);
    let io: Arc<dyn GraphIo> = Arc::new(SimpleGraphIo::new(Arc::new(agent), personas));
    let router = Router::Directory(
        Directory::new("main")
            .tenant("acme", "acme-db")
            .tenant("globex", "globex-db")
            .strict(),
    );
    let queue = || Arc::new(InMemQueue::new(clock.clone()));
    let acme_queue = queue();
    let parts = vec![
        shard("main", queue()),
        shard("acme-db", acme_queue.clone()),
        shard("globex-db", queue()),
    ];
    Env {
        sharded: Sharded::open(parts, router).await.unwrap(),
        ledger,
        io,
        clock,
        acme_queue,
        _dir: dir,
    }
}

fn host_limits(
    sharded: &Sharded,
    user_cap: u64,
) -> impl Fn(
    RunId,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Limits, CoreError>> + Send>>
+ Send
+ Sync
+ 'static {
    let sharded = sharded.clone();
    move |id| {
        let sharded = sharded.clone();
        Box::pin(async move {
            let tenant = sharded
                .tenant_of(id)
                .await?
                .ok_or_else(|| CoreError::NotFound("no tenant".into()))?;
            Ok(Limits {
                user: Some(PeriodLimit {
                    key: format!("{tenant}:user-1"),
                    max_usd_micros: user_cap,
                }),
                scope: Some(PeriodLimit {
                    key: format!("{tenant}:day"),
                    max_usd_micros: 10_000_000,
                }),
                ..Limits::default()
            })
        })
    }
}

fn runner(env: &Env, user_cap: u64) -> Runner {
    let inner: Arc<dyn UsageLedger> = env.ledger.clone();
    runner_over(env, env.io.clone(), inner, user_cap)
}

fn runner_over(
    env: &Env,
    io: Arc<dyn GraphIo>,
    inner: Arc<dyn UsageLedger>,
    user_cap: u64,
) -> Runner {
    Runner::new(
        Arc::new(env.sharded.clone()),
        Arc::new(env.sharded.clone()),
        io,
    )
    .ledger_for(env.sharded.tenant_ledgers(inner))
    .limits_for(host_limits(&env.sharded, user_cap))
}

fn usage(cost: u64) -> Usage {
    Usage {
        cost_usd_micros: cost,
        ..Usage::default()
    }
}

fn goal() -> Map<String, serde_json::Value> {
    [("goal".to_string(), json!("a week"))]
        .into_iter()
        .collect()
}

fn acme_limits() -> Limits {
    Limits {
        user: Some(PeriodLimit {
            key: "acme:user-1".into(),
            max_usd_micros: COST,
        }),
        ..Limits::default()
    }
}

async fn submit(
    env: &Env,
    flow: &str,
    input: Map<String, serde_json::Value>,
    craft: impl FnOnce(&mut serde_json::Value),
) -> RunId {
    let wf = Workflow::parse("test/wf.toml", flow).unwrap();
    let run = GraphRun::new(wf, input, acme_limits(), env.io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    let mut cp = run.checkpoint();
    craft(&mut cp.state);
    let acme = env.sharded.tenant("acme").unwrap();
    acme.save(cp).await.unwrap();
    JobQueue::enqueue(&acme, id, 1_000_000).await.unwrap();
    id
}

async fn tick(env: &Env, user_cap: u64) -> TickReport {
    runner(env, user_cap)
        .tick(TickOptions::default())
        .await
        .unwrap()
}

async fn assert_budget_pause(env: &Env, id: RunId, report: &TickReport) {
    assert_eq!(report.processed, 1, "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    let cp = env.sharded.latest(id).await.unwrap().unwrap();
    let status = GraphRun::from_checkpoint(&cp).unwrap().status().clone();
    assert!(
        matches!(status, GraphStatus::WaitingBudget { .. }),
        "{status:?}"
    );
}

async fn saved_cost(env: &Env, id: RunId) -> u64 {
    let cp = env.sharded.latest(id).await.unwrap().unwrap();
    GraphRun::from_checkpoint(&cp)
        .unwrap()
        .usage()
        .cost_usd_micros
}

async fn full_user_cap(env: &Env) {
    env.ledger.record("acme:user-1", usage(COST)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s1_a_stored_limits_key_of_another_tenant_does_not_move_the_spend() {
    let env = env(0).await;
    full_user_cap(&env).await;
    let id = submit(&env, PLAN_ONLY, goal(), |state| {
        state["limits"]["user"] = json!({"key": "globex:user-9", "max_usd_micros": u64::MAX});
    })
    .await;
    let report = tick(&env, COST).await;
    assert_budget_pause(&env, id, &report).await;
    assert_eq!(env.ledger.period_total("globex:user-9").await.unwrap(), 0);
    assert_eq!(env.ledger.period_total("acme:user-1").await.unwrap(), COST);
    assert_eq!(
        saved_cost(&env, id).await,
        0,
        "acme's paid call is refused at its host cap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s2_emptied_limits_do_not_lift_the_host_cap() {
    let env = env(0).await;
    full_user_cap(&env).await;
    let id = submit(&env, PLAN_ONLY, goal(), |state| {
        state["limits"] = json!({});
    })
    .await;
    let report = tick(&env, COST).await;
    assert_budget_pause(&env, id, &report).await;
    assert_eq!(env.ledger.period_total("acme:user-1").await.unwrap(), COST);
    assert_eq!(
        saved_cost(&env, id).await,
        0,
        "acme's paid call is refused at its host cap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_an_owed_entry_cannot_free_another_tenants_hold() {
    let env = env(0).await;
    let Hold::Held(victim) = env
        .ledger
        .hold(&[("globex:user-9", 1_000_000)], 500)
        .await
        .unwrap()
    else {
        panic!("victim hold");
    };
    let owed = json!([["globex:user-9", usage(1), victim]]);
    submit(&env, PLAN_ONLY, goal(), |state| state["owed"] = owed).await;
    tick(&env, 1_000_000).await;
    assert_eq!(env.ledger.held("globex:user-9").await.unwrap(), 500);
    assert_eq!(env.ledger.period_total("globex:user-9").await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s4_an_unchanged_checkpoint_at_a_full_cap_is_refused() {
    let env = env(0).await;
    full_user_cap(&env).await;
    let id = submit(&env, PLAN_ONLY, goal(), |_| {}).await;
    let report = tick(&env, COST).await;
    assert_budget_pause(&env, id, &report).await;
    assert_eq!(env.ledger.period_total("acme:user-1").await.unwrap(), COST);
    assert_eq!(saved_cost(&env, id).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g1_a_graph_owed_entry_cannot_charge_or_end_another_tenants_key() {
    let env = env(0).await;
    let Hold::Held(victim) = env
        .ledger
        .hold(&[("globex:day", 1_000_000)], 900_000)
        .await
        .unwrap()
    else {
        panic!("victim hold");
    };
    let owed = json!([
        ["globex:day", usage(0), victim],
        ["globex:user", usage(5_000_000), null]
    ]);
    submit(&env, ONE_TOOL, Map::new(), |state| state["owed"] = owed).await;
    tick(&env, 1_000_000).await;
    assert_eq!(env.ledger.held("globex:day").await.unwrap(), 900_000);
    assert_eq!(env.ledger.period_total("globex:user").await.unwrap(), 0);
    env.ledger
        .record_held("globex:day", usage(900_000), victim)
        .await
        .unwrap();
    assert_eq!(
        env.ledger.period_total("globex:day").await.unwrap(),
        900_000
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g2_stored_limits_cannot_move_a_paid_call_to_another_tenants_key() {
    let env = env(300_000).await;
    let id = submit(&env, ONE_TOOL, Map::new(), |state| {
        state["limits"] = json!({"call": null, "run": null, "scope": {"key": "globex:day", "max_usd_micros": 9_000_000_000u64}, "user": null});
    })
    .await;
    tick(&env, 1_000_000).await;
    assert_eq!(env.ledger.period_total("globex:day").await.unwrap(), 0);
    assert_eq!(env.ledger.period_total("acme:day").await.unwrap(), 300_000);
    assert_eq!(saved_cost(&env, id).await, 300_000);
}

#[tokio::test]
async fn d2_release_never_ends_a_debt_hold() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(SqliteStore::open(dir.path().join("l.db")).await.unwrap());
    let acme = TenantLedger::for_tenant(ledger.clone(), "acme").unwrap();
    let debt = acme
        .hold_debt(&["acme:user-1"], 700)
        .await
        .unwrap()
        .unwrap();
    acme.release(debt).await.unwrap();
    assert_eq!(acme.held("acme:user-1").await.unwrap(), 700);
    let call = acme.hold(&[("acme:user-1", 10_000)], 100).await.unwrap();
    let Hold::Held(call) = call else {
        panic!("a call hold");
    };
    acme.release(call).await.unwrap();
    assert_eq!(acme.held("acme:user-1").await.unwrap(), 700);
}

#[tokio::test]
async fn a_tenant_repeats_its_debt_once_and_takes_no_other_id() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(SqliteStore::open(dir.path().join("l.db")).await.unwrap());
    let acme = TenantLedger::for_tenant(ledger.clone(), "acme").unwrap();
    let globex = TenantLedger::for_tenant(ledger.clone(), "globex").unwrap();
    let id = random_hold_id();
    for _ in 0..2 {
        let got = acme.hold_debt_once(id, &["acme:day"], 700).await;
        assert_eq!(got.unwrap(), Some(id));
    }
    assert_eq!(acme.held("acme:day").await.unwrap(), 700);
    let outside = acme.hold_debt_once(random_hold_id(), &["globex:day"], 700);
    assert!(outside.await.is_err());
    let taken = globex.hold_debt_once(id, &["globex:day"], 700).await;
    let text = taken.unwrap_err().to_string();
    assert!(text.ends_with("the debt id is already taken"), "{text}");
    assert_eq!(ledger.held("globex:day").await.unwrap(), 0);
    assert_eq!(ledger.held("acme:day").await.unwrap(), 700);
}

fn agent_io(ledger: Arc<dyn UsageLedger>) -> SimpleIo {
    let mut io = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model(), PRICE);
    io.ledger = ledger;
    io.clock = Arc::new(FixedClock::new(1_000));
    io
}

async fn crafted_agent_step(env: &Env, craft: impl FnOnce(&mut serde_json::Value)) -> StepOutcome {
    let inner: Arc<dyn UsageLedger> = env.ledger.clone();
    let io = agent_io(Arc::new(TenantLedger::for_tenant(inner, "acme").unwrap()));
    let persona = Persona::parse("test/p.toml", PERSONA).unwrap();
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "acme:day".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let run = AgentRun::new(
        &persona,
        vec![Message::text(Role::User, "go")],
        limits.clone(),
        &io,
    )
    .await
    .unwrap();
    let mut cp = run.checkpoint();
    craft(&mut cp.state);
    let view = env.sharded.tenant("acme").unwrap();
    view.save(cp).await.unwrap();
    let cp = view.latest(run.run_id()).await.unwrap().unwrap();
    let mut crafted = AgentRun::from_checkpoint(&cp).unwrap();
    crafted.tighten(&limits);
    loop {
        let out = crafted.step(&io).await;
        if out != StepOutcome::Continue {
            return out;
        }
    }
}

async fn victim_hold(env: &Env) -> u64 {
    let Hold::Held(id) = env
        .ledger
        .hold(&[("globex:day", 1_000_000)], 900_000)
        .await
        .unwrap()
    else {
        panic!("victim hold");
    };
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_an_own_key_with_another_tenants_hold_id_does_not_free_it() {
    let env = env(0).await;
    let victim = victim_hold(&env).await;
    let owed = json!([["acme:day", usage(0), victim]]);
    crafted_agent_step(&env, |state| state["unrecorded"] = owed).await;
    assert_eq!(env.ledger.held("globex:day").await.unwrap(), 900_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_a_foreign_key_with_a_foreign_hold_does_not_end_it() {
    let env = env(0).await;
    let victim = victim_hold(&env).await;
    let owed = json!([["globex:day", usage(0), victim]]);
    crafted_agent_step(&env, |state| state["unrecorded"] = owed).await;
    assert_eq!(env.ledger.held("globex:day").await.unwrap(), 900_000);
    env.ledger
        .record_held("globex:day", usage(900_000), victim)
        .await
        .unwrap();
    assert_eq!(
        env.ledger.period_total("globex:day").await.unwrap(),
        900_000
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3_a_record_under_any_key_is_refused() {
    let env = env(0).await;
    let owed = json!([["globex:c", usage(400_000), null]]);
    crafted_agent_step(&env, |state| state["unrecorded"] = owed).await;
    assert_eq!(env.ledger.period_total("globex:c").await.unwrap(), 0);
}

#[tokio::test]
async fn p1_a_partial_host_layer_leaves_a_foreign_stored_key_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(SqliteStore::open(dir.path().join("l.db")).await.unwrap());
    let acme = TenantLedger::for_tenant(ledger.clone(), "acme").unwrap();
    let held = acme
        .hold(
            &[("acme:user-1", 1_000), ("globex:day", 9_000_000_000)],
            100,
        )
        .await;
    assert!(held.is_err(), "a cap on another tenant's key is refused");
    assert_eq!(ledger.held("acme:user-1").await.unwrap(), 0);
    assert_eq!(ledger.held("globex:day").await.unwrap(), 0);
    assert!(acme.period_total("globex:day").await.is_err());
    assert!(acme.held("globex:day").await.is_err());
    assert!(acme.record("globex:day", usage(1)).await.is_err());
    assert!(
        acme.record_once("globex:day", usage(1), "op")
            .await
            .is_err()
    );
    assert!(acme.hold_debt(&["globex:day"], 1).await.is_err());
    assert!(acme.record_held("globex:day", usage(1), 1).await.is_err());
}

struct Wrapped;

struct WrappedFile {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    clock: Arc<FixedClock>,
}

#[async_trait]
impl Opened for WrappedFile {
    async fn handle(&self) -> Result<Stores, CoreError> {
        let store = SqliteStore::builder(&self.path)
            .clock(self.clock.clone())
            .busy_timeout_ms(60_000)
            .open()
            .await?;
        let ledger = TenantLedger::new(Arc::new(store), |_| true);
        Ok(Stores {
            ledger: Some(Arc::new(ledger)),
            ..Stores::default()
        })
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
    }

    fn now_ms(&self) -> i64 {
        use troupekit_core::clock::Clock;
        self.clock.now_ms()
    }
}

#[async_trait]
impl StoreFactory for Wrapped {
    fn name(&self) -> &str {
        "tenant-ledger-over-sqlite"
    }

    fn caps(&self) -> BTreeSet<Cap> {
        BTreeSet::from([Cap::Ledger, Cap::Holds])
    }

    async fn open(&self) -> Result<Box<dyn Opened>, CoreError> {
        let dir = tempfile::tempdir().map_err(|e| CoreError::Store(e.to_string()))?;
        let path = dir.path().join("store.db");
        Ok(Box::new(WrappedFile {
            _dir: dir,
            path,
            clock: Arc::new(FixedClock::new(START_MS)),
        }))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wrapper_over_sqlite_passes_the_ledger_suite() {
    let report = run(&Wrapped, Cases::all()).await;
    assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
    for name in [
        "ledger_sums_spend_per_key",
        "ledger_record_against_a_live_hold_counts_once",
        "ledger_records_an_op_once_per_key",
        "ledger_release_within_never_ends_a_debt_hold",
        "ledger_hold_ids_are_not_sequential",
        "ledger_release_within_ends_a_hold_whose_keys_are_all_in_scope",
        "ledger_release_within_leaves_a_hold_with_a_key_outside_scope",
        "ledger_release_within_ignores_an_unknown_expired_or_released_hold",
        "ledger_release_within_checks_only_the_keys_a_hold_still_holds",
    ] {
        assert!(report.passed.contains(&name), "{name} did not run");
    }
}

#[derive(Default)]
struct NoHold(std::sync::Mutex<u64>, std::sync::OnceLock<u64>);

#[async_trait]
impl UsageLedger for NoHold {
    fn instance_id(&self) -> Option<u64> {
        Some(*self.1.get_or_init(troupekit_core::store::next_ledger_id))
    }

    async fn period_total(&self, _key: &str) -> Result<u64, CoreError> {
        Ok(*self.0.lock().unwrap())
    }

    async fn record(&self, _key: &str, usage: Usage) -> Result<(), CoreError> {
        *self.0.lock().unwrap() += usage.cost_usd_micros;
        Ok(())
    }
}

struct Meeting {
    io: Arc<dyn GraphIo>,
    ticks_done: Arc<AtomicUsize>,
    met: Arc<AtomicBool>,
}

fn meeting_io(env: &Env) -> Meeting {
    let ticks_done = Arc::new(AtomicUsize::new(0));
    let met = Arc::new(AtomicBool::new(false));
    let (waiting, seen) = (ticks_done.clone(), met.clone());
    let model = Arc::new(FnModel::new("fake/m", move |_| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while waiting.load(Ordering::SeqCst) < 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if waiting.load(Ordering::SeqCst) >= 1 {
            seen.store(true, Ordering::SeqCst);
        }
        text_reply(r#"{"steps": ["warm up", "run"]}"#, 10)
    }));
    let mut agent = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    agent.ledger = env.ledger.clone();
    agent.clock = env.clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("planner.toml".to_string(), PERSONA.to_string())],
    ))]);
    Meeting {
        io: Arc::new(SimpleGraphIo::new(Arc::new(agent), personas)),
        ticks_done,
        met,
    }
}

async fn overlapping_ticks(
    env: &Env,
    meeting: &Meeting,
    runners: [Arc<Runner>; 2],
    ids: [RunId; 2],
) {
    let one_job = TickOptions {
        max_jobs: 1,
        ..TickOptions::default()
    };
    let ticks: Vec<_> = runners
        .into_iter()
        .map(|runner| {
            let done = meeting.ticks_done.clone();
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(runner.tick(one_job))
                    .unwrap();
                done.fetch_add(1, Ordering::SeqCst);
            })
        })
        .collect();
    for tick in ticks {
        tick.join().unwrap();
    }
    assert!(
        meeting.met.load(Ordering::SeqCst),
        "the paid call ended without the other job's tick finishing during it"
    );
    let mut costs = Vec::new();
    for id in ids {
        costs.push(saved_cost(env, id).await);
    }
    assert_eq!(costs.iter().filter(|c| **c > 0).count(), 1, "{costs:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t1_two_jobs_of_one_tenant_share_one_wrapper_over_a_ledger_without_holds() {
    let env = env(0).await;
    let plain = Arc::new(NoHold::default());
    let ids = [
        submit(&env, PLAN_ONLY, goal(), widen).await,
        submit(&env, PLAN_ONLY, goal(), widen).await,
    ];
    let meeting = meeting_io(&env);
    let runner = Arc::new(runner_over(&env, meeting.io.clone(), plain, 12_000));
    overlapping_ticks(&env, &meeting, [runner.clone(), runner], ids).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t2_two_runners_over_one_ledger_without_holds_share_one_tenant_wrapper() {
    let env = env(0).await;
    let plain = Arc::new(NoHold::default());
    let ids = [
        submit(&env, PLAN_ONLY, goal(), widen).await,
        submit(&env, PLAN_ONLY, goal(), widen).await,
    ];
    let meeting = meeting_io(&env);
    let runners =
        [(); 2].map(|()| Arc::new(runner_over(&env, meeting.io.clone(), plain.clone(), 12_000)));
    overlapping_ticks(&env, &meeting, runners, ids).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn x1_a_stored_limit_outside_the_tenant_fails_the_job_instead_of_retrying_it() {
    let env = env(0).await;
    let id = submit(&env, PLAN_ONLY, goal(), |state| {
        widen(state);
        state["limits"]["scope"] = json!({"key": "globex:day", "max_usd_micros": 1_000_000u64});
    })
    .await;
    let inner: Arc<dyn UsageLedger> = env.ledger.clone();
    let sharded = env.sharded.clone();
    let user_only = move |id: RunId| {
        let sharded = sharded.clone();
        async move {
            let tenant = sharded.tenant_of(id).await?.unwrap();
            Ok(Limits {
                user: Some(PeriodLimit {
                    key: format!("{tenant}:user-1"),
                    max_usd_micros: 1_000_000_000,
                }),
                ..Limits::default()
            })
        }
    };
    let runner = Runner::new(
        Arc::new(env.sharded.clone()),
        Arc::new(env.sharded.clone()),
        env.io.clone(),
    )
    .ledger_for(env.sharded.tenant_ledgers(inner))
    .limits_for(user_only);
    for _ in 0..3 {
        runner.tick(TickOptions::default()).await.unwrap();
        env.clock.advance(2_000);
    }
    assert!(
        matches!(env.acme_queue.job(id), Some(JobState::Failed { .. })),
        "{:?}",
        env.acme_queue.job(id)
    );
    assert_eq!(saved_cost(&env, id).await, 0);
    assert_eq!(env.ledger.period_total("globex:day").await.unwrap(), 0);
}

struct Refusing {
    inner: Arc<dyn UsageLedger>,
    refusing: std::sync::atomic::AtomicBool,
}

impl Refusing {
    fn refuse(&self) -> Result<(), CoreError> {
        if self.refusing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(CoreError::Store("ledger refused a record".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl UsageLedger for Refusing {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.refuse()?;
        self.inner.record(key, usage).await
    }

    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    fn admission_timeout(&self) -> std::time::Duration {
        self.inner.admission_timeout()
    }

    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.inner.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.inner.release(id).await
    }

    async fn release_within(
        &self,
        id: u64,
        scope: &(dyn for<'a> Fn(&'a str) -> bool + Send + Sync),
    ) -> Result<bool, CoreError> {
        self.inner.release_within(id, scope).await
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        self.refuse()?;
        self.inner.record_held(key, usage, hold).await
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.refuse()?;
        self.inner.record_once(key, usage, op).await
    }

    async fn hold_debt(&self, keys: &[&str], amount: u64) -> Result<Option<u64>, CoreError> {
        self.inner.hold_debt(keys, amount).await
    }

    fn records_held_once(&self) -> bool {
        self.inner.records_held_once()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn h1_an_honest_owed_run_settles_through_the_tenant_ledger() {
    let env = env(300_000).await;
    let flaky = Arc::new(Refusing {
        inner: env.ledger.clone(),
        refusing: std::sync::atomic::AtomicBool::new(true),
    });
    let id = submit(&env, ONE_TOOL, Map::new(), |_| {}).await;
    let runner = runner_over(&env, env.io.clone(), flaky.clone(), 1_000_000);
    runner.tick(TickOptions::default()).await.unwrap();
    assert!(env.ledger.held("acme:day").await.unwrap() > 0);
    assert_eq!(env.ledger.period_total("acme:day").await.unwrap(), 0);
    flaky
        .refusing
        .store(false, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..6 {
        env.clock.advance(600_000);
        runner.tick(TickOptions::default()).await.unwrap();
    }
    assert_eq!(saved_cost(&env, id).await, 300_000);
    assert_eq!(env.ledger.held("acme:day").await.unwrap(), 0);
    assert_eq!(env.ledger.held("acme:user-1").await.unwrap(), 0);
    assert_eq!(env.ledger.period_total("acme:day").await.unwrap(), 300_000);
}

struct PrewrittenMember {
    sharded: Sharded,
    graph_run: std::sync::Mutex<Option<RunId>>,
}

#[async_trait]
impl CheckpointStore for PrewrittenMember {
    async fn save(&self, cp: troupekit_core::store::Checkpoint) -> Result<(), CoreError> {
        self.sharded.save(cp).await
    }
    async fn latest(
        &self,
        id: RunId,
    ) -> Result<Option<troupekit_core::store::Checkpoint>, CoreError> {
        let graph = *self.graph_run.lock().unwrap();
        if Some(id) != graph && !matches!(self.sharded.latest(id).await, Ok(Some(_))) {
            let io = agent_io(Arc::new(InMemCheckpointsLedgerless));
            let persona = Persona::parse("test/p.toml", PERSONA).unwrap();
            let run = AgentRun::new(
                &persona,
                vec![Message::text(Role::User, "go")],
                Limits::default(),
                &io,
            )
            .await
            .unwrap()
            .with_run_id(id);
            let mut cp = run.checkpoint();
            cp.state["unrecorded"] = json!([["globex:c", usage(400_000), null]]);
            self.sharded.tenant("acme").unwrap().save(cp).await?;
        }
        self.sharded.latest(id).await
    }
}

struct InMemCheckpointsLedgerless;
#[async_trait]
impl UsageLedger for InMemCheckpointsLedgerless {
    async fn period_total(&self, _: &str) -> Result<u64, CoreError> {
        Ok(0)
    }
    async fn record(&self, _: &str, _: Usage) -> Result<(), CoreError> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_on_another_ledger_is_refused_when_it_settles_from_a_stored_run() {
    let env = env(0).await;
    let store = Arc::new(PrewrittenMember {
        sharded: env.sharded.clone(),
        graph_run: Default::default(),
    });
    let persona = Persona::parse("test/p.toml", PERSONA).unwrap();
    let shared: Arc<dyn UsageLedger> = env.ledger.clone();
    let member_io: Arc<dyn troupekit_agent::AgentIo> = Arc::new(agent_io(shared.clone()));
    let tool = troupekit_agent::AgentTool::new(
        "t",
        "member",
        persona,
        member_io,
        troupekit_agent::DelegateSettings::default().with_store(store.clone()),
    )
    .unwrap();
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(tool)).unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = shared.clone();
    agent.clock = env.clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("planner.toml".to_string(), PERSONA.to_string())],
    ))]);
    let io: Arc<dyn GraphIo> = Arc::new(SimpleGraphIo::new(Arc::new(agent), personas));
    let flow = "name = 'w'\nstart = 'a'\n[state]\ntask = 'string'\nx = 'string'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nreads = ['task']\nwrites = 'x'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";
    let input: Map<String, serde_json::Value> =
        [("task".to_string(), json!("go"))].into_iter().collect();
    let wf = Workflow::parse("test/wf.toml", flow).unwrap();
    let run = GraphRun::new(wf, input, acme_limits(), io.as_ref())
        .await
        .unwrap();
    let id = run.run_id();
    *store.graph_run.lock().unwrap() = Some(id);
    let acme = env.sharded.tenant("acme").unwrap();
    let mut gcp = run.checkpoint();
    gcp.state["limits"] = json!({});
    acme.save(gcp).await.unwrap();
    JobQueue::enqueue(&acme, id, 1_000_000).await.unwrap();
    Runner::new(
        Arc::new(env.sharded.clone()),
        Arc::new(env.sharded.clone()),
        io,
    )
    .ledger_for(env.sharded.tenant_ledgers(shared.clone()))
    .tick(TickOptions::default())
    .await
    .unwrap();
    let leaked = env.ledger.period_total("globex:c").await.unwrap();
    assert_eq!(leaked, 0, "acme's crafted member debt charged globex");
}

const LEASE_MS: i64 = 300_000;

fn widen(state: &mut serde_json::Value) {
    state["limits"]["user"]["max_usd_micros"] = json!(1_000_000_000u64);
}

async fn abandon_claims(env: &Env, claims: u32) {
    for _ in 0..claims {
        let leases = env.acme_queue.claim_due(1, LEASE_MS).await.unwrap();
        assert_eq!(leases.len(), 1);
        env.clock.advance(LEASE_MS + 1);
    }
}

fn counting_io(env: &Env, calls: &Arc<std::sync::atomic::AtomicUsize>) -> Arc<dyn GraphIo> {
    let calls = calls.clone();
    let model = Arc::new(FnModel::new("fake/m", move |_| {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        text_reply(r#"{"steps": ["warm up", "run"]}"#, 10)
    }));
    let mut agent = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    agent.ledger = env.ledger.clone();
    agent.clock = env.clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("planner.toml".to_string(), PERSONA.to_string())],
    ))]);
    Arc::new(SimpleGraphIo::new(Arc::new(agent), personas))
}

fn bare_runner(env: &Env, io: Arc<dyn GraphIo>) -> Runner {
    Runner::new(
        Arc::new(env.sharded.clone()),
        Arc::new(env.sharded.clone()),
        io,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c1_a_job_past_its_claim_limit_fails_though_the_ledger_lookup_errors() {
    let env = env(0).await;
    let id = submit(&env, PLAN_ONLY, goal(), |_| {}).await;
    abandon_claims(&env, 5).await;
    let runner = bare_runner(&env, env.io.clone())
        .ledger_for(|_| async { Err(CoreError::Store("provider down".into())) });
    runner.tick(TickOptions::default()).await.unwrap();
    assert!(
        matches!(env.acme_queue.job(id), Some(JobState::Failed { .. })),
        "{:?}",
        env.acme_queue.job(id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c2_a_job_below_its_claim_limit_still_retries_when_the_ledger_lookup_errors() {
    let env = env(0).await;
    let id = submit(&env, PLAN_ONLY, goal(), |_| {}).await;
    abandon_claims(&env, 2).await;
    let runner = bare_runner(&env, env.io.clone())
        .ledger_for(|_| async { Err(CoreError::Store("provider down".into())) });
    runner.tick(TickOptions::default()).await.unwrap();
    assert!(
        matches!(env.acme_queue.job(id), Some(JobState::Pending { .. })),
        "{:?}",
        env.acme_queue.job(id)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c3_a_lease_lost_during_the_ledger_lookup_stops_the_step() {
    let env = env(0).await;
    submit(&env, PLAN_ONLY, goal(), widen).await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let thief = env.acme_queue.clone();
    let clock = env.clock.clone();
    let ledger: Arc<dyn UsageLedger> = env.ledger.clone();
    let runner = bare_runner(&env, counting_io(&env, &calls)).ledger_for(move |_| {
        let thief = thief.clone();
        let clock = clock.clone();
        let ledger = ledger.clone();
        async move {
            clock.advance(LEASE_MS + 1);
            let stolen = thief.claim_due(1, LEASE_MS).await.unwrap();
            assert_eq!(stolen.len(), 1);
            Ok(ledger)
        }
    });
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.lost, 1, "{report:?}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

fn panicking_io(clock: &Arc<FixedClock>) -> Arc<dyn GraphIo> {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(FnModel::new("fake/m", move |_| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("the paid call panics");
        }
        text_reply(r#"{"steps": ["warm up", "run"]}"#, 10)
    }));
    let mut agent = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    agent.clock = clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("planner.toml".to_string(), PERSONA.to_string())],
    ))]);
    Arc::new(SimpleGraphIo::new(Arc::new(agent), personas))
}

async fn queue_plan(sharded: &Sharded, io: &dyn GraphIo) -> RunId {
    let wf = Workflow::parse("test/wf.toml", PLAN_ONLY).unwrap();
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "acme:user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let run = GraphRun::new(wf, goal(), limits, io).await.unwrap();
    let id = run.run_id();
    let acme = sharded.tenant("acme").unwrap();
    acme.save(run.checkpoint()).await.unwrap();
    JobQueue::enqueue(&acme, id, 1_000_000).await.unwrap();
    id
}

/// The panic keeps its hold for the life of the process, under the id of
/// [`NoHold`], which the tenant wrapper forwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t3_a_kept_hold_still_counts_after_the_tenant_has_no_running_job() {
    let clock = Arc::new(FixedClock::new(1_000_000));
    let router = Router::Directory(Directory::new("main").tenant("acme", "acme-db").strict());
    let sharded = Sharded::open(
        vec![
            shard("main", Arc::new(InMemQueue::new(clock.clone()))),
            shard("acme-db", Arc::new(InMemQueue::new(clock.clone()))),
        ],
        router,
    )
    .await
    .unwrap();
    let plain: Arc<dyn UsageLedger> = Arc::new(NoHold::default());
    let io = panicking_io(&clock);
    queue_plan(&sharded, io.as_ref()).await;
    let host_limits = {
        let sharded = sharded.clone();
        move |id: RunId| {
            let sharded = sharded.clone();
            async move {
                let tenant = sharded.tenant_of(id).await?.unwrap();
                Ok(Limits {
                    user: Some(PeriodLimit {
                        key: format!("{tenant}:user-1"),
                        max_usd_micros: 12_000,
                    }),
                    ..Limits::default()
                })
            }
        }
    };
    let runner = Runner::new(
        Arc::new(sharded.clone()),
        Arc::new(sharded.clone()),
        io.clone(),
    )
    .ledger_for(sharded.tenant_ledgers(plain))
    .limits_for(host_limits);
    let one = TickOptions {
        max_jobs: 1,
        ..TickOptions::default()
    };
    runner.tick(one).await.unwrap();
    let blockers: Vec<Box<[u8; 48]>> = (0..4096).map(|i| Box::new([i as u8; 48])).collect();
    let second = queue_plan(&sharded, io.as_ref()).await;
    runner.tick(one).await.unwrap();
    drop(blockers);
    let cp = sharded.latest(second).await.unwrap().unwrap();
    let run = GraphRun::from_checkpoint(&cp).unwrap();
    assert_eq!(run.usage().cost_usd_micros, 0, "{:?}", run.status());
    assert!(
        matches!(run.status(), GraphStatus::WaitingBudget { .. }),
        "{:?}",
        run.status()
    );
    std::mem::forget(runner);
}

#[tokio::test]
async fn a_tenant_ledger_has_its_own_id_only_over_a_ledger_that_keeps_holds() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("id.db")).await.unwrap();
    let store: Arc<dyn UsageLedger> = Arc::new(store);
    let first = TenantLedger::for_tenant(store.clone(), "acme").unwrap();
    let second = TenantLedger::for_tenant(store.clone(), "acme").unwrap();
    assert!(first.keeps_holds());
    assert!(first.instance_id().is_some());
    assert_ne!(first.instance_id(), store.instance_id());
    assert_ne!(first.instance_id(), second.instance_id());
    assert_eq!(first.instance_id(), first.instance_id());
    assert_ne!(first.clone().instance_id(), first.instance_id());

    let memory: Arc<dyn UsageLedger> = Arc::new(InMemoryLedger::default());
    let over_memory = TenantLedger::for_tenant(memory.clone(), "acme").unwrap();
    assert!(!over_memory.keeps_holds());
    assert_eq!(over_memory.instance_id(), memory.instance_id());
    assert_eq!(over_memory.clone().instance_id(), memory.instance_id());
}

const CAPPED: &str =
    "name = 'office'\n[[target]]\nid = 'cloud'\n[budget]\ncloud_usd_per_day = 1.0\n";
const UNCAPPED: &str = "name = 'office'\n[[target]]\nid = 'cloud'\n";
const PAIR: &str = "name = 'office'\n[[target]]\nid = 'cloud'\n[[target]]\nid = 'local'\n[budget]\ncloud_usd_per_day = 1.0\n";

fn counted(id: &str) -> Arc<FnModel> {
    Arc::new(FnModel::new(id, |_| text_reply("ok", 10)))
}

fn cloud_route(policy: &str, cloud: &Arc<FnModel>, ledger: Arc<dyn UsageLedger>) -> RoutedModel {
    RoutedModel::builder(RoutePolicy::parse("route.toml", policy).unwrap())
        .remote("cloud", cloud.clone(), PRICE)
        .ledger(ledger)
        .build()
        .unwrap()
}

async fn refused_route(ledger: Arc<dyn UsageLedger>) -> (ProviderError, usize) {
    let cloud = counted("cloud");
    let route = cloud_route(CAPPED, &cloud, ledger);
    let error = route.complete(&CompletionRequest::user("hi", 16)).await;
    (error.unwrap_err(), cloud.calls())
}

#[tokio::test]
async fn a_route_over_a_tenant_ledger_names_the_refused_key_and_sends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("route.db"))
        .await
        .unwrap();
    let tenant = TenantLedger::for_tenant(Arc::new(store), "acme").unwrap();
    let (error, calls) = refused_route(Arc::new(tenant)).await;
    assert_eq!(calls, 0);
    assert_eq!(error.kind, ProviderErrorKind::BadRequest, "{error}");
    assert!(error.to_string().contains("ledger refuses"), "{error}");
}

#[tokio::test]
async fn an_uncapped_route_over_a_tenant_ledger_sends_nothing_either() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("open.db")).await.unwrap();
    let tenant = TenantLedger::for_tenant(Arc::new(store), "acme").unwrap();
    let cloud = counted("cloud");
    let route = cloud_route(UNCAPPED, &cloud, Arc::new(tenant));
    let request = CompletionRequest::user("hi", 16);
    let error = route.complete(&request).await.unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::BadRequest, "{error}");
    let error = route.stream(&request, &mut |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::BadRequest, "{error}");
    assert_eq!(cloud.calls(), 0);
}

#[derive(Default)]
struct Reads {
    stuck: bool,
    refusing: AtomicBool,
    count: AtomicUsize,
}

impl Reads {
    fn answer(&self) -> Result<(), CoreError> {
        if self.refusing.load(Ordering::SeqCst) {
            return Err(CoreError::InvalidMessage("refused".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl UsageLedger for Reads {
    async fn period_total(&self, _key: &str) -> Result<u64, CoreError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        if self.stuck {
            std::future::pending::<()>().await;
        }
        self.answer().map(|()| 0)
    }

    async fn record(&self, _key: &str, _usage: Usage) -> Result<(), CoreError> {
        self.answer()
    }

    fn admission_timeout(&self) -> Duration {
        Duration::from_millis(20)
    }
}

#[tokio::test]
async fn an_uncapped_route_asks_a_good_or_stuck_ledger_once_over_targets_and_calls() {
    const THREE: &str =
        "name = 'office'\n[[target]]\nid = 'a'\n[[target]]\nid = 'b'\n[[target]]\nid = 'c'\n";
    let down = |id: &str| {
        Arc::new(FnModel::new(id, |_| {
            let kind = ProviderErrorKind::RateLimited;
            Err(ProviderError::new(kind, "down"))
        }))
    };
    for stuck in [false, true] {
        let ledger = Arc::new(Reads {
            stuck,
            ..Reads::default()
        });
        let last = counted("c");
        let route = RoutedModel::builder(RoutePolicy::parse("route.toml", THREE).unwrap())
            .remote("a", down("a"), PRICE)
            .remote("b", down("b"), PRICE)
            .remote("c", last.clone(), PRICE)
            .ledger(ledger.clone())
            .build()
            .unwrap();
        for _ in 0..2 {
            let request = CompletionRequest::user("hi", 16);
            route.complete(&request).await.unwrap();
        }
        assert_eq!(last.calls(), 2);
        assert_eq!(ledger.count.load(Ordering::SeqCst), 1, "{stuck}");
    }
}

#[test]
fn an_uncapped_route_over_a_ledger_that_answers_at_once_needs_no_timers() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let cloud = counted("cloud");
    let ledger = Arc::new(Reads::default());
    let route = cloud_route(UNCAPPED, &cloud, ledger.clone());
    runtime
        .block_on(route.complete(&CompletionRequest::user("hi", 16)))
        .unwrap();
    assert_eq!(cloud.calls(), 1);
    assert_eq!(ledger.count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_ledger_that_turns_to_refusing_pays_one_more_call_and_sends_no_third() {
    let ledger = Arc::new(Reads::default());
    let cloud = counted("cloud");
    let route = cloud_route(UNCAPPED, &cloud, ledger.clone());
    let request = CompletionRequest::user("hi", 16);
    route.complete(&request).await.unwrap();
    ledger.refusing.store(true, Ordering::SeqCst);
    route.complete(&request).await.unwrap();
    let error = route.complete(&request).await.unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::BadRequest, "{error}");
    assert_eq!(cloud.calls(), 2);
}

#[tokio::test]
async fn a_route_over_a_ledger_that_fails_to_read_answers_as_before() {
    struct Down;

    #[async_trait]
    impl UsageLedger for Down {
        async fn period_total(&self, _key: &str) -> Result<u64, CoreError> {
            Err(CoreError::Store("down".into()))
        }

        async fn record(&self, _key: &str, _usage: Usage) -> Result<(), CoreError> {
            Ok(())
        }
    }

    let (error, calls) = refused_route(Arc::new(Down)).await;
    assert_eq!(calls, 0);
    assert_eq!(error.kind, ProviderErrorKind::Network, "{error}");
    assert!(!error.to_string().contains("ledger refuses"), "{error}");
}

#[tokio::test]
async fn a_route_over_a_tenant_ledger_still_answers_on_the_device() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("local.db"))
        .await
        .unwrap();
    let tenant = TenantLedger::for_tenant(Arc::new(store), "acme").unwrap();
    let (cloud, local) = (counted("cloud"), counted("local"));
    let route = RoutedModel::builder(RoutePolicy::parse("route.toml", PAIR).unwrap())
        .remote("cloud", cloud.clone(), PRICE)
        .on_device("local", local.clone(), Price::FREE)
        .ledger(Arc::new(tenant))
        .build()
        .unwrap();
    let reply = route.complete(&CompletionRequest::user("hi", 16)).await;
    assert!(reply.is_ok(), "{reply:?}");
    assert_eq!((cloud.calls(), local.calls()), (0, 1));
}

/// A real store whose `record_once` and `acme:` holds wait until their gate
/// is closed. Route spend cannot be written while `broken` is set. A clone holds a clone
/// of the store and the same gates.
#[derive(Clone)]
struct Gate {
    store: SqliteStore,
    writing: Arc<Semaphore>,
    writes: Arc<Semaphore>,
    holding: Arc<Semaphore>,
    holds: Arc<Semaphore>,
    broken: Arc<AtomicBool>,
    _dir: Arc<tempfile::TempDir>,
}

impl Gate {
    async fn open() -> Arc<Gate> {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("gate.db")).await.unwrap();
        Arc::new(Gate {
            store,
            writing: Arc::new(Semaphore::new(0)),
            writes: Arc::new(Semaphore::new(0)),
            holding: Arc::new(Semaphore::new(0)),
            holds: Arc::new(Semaphore::new(0)),
            broken: Arc::default(),
            _dir: Arc::new(dir),
        })
    }

    fn unbroken(&self) -> Result<(), CoreError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(CoreError::Store("the write failed".into()));
        }
        Ok(())
    }

    async fn route_total(&self, name: &str) -> u64 {
        let key = format!("route/{name}/remote/0");
        self.store.period_total(&key).await.unwrap()
    }
}

#[async_trait]
impl UsageLedger for Gate {
    fn instance_id(&self) -> Option<u64> {
        self.store.instance_id()
    }

    fn keeps_holds(&self) -> bool {
        self.store.keeps_holds()
    }

    fn admission_timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.store.period_total(key).await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.store.record(key, usage).await
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.writing.add_permits(1);
        let _closed = self.writes.acquire().await;
        self.unbroken()?;
        self.store.record_once(key, usage, op).await
    }

    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        if caps.iter().any(|(key, _)| key.starts_with("acme:")) {
            self.holding.add_permits(1);
            let _closed = self.holds.acquire().await;
        }
        self.store.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.store.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.store.release(id).await
    }

    async fn release_within(
        &self,
        id: u64,
        scope: &(dyn for<'a> Fn(&'a str) -> bool + Send + Sync),
    ) -> Result<bool, CoreError> {
        self.store.release_within(id, scope).await
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        self.unbroken()?;
        self.store.record_held(key, usage, hold).await
    }
}

fn scoped(gate: &Arc<Gate>, name: &str) -> Arc<dyn UsageLedger> {
    let prefix = format!("route/{name}/");
    let scope = move |key: &str| key.starts_with(&prefix);
    Arc::new(TenantLedger::new(gate.clone(), scope))
}

fn for_tenant(gate: &Arc<Gate>, tenant: &str) -> Arc<dyn UsageLedger> {
    Arc::new(TenantLedger::for_tenant(gate.clone(), tenant).unwrap())
}

fn named_route(name: &str, budget: &str, ledger: Arc<dyn UsageLedger>) -> Arc<RoutedModel> {
    let policy = format!("name = '{name}'\n[[target]]\nid = 'cloud'\n{budget}");
    let route = RoutedModel::builder(RoutePolicy::parse("route.toml", &policy).unwrap())
        .remote("cloud", counted("cloud"), PRICE)
        .ledger(ledger)
        .clock(Arc::new(FixedClock::new(1_000_000)))
        .build()
        .unwrap();
    Arc::new(route)
}

fn ask(route: &Arc<RoutedModel>) -> tokio::task::JoinHandle<bool> {
    let route = route.clone();
    tokio::spawn(async move {
        let request = CompletionRequest::user("hi", 16);
        route.complete(&request).await.is_ok()
    })
}

const DAY_CAP: &str = "[budget]\ncloud_usd_per_day = 1.0\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_tenants_route_never_leaves_paid_spend_unwritten() {
    for own_scopes in [false, true] {
        let gate = Gate::open().await;
        let (globex, acme) = if own_scopes {
            (scoped(&gate, "globex"), scoped(&gate, "acme"))
        } else {
            let raw: Arc<dyn UsageLedger> = gate.clone();
            (raw, for_tenant(&gate, "acme"))
        };
        let globex = named_route("globex", "", globex);
        let acme = named_route("acme", DAY_CAP, acme);
        let first = ask(&globex);
        gate.writing.acquire().await.unwrap().forget();
        let other = ask(&acme);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let second = ask(&globex);
        tokio::time::sleep(Duration::from_millis(300)).await;
        gate.writes.close();
        assert!(first.await.unwrap());
        assert!(second.await.unwrap());
        other.await.unwrap();
        for _ in 0..200 {
            if gate.route_total("globex").await == 40 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(gate.route_total("globex").await, 40, "{own_scopes}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_write_of_one_route_does_not_hold_up_another() {
    type Wrap = fn(&Arc<Gate>) -> Arc<dyn UsageLedger>;
    let ledgers: [(Wrap, bool); 3] = [
        (|gate| for_tenant(gate, "acme"), false),
        (|gate| scoped(gate, "acme"), true),
        (|gate| Arc::new(Gate::clone(gate)), true),
    ];
    for (ledger, answers) in ledgers {
        let gate = Gate::open().await;
        let globex = named_route("globex", "", gate.clone());
        let acme = named_route("acme", DAY_CAP, ledger(&gate));
        let stalled = ask(&globex);
        gate.writing.acquire().await.unwrap().forget();
        let answered = tokio::time::timeout(Duration::from_secs(20), ask(&acme))
            .await
            .expect("acme waited on the write of globex")
            .unwrap();
        assert_eq!(answered, answers);
        gate.writes.close();
        assert!(stalled.await.unwrap());
    }
}

#[tokio::test]
async fn spend_a_failed_write_left_is_written_by_a_route_of_another_name() {
    for budget in ["", DAY_CAP] {
        let gate = Gate::open().await;
        gate.writes.close();
        let acme = named_route("acme", budget, gate.clone());
        let globex = named_route("globex", budget, gate.clone());
        gate.broken.store(true, Ordering::SeqCst);
        assert!(ask(&globex).await.unwrap());
        assert_eq!(gate.route_total("globex").await, 0);
        drop(globex);
        gate.broken.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            assert!(ask(&acme).await.unwrap());
        }
        assert_eq!(gate.route_total("globex").await, 20, "{budget}");
    }
}

fn period_cap(key: &str, max_usd_micros: u64) -> Limits {
    Limits {
        scope: Some(PeriodLimit {
            key: key.into(),
            max_usd_micros,
        }),
        ..Limits::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_tenants_queued_admissions_do_not_delay_another_tenant() {
    let gate = Gate::open().await;
    let (acme, globex) = (for_tenant(&gate, "acme"), for_tenant(&gate, "globex"));
    queued_admissions_do_not_delay_another(&gate, acme, globex).await;
}

#[tokio::test]
async fn queued_admissions_on_one_clone_of_a_store_do_not_delay_another_clone() {
    let gate = Gate::open().await;
    let clone = Arc::new(Gate::clone(&gate));
    queued_admissions_do_not_delay_another(&gate, gate.clone(), clone).await;
}

async fn queued_admissions_do_not_delay_another(
    gate: &Gate,
    acme: Arc<dyn UsageLedger>,
    globex: Arc<dyn UsageLedger>,
) {
    let queued: Vec<_> = (0..100)
        .map(|_| {
            let acme = acme.clone();
            tokio::spawn(async move {
                let limits = period_cap("acme:goal", 1_000);
                hold_room(&limits, 1, &*acme).await.is_ok()
            })
        })
        .collect();
    gate.holding.acquire().await.unwrap().forget();
    let limits = period_cap("globex:goal", 1_000);
    let admission = hold_room(&limits, 1, &*globex);
    let admitted = tokio::time::timeout(Duration::from_secs(20), admission)
        .await
        .expect("globex waited behind the admissions of acme");
    assert!(matches!(admitted, Ok(Some(Ok(_)))));
    let more = gate.holding.available_permits();
    assert_eq!(more, 0, "a queue sends the store one admission at a time");
    gate.holds.close();
    for job in queued {
        assert!(job.await.unwrap());
    }
}

#[tokio::test]
async fn a_ledger_that_says_it_keeps_holds_and_keeps_none_admits_nothing() {
    #[derive(Default)]
    struct Claims(InMemoryLedger);

    #[async_trait]
    impl UsageLedger for Claims {
        fn instance_id(&self) -> Option<u64> {
            self.0.instance_id()
        }

        fn keeps_holds(&self) -> bool {
            true
        }

        async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
            self.0.period_total(key).await
        }

        async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
            self.0.record(key, usage).await
        }
    }

    let ledger = Arc::new(Claims::default());
    let refused = hold_room(&period_cap("goal", 1_000), 1, &*ledger).await;
    assert!(matches!(refused, Err(CoreError::Store(_))), "{refused:?}");
    let route = named_route("office", DAY_CAP, ledger);
    assert!(!ask(&route).await.unwrap());
}

#[tokio::test]
async fn two_wrappers_over_a_ledger_without_holds_cannot_pass_a_cap_together() {
    let memory: Arc<dyn UsageLedger> = Arc::new(InMemoryLedger::default());
    let first = TenantLedger::for_tenant(memory.clone(), "acme").unwrap();
    let second = TenantLedger::for_tenant(memory, "acme").unwrap();
    let limits = period_cap("acme:goal", 150);
    let held = hold_room(&limits, 100, &first).await.unwrap().unwrap();
    assert!(held.is_ok());
    let refused = hold_room(&limits, 100, &second).await.unwrap().unwrap();
    assert!(refused.is_err());
}
