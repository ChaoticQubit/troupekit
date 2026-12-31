//! Store cases against a real Postgres, written against the store traits
//! only so they move into the shared conformance suite unchanged. Needs
//! `TROUPEKIT_PG_URL`, a plaintext URL to a local server whose role may
//! create schemas. Without it each case prints a named skip, and fails
//! instead when `TROUPEKIT_PG_REQUIRED` is set, as CI sets it. The TLS
//! cases also need `TROUPEKIT_PG_TLS_URL` and `TROUPEKIT_PG_ROOT_PEM`.

use serde_json::json;
use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_postgres::NoTls;
use troupekit_core::clock::FixedClock;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::message::{Message, Role};
use troupekit_core::secret::Secret;
use troupekit_core::store::*;
use troupekit_store_postgres::{PgStore, PgStoreBuilder, PgVectorSettings, Tls, VectorMode};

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
    std::io::stderr()
        .write_all(format!("SKIP {case}: {why}\n").as_bytes())
        .unwrap();
}

/// Returns a schema name no other case or run uses.
fn fresh_schema() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "t_{}_{}_{}",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn builder(url: &str, schema: &str) -> PgStoreBuilder {
    PgStore::builder()
        .url(Secret::new(url.into()).unwrap())
        .schema(schema)
}

/// Opens a store over a new, empty schema of the test server.
async fn fresh(url: &str) -> PgStore {
    builder(url, &fresh_schema()).open().await.unwrap()
}

#[tokio::test]
async fn a_store_with_its_socket_settings_in_the_url_works() {
    let Some(url) = url("a_store_with_its_socket_settings_in_the_url_works") else {
        return;
    };
    let join = if url.contains('?') { '&' } else { '?' };
    let settings = "keepalives_idle=20&keepalives_interval=2&keepalives_retries=4\
                    &tcp_user_timeout=40";
    for url in [url.clone(), format!("{url}{join}{settings}")] {
        let store = fresh(&url).await;
        let hold = store.hold(&[("k", 10)], 4).await.unwrap();
        let Hold::Held(id) = hold else {
            panic!("the hold was refused");
        };
        assert_eq!(store.held("k").await.unwrap(), 4);
        store.release(id).await.unwrap();
        assert_eq!(store.held("k").await.unwrap(), 0);
    }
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
    Checkpoint {
        run_id,
        step,
        state: json!({ "step": step }),
    }
}

