use crate::harness::{is_role, Mode, Spend};
use crate::row;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use troupekit::agent::{PersonaLoader, SimpleIo};
use troupekit::core::ids::RunId;
use troupekit::graph::{GraphRun, GraphStatus, SimpleGraphIo, Workflow};
use troupekit::host::WorkOptions;
use troupekit::tools::ToolRegistry;
use troupekit::{tool, AsTool, Json, Troupe};

const DB: &str = "E2E_LEASE_DB";
const LOG: &str = "E2E_LEASE_LOG";
const MARKER: &str = "E2E_LEASE_MARKER";
const RUN: &str = "E2E_LEASE_RUN";
const LEASE_MS: i64 = 2_000;
const DEADLINE: Duration = Duration::from_secs(120);

const PIPELINE: &str = r#"
name = "lease"
start = "first"
[state]
topic = "string"
a = "string"
b = "string"
c = "string"
[[nodes]]
id = "first"
kind = "tool"
tool = "first"
reads = ["topic"]
writes = "a"
[[nodes]]
id = "slow"
kind = "tool"
tool = "slow"
reads = ["a"]
writes = "b"
[[nodes]]
id = "last"
kind = "tool"
tool = "last"
reads = ["b"]
writes = "c"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "first"
to = "slow"
[[edges]]
from = "slow"
to = "last"
[[edges]]
from = "last"
to = "done"
"#;

/// Appends `step` to the log file both workers share.
/// Input: the step name. Output: none.
fn log(step: &str) {
    use std::io::Write;
    let path = std::env::var(LOG).expect("log path");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the step log");
    writeln!(file, "{step}").expect("log the step");
}

/// The first step: logs and passes the topic on.
#[tool]
fn first(topic: String) -> Json<String> {
    log("first");
    Json(format!("notes on {topic}"))
}

/// The middle step. With the marker set (worker a) it writes the marker
/// and never returns, so the parent kills the worker holding the lease.
#[tool]
async fn slow(a: String) -> Json<String> {
    log("slow");
    if let Ok(marker) = std::env::var(MARKER) {
        std::fs::write(marker, b"inside").expect("write the marker");
        std::future::pending::<()>().await;
    }
    Json(format!("gist of {a}"))
}

/// The last step: logs and wraps the gist.
#[tool]
fn last(b: String) -> Json<String> {
    log("last");
    Json(format!("[{b}]"))
}

/// The graph io a host writes for this tool-only workflow.
/// Output: the io.
fn io() -> Arc<SimpleGraphIo> {
    let mut tools = ToolRegistry::new();
    for t in [first.into_arc(), slow.into_arc(), last.into_arc()] {
        tools.register(t).expect("register a tool");
    }
    Arc::new(SimpleGraphIo::new(
        Arc::new(SimpleIo::new(tools)),
        PersonaLoader::new(Vec::new()),
    ))
}

/// Reads the run's latest saved status from the store.
/// Input: the troupe and run. Output: the status, if saved.
async fn status(troupe: &Troupe, id: RunId) -> Option<GraphStatus> {
    let cp = troupe.checkpoints().latest(id).await.expect("read")?;
    Some(
        GraphRun::from_checkpoint(&cp)
            .expect("restore")
            .status()
            .clone(),
    )
}

/// Waits until `path` exists. Output: true when it appeared in time.
async fn appeared(path: &Path) -> bool {
    let start = Instant::now();
    while !path.exists() {
        if start.elapsed() > DEADLINE {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_worker_lease_expires_and_another_worker_finishes() {
    let _row = row!(
        "host.lease_takeover",
        "lease::killed_worker_lease_expires_and_another_worker_finishes",
        Mode::Offline
    );
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("troupe.db");
    let steps = dir.path().join("steps");
    let marker = dir.path().join("marker");
    let troupe = Troupe::builder()
        .sqlite(&db)
        .build()
        .await
        .expect("sqlite troupe");
    let wf = Workflow::parse("lease.toml", PIPELINE).expect("valid workflow");
    let input: Map<String, Value> = [("topic".to_string(), json!("leases"))]
        .into_iter()
        .collect();
    let graph_io = io();
    let run = GraphRun::new(wf, input, Default::default(), graph_io.as_ref())
        .await
        .expect("new run");
    let id = run.run_id();
    troupe
        .runner(graph_io)
        .enqueue(&run)
        .await
        .expect("enqueue");
    let worker = |role: &str| {
        let mut cmd = crate::harness::child("lease::lease_worker", role, &spend);
        cmd.env(DB, &db).env(LOG, &steps).env(RUN, id.to_string());
        cmd
    };
    let mut first_worker = worker("lease-a")
        .env(MARKER, &marker)
        .spawn()
        .expect("start worker a");
    let inside = appeared(&marker).await;
    first_worker.kill().expect("kill worker a");
    let _ = first_worker.wait();
    assert!(inside, "worker a never reached the slow step");
    let second = worker("lease-b").status().expect("run worker b");
    assert!(second.success(), "worker b failed: {second}");
    assert_eq!(status(&troupe, id).await, Some(GraphStatus::Done));
    let logged = std::fs::read_to_string(&steps).expect("step log");
    let count = |step: &str| logged.lines().filter(|l| *l == step).count();
    assert_eq!(
        (count("first"), count("slow"), count("last")),
        (1, 2, 1),
        "only the step in flight at the kill runs again: {logged}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of killed_worker_lease_expires_and_another_worker_finishes"]
async fn lease_worker() {
    if !is_role("lease-a") && !is_role("lease-b") {
        return;
    }
    let db = PathBuf::from(std::env::var(DB).expect("db"));
    let id: RunId = std::env::var(RUN).expect("run").parse().expect("a run id");
    let troupe = Troupe::builder()
        .sqlite(&db)
        .build()
        .await
        .expect("sqlite troupe");
    let runner = troupe.runner(io()).with_lease_ms(LEASE_MS);
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let options = WorkOptions {
        idle_ms: 100,
        ..WorkOptions::default()
    };
    let work = tokio::spawn(async move { runner.work(options, shutdown).await });
    let start = Instant::now();
    while status(&troupe, id).await != Some(GraphStatus::Done) {
        assert!(start.elapsed() < DEADLINE, "the run never finished");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.send(true).expect("stop the loop");
    tokio::time::timeout(DEADLINE, work)
        .await
        .expect("the loop stops")
        .expect("the loop task");
}
