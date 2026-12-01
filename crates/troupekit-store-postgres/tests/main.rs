//! Store cases against a real Postgres, written against the store traits
//! only so they move into the shared conformance suite unchanged. Needs
//! `TROUPEKIT_PG_URL`, a plaintext URL to a local server whose role may
//! create schemas. Without it each case prints a named skip, and fails
//! instead when `TROUPEKIT_PG_REQUIRED` is set, as CI sets it. The TLS
//! cases also need `TROUPEKIT_PG_TLS_URL` and `TROUPEKIT_PG_ROOT_PEM`.

use serde_json::json;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_postgres::NoTls;
use troupekit_core::clock::FixedClock;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::message::{Message, Role};
use troupekit_core::secret::Secret;
use troupekit_core::store::*;
use troupekit_store_postgres::{PgStore, PgStoreBuilder, Tls};

const CANARY: &str = "canary-pw-9b3e";
const WRITERS: usize = 8;

/// Returns the test server URL, or `None` after printing the skip for
/// `case`. Panics instead of skipping when `TROUPEKIT_PG_REQUIRED` is set.
fn url(case: &str) -> Option<String> {
    match std::env::var("TROUPEKIT_PG_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var_os("TROUPEKIT_PG_REQUIRED").is_some() => {
            panic!("{case}: TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not")
        }
        Err(_) => {
            skip(case, "TROUPEKIT_PG_URL is not set");
            None
        }
    }
}

/// Prints the skip of `case` on the real stderr, which the test harness
/// does not capture, so a skipped run never looks like a passing one.
fn skip(case: &str, why: &str) {
    writeln!(std::io::stderr(), "SKIP {case}: {why}").unwrap();
}

/// Returns a schema name no other case or run uses.
fn fresh_schema() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("t_{}_{}_{}", std::process::id(), nanos, N.fetch_add(1, Ordering::Relaxed))
}

fn builder(url: &str, schema: &str) -> PgStoreBuilder {
    PgStore::builder().url(Secret::new(url.into()).unwrap()).schema(schema)
}

/// Opens a store over a new, empty schema of the test server.
async fn fresh(url: &str) -> PgStore {
    builder(url, &fresh_schema()).open().await.unwrap()
}

/// Runs `sql` on the test server with a plain driver connection.
async fn raw(url: &str, sql: &str) {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
    let task = tokio::spawn(conn);
    client.batch_execute(sql).await.unwrap();
    drop(client);
    task.await.unwrap().unwrap();
}

fn cp(run_id: RunId, step: u64) -> Checkpoint {
    Checkpoint { run_id, step, state: json!({ "step": step }) }
}

