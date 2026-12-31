//! A restored graph run takes its next step when its checkpoints are in
//! Postgres, through `GraphRun::restore` and through a host worker. Needs
//! `TROUPEKIT_PG_URL`; without it each case prints a named skip, and fails
//! when `TROUPEKIT_PG_REQUIRED` is set.

use serde_json::json;
use std::io::Write;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use troupekit::PgStore;
use troupekit::agent::{Limits, PersonaLoader, SimpleIo};
use troupekit::core::secret::Secret;
use troupekit::core::store::{CheckpointStore, JobQueue};
use troupekit::graph::{Flow, GraphOutcome, GraphRun, SimpleGraphIo};
use troupekit::host::{Runner, TickOptions};
use troupekit::tools::ToolRegistry;

const GATE: &str = "name = 'gate'\nstart = 'h'\n[state]\ngoal = 'string'\nok = 'bool'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nwrites = 'ok'\n[[nodes]]\nid = 'done'\nkind = 'end'\n[[edges]]\nfrom = 'h'\nto = 'done'\n";

async fn store(case: &str) -> Option<Arc<PgStore>> {
    let Ok(url) = std::env::var("TROUPEKIT_PG_URL") else {
        assert!(
            std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
            "{case}: TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not"
        );
        std::io::stderr()
            .write_all(format!("SKIP {case}: TROUPEKIT_PG_URL is not set\n").as_bytes())
            .unwrap();
        return None;
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let store = PgStore::builder()
        .url(Secret::new(url).unwrap())
        .schema(format!("t_restore_{}_{nanos}", std::process::id()))
        .open()
        .await
        .unwrap();
    Some(Arc::new(store))
}

fn graph_io() -> Arc<SimpleGraphIo> {
    let agent = SimpleIo::new(ToolRegistry::new());
    Arc::new(SimpleGraphIo::new(
        Arc::new(agent),
        PersonaLoader::new(Vec::new()),
    ))
}

async fn started(io: &SimpleGraphIo) -> GraphRun {
    let flow = Flow::parse("test/gate.toml", GATE).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    GraphRun::start(flow, input, Limits::default(), io)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_run_takes_its_next_step_on_postgres() {
    let Some(store) = store("a_restored_run_takes_its_next_step_on_postgres").await else {
        return;
    };
    let io = graph_io();
    let mut run = started(&io).await;
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    let out = run.step_durable(io.as_ref(), store.as_ref()).await.unwrap();
    assert!(matches!(out, GraphOutcome::Waiting(_)), "{out:?}");
    store.save(run.checkpoint()).await.unwrap();

    let mut run = GraphRun::restore(store.as_ref(), id).await.unwrap();
    run.resume("h", json!(true)).unwrap();
    store.save(run.checkpoint()).await.unwrap();
    let out = run.step_durable(io.as_ref(), store.as_ref()).await.unwrap();
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_steps_a_run_it_restored_from_postgres() {
    let Some(store) = store("a_worker_steps_a_run_it_restored_from_postgres").await else {
        return;
    };
    let io = graph_io();
    let run = started(&io).await;
    store.save(run.checkpoint()).await.unwrap();
    store.enqueue(run.run_id(), 0).await.unwrap();
    let runner = Runner::new(store.clone(), store.clone(), io);
    let report = runner.tick(TickOptions::default()).await.unwrap();
    assert_eq!(report.errors, Vec::<String>::new());
    assert_eq!(report.processed, 1);
    let cp = store.latest(run.run_id()).await.unwrap().unwrap();
    assert_eq!(cp.step, 1, "the worker did not save its step");
}