fn conflict(r: Result<(), CoreError>) -> (u64, u64) {
    match r {
        Err(CoreError::Conflict { expected, actual }) => (expected, actual),
        other => panic!("expected a conflict, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checkpoints_take_only_the_next_step() {
    let Some(url) = url("checkpoints_take_only_the_next_step") else {
        return;
    };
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
    let Some(url) = url("one_of_eight_concurrent_writers_wins_each_step") else {
        return;
    };
    let store = fresh(&url).await;
    let run = RunId::new();
    for step in 0..4u64 {
        let tasks: Vec<_> = (0..WRITERS)
            .map(|i| {
                let store = store.clone();
                tokio::spawn(async move {
                    store
                        .save(Checkpoint {
                            run_id: run,
                            step,
                            state: json!({ "writer": i }),
                        })
                        .await
                })
            })
            .collect();
        let mut won = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(()) => won += 1,
                Err(CoreError::Conflict { expected, actual }) => {
                    assert_eq!((expected, actual), (step + 1, step))
                }
                Err(e) => panic!("step {step}: {e}"),
            }
        }
        assert_eq!(won, 1, "step {step}");
    }
    assert_eq!(store.history(run).await.unwrap().len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn history_at_and_prune_keep_the_latest() {
    let Some(url) = url("history_at_and_prune_keep_the_latest") else {
        return;
    };
    let store = fresh(&url).await;
    let run = RunId::new();
    assert_eq!(store.prune(run, 1).await.unwrap(), 0);
    for step in 0..5 {
        store.save(cp(run, step)).await.unwrap();
    }
    let steps: Vec<u64> = store
        .history(run)
        .await
        .unwrap()
        .iter()
        .map(|c| c.step)
        .collect();
    assert_eq!(steps, [0, 1, 2, 3, 4]);
    assert_eq!(store.at(run, 2).await.unwrap(), Some(cp(run, 2)));
    assert_eq!(store.at(run, 9).await.unwrap(), None);
    assert!(store.prune(run, 0).await.is_err());
    assert_eq!(store.prune(run, 2).await.unwrap(), 3);
    let steps: Vec<u64> = store
        .history(run)
        .await
        .unwrap()
        .iter()
        .map(|c| c.step)
        .collect();
    assert_eq!(steps, [3, 4]);
    store.save(cp(run, 5)).await.unwrap();
    assert_eq!(store.latest(run).await.unwrap(), Some(cp(run, 5)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn history_past_its_cap_is_refused() {
    let Some(url) = url("history_past_its_cap_is_refused") else {
        return;
    };
    let store = builder(&url, &fresh_schema())
        .max_history_steps(2)
        .open()
        .await
        .unwrap();
    let run = RunId::new();
    for step in 0..3 {
        store.save(cp(run, step)).await.unwrap();
    }
    assert!(matches!(
        store.history(run).await,
        Err(CoreError::TooLarge(_))
    ));
    let small = builder(&url, &fresh_schema())
        .max_history_bytes(20)
        .open()
        .await
        .unwrap();
    for step in 0..3 {
        small.save(cp(run, step)).await.unwrap();
    }
    let err = small.history(run).await.unwrap_err().to_string();
    assert!(err.contains("max_history_bytes"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_branch_write_is_a_retry_only_with_the_same_write() {
    let Some(url) = url("a_second_branch_write_is_a_retry_only_with_the_same_write") else {
        return;
    };
    let store = fresh(&url).await;
    let run = RunId::new();
    let write = |node: &str, v: u32| BranchWrite::new(0, node, json!({ "v": v }));
    assert!(store.save_branch(run, 1, write("a", 1)).await.unwrap());
    assert!(store.save_branch(run, 1, write("a", 1)).await.unwrap());
    assert!(matches!(
        store.save_branch(run, 1, write("a", 2)).await,
        Err(CoreError::Conflict { .. })
    ));
    assert!(matches!(
        store.save_branch(run, 1, write("b", 1)).await,
        Err(CoreError::Conflict { .. })
    ));
    assert!(
        store
            .save_branch(run, 1, BranchWrite::new(1, "b", json!(2)))
            .await
            .unwrap()
    );
    let kept = store.branch_writes(run, 1).await.unwrap();
    assert_eq!(
        kept.iter().map(BranchWrite::branch).collect::<Vec<_>>(),
        [0, 1]
    );
    store.save(cp(run, 0)).await.unwrap();
    store.save(cp(run, 1)).await.unwrap();
    assert!(matches!(
        store.save_branch(run, 1, write("a", 1)).await,
        Err(CoreError::Conflict {
            expected: 2,
            actual: 1
        })
    ));
    assert_eq!(store.drop_branch_writes(run, 2).await.unwrap(), 2);
    assert!(store.branch_writes(run, 1).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_links_are_kept_once_and_listed_in_id_order() {
    let Some(url) = url("fork_links_are_kept_once_and_listed_in_id_order") else {
        return;
    };
    let store = fresh(&url).await;
    let parent = RunId::new();
    let children = [RunId::new(), RunId::new(), RunId::new()];
    for child in children.iter().rev() {
        assert!(
            store
                .link_fork(ForkLink::new(*child, parent, 3))
                .await
                .unwrap()
        );
    }
    assert!(
        store
            .link_fork(ForkLink::new(children[0], parent, 3))
            .await
            .unwrap()
    );
    assert_eq!(
        conflict(
            store
                .link_fork(ForkLink::new(children[0], parent, 4))
                .await
                .map(|_| ())
        ),
        (3, 4)
    );
    assert!(
        store
            .link_fork(ForkLink::new(parent, parent, 0))
            .await
            .is_err()
    );
    let listed: Vec<RunId> = store
        .forks(parent)
        .await
        .unwrap()
        .iter()
        .map(ForkLink::child)
        .collect();
    assert_eq!(listed, children);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_appends_only_at_the_current_length() {
    let Some(url) = url("memory_appends_only_at_the_current_length") else {
        return;
    };
    let store = fresh(&url).await;
    let hi = || Message::text(Role::User, "hi");
    assert_eq!(store.append("log", 0, vec![hi(), hi()]).await.unwrap(), 2);
    assert_eq!(
        conflict(store.append("log", 0, vec![hi()]).await.map(|_| ())),
        (0, 2)
    );
    assert_eq!(store.append("log", 2, vec![]).await.unwrap(), 2);
    assert_eq!(store.read("log").await.unwrap(), vec![hi(), hi()]);
    assert!(store.read("other").await.unwrap().is_empty());
    let tasks: Vec<_> = (0..WRITERS)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .append("race", 0, vec![Message::text(Role::User, "x")])
                    .await
            })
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
    let Some(url) = url("blobs_round_trip_and_respect_their_cap") else {
        return;
    };
    let store = builder(&url, &fresh_schema())
        .max_blob_bytes(4)
        .open()
        .await
        .unwrap();
    store.put("a", vec![1, 2]).await.unwrap();
    store.put("a", vec![3]).await.unwrap();
    assert_eq!(store.get("a").await.unwrap(), vec![3]);
    assert!(matches!(store.get("b").await, Err(CoreError::NotFound(p)) if p == "b"));
    assert!(matches!(
        store.put("c", vec![0; 5]).await,
        Err(CoreError::TooLarge(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosts_opening_together_migrate_once() {
    let Some(url) = url("hosts_opening_together_migrate_once") else {
        return;
    };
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

/// A schema from before private jobs, holding a pending and a leased
/// job, migrates to `SCHEMA_VERSION` with both jobs kept and neither
/// private, so workers still take them. A fresh schema is at
/// `SCHEMA_VERSION` with the private job column.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_before_private_jobs_keeps_its_jobs_for_workers() {
    let Some(url) = url("a_schema_before_private_jobs_keeps_its_jobs_for_workers") else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema).open().await.unwrap();
    let pending = RunId::new();
    let leased = RunId::new();
    store.enqueue(pending, 0).await.unwrap();
    store.enqueue(leased, 0).await.unwrap();
    drop(store);
    let before = 4;
    raw(
        &url,
        &format!(
            "ALTER TABLE {schema}.job DROP COLUMN held_done; \
             ALTER TABLE {schema}.job DROP COLUMN held_error; \
             ALTER TABLE {schema}.job DROP COLUMN private; \
             UPDATE {schema}.job SET state = 'leased', claim_at_ms = 1, token = 1 \
             WHERE run_id = '{leased}'; \
             UPDATE {schema}.troupekit_meta SET value = '{before}' WHERE key = 'schema_version';"
        ),
    )
    .await;
    let store = builder(&url, &schema).open().await.unwrap();
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    let task = tokio::spawn(conn);
    let version: String = client
        .query_one(
            &format!("SELECT value FROM {schema}.troupekit_meta WHERE key = 'schema_version'"),
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        version,
        troupekit_store_postgres::SCHEMA_VERSION.to_string()
    );
    let private: i64 = client
        .query_one(
            &format!("SELECT count(*) FROM {schema}.job WHERE private"),
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(private, 0, "an upgraded job became private");
    drop(client);
    task.await.unwrap().unwrap();
    let mut taken: Vec<RunId> = store
        .claim_due(10, 60_000)
        .await
        .unwrap()
        .into_iter()
        .map(|l| l.run_id)
        .collect();
    taken.sort();
    let mut want = vec![pending, leased];
    want.sort();
    assert_eq!(taken, want, "a worker did not take an upgraded job");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreign_and_newer_schemas_are_refused() {
    let Some(url) = url("foreign_and_newer_schemas_are_refused") else {
        return;
    };
    let foreign = fresh_schema();
    raw(
        &url,
        &format!("CREATE SCHEMA {foreign}; CREATE TABLE {foreign}.app_users (id int);"),
    )
    .await;
    let err = builder(&url, &foreign)
        .open()
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not troupekit's"), "{err}");
    let newer = fresh_schema();
    builder(&url, &newer).open().await.unwrap();
    raw(
        &url,
        &format!("UPDATE {newer}.troupekit_meta SET value = '999' WHERE key = 'schema_version'"),
    )
    .await;
    let err = builder(&url, &newer).open().await.unwrap_err().to_string();
    assert!(err.contains("newer"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn credentials_never_leak() {
    let Some(url) = url("credentials_never_leak") else {
        return;
    };
    let schema = fresh_schema();
    let err = builder(&url, &schema)
        .user("troupekit_no_such_role")
        .password(Secret::new(CANARY.into()).unwrap())
        .open()
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("store error: postgres:"), "{err}");
    assert!(
        !err.contains(CANARY) && !err.contains("troupekit_no_such_role"),
        "{err}"
    );
    let store = builder(&url, &schema).open().await.unwrap();
    let shown = format!("{store:?}");
    assert!(!shown.contains(CANARY) && !shown.contains('@'), "{shown}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_clock_is_the_database_unless_a_test_sets_one() {
    let Some(url) = url("the_clock_is_the_database_unless_a_test_sets_one") else {
        return;
    };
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
    let Some(_) = url("tls_checks_the_server_certificate") else {
        return;
    };
    let (Ok(tls_url), Ok(pem)) = (
        std::env::var("TROUPEKIT_PG_TLS_URL"),
        std::env::var("TROUPEKIT_PG_ROOT_PEM"),
    ) else {
        assert!(
            std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
            "TROUPEKIT_PG_REQUIRED needs TROUPEKIT_PG_TLS_URL and TROUPEKIT_PG_ROOT_PEM"
        );
        skip(
            "tls_checks_the_server_certificate",
            "TROUPEKIT_PG_TLS_URL is not set",
        );
        return;
    };
    let root = std::fs::read(pem).unwrap();
    let schema = fresh_schema();
    let store = builder(&tls_url, &schema)
        .tls(Tls::Require)
        .tls_root_pem(root)
        .open()
        .await
        .unwrap();
    store.put("k", vec![1]).await.unwrap();
    assert!(
        builder(&tls_url, &schema)
            .tls(Tls::Require)
            .open()
            .await
            .is_err()
    );
}

const HOSTS: usize = 4;

/// Opens `n` stores over one fresh schema, each with its own pool, as
/// `n` hosts sharing one database would.
async fn hosts(url: &str, n: usize, clock: Option<Arc<FixedClock>>) -> Vec<PgStore> {
    let schema = fresh_schema();
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let mut b = builder(url, &schema);
        if let Some(clock) = &clock {
            b = b.clock(clock.clone());
        }
        out.push(b.open().await.unwrap());
    }
    out
}

fn cost(micros: u64) -> Usage {
    Usage {
        input_tokens: 1,
        output_tokens: 2,
        cost_usd_micros: micros,
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_runs_its_lease_life() {
    let Some(url) = url("a_job_runs_its_lease_life") else {
        return;
    };
    let clock = Arc::new(FixedClock::new(1_000));
    let store = hosts(&url, 1, Some(clock.clone())).await.remove(0);
    let run = RunId::new();
    store.enqueue(run, 2_000).await.unwrap();
    store.enqueue(run, 1_500).await.unwrap();
    assert_eq!(
        store.job(run).await.unwrap(),
        Some(JobState::Pending { due_ms: 1_500 })
    );
    assert!(store.claim_due(10, 100).await.unwrap().is_empty());
    clock.advance(500);
    let lease = store.claim_due(10, 100).await.unwrap().remove(0);
    assert_eq!((lease.run_id, lease.attempts), (run, 1));
    store.enqueue(run, 1_700).await.unwrap();
    store.complete(&lease).await.unwrap();
    assert_eq!(
        store.job(run).await.unwrap(),
        Some(JobState::Pending { due_ms: 1_700 })
    );
    assert!(matches!(
        store.complete(&lease).await,
        Err(CoreError::Conflict { .. })
    ));
    clock.advance(200);
    let lease = store.claim_due(10, 100).await.unwrap().remove(0);
    store.reschedule(&lease, 5_000).await.unwrap();
    assert_eq!(
        store.job(run).await.unwrap(),
        Some(JobState::Pending { due_ms: 5_000 })
    );
    clock.advance(4_000);
    let lease = store.claim_due(10, 100).await.unwrap().remove(0);
    store.fail(&lease, "boom").await.unwrap();
    assert_eq!(
        store.job(run).await.unwrap(),
        Some(JobState::Failed {
            error: "boom".into()
        })
    );
    assert!(matches!(
        store
            .complete(&Lease {
                run_id: RunId::new(),
                token: 1,
                attempts: 1
            })
            .await,
        Err(CoreError::NotFound(_))
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_lease_is_claimed_again_and_its_old_token_is_stale() {
    let Some(url) = url("an_expired_lease_is_claimed_again_and_its_old_token_is_stale") else {
        return;
    };
    let clock = Arc::new(FixedClock::new(0));
    let store = hosts(&url, 1, Some(clock.clone())).await.remove(0);
    let run = RunId::new();
    store.enqueue(run, 0).await.unwrap();
    let first = store.claim_due(1, 100).await.unwrap().remove(0);
    clock.advance(99);
    assert!(store.claim_due(1, 100).await.unwrap().is_empty());
    clock.advance(1);
    let second = store.claim_due(1, 100).await.unwrap().remove(0);
    assert!(second.token > first.token);
    assert_eq!(second.attempts, 2);
    assert_eq!(
        store.complete(&first).await,
        Err(CoreError::Conflict {
            expected: second.token,
            actual: first.token
        })
    );
    store.complete(&second).await.unwrap();
    assert_eq!(store.job(run).await.unwrap(), Some(JobState::Done));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_job_is_leased_by_one_host_at_a_time() {
    let Some(url) = url("each_job_is_leased_by_one_host_at_a_time") else {
        return;
    };
    let stores = hosts(&url, HOSTS, None).await;
    let runs: Vec<RunId> = (0..40).map(|_| RunId::new()).collect();
    for run in &runs {
        stores[0].enqueue(*run, 0).await.unwrap();
    }
    let tasks: Vec<_> = stores
        .iter()
        .cloned()
        .map(|store| {
            tokio::spawn(async move {
                let mut mine = Vec::new();
                for _ in 0..10 {
                    mine.extend(store.claim_due(3, 60_000).await.unwrap());
                }
                mine
            })
        })
        .collect();
    let mut claimed = Vec::new();
    for task in tasks {
        claimed.extend(task.await.unwrap());
    }
    let mut ids: Vec<RunId> = claimed.iter().map(|l| l.run_id).collect();
    ids.sort();
    let mut want = runs.clone();
    want.sort();
    assert_eq!(ids, want, "every job leased exactly once");
    let mut tokens: Vec<u64> = claimed.iter().map(|l| l.token).collect();
    tokens.sort_unstable();
    tokens.dedup();
    assert_eq!(tokens.len(), runs.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn totals_add_up_per_key() {
    let Some(url) = url("totals_add_up_per_key") else {
        return;
    };
    let store = fresh(&url).await;
    assert_eq!(store.period_total("k").await.unwrap(), 0);
    store.record("k", cost(5)).await.unwrap();
    store.record("k", cost(7)).await.unwrap();
    assert_eq!(store.period_total("k").await.unwrap(), 12);
    assert_eq!(store.period_total("other").await.unwrap(), 0);
    assert!(store.record("k", cost(u64::MAX)).await.is_err());
    store.record("k", cost(i64::MAX as u64)).await.unwrap_err();
    assert_eq!(
        store.period_total("k").await.unwrap(),
        12,
        "a failed record adds nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn holds_never_pass_the_cap_across_hosts() {
    let Some(url) = url("holds_never_pass_the_cap_across_hosts") else {
        return;
    };
    let stores = hosts(&url, WRITERS, None).await;
    stores[0].record("scope", cost(10)).await.unwrap();
    let tasks: Vec<_> = stores
        .iter()
        .cloned()
        .map(|store| {
            tokio::spawn(
                async move { store.try_hold(&[("scope", 100), ("user", 1_000)], 30).await },
            )
        })
        .collect();
    let mut held = Vec::new();
    for task in tasks {
        match task.await.unwrap().unwrap() {
            Ok(id) => held.push(id),
            Err(at) => assert_eq!(at, 0, "only the scope cap binds"),
        }
    }
    assert_eq!(
        held.len(),
        3,
        "10 spent + 3 x 30 held fits 100, a fourth does not"
    );
    assert_eq!(stores[1].held_total("scope").await.unwrap(), 90);
    assert_eq!(stores[1].held_total("user").await.unwrap(), 90);
    stores[2]
        .settle_hold(held[0], &["scope", "user", "scope"], cost(25))
        .await
        .unwrap();
    assert_eq!(stores[3].period_total("scope").await.unwrap(), 35);
    assert_eq!(stores[3].period_total("user").await.unwrap(), 25);
    assert_eq!(stores[3].held_total("scope").await.unwrap(), 60);
    stores[4].release_hold(held[1]).await.unwrap();
    stores[4].release_hold(held[1]).await.unwrap();
    assert_eq!(stores[5].held_total("scope").await.unwrap(), 30);
    assert_eq!(
        stores[5].try_hold(&[("scope", 100)], 36).await.unwrap(),
        Err(0)
    );
    assert!(
        stores[5]
            .try_hold(&[("scope", 100)], 35)
            .await
            .unwrap()
            .is_ok()
    );
    assert!(stores[5].try_hold(&[("scope", 100)], 0).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ledger_trait_holds_in_the_database_for_every_host() {
    let Some(url) = url("the_ledger_trait_holds_in_the_database_for_every_host") else {
        return;
    };
    let stores = hosts(&url, WRITERS, None).await;
    let ledgers: Vec<Arc<dyn UsageLedger>> = stores
        .iter()
        .map(|s| Arc::new(s.clone()) as Arc<dyn UsageLedger>)
        .collect();
    ledgers[0].record("scope", cost(10)).await.unwrap();
    let tasks: Vec<_> = ledgers
        .iter()
        .cloned()
        .map(|ledger| {
            tokio::spawn(async move { ledger.hold(&[("scope", 100), ("user", 1_000)], 30).await })
        })
        .collect();
    let mut held = Vec::new();
    for task in tasks {
        match task.await.unwrap().unwrap() {
            Hold::Held(id) => held.push(id),
            Hold::Crossed(at) => assert_eq!(at, 0, "only the scope cap binds"),
            Hold::Unsupported => panic!("a Postgres ledger keeps its holds in the database"),
        }
    }
    assert_eq!(
        held.len(),
        3,
        "10 spent + 3 x 30 held fits 100, a fourth does not"
    );
    assert_eq!(ledgers[1].held("scope").await.unwrap(), 90);
    assert_eq!(ledgers[1].held("user").await.unwrap(), 90);
    assert_eq!(stores[2].held_total("scope").await.unwrap(), 90);
    ledgers[3].release(held[0]).await.unwrap();
    ledgers[3].release(held[0]).await.unwrap();
    ledgers[3].release(u64::MAX).await.unwrap();
    assert_eq!(ledgers[4].held("scope").await.unwrap(), 60);
    assert_eq!(
        ledgers[4].hold(&[("scope", 100)], 31).await.unwrap(),
        Hold::Crossed(0)
    );
    assert!(matches!(
        ledgers[4].hold(&[("scope", 100)], 30).await.unwrap(),
        Hold::Held(_)
    ));
    assert!(ledgers[4].hold(&[("scope", 100)], 0).await.is_err());
    assert_eq!(ledgers[5].period_total("scope").await.unwrap(), 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hold_expires_by_the_store_clock_and_settle_still_records() {
    let Some(url) = url("a_hold_expires_by_the_store_clock_and_settle_still_records") else {
        return;
    };
    let clock = Arc::new(FixedClock::new(0));
    let schema = fresh_schema();
    let store = builder(&url, &schema)
        .clock(clock.clone())
        .hold_ms(1_000)
        .open()
        .await
        .unwrap();
    let id = store.try_hold(&[("k", 50)], 50).await.unwrap().unwrap();
    assert_eq!(store.try_hold(&[("k", 50)], 1).await.unwrap(), Err(0));
    clock.advance(999);
    assert_eq!(store.held_total("k").await.unwrap(), 50);
    clock.advance(1);
    assert_eq!(store.held_total("k").await.unwrap(), 0);
    assert!(store.try_hold(&[("k", 50)], 50).await.unwrap().is_ok());
    store.settle_hold(id, &["k"], cost(4)).await.unwrap();
    assert_eq!(store.period_total("k").await.unwrap(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_settle_records_nothing_and_keeps_the_hold() {
    let Some(url) = url("a_failed_settle_records_nothing_and_keeps_the_hold") else {
        return;
    };
    let store = fresh(&url).await;
    store
        .record("full", cost(i64::MAX as u64 - 1))
        .await
        .unwrap();
    let id = store
        .try_hold(&[("a", 100), ("full", u64::MAX)], 10)
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .settle_hold(id, &["a", "full"], cost(5))
            .await
            .is_err()
    );
    assert_eq!(store.period_total("a").await.unwrap(), 0);
    assert_eq!(store.held_total("a").await.unwrap(), 10);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settling_a_hold_twice_counts_its_cost_once() {
    let Some(url) = url("settling_a_hold_twice_counts_its_cost_once") else {
        return;
    };
    let store = fresh(&url).await;
    let id = store
        .try_hold(&[("a", 100), ("b", 100)], 10)
        .await
        .unwrap()
        .unwrap();
    store.settle_hold(id, &["a", "b"], cost(4)).await.unwrap();
    store.settle_hold(id, &["a", "b"], cost(4)).await.unwrap();
    assert_eq!(store.period_total("a").await.unwrap(), 4);
    assert_eq!(store.period_total("b").await.unwrap(), 4);
    assert_eq!(store.held_total("a").await.unwrap(), 0);
}

fn record(id: &str, vector: [f32; 3], text: &str, tag: &str) -> VectorRecord {
    VectorRecord {
        id: id.into(),
        vector: vector.to_vec(),
        text: text.into(),
        meta: BTreeMap::from([("tag".to_string(), tag.to_string())]),
    }
}

fn tag(value: &str) -> Filter {
    Filter(BTreeMap::from([("tag".to_string(), value.to_string())]))
}

/// Runs the vector cases on index `name` of `store` in `mode`: exact
/// order, filters that keep `k` matches, upsert in place, dims checks.
async fn vector_cases(store: &PgStore, name: &str, mode: VectorMode) {
    let v = store
        .vectors(name, PgVectorSettings::new(3).with_mode(mode))
        .await
        .unwrap();
    v.upsert(vec![
        record("a", [1.0, 0.0, 0.0], "alpha", "x"),
        record("b", [0.9, 0.1, 0.0], "beta", "y"),
        record("c", [0.0, 1.0, 0.0], "gamma", "x"),
        record("d", [0.0, 0.0, 1.0], "delta", "y"),
    ])
    .await
    .unwrap();
    let ids = |hits: Vec<Scored>| hits.into_iter().map(|h| h.id).collect::<Vec<_>>();
    let all = v
        .search(&[1.0, 0.0, 0.0], 3, &Filter::default())
        .await
        .unwrap();
    assert!((all[0].score - 1.0).abs() < 1e-5, "{all:?}");
    assert_eq!(ids(all), ["a", "b", "c"]);
    assert_eq!(
        ids(v.search(&[1.0, 0.0, 0.0], 2, &tag("y")).await.unwrap()),
        ["b", "d"]
    );
    assert!(
        v.search(&[1.0, 0.0, 0.0], 0, &Filter::default())
            .await
            .unwrap()
            .is_empty()
    );
    v.upsert(vec![record("b", [0.0, 0.0, 1.0], "beta again", "y")])
        .await
        .unwrap();
    assert_eq!(v.len().await.unwrap(), 4);
    assert_eq!(
        ids(v.search(&[0.0, 0.0, 1.0], 2, &tag("y")).await.unwrap()),
        ["b", "d"]
    );
    assert!(matches!(
        v.search(&[1.0, 0.0], 1, &Filter::default()).await,
        Err(CoreError::DimensionMismatch { .. })
    ));
    assert!(matches!(
        v.upsert(vec![VectorRecord {
            id: "e".into(),
            vector: vec![1.0],
            text: String::new(),
            meta: BTreeMap::new()
        }])
        .await,
        Err(CoreError::DimensionMismatch { .. })
    ));
    assert!(matches!(
        store.vectors(name, PgVectorSettings::new(4)).await,
        Err(CoreError::DimensionMismatch { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn portable_vectors_search_exactly() {
    let Some(url) = url("portable_vectors_search_exactly") else {
        return;
    };
    let store = fresh(&url).await;
    vector_cases(&store, "docs", VectorMode::Portable).await;
    let v = store
        .vectors("emb", PgVectorSettings::new(3).with_embedder("m1"))
        .await
        .unwrap();
    assert!(v.is_empty().await.unwrap());
    let err = store
        .vectors("emb", PgVectorSettings::new(3).with_embedder("m2"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("embedder"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pgvector_vectors_search_through_the_extension() {
    let Some(url) = url("pgvector_vectors_search_through_the_extension") else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema).open().await.unwrap();
    let err = store
        .vectors(
            "needs_ext",
            PgVectorSettings::new(3).with_mode(VectorMode::Pgvector),
        )
        .await;
    let installed = err.is_ok();
    if !installed {
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("CREATE EXTENSION vector")
        );
        raw(&url, "CREATE EXTENSION IF NOT EXISTS vector").await;
    }
    vector_cases(&store, "docs", VectorMode::Pgvector).await;
    let v = store
        .vectors("auto", PgVectorSettings::new(3))
        .await
        .unwrap();
    assert!(format!("{v:?}").contains("pgvector: true"), "{v:?}");
}

/// The BM25 score SQLite FTS5 gives one document: `idf` per query term
/// floored at 1e-6, k1 = 1.2, b = 0.75. Input: the document's term counts,
/// its length, each term's document count, the corpus size and average
/// length. Output: the score.
fn bm25(tf: &[(f64, f64)], len: f64, n_docs: f64, avgdl: f64) -> f64 {
    tf.iter()
        .map(|(f, n)| {
            let idf = ((n_docs - n + 0.5) / (n + 0.5)).ln();
            let idf = if idf <= 0.0 { 1e-6 } else { idf };
            idf * (f * 2.2) / (f + 1.2 * (0.25 + 0.75 * len / avgdl))
        })
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keyword_search_ranks_by_the_fts5_bm25_formula() {
    let Some(url) = url("keyword_search_ranks_by_the_fts5_bm25_formula") else {
        return;
    };
    let store = fresh(&url).await;
    let v = store
        .vectors(
            "kw",
            PgVectorSettings::new(3).with_mode(VectorMode::Portable),
        )
        .await
        .unwrap();
    v.upsert(vec![
        record("d1", [1.0, 0.0, 0.0], "Apple banana APPLE", "x"),
        record("d2", [1.0, 0.0, 0.0], "banana cherry", "y"),
        record("d3", [1.0, 0.0, 0.0], "cherry date elder fig", "x"),
        record("d4", [1.0, 0.0, 0.0], "grape", "x"),
    ])
    .await
    .unwrap();
    let hits = v
        .search_text("apple, cherry", 10, &Filter::default())
        .await
        .unwrap();
    assert_eq!(
        hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
        ["d1", "d2", "d3"]
    );
    let (n, avgdl) = (4.0, 10.0 / 4.0);
    let want = [
        bm25(&[(2.0, 1.0)], 3.0, n, avgdl),
        bm25(&[(1.0, 2.0)], 2.0, n, avgdl),
        bm25(&[(1.0, 2.0)], 4.0, n, avgdl),
    ];
    for (hit, want) in hits.iter().zip(want) {
        assert!(
            (f64::from(hit.score) - want).abs() <= want.abs() * 1e-4 + 1e-9,
            "{}: {} vs {want}",
            hit.id,
            hit.score
        );
    }
    let twice = v
        .search_text("apple apple", 1, &Filter::default())
        .await
        .unwrap();
    assert!(
        (f64::from(twice[0].score) - 2.0 * want[0]).abs() <= want[0] * 1e-4,
        "a repeated term counts twice, as in FTS5"
    );
    let filtered = v.search_text("cherry", 10, &tag("x")).await.unwrap();
    assert_eq!(
        filtered.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
        ["d3"]
    );
    assert!(
        v.search_text("!!", 10, &Filter::default())
            .await
            .unwrap()
            .is_empty()
    );
    v.upsert(vec![record("d1", [1.0, 0.0, 0.0], "grape", "x")])
        .await
        .unwrap();
    assert!(
        v.search_text("apple", 10, &Filter::default())
            .await
            .unwrap()
            .is_empty()
    );
    let bad = VectorRecord {
        id: "z".into(),
        vector: vec![1.0, 0.0, 0.0],
        text: "a\0b".into(),
        meta: BTreeMap::new(),
    };
    assert!(
        v.upsert(vec![bad])
            .await
            .unwrap_err()
            .to_string()
            .contains("NUL")
    );
}

/// A paid model that takes 500 ms to answer, so every host's admission
/// happens while the first admitted call is still in flight.
#[derive(Default)]
struct Slow(std::sync::atomic::AtomicUsize, &'static str);

#[async_trait::async_trait]
impl troupekit_providers::model::Model for Slow {
    fn id(&self) -> &str {
        self.1
    }

    async fn complete(
        &self,
        _: &troupekit_providers::request::CompletionRequest,
    ) -> Result<
        troupekit_providers::request::CompletionResponse,
        troupekit_core::error::ProviderError,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        Ok(troupekit_providers::request::CompletionResponse {
            message: Message::text(Role::Assistant, "paid"),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                cost_usd_micros: 0,
                ..Default::default()
            },
            stop: troupekit_providers::request::StopReason::EndTurn,
        })
    }

    async fn stream(
        &self,
        req: &troupekit_providers::request::CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d troupekit_providers::request::Delta) + Send),
    ) -> Result<
        troupekit_providers::request::CompletionResponse,
        troupekit_core::error::ProviderError,
    > {
        self.complete(req).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn routes_on_two_pools_never_pass_the_daily_cloud_cap_together() {
    let Some(url) = url("routes_on_two_pools_never_pass_the_daily_cloud_cap_together") else {
        return;
    };
    let stores = hosts(&url, 2, None).await;
    let policy = troupekit_providers::route::RoutePolicy::parse(
        "office.toml",
        "name = \"office\"\ndefault = \"cloud\"\norder = [\"local\", \"cloud\"]\n\
         [[target]]\nid = \"local\"\ntiers = [\"small\"]\n\
         [[target]]\nid = \"cloud\"\ntiers = [\"large\"]\n\
         [budget]\ncloud_usd_per_day = 1.0\n",
    )
    .unwrap();
    let cloud = Arc::new(Slow(Default::default(), "cloud"));
    let local = Arc::new(Slow(Default::default(), "local"));
    let costly = troupekit_providers::catalog::Price {
        output_usd_micros_per_mtok: 100_000_000_000,
        ..troupekit_providers::catalog::Price::FREE
    };
    let routes: Vec<_> = stores
        .iter()
        .map(|store| {
            troupekit_providers::route::RoutedModel::builder(policy.clone())
                .on_device(
                    "local",
                    local.clone(),
                    troupekit_providers::catalog::Price::FREE,
                )
                .remote("cloud", cloud.clone(), costly)
                .ledger(Arc::new(store.clone()))
                .build()
                .unwrap()
        })
        .collect();
    use troupekit_providers::model::Model;
    let request = troupekit_providers::request::CompletionRequest::user("hi", 16);
    let (a, b) = tokio::join!(routes[0].complete(&request), routes[1].complete(&request));
    a.unwrap();
    b.unwrap();
    assert_eq!(
        cloud.0.load(Ordering::SeqCst),
        1,
        "the worst case of one call fills the cap; the other pool sees its hold"
    );
    assert_eq!(local.0.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_settled_hold_is_not_recorded_again_by_record_held() {
    let Some(url) = url("a_settled_hold_is_not_recorded_again_by_record_held") else {
        return;
    };
    let store = fresh(&url).await;
    let id = store.try_hold(&[("k", 100)], 10).await.unwrap().unwrap();
    store.settle_hold(id, &["k"], cost(4)).await.unwrap();
    store.record_held("k", cost(4), id).await.unwrap();
    assert_eq!(store.period_total("k").await.unwrap(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settle_hold_records_nothing_for_a_key_the_hold_never_had() {
    let Some(url) = url("settle_hold_records_nothing_for_a_key_the_hold_never_had") else {
        return;
    };
    let store = fresh(&url).await;
    let id = store.try_hold(&[("user", 100)], 10).await.unwrap().unwrap();
    store
        .settle_hold(id, &["user", "scope"], cost(4))
        .await
        .unwrap();
    assert_eq!(store.period_total("user").await.unwrap(), 4);
    assert_eq!(store.period_total("scope").await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_settles_of_one_hold_race_and_count_it_once() {
    let Some(url) = url("two_settles_of_one_hold_race_and_count_it_once") else {
        return;
    };
    let schema = fresh_schema();
    let one = builder(&url, &schema).open().await.unwrap();
    let two = builder(&url, &schema).open().await.unwrap();
    for round in 0..20u64 {
        let (sa, sb) = (format!("a{round}"), format!("b{round}"));
        let (a, b) = (sa.as_str(), sb.as_str());
        let keys = [a, b];
        let id = one
            .try_hold(&[(a, 1_000_000), (b, 1_000_000)], 3)
            .await
            .unwrap()
            .unwrap();
        let (r1, r2) = tokio::join!(
            one.settle_hold(id, &keys, cost(5)),
            two.settle_hold(id, &keys, cost(5)),
        );
        r1.unwrap();
        r2.unwrap();
        assert_eq!(one.period_total(a).await.unwrap(), 5, "round {round}");
        assert_eq!(one.period_total(b).await.unwrap(), 5, "round {round}");
        assert_eq!(one.held_total(a).await.unwrap(), 0, "round {round}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_settle_racing_record_held_on_one_hold_counts_it_once() {
    let Some(url) = url("a_settle_racing_record_held_on_one_hold_counts_it_once") else {
        return;
    };
    let schema = fresh_schema();
    let one = builder(&url, &schema).open().await.unwrap();
    let two = builder(&url, &schema).open().await.unwrap();
    for round in 0..20u64 {
        let (sa, sb) = (format!("a{round}"), format!("b{round}"));
        let (a, b) = (sa.as_str(), sb.as_str());
        let keys = [a, b];
        let id = one
            .try_hold(&[(a, 1_000_000), (b, 1_000_000)], 3)
            .await
            .unwrap()
            .unwrap();
        let (r1, r2) = tokio::join!(
            one.settle_hold(id, &keys, cost(5)),
            two.record_held(a, cost(5), id),
        );
        r1.unwrap();
        r2.unwrap();
        assert_eq!(one.period_total(a).await.unwrap(), 5, "round {round}");
        assert_eq!(one.period_total(b).await.unwrap(), 5, "round {round}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_debt_id_taken_at_once_by_many_callers_holds_one_debt() {
    let Some(url) = url("a_debt_id_taken_at_once_by_many_callers_holds_one_debt") else {
        return;
    };
    let schema = fresh_schema();
    let store = Arc::new(builder(&url, &schema).open().await.unwrap());
    for round in 0..10 {
        let id = random_hold_id();
        let (a, b) = (format!("a{round}"), format!("b{round}"));
        let repeats: Vec<_> = (0..8)
            .map(|n| {
                let store = store.clone();
                let keys = if n % 2 == 0 {
                    [a.clone(), b.clone()]
                } else {
                    [b.clone(), a.clone()]
                };
                tokio::spawn(async move {
                    let keys = [keys[0].as_str(), keys[1].as_str()];
                    store.hold_debt_once(id, &keys, 7).await
                })
            })
            .collect();
        for repeat in repeats {
            assert_eq!(repeat.await.unwrap().unwrap(), Some(id));
        }
        assert_eq!(store.held(&a).await.unwrap(), 7);
        assert_eq!(store.held(&b).await.unwrap(), 7);
    }
    let id = random_hold_id();
    let rivals: Vec<_> = (0..8)
        .map(|n| {
            let store = store.clone();
            let key = format!("rival:{n}");
            tokio::spawn(async move { store.hold_debt_once(id, &["shared", &key], 7).await })
        })
        .collect();
    let mut won = 0;
    for rival in rivals {
        match rival.await.unwrap() {
            Ok(got) => won += usize::from(got == Some(id)),
            Err(e) => assert!(e.to_string().contains("already taken"), "{e}"),
        }
    }
    assert_eq!(won, 1, "one caller takes the id");
    assert_eq!(store.held("shared").await.unwrap(), 7);
    for id in [0, u64::MAX, 1 << 63] {
        let got = store.hold_debt_once(id, &["bad"], 7).await;
        assert!(matches!(got, Err(CoreError::Store(_))), "{id}: {got:?}");
    }
    assert_eq!(store.held("bad").await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_debt_hold_expires_once_its_last_key_is_recorded() {
    let Some(url) = url("a_debt_hold_expires_once_its_last_key_is_recorded") else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema).open().await.unwrap();
    let id = store.hold_debt(&["a", "b"], 7).await.unwrap().unwrap();
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    let task = tokio::spawn(conn);
    let sql = format!("SELECT expires_at_ms FROM {schema}.usage_hold WHERE id = $1");
    let at = i64::try_from(id).unwrap();
    let expires = || async {
        client
            .query_one(&sql, &[&at])
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    assert_eq!(expires().await, i64::MAX);
    store.record_held("a", cost(7), id).await.unwrap();
    assert_eq!(expires().await, i64::MAX, "a key is still held");
    store.record_held("b", cost(7), id).await.unwrap();
    assert!(
        expires().await <= 0,
        "the debt hold with no key left never expires"
    );
    store.record_held("b", cost(7), id).await.unwrap();
    assert_eq!(store.period_total("b").await.unwrap(), 7);
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_record_held_on_two_keys_ends_the_debt_hold() {
    let Some(url) = url("concurrent_record_held_on_two_keys_ends_the_debt_hold") else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema).open().await.unwrap();
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    let task = tokio::spawn(conn);
    let sql = format!("SELECT expires_at_ms FROM {schema}.usage_hold WHERE id = $1");
    for round in 0..20 {
        let id = store.hold_debt(&["a", "b"], 7).await.unwrap().unwrap();
        let (s1, s2) = (store.clone(), store.clone());
        let t1 = tokio::spawn(async move { s1.record_held("a", cost(7), id).await });
        let t2 = tokio::spawn(async move { s2.record_held("b", cost(7), id).await });
        t1.await.unwrap().unwrap();
        t2.await.unwrap().unwrap();
        let at = i64::try_from(id).unwrap();
        let expires: i64 = client.query_one(&sql, &[&at]).await.unwrap().get(0);
        assert!(expires <= 0, "round {round}: the debt hold was left live");
    }
    drop(client);
    task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settle_hold_on_an_expired_hold_never_deadlocks_with_the_sweep() {
    let Some(url) = url("settle_hold_on_an_expired_hold_never_deadlocks_with_the_sweep") else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema).open().await.unwrap();
    let (client, conn) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    let task = tokio::spawn(conn);
    let expire = format!("UPDATE {schema}.usage_hold SET expires_at_ms = 1 WHERE id = $1");
    let rounds = 40u64;
    for round in 0..rounds {
        let id = store
            .try_hold(&[("a", 1_000_000), ("b", 1_000_000)], 3)
            .await
            .unwrap()
            .unwrap();
        let at = i64::try_from(id).unwrap();
        client.execute(&expire, &[&at]).await.unwrap();
        let settle = {
            let s = store.clone();
            tokio::spawn(async move { s.settle_hold(id, &["a", "b"], cost(5)).await })
        };
        let sweeps: Vec<_> = (0..3)
            .map(|_| {
                let s = store.clone();
                tokio::spawn(async move { s.try_hold(&[("c", 1_000_000)], 1).await })
            })
            .collect();
        settle
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("round {round}: settle failed: {e}"));
        for sweep in sweeps {
            sweep
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("round {round}: sweep failed: {e}"))
                .unwrap();
        }
    }
    assert_eq!(store.period_total("a").await.unwrap(), 5 * rounds);
    assert_eq!(store.period_total("b").await.unwrap(), 5 * rounds);
    drop(client);
    task.await.unwrap().unwrap();
}

const LOG_CHILD: &str = "TROUPEKIT_TEST_PG_LOG";

/// Saves and loads a checkpoint, then makes one save fail, with the process
/// log at the level of `TROUPEKIT_LOG`.
async fn log_a_save_and_a_load(url: &str) {
    use troupekit_trace::{LogLevel, Tracer};
    let level = LogLevel::from_env().expect("TROUPEKIT_LOG names a level");
    let store = fresh(url).await;
    let run = RunId::new();
    Tracer::builder()
        .log(level)
        .build()
        .unwrap()
        .in_scope(async {
            store.save(cp(run, 0)).await.unwrap();
            store.latest(run).await.unwrap().unwrap();
            assert_eq!(conflict(store.save(cp(run, 3)).await), (1, 3));
        })
        .await;
}

/// Runs `name` in a child at `level`, which has a log of its own, and
/// returns the records of that log.
fn log_records_at(name: &str, level: &str) -> Vec<serde_json::Value> {
    let dir = std::env::temp_dir().join(format!("troupekit-pg-log-{}", fresh_schema()));
    std::fs::create_dir(&dir).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1"])
        .env(LOG_CHILD, "1")
        .env("TROUPEKIT_LOG", level)
        .env("TROUPEKIT_LOG_DIR", &dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    let log: String = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    std::fs::remove_dir_all(&dir).unwrap();
    log.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_log_at_info_holds_only_a_failed_save() {
    let name = "the_log_at_info_holds_only_a_failed_save";
    let Some(url) = url(name) else {
        return;
    };
    if std::env::var_os(LOG_CHILD).is_some() {
        return log_a_save_and_a_load(&url).await;
    }
    let started = |records: &[serde_json::Value], name: &str| {
        let starts = records
            .iter()
            .filter(|r| r["t"] == "start" && r["name"] == name);
        starts.map(|r| r["span"].clone()).collect::<Vec<_>>()
    };
    let debug = log_records_at(name, "debug");
    assert_eq!(started(&debug, "checkpoint.save").len(), 2, "{debug:?}");
    assert_eq!(started(&debug, "checkpoint.latest").len(), 1, "{debug:?}");
    let info = log_records_at(name, "info");
    assert_eq!(started(&info, "checkpoint.latest").len(), 0, "{info:?}");
    let saves = started(&info, "checkpoint.save");
    assert_eq!(saves.len(), 1, "only the failed save: {info:?}");
    let failed = info
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == saves[0])
        .unwrap();
    assert_eq!(failed["level"], "error", "{failed}");
    assert_eq!(failed["err"], "checkpoint save failed", "{failed}");
    assert_eq!(failed["fields"]["reason"], "conflict", "{failed}");
}

fn assert_overflow(err: CoreError) {
    assert!(
        matches!(&err, CoreError::Store(m)
            if m == "lease of 9223372036854775807 ms overflows the clock"),
        "{err:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_due_refuses_a_lease_past_the_clock() {
    let Some(url) = url("claim_due_refuses_a_lease_past_the_clock") else {
        return;
    };
    let clock = Arc::new(FixedClock::new(1_000));
    let store = hosts(&url, 1, Some(clock.clone())).await.remove(0);
    let run = RunId::new();
    store.enqueue(run, 0).await.unwrap();
    let held = store.claim_due(1, 500).await.unwrap().remove(0);
    clock.advance(500);
    let before = store.job(run).await.unwrap();
    assert_overflow(store.claim_due(1, i64::MAX).await.unwrap_err());
    assert_eq!(store.job(run).await.unwrap(), before);
    let next = store.claim_due(1, 500).await.unwrap().remove(0);
    assert_eq!(next.token, held.token + 1);
    assert_eq!(next.attempts, held.attempts + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_refuses_a_lease_past_the_clock() {
    let Some(url) = url("claim_refuses_a_lease_past_the_clock") else {
        return;
    };
    let clock = Arc::new(FixedClock::new(1_000));
    let store = hosts(&url, 1, Some(clock.clone())).await.remove(0);
    let (run, unknown) = (RunId::new(), RunId::new());
    let (held, _) = store.claim(run, 500).await.unwrap().unwrap();
    clock.advance(500);
    let before = store.job(run).await.unwrap();
    assert_overflow(store.claim(run, i64::MAX).await.unwrap_err());
    assert_overflow(store.claim(unknown, i64::MAX).await.unwrap_err());
    assert_eq!(store.job(run).await.unwrap(), before);
    assert_eq!(store.job(unknown).await.unwrap(), None);
    let (next, _) = store.claim(run, 500).await.unwrap().unwrap();
    assert_eq!(next.token, held.token + 1);
    assert_eq!(next.attempts, held.attempts);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renew_refuses_a_lease_past_the_clock() {
    let Some(url) = url("renew_refuses_a_lease_past_the_clock") else {
        return;
    };
    let clock = Arc::new(FixedClock::new(1_000));
    let store = hosts(&url, 1, Some(clock.clone())).await.remove(0);
    let run = RunId::new();
    store.enqueue(run, 0).await.unwrap();
    let held = store.claim_due(1, 500).await.unwrap().remove(0);
    let before = store.job(run).await.unwrap();
    assert_overflow(store.renew(&held, i64::MAX).await.unwrap_err());
    assert_eq!(store.job(run).await.unwrap(), before);
    clock.advance(500);
    let next = store.claim_due(1, 500).await.unwrap().remove(0);
    assert_eq!(next.token, held.token + 1);
    assert_eq!(next.attempts, held.attempts + 1);
}

/// Every `(hold, ledger_key)` row of `schema`, by hold and then key bytes,
/// and the number of hold rows.
async fn hold_rows(url: &str, schema: &str) -> (Vec<(i64, String)>, i64) {
    let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
    let task = tokio::spawn(conn);
    let keys = format!(
        "SELECT hold, ledger_key FROM {schema}.usage_hold_key ORDER BY hold, ledger_key COLLATE \"C\""
    );
    let keys = client.query(&keys, &[]).await.unwrap();
    let keys = keys.iter().map(|row| (row.get(0), row.get(1))).collect();
    let holds = format!("SELECT count(*) FROM {schema}.usage_hold");
    let holds = client.query_one(&holds, &[]).await.unwrap().get(0);
    drop(client);
    task.await.unwrap().unwrap();
    (keys, holds)
}

/// The keys of hold `id` among `rows`.
fn keys_of(rows: &[(i64, String)], id: u64) -> Vec<&str> {
    let id = i64::try_from(id).unwrap();
    rows.iter()
        .filter(|row| row.0 == id)
        .map(|row| row.1.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spend_hold_writes_one_row_for_each_distinct_key() {
    let Some(url) = url("a_spend_hold_writes_one_row_for_each_distinct_key") else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema).open().await.unwrap();
    let caps = [("b", 100), ("a", 100), ("b", 100), ("", 100)];
    let held = store.try_hold(&caps, 30).await.unwrap().unwrap();
    let debt = store.hold_debt(&["b", "a", "b", ""], 7).await;
    let debt = debt.unwrap().unwrap();
    let bare = store.try_hold(&[], 30).await.unwrap().unwrap();
    let bare_debt = store.hold_debt(&[], 7).await.unwrap().unwrap();
    for key in ["", "a", "b"] {
        assert_eq!(store.held_total(key).await.unwrap(), 37);
    }
    let (rows, holds) = hold_rows(&url, &schema).await;
    assert_eq!(keys_of(&rows, held), ["", "a", "b"]);
    assert_eq!(keys_of(&rows, debt), ["", "a", "b"]);
    assert!(keys_of(&rows, bare).is_empty());
    assert!(keys_of(&rows, bare_debt).is_empty());
    assert_eq!(holds, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_key_insert_rolls_the_spend_hold_back() {
    let Some(url) = url("a_failed_key_insert_rolls_the_spend_hold_back") else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema).open().await.unwrap();
    let refuse = format!(
        "ALTER TABLE {schema}.usage_hold_key ADD CONSTRAINT no_bad CHECK (ledger_key <> 'bad')"
    );
    raw(&url, &refuse).await;
    let held = store.try_hold(&[("bad", 100), ("a", 100)], 30).await;
    assert!(matches!(held, Err(CoreError::Store(_))), "{held:?}");
    let debt = store.hold_debt(&["bad", "a"], 7).await;
    assert!(matches!(debt, Err(CoreError::Store(_))), "{debt:?}");
    assert_eq!(hold_rows(&url, &schema).await, (Vec::new(), 0));
    assert_eq!(store.held_total("a").await.unwrap(), 0);
    let next = store.try_hold(&[("a", 100)], 100).await.unwrap();
    assert!(next.is_ok(), "{next:?}");
}

/// A call hold of the longest `hold_ms` still expires, also on a clock at
/// the epoch, so no debt may be held under its id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_hold_of_the_longest_hold_is_not_a_debt() {
    let Some(url) = url("a_call_hold_of_the_longest_hold_is_not_a_debt") else {
        return;
    };
    let store = builder(&url, &fresh_schema())
        .clock(Arc::new(FixedClock::new(0)))
        .hold_ms(i64::MAX as u64)
        .open()
        .await
        .unwrap();
    let id = store
        .try_hold(&[("user:1", 100)], 10)
        .await
        .unwrap()
        .unwrap();
    let got = store.hold_debt_once(id, &["user:1"], 10).await;
    assert!(got.is_err(), "a call hold passed as a debt: {got:?}");
    assert_eq!(store.held("user:1").await.unwrap(), 10);
}

/// Takes a call hold of 1 ms on a clock at `now_ms` and checks the error,
/// then reads with an early clock that nothing was written.
async fn hold_at_the_clock_end(case: &str, now_ms: i64) {
    let Some(url) = url(case) else {
        return;
    };
    let schema = fresh_schema();
    let store = builder(&url, &schema)
        .clock(Arc::new(FixedClock::new(now_ms)))
        .hold_ms(1)
        .open()
        .await
        .unwrap();
    let got = store.try_hold(&[("user:1", 100)], 10).await;
    let text = got.expect_err("a hold that cannot expire").to_string();
    assert!(text.contains("hold of 1 ms overflows the clock"), "{text}");
    let reader = builder(&url, &schema)
        .clock(Arc::new(FixedClock::new(0)))
        .open()
        .await
        .unwrap();
    assert_eq!(
        reader.held("user:1").await.unwrap(),
        0,
        "a hold was written"
    );
}

#[tokio::test]
async fn a_hold_one_ms_before_the_clock_end_is_refused() {
    hold_at_the_clock_end(
        "a_hold_one_ms_before_the_clock_end_is_refused",
        i64::MAX - 1,
    )
    .await;
}

#[tokio::test]
async fn a_hold_at_the_clock_end_is_refused() {
    hold_at_the_clock_end("a_hold_at_the_clock_end_is_refused", i64::MAX).await;
}