fn conflict(r: Result<(), CoreError>) -> (u64, u64) {
    match r {
        Err(CoreError::Conflict { expected, actual }) => (expected, actual),
        other => panic!("expected a conflict, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checkpoints_take_only_the_next_step() {
    let Some(url) = url("checkpoints_take_only_the_next_step") else { return };
    let store = fresh(&url).await;
    let run = RunId::new();
    assert_eq!(conflict(store.save(cp(run, 1)).await), (0, 1));
    store.save(cp(run, 0)).await.unwrap();
    assert_eq!(conflict(store.save(cp(run, 0)).await), (1, 0));
    store.save(cp(run, 1)).await.unwrap();
    assert_eq!(store.latest(run).await.unwrap(), Some(cp(run, 1)));
    assert_eq!(store.latest(RunId::new()).await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_eight_concurrent_writers_wins_each_step() {
    let Some(url) = url("one_of_eight_concurrent_writers_wins_each_step") else { return };
    let store = fresh(&url).await;
    let run = RunId::new();
    for step in 0..4u64 {
        let tasks: Vec<_> = (0..WRITERS)
            .map(|i| {
                let store = store.clone();
                tokio::spawn(async move {
                    store.save(Checkpoint { run_id: run, step, state: json!({ "writer": i }) }).await
                })
            })
            .collect();
        let mut won = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(()) => won += 1,
                Err(CoreError::Conflict { expected, actual }) => assert_eq!((expected, actual), (step + 1, step)),
                Err(e) => panic!("step {step}: {e}"),
            }
        }
        assert_eq!(won, 1, "step {step}");
    }
    assert_eq!(store.history(run).await.unwrap().len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn history_at_and_prune_keep_the_latest() {
    let Some(url) = url("history_at_and_prune_keep_the_latest") else { return };
    let store = fresh(&url).await;
    let run = RunId::new();
    assert_eq!(store.prune(run, 1).await.unwrap(), 0);
    for step in 0..5 {
        store.save(cp(run, step)).await.unwrap();
    }
    let steps: Vec<u64> = store.history(run).await.unwrap().iter().map(|c| c.step).collect();
    assert_eq!(steps, [0, 1, 2, 3, 4]);
    assert_eq!(store.at(run, 2).await.unwrap(), Some(cp(run, 2)));
    assert_eq!(store.at(run, 9).await.unwrap(), None);
    assert!(store.prune(run, 0).await.is_err());
    assert_eq!(store.prune(run, 2).await.unwrap(), 3);
    let steps: Vec<u64> = store.history(run).await.unwrap().iter().map(|c| c.step).collect();
    assert_eq!(steps, [3, 4]);
    store.save(cp(run, 5)).await.unwrap();
    assert_eq!(store.latest(run).await.unwrap(), Some(cp(run, 5)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn history_past_its_cap_is_refused() {
    let Some(url) = url("history_past_its_cap_is_refused") else { return };
    let store = builder(&url, &fresh_schema()).max_history_steps(2).open().await.unwrap();
    let run = RunId::new();
    for step in 0..3 {
        store.save(cp(run, step)).await.unwrap();
    }
    assert!(matches!(store.history(run).await, Err(CoreError::TooLarge(_))));
    let small = builder(&url, &fresh_schema()).max_history_bytes(20).open().await.unwrap();
    for step in 0..3 {
        small.save(cp(run, step)).await.unwrap();
    }
    let err = small.history(run).await.unwrap_err().to_string();
    assert!(err.contains("max_history_bytes"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_branch_write_is_a_retry_only_with_the_same_write() {
    let Some(url) = url("a_second_branch_write_is_a_retry_only_with_the_same_write") else { return };
    let store = fresh(&url).await;
    let run = RunId::new();
    let write = |node: &str, v: u32| BranchWrite::new(0, node, json!({ "v": v }));
    assert!(store.save_branch(run, 1, write("a", 1)).await.unwrap());
    assert!(store.save_branch(run, 1, write("a", 1)).await.unwrap());
    assert!(matches!(store.save_branch(run, 1, write("a", 2)).await, Err(CoreError::Conflict { .. })));
    assert!(matches!(store.save_branch(run, 1, write("b", 1)).await, Err(CoreError::Conflict { .. })));
    assert!(store.save_branch(run, 1, BranchWrite::new(1, "b", json!(2))).await.unwrap());
    let kept = store.branch_writes(run, 1).await.unwrap();
    assert_eq!(kept.iter().map(BranchWrite::branch).collect::<Vec<_>>(), [0, 1]);
    store.save(cp(run, 0)).await.unwrap();
    store.save(cp(run, 1)).await.unwrap();
    assert!(matches!(
        store.save_branch(run, 1, write("a", 1)).await,
        Err(CoreError::Conflict { expected: 2, actual: 1 })
    ));
    assert_eq!(store.drop_branch_writes(run, 2).await.unwrap(), 2);
    assert!(store.branch_writes(run, 1).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_links_are_kept_once_and_listed_in_id_order() {
    let Some(url) = url("fork_links_are_kept_once_and_listed_in_id_order") else { return };
    let store = fresh(&url).await;
    let parent = RunId::new();
    let children = [RunId::new(), RunId::new(), RunId::new()];
    for child in children.iter().rev() {
        assert!(store.link_fork(ForkLink::new(*child, parent, 3)).await.unwrap());
    }
    assert!(store.link_fork(ForkLink::new(children[0], parent, 3)).await.unwrap());
    assert_eq!(
        conflict(store.link_fork(ForkLink::new(children[0], parent, 4)).await.map(|_| ())),
        (3, 4)
    );
    assert!(store.link_fork(ForkLink::new(parent, parent, 0)).await.is_err());
    let listed: Vec<RunId> = store.forks(parent).await.unwrap().iter().map(ForkLink::child).collect();
    assert_eq!(listed, children);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_appends_only_at_the_current_length() {
    let Some(url) = url("memory_appends_only_at_the_current_length") else { return };
    let store = fresh(&url).await;
    let hi = || Message::text(Role::User, "hi");
    assert_eq!(store.append("log", 0, vec![hi(), hi()]).await.unwrap(), 2);
    assert_eq!(conflict(store.append("log", 0, vec![hi()]).await.map(|_| ())), (0, 2));
    assert_eq!(store.append("log", 2, vec![]).await.unwrap(), 2);
    assert_eq!(store.read("log").await.unwrap(), vec![hi(), hi()]);
    assert!(store.read("other").await.unwrap().is_empty());
    let tasks: Vec<_> = (0..WRITERS)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move { store.append("race", 0, vec![Message::text(Role::User, "x")]).await })
        })
        .collect();
    let mut won = 0;
    for task in tasks {
        if task.await.unwrap().is_ok() {
            won += 1;
        }
    }
    assert_eq!(won, 1);
    assert_eq!(store.read("race").await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blobs_round_trip_and_respect_their_cap() {
    let Some(url) = url("blobs_round_trip_and_respect_their_cap") else { return };
    let store = builder(&url, &fresh_schema()).max_blob_bytes(4).open().await.unwrap();
    store.put("a", vec![1, 2]).await.unwrap();
    store.put("a", vec![3]).await.unwrap();
    assert_eq!(store.get("a").await.unwrap(), vec![3]);
    assert!(matches!(store.get("b").await, Err(CoreError::NotFound(p)) if p == "b"));
    assert!(matches!(store.put("c", vec![0; 5]).await, Err(CoreError::TooLarge(_))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosts_opening_together_migrate_once() {
    let Some(url) = url("hosts_opening_together_migrate_once") else { return };
    let schema = fresh_schema();
    let opens: Vec<_> = (0..4)
        .map(|_| {
            let b = builder(&url, &schema);
            tokio::spawn(async move { b.open().await })
        })
        .collect();
    for open in opens {
        open.await.unwrap().unwrap();
    }
    let store = builder(&url, &schema).open().await.unwrap();
    store.put("k", vec![1]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreign_and_newer_schemas_are_refused() {
    let Some(url) = url("foreign_and_newer_schemas_are_refused") else { return };
    let foreign = fresh_schema();
    raw(&url, &format!("CREATE SCHEMA {foreign}; CREATE TABLE {foreign}.app_users (id int);")).await;
    let err = builder(&url, &foreign).open().await.unwrap_err().to_string();
    assert!(err.contains("not troupekit's"), "{err}");
    let newer = fresh_schema();
    builder(&url, &newer).open().await.unwrap();
    raw(&url, &format!("UPDATE {newer}.troupekit_meta SET value = '999' WHERE key = 'schema_version'")).await;
    let err = builder(&url, &newer).open().await.unwrap_err().to_string();
    assert!(err.contains("newer"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn credentials_never_leak() {
    let Some(url) = url("credentials_never_leak") else { return };
    let schema = fresh_schema();
    let err = builder(&url, &schema)
        .user("troupekit_no_such_role")
        .password(Secret::new(CANARY.into()).unwrap())
        .open()
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("store error: postgres:"), "{err}");
    assert!(!err.contains(CANARY) && !err.contains("troupekit_no_such_role"), "{err}");
    let store = builder(&url, &schema).open().await.unwrap();
    let shown = format!("{store:?}");
    assert!(!shown.contains(CANARY) && !shown.contains('@'), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_clock_is_the_database_unless_a_test_sets_one() {
    let Some(url) = url("the_clock_is_the_database_unless_a_test_sets_one") else { return };
    let db = fresh(&url).await.now_ms().await.unwrap();
    assert!(db > 1_700_000_000_000, "{db}");
    let fixed = builder(&url, &fresh_schema())
        .clock(Arc::new(FixedClock::new(42)))
        .open()
        .await
        .unwrap();
    assert_eq!(fixed.now_ms().await.unwrap(), 42);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tls_checks_the_server_certificate() {
    let Some(_) = url("tls_checks_the_server_certificate") else { return };
    let (Ok(tls_url), Ok(pem)) = (std::env::var("TROUPEKIT_PG_TLS_URL"), std::env::var("TROUPEKIT_PG_ROOT_PEM")) else {
        assert!(
            std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
            "TROUPEKIT_PG_REQUIRED needs TROUPEKIT_PG_TLS_URL and TROUPEKIT_PG_ROOT_PEM"
        );
        skip("tls_checks_the_server_certificate", "TROUPEKIT_PG_TLS_URL is not set");
        return;
    };
    let root = std::fs::read(pem).unwrap();
    let schema = fresh_schema();
    let store = builder(&tls_url, &schema).tls(Tls::Require).tls_root_pem(root).open().await.unwrap();
    store.put("k", vec![1]).await.unwrap();
    assert!(builder(&tls_url, &schema).tls(Tls::Require).open().await.is_err());
}
