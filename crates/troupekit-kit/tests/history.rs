use serde::Deserialize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use troupekit::{tool, Graph, Storage};
use troupekit_core::ids::RunId;
use troupekit_core::store::CheckpointStore;
use troupekit_store_sqlite::SqliteStore;
use troupekit_tools::{typed_tool, ToolOutput};

const WAIT: Duration = Duration::from_secs(5);

/// Trims the run input.
#[tool]
fn trim_text(input: String) -> String {
    input.trim().to_string()
}

/// Joins both branch outputs.
#[tool]
fn both_halves(fast: String, slow: String) -> String {
    format!("{fast}|{slow}")
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Clean {
    clean: String,
}

/// Counts the calls of each branch tool and records the run id the
/// engine passes to them. `slow` hangs on its first call, so the step
/// is cut after `fast`'s write while `slow` still runs.
#[derive(Default)]
struct Calls {
    fast: AtomicUsize,
    slow: AtomicUsize,
    run: Mutex<Option<RunId>>,
}

/// Builds the fan-out graph `clean -> (fast, slow) -> both -> glue` on
/// `storage`, with branch tools that log into `calls`.
/// Returns the unbuilt graph.
fn fan(storage: Storage, calls: Arc<Calls>) -> Graph {
    let seen = calls.clone();
    let fast = typed_tool("fast", "the fast branch", move |args: Clean, ctx| {
        let seen = seen.clone();
        async move {
            seen.fast.fetch_add(1, Ordering::SeqCst);
            *seen.run.lock().unwrap() = ctx.run_id;
            Ok(ToolOutput::text(args.clean.to_uppercase()))
        }
    });
    let slow = typed_tool("slow", "the slow branch", move |args: Clean, _ctx| {
        let calls = calls.clone();
        async move {
            if calls.slow.fetch_add(1, Ordering::SeqCst) == 0 {
                std::future::pending::<()>().await;
            }
            Ok(ToolOutput::text(args.clean.len().to_string()))
        }
    });
    Graph::new("cut")
        .step("clean", trim_text)
        .step("fast", fast)
        .step("slow", slow)
        .step("glue", both_halves)
        .parallel("clean", ["fast", "slow"])
        .join("both", ["fast", "slow"])
        .edge("both", "glue")
        .checkpoints(storage)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_applies_pending_branch_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cut.db");
    let calls = Arc::new(Calls::default());
    let first = fan(Storage::sqlite(&path), calls.clone()).build().await.unwrap();
    let cut = tokio::spawn(async move { first.run_with("  hi  ").await });
    let store = SqliteStore::open(&path).await.unwrap();
    let begin = Instant::now();
    let id = loop {
        assert!(begin.elapsed() < WAIT, "fast's write never became durable");
        let run = *calls.run.lock().unwrap();
        if let Some(id) = run {
            let next = store.latest(id).await.unwrap().map_or(0, |cp| cp.step + 1);
            let writes = store.branch_writes(id, next).await.unwrap();
            if writes.iter().any(|w| w.node() == "fast") && calls.slow.load(Ordering::SeqCst) == 1 {
                break id;
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    cut.abort();
    assert!(cut.await.unwrap_err().is_cancelled());
    let second = fan(Storage::sqlite(&path), calls.clone()).build().await.unwrap();
    assert_eq!(second.resume(id).await.unwrap(), serde_json::json!("HI|2"));
    assert_eq!(calls.fast.load(Ordering::SeqCst), 1, "the kept branch is applied, not re-run");
    assert_eq!(calls.slow.load(Ordering::SeqCst), 2);
}
