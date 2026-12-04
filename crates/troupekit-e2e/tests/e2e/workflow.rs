use crate::harness::{ANTHROPIC, Mode, Spend, child, is_role};
use crate::row;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use troupekit::agent::{MemorySource, PersonaLoader, SimpleIo};
use troupekit::core::clock::SystemClock;
use troupekit::core::event::PauseReason;
use troupekit::core::ids::RunId;
use troupekit::core::secret::Secret;
use troupekit::core::store::JobState;
use troupekit::graph::{GraphRun, GraphStatus, SimpleGraphIo, Workflow};
use troupekit::host::TickOptions;
use troupekit::providers::Catalog;
use troupekit::tools::ToolRegistry;
use troupekit::{AsTool, Json, SqliteStore, Troupe, tool};

const CATALOG: &str = include_str!("../../../troupekit-providers/catalog/providers.toml");
const DB: &str = "E2E_WF_DB";
const LOCAL: &str = "E2E_WF_LOCAL";
const LOCAL_SELECTOR: &str = "local/pocket";
const RUN: &str = "E2E_WF_RUN";
const DEADLINE: Duration = Duration::from_secs(180);

const WORKFLOW: &str = r#"
name = "release-note"
start = "draft"
[state]
goal = "string"
draft = "string"
approved = "bool"
published = "string"
[[nodes]]
id = "draft"
kind = "agent"
persona = "writer"
prompt = "Write the release note."
reads = ["goal"]
writes = "draft"
[[nodes]]
id = "approve"
kind = "human"
ask = "approval"
prompt = "Publish this note?"
reads = ["draft"]
writes = "approved"
[[nodes]]
id = "publish"
kind = "tool"
tool = "publish"
reads = ["draft"]
writes = "published"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "draft"
to = "approve"
[[edges]]
from = "approve"
to = "publish"
[[edges]]
from = "publish"
to = "done"
"#;

const WRITER: &str = "name = 'writer'\ndisplay_name = 'Writer'\nrole = 'Writes release notes.'\ngoal = 'One sentence.'\ninstructions = 'Write a one-sentence release note for the goal. Plain text only. /no_think'\nmodel = 'anthropic/claude-haiku-5-5'\nmax_tokens = 200\n";

/// Publishes an approved release note.
#[tool]
fn publish(draft: String) -> Json<String> {
    Json(format!("published: {}", draft.trim()))
}

/// Wires the engine the way a host app does: the built-in catalog
/// connects the writer's model, the registry holds `publish`, and the
/// suite's shared ledger meters spend. Output: the graph io.
fn io(spend: &Spend) -> Arc<SimpleGraphIo> {
    let (selector, model, price, writer) = match std::env::var_os(LOCAL) {
        Some(path) => (
            LOCAL_SELECTOR,
            local_chat(PathBuf::from(path)),
            troupekit::providers::Price::FREE,
            WRITER.replace(ANTHROPIC.model, LOCAL_SELECTOR),
        ),
        None => {
            let catalog = Catalog::load(CATALOG).expect("the built-in catalog parses");
            let key = std::env::var(ANTHROPIC.key_env).expect("the key is set");
            let model = catalog
                .connect(
                    ANTHROPIC.model,
                    Some(Secret::new(key).expect("a usable key")),
                )
                .expect("connect the model");
            let price = catalog.price(ANTHROPIC.model).expect("a priced model");
            (ANTHROPIC.model, Arc::from(model), price, WRITER.to_string())
        }
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(publish.into_arc())
        .expect("register publish");
    let mut agent = SimpleIo::new(tools).with_model(selector, model, price);
    agent.ledger = spend.ledger.clone();
    agent.clock = Arc::new(SystemClock);
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "personas",
        [("writer.toml".to_string(), writer)],
    ))]);
    Arc::new(SimpleGraphIo::new(Arc::new(agent), personas))
}

/// Loads the GGUF at `path` as the chat model a host app registers for
/// its personas. Input: the file. Output: the model.
#[cfg(feature = "llama")]
fn local_chat(path: PathBuf) -> Arc<dyn troupekit::providers::Model> {
    use troupekit::local::llama::{LlamaModel, LlamaSettings};
    let model = LlamaModel::load(&path, LlamaSettings::default()).expect("load the GGUF");
    Arc::new(
        troupekit::local::LocalChat::new(Arc::new(model), LOCAL_SELECTOR)
            .with_settings(crate::harness::greedy()),
    )
}

/// Without feature `llama` no worker is started with `E2E_WF_LOCAL`.
/// Input: the path. Output: never returns.
#[cfg(not(feature = "llama"))]
fn local_chat(_path: PathBuf) -> Arc<dyn troupekit::providers::Model> {
    unreachable!("E2E_WF_LOCAL needs feature llama")
}

/// Ticks `troupe`'s runner until job `id` is done or the deadline
/// passes. Input: the troupe, its io and the run. Output: none.
async fn drain(troupe: &Troupe, io: Arc<SimpleGraphIo>, path: &Path, id: RunId) {
    let runner = troupe.runner(io);
    let store = SqliteStore::open(path).await.expect("open");
    let start = Instant::now();
    while store.job(id).await.expect("job") != Some(JobState::Done) {
        assert!(start.elapsed() < DEADLINE, "the job did not finish in time");
        runner.tick(TickOptions::default()).await.expect("tick");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Reads run `id`'s latest saved state from the SQLite file.
/// Input: the file and the run. Output: the restored run.
async fn saved(path: &Path, id: RunId) -> GraphRun {
    let troupe = Troupe::builder().sqlite(path).build().await.expect("open");
    let cp = troupe
        .checkpoints()
        .latest(id)
        .await
        .expect("read")
        .expect("a checkpoint");
    GraphRun::from_checkpoint(&cp).expect("restore")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_pauses_then_resumes_in_a_new_process() {
    let row = row!(
        "workflow.approval",
        "workflow::approval_pauses_then_resumes_in_a_new_process",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    approve_across_processes(&Spend::open().await, None).await;
}

#[cfg(feature = "llama")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_approval_pauses_then_resumes_in_a_new_process() {
    let row = row!(
        "workflow.approval",
        "workflow::local_approval_pauses_then_resumes_in_a_new_process",
        Mode::Offline
    );
    let path = std::env::var_os("TROUPEKIT_TEST_GGUF")
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    if !crate::harness::ready(
        "gguf",
        path.is_some(),
        "TROUPEKIT_TEST_GGUF is not set: run cargo xtask fetch-test-model",
    ) {
        return row.skip();
    }
    approve_across_processes(&Spend::open().await, path).await;
}

/// Runs the release-note workflow to its approval pause in one worker,
/// approves it in a second and checks the publish step used the draft.
/// Input: the spend and the GGUF for the writer persona, if local.
/// Output: none; panics on a broken pause or resume.
async fn approve_across_processes(spend: &Spend, local: Option<PathBuf>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("wf.db");
    let out = dir.path().join("run-id");
    let mut first = child("workflow::workflow_worker", "wf-first", spend);
    let mut second = child("workflow::workflow_worker", "wf-second", spend);
    if let Some(path) = &local {
        first.env(LOCAL, path);
        second.env(LOCAL, path);
    }
    let first = first
        .env(DB, &db)
        .env(RUN, &out)
        .status()
        .expect("run the first worker");
    assert!(first.success(), "the first worker failed: {first}");
    let id: RunId = std::fs::read_to_string(&out)
        .expect("run id")
        .trim()
        .parse()
        .expect("a run id");
    let paused = saved(&db, id).await;
    assert_eq!(
        paused.status(),
        &GraphStatus::WaitingHuman {
            reason: PauseReason::Approval {
                node: "approve".into()
            }
        }
    );
    let draft = paused.state()["draft"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        !draft.trim().is_empty(),
        "the model wrote a draft before the pause"
    );
    assert!(
        paused.state().get("published").is_none_or(Value::is_null),
        "nothing published before approval"
    );
    let second = second
        .env(DB, &db)
        .env(RUN, &out)
        .status()
        .expect("run the second worker");
    assert!(second.success(), "the second worker failed: {second}");
    let done = saved(&db, id).await;
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_eq!(done.state()["approved"], json!(true));
    assert_eq!(
        done.state()["published"],
        json!(format!("published: {}", draft.trim()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of approval_pauses_then_resumes_in_a_new_process"]
async fn workflow_worker() {
    let first = is_role("wf-first");
    if !first && !is_role("wf-second") {
        return;
    }
    let spend = Spend::open().await;
    let db = PathBuf::from(std::env::var(DB).expect("db path"));
    let out = PathBuf::from(std::env::var(RUN).expect("run id path"));
    let troupe = Troupe::builder().sqlite(&db).build().await.expect("open");
    let io = io(&spend);
    if first {
        let wf = Workflow::parse("release-note.toml", WORKFLOW).expect("valid workflow");
        let input: Map<String, Value> = [("goal".to_string(), json!("faster startup in 0.4"))]
            .into_iter()
            .collect();
        let run = GraphRun::new(wf, input, spend.limits.clone(), io.as_ref())
            .await
            .expect("new run");
        troupe
            .runner(io.clone())
            .enqueue(&run)
            .await
            .expect("enqueue");
        std::fs::write(&out, run.run_id().to_string()).expect("save the run id");
        drain(&troupe, io, &db, run.run_id()).await;
        return;
    }
    let id: RunId = std::fs::read_to_string(&out)
        .expect("run id")
        .trim()
        .parse()
        .expect("a run id");
    troupe
        .runner(io.clone())
        .resume(id, "approve", json!(true))
        .await
        .expect("approve the paused run");
    drain(&troupe, io, &db, id).await;
}

const DRAFT_ONLY: &str = r#"
name = "draft-only"
start = "draft"
[state]
goal = "string"
draft = "string"
[[nodes]]
id = "draft"
kind = "agent"
persona = "writer"
prompt = "Write the release note."
reads = ["goal"]
writes = "draft"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "draft"
to = "done"
"#;

/// Ticks the runner until run `id`'s saved status matches `want`.
/// Input: the troupe, its runner, the run and the check.
/// Output: the saved run.
async fn tick_until(
    troupe: &Troupe,
    runner: &troupekit::host::Runner,
    id: RunId,
    want: impl Fn(&GraphStatus) -> bool,
) -> GraphRun {
    let start = Instant::now();
    loop {
        runner.tick(TickOptions::default()).await.expect("tick");
        if let Some(cp) = troupe.checkpoints().latest(id).await.expect("read") {
            let run = GraphRun::from_checkpoint(&cp).expect("restore");
            if want(run.status()) {
                return run;
            }
        }
        assert!(
            start.elapsed() < DEADLINE,
            "run {id} never reached the wanted status"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_pause_then_raise_budget_finishes() {
    let row = row!(
        "host.raise_budget",
        "workflow::budget_pause_then_raise_budget_finishes",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let troupe = Troupe::builder()
        .sqlite(dir.path().join("budget.db"))
        .build()
        .await
        .expect("open");
    let io = io(&spend);
    let runner = troupe.runner(io.clone());
    let wf = Workflow::parse("draft-only.toml", DRAFT_ONLY).expect("valid workflow");
    let input: Map<String, Value> = [("goal".to_string(), json!("smaller binaries"))]
        .into_iter()
        .collect();
    let tight = troupekit::agent::Limits {
        run: Some(1),
        ..spend.limits.clone()
    };
    let run = GraphRun::new(wf, input, tight, io.as_ref())
        .await
        .expect("new run");
    let id = run.run_id();
    runner.enqueue(&run).await.expect("enqueue");
    let paused = tick_until(&troupe, &runner, id, |s| {
        matches!(s, GraphStatus::WaitingBudget { .. })
    })
    .await;
    assert!(
        paused.state().get("draft").is_none_or(Value::is_null),
        "no draft before the raise"
    );
    runner
        .raise_budget(id, spend.limits.clone())
        .await
        .expect("raise the budget");
    let done = tick_until(&troupe, &runner, id, |s| *s == GraphStatus::Done).await;
    let draft = done.state()["draft"].as_str().unwrap_or_default();
    assert!(
        !draft.trim().is_empty(),
        "the model wrote the draft after the raise"
    );
}

const LEASE_DB: &str = "E2E_LEASE_DB";
const LEASE_LOG: &str = "E2E_LEASE_LOG";
const LEASE_RUN: &str = "E2E_LEASE_RUN";
const LEASE_GATE: &str = "E2E_LEASE_GATE";
const LEASE_MS: i64 = 2_000;

const LEASED: &str = r#"
name = "leased"
start = "mark"
[state]
goal = "string"
marked = "string"
held = "string"
sealed = "string"
[[nodes]]
id = "mark"
kind = "tool"
tool = "mark"
reads = ["goal"]
writes = "marked"
[[nodes]]
id = "hold"
kind = "tool"
tool = "hold_lease"
reads = ["marked"]
writes = "held"
[[nodes]]
id = "seal"
kind = "tool"
tool = "seal_job"
reads = ["held"]
writes = "sealed"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "mark"
to = "hold"
[[edges]]
from = "hold"
to = "seal"
[[edges]]
from = "seal"
to = "done"
"#;

/// Appends `line` to the log file named by `E2E_LEASE_LOG`, so the test
/// can count which steps ran across both workers. Input: the line.
fn lease_log(line: &str) {
    use std::io::Write;
    let path = std::env::var(LEASE_LOG).expect("log path");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the step log");
    writeln!(file, "{line}").expect("log a step");
}

/// The first step: logs `mark` and passes the goal on.
#[tool]
fn mark(goal: String) -> Json<String> {
    lease_log("mark");
    Json(format!("{}!", goal.trim()))
}

/// The step the first worker dies in. With `E2E_LEASE_GATE` set it logs
/// `held` and never returns, so the parent kills the worker while it
/// holds the job's lease; otherwise it logs `hold` and passes on.
#[tool]
async fn hold_lease(marked: String) -> Json<String> {
    if std::env::var(LEASE_GATE).is_ok() {
        lease_log("held");
        std::future::pending::<()>().await;
    }
    lease_log("hold");
    Json(marked)
}

/// The last step: logs `seal` and wraps the input in brackets.
#[tool]
fn seal_job(held: String) -> Json<String> {
    lease_log("seal");
    Json(format!("[{held}]"))
}

/// The graph io of a tool-only host: the registry holds the three steps
/// and time comes from the system clock. Output: the graph io.
fn lease_io() -> Arc<SimpleGraphIo> {
    let mut tools = ToolRegistry::new();
    tools.register(mark.into_arc()).expect("register mark");
    tools
        .register(hold_lease.into_arc())
        .expect("register hold_lease");
    tools
        .register(seal_job.into_arc())
        .expect("register seal_job");
    let mut agent = SimpleIo::new(tools);
    agent.clock = Arc::new(SystemClock);
    let personas = PersonaLoader::new(Vec::new());
    Arc::new(SimpleGraphIo::new(Arc::new(agent), personas))
}

/// Reads the step log. Input: the file. Output: one entry per line.
fn lease_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_workers_lease_expires_and_another_worker_finishes_the_job() {
    let _row = row!(
        "host.lease_takeover",
        "workflow::a_killed_workers_lease_expires_and_another_worker_finishes_the_job",
        Mode::Offline
    );
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("lease.db");
    let log = dir.path().join("steps");
    let out = dir.path().join("run");
    let mut first = child("workflow::lease_worker", "lease-first", &spend)
        .env(LEASE_DB, &db)
        .env(LEASE_LOG, &log)
        .env(LEASE_RUN, &out)
        .env(LEASE_GATE, "1")
        .spawn()
        .expect("spawn the first worker");
    let start = Instant::now();
    while !lease_lines(&log).iter().any(|l| l == "held") {
        if start.elapsed() > DEADLINE {
            let _ = first.kill();
            panic!("the first worker never reached `hold`");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    first.kill().expect("kill the first worker");
    let _ = first.wait();
    let id: RunId = std::fs::read_to_string(&out)
        .expect("the first worker saved its run id")
        .trim()
        .parse()
        .expect("a run id");
    let store = SqliteStore::open(&db).await.expect("open");
    assert!(
        matches!(
            store.job(id).await.expect("job"),
            Some(JobState::Leased { .. })
        ),
        "the killed worker left the job leased"
    );
    let status = child("workflow::lease_worker", "lease-second", &spend)
        .env(LEASE_DB, &db)
        .env(LEASE_LOG, &log)
        .env(LEASE_RUN, &out)
        .status()
        .expect("run the second worker");
    assert!(status.success(), "the second worker failed: {status}");
    assert_eq!(
        store.job(id).await.expect("job"),
        Some(JobState::Done),
        "the second worker finished the job"
    );
    let done = saved(&db, id).await;
    assert_eq!(*done.status(), GraphStatus::Done, "the run is done");
    assert_eq!(
        done.state()["sealed"],
        json!("[the sea!]"),
        "the run went on from the checkpoint before the kill"
    );
    assert_eq!(
        lease_lines(&log),
        ["mark", "held", "hold", "seal"],
        "the killed step ran twice, every finished step once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of the host.lease_takeover row"]
async fn lease_worker() {
    let first = is_role("lease-first");
    if !first && !is_role("lease-second") {
        return;
    }
    let db = PathBuf::from(std::env::var(LEASE_DB).expect("db path"));
    let out = PathBuf::from(std::env::var(LEASE_RUN).expect("run id path"));
    let troupe = Troupe::builder().sqlite(&db).build().await.expect("open");
    let io = lease_io();
    let runner = Arc::new(troupe.runner(io.clone()).with_lease_ms(LEASE_MS));
    let opts = troupekit::host::WorkOptions {
        idle_ms: 100,
        ..Default::default()
    };
    if first {
        let wf = Workflow::parse("leased.toml", LEASED).expect("valid workflow");
        let input: Map<String, Value> = [("goal".to_string(), json!("the sea"))]
            .into_iter()
            .collect();
        let run = GraphRun::new(wf, input, troupekit::agent::Limits::default(), io.as_ref())
            .await
            .expect("new run");
        runner.enqueue(&run).await.expect("enqueue");
        std::fs::write(&out, run.run_id().to_string()).expect("save the run id");
        let (_stop, shutdown) = tokio::sync::watch::channel(false);
        runner.work(opts, shutdown).await;
        panic!("the gate should have held the first worker");
    }
    let id: RunId = std::fs::read_to_string(&out)
        .expect("run id")
        .trim()
        .parse()
        .expect("a run id");
    let store = SqliteStore::open(&db).await.expect("open");
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let worker = {
        let runner = runner.clone();
        tokio::spawn(async move { runner.work(opts, shutdown).await })
    };
    let start = Instant::now();
    while store.job(id).await.expect("job") != Some(JobState::Done) {
        assert!(
            start.elapsed() < DEADLINE,
            "the second worker did not finish the job"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop.send(true).expect("stop the worker");
    worker.await.expect("the worker stopped");
}
