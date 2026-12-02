use serde::Deserialize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use troupekit::{Graph, Storage, tool};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore};
use troupekit_store_sqlite::SqliteStore;
use troupekit_tools::{ToolOutput, typed_tool};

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

#[derive(Deserialize, troupekit::JsonSchema)]
struct Clean {
    clean: String,
}

/// Counts the calls of each branch tool and records the run id the
/// engine passes to them. `slow` hangs on its first call until `release`
/// is notified, so the step is cut after `fast`'s write while `slow`
/// still runs. With `crash` set, that first call then panics, so the
/// step's task dies without `slow`'s write, as in a killed process.
#[derive(Default)]
struct Calls {
    fast: AtomicUsize,
    slow: AtomicUsize,
    run: Mutex<Option<RunId>>,
    release: tokio::sync::Notify,
    crash: std::sync::atomic::AtomicBool,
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
                calls.release.notified().await;
                assert!(
                    !calls.crash.load(Ordering::SeqCst),
                    "the process running the first step dies here"
                );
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
    let calls = Arc::new(Calls {
        crash: true.into(),
        ..Calls::default()
    });
    let first = fan(Storage::sqlite(&path), calls.clone())
        .build()
        .await
        .unwrap();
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
    let second = fan(Storage::sqlite(&path), calls.clone())
        .build()
        .await
        .unwrap();
    calls.release.notify_one();
    let resumed = tokio::time::timeout(WAIT, second.resume(id))
        .await
        .expect("the resume waited on a claim nothing frees");
    assert_eq!(resumed.unwrap(), serde_json::json!("HI|2"));
    assert_eq!(
        calls.fast.load(Ordering::SeqCst),
        1,
        "the kept branch is applied, not re-run"
    );
    assert_eq!(calls.slow.load(Ordering::SeqCst), 2);
}

/// Uppercases the cleaned text.
#[tool]
fn shout_clean(clean: String) -> String {
    clean.to_uppercase()
}

/// Builds the chain `clean -> upper` on `storage`, where `upper` counts
/// its calls in `calls.fast`. Returns the unbuilt graph.
fn chain(storage: Storage, calls: Arc<Calls>) -> Graph {
    let upper = typed_tool("upper", "uppercases", move |args: Clean, _ctx| {
        let calls = calls.clone();
        async move {
            calls.fast.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text(args.clean.to_uppercase()))
        }
    });
    Graph::new("chain")
        .step("clean", trim_text)
        .step("upper", upper)
        .checkpoints(storage)
}

/// Returns the step of the first checkpoint in `history` whose state
/// holds key `key`, so tests never hard-code step numbers.
fn first_with(history: &[troupekit_core::store::Checkpoint], key: &str) -> u64 {
    history
        .iter()
        .find(|cp| {
            troupekit_graph::GraphRun::from_checkpoint(cp)
                .unwrap()
                .state()
                .contains_key(key)
        })
        .map(|cp| cp.step)
        .expect("some checkpoint holds the key")
}

#[tokio::test]
async fn history_lists_steps() {
    let built = chain(Storage::memory(), Arc::default())
        .build()
        .await
        .unwrap();
    let report = built.run_with("  hi  ").await.unwrap();
    let history = built.history(report.run_id()).await.unwrap();
    let steps: Vec<u64> = history.iter().map(|cp| cp.step).collect();
    assert_eq!(steps, (0..=report.steps()).collect::<Vec<_>>());
    assert!(history.iter().all(|cp| cp.run_id == report.run_id()));
    let unknown = built.history(RunId::new()).await;
    assert!(
        matches!(unknown, Err(troupekit::KitError::Config { .. })),
        "{unknown:?}"
    );
}

#[tokio::test]
async fn fork_from_step_diverges() {
    let calls = Arc::new(Calls::default());
    let built = chain(Storage::memory(), calls.clone())
        .build()
        .await
        .unwrap();
    let report = built.run_with("  hi  ").await.unwrap();
    let id = report.run_id();
    let before = built.history(id).await.unwrap();
    let step = first_with(&before, "clean");
    let child = built.fork(id, step).await.unwrap();
    assert_ne!(child, id);
    built
        .update_state(child, "clean", serde_json::json!("bye"))
        .await
        .unwrap();
    assert_eq!(built.resume(child).await.unwrap(), serde_json::json!("BYE"));
    assert_eq!(built.resume(id).await.unwrap(), serde_json::json!("HI"));
    assert_eq!(
        built.history(id).await.unwrap(),
        before,
        "the original never changes"
    );
    assert_eq!(calls.fast.load(Ordering::SeqCst), 2);
    let missing = built.fork(id, 999).await;
    assert!(
        matches!(missing, Err(troupekit::KitError::Config { .. })),
        "{missing:?}"
    );
}

#[tokio::test]
async fn fork_works_across_graphs_on_one_sqlite_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fork.db");
    let first = chain(Storage::sqlite(&path), Arc::default())
        .build()
        .await
        .unwrap();
    let report = first.run_with("  hi  ").await.unwrap();
    drop(first);
    let second = chain(Storage::sqlite(&path), Arc::default())
        .build()
        .await
        .unwrap();
    let step = first_with(&second.history(report.run_id()).await.unwrap(), "clean");
    let child = second.fork(report.run_id(), step).await.unwrap();
    assert_eq!(second.resume(child).await.unwrap(), serde_json::json!("HI"));
    let links = second.forks(report.run_id()).await.unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].child(), child);
}

#[tokio::test]
async fn history_and_forks_refuse_another_workflows_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.db");
    let first = chain(Storage::sqlite(&path), Arc::default())
        .build()
        .await
        .unwrap();
    let id = first.run_with("  hi  ").await.unwrap().run_id();
    let step = first_with(&first.history(id).await.unwrap(), "clean");
    first.fork(id, step).await.unwrap();
    drop(first);
    let other = Graph::new("other")
        .step("clean", trim_text)
        .checkpoints(Storage::sqlite(&path))
        .build()
        .await
        .unwrap();
    let history = other.history(id).await;
    assert!(
        matches!(history, Err(troupekit::KitError::Config { .. })),
        "another workflow read this run's checkpoints: {history:?}"
    );
    let forks = other.forks(id).await;
    assert!(
        matches!(forks, Err(troupekit::KitError::Config { .. })),
        "another workflow listed this run's forks: {forks:?}"
    );
    assert!(other.forks(RunId::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn forks_lists_children() {
    let built = chain(Storage::memory(), Arc::default())
        .build()
        .await
        .unwrap();
    let id = built.run_with("hi").await.unwrap().run_id();
    let step = first_with(&built.history(id).await.unwrap(), "clean");
    let a = built.fork(id, step).await.unwrap();
    let b = built.replay_from(id, "upper").await.unwrap();
    let mut children: Vec<RunId> = built
        .forks(id)
        .await
        .unwrap()
        .iter()
        .map(|l| l.child())
        .collect();
    let mut want = vec![a, b];
    children.sort_by_key(|r| r.to_string());
    want.sort_by_key(|r| r.to_string());
    assert_eq!(children, want);
    assert!(
        built.forks(a).await.unwrap().is_empty(),
        "a child has no children yet"
    );
    assert!(built.forks(RunId::new()).await.unwrap().is_empty());
}

#[tokio::test]
async fn update_state_then_continue() {
    let built = Graph::new("gate")
        .step("clean", trim_text)
        .approval("ok", "Ship it?")
        .step("upper", shout_clean)
        .edge("clean", "ok")
        .edge("ok", "upper")
        .build()
        .await
        .unwrap();
    let id = match built.run_with("hi").await.unwrap_err() {
        troupekit::KitError::Paused { run_id, .. } => run_id,
        other => panic!("expected a pause, got {other}"),
    };
    built
        .update_state(id, "clean", serde_json::json!("edited"))
        .await
        .unwrap();
    let again = built.resume(id).await.unwrap_err();
    assert!(
        matches!(again, troupekit::KitError::Paused { .. }),
        "the approval still waits: {again}"
    );
    assert_eq!(
        built
            .answer(id, "ok", serde_json::json!(true))
            .await
            .unwrap(),
        serde_json::json!("EDITED")
    );
    let done = built
        .update_state(id, "clean", serde_json::json!("late"))
        .await;
    assert!(
        matches!(done, Err(troupekit::KitError::Graph(_))),
        "a finished run is forked, not edited: {done:?}"
    );
}

#[tokio::test]
async fn replay_from_node() {
    let calls = Arc::new(Calls::default());
    let built = chain(Storage::memory(), calls.clone())
        .build()
        .await
        .unwrap();
    let id = built.run_with("  hi  ").await.unwrap().run_id();
    let child = built.replay_from(id, "upper").await.unwrap();
    assert_eq!(built.resume(child).await.unwrap(), serde_json::json!("HI"));
    assert_eq!(
        calls.fast.load(Ordering::SeqCst),
        2,
        "the replay runs `upper` again"
    );
    let first = built.replay_from(id, "clean").await;
    assert!(
        matches!(first, Err(troupekit::KitError::Config { .. })),
        "{first:?}"
    );
}

/// An edit of a run this graph is stepping in the same process is
/// refused, so it never saves a step over the step in flight and never
/// drops that step's kept branch writes. A cut caller's step in flight
/// keeps the run until it ends; then the edit lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_state_of_a_run_in_flight_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("busy.db");
    let calls = Arc::new(Calls::default());
    let built = fan(Storage::sqlite(&path), calls.clone())
        .build()
        .await
        .unwrap();
    let running = built.clone();
    let cut = tokio::spawn(async move { running.run_with("  hi  ").await });
    let store = SqliteStore::open(&path).await.unwrap();
    let begin = Instant::now();
    let (id, next) = loop {
        assert!(begin.elapsed() < WAIT, "fast's write never became durable");
        let run = *calls.run.lock().unwrap();
        if let Some(id) = run {
            let next = store.latest(id).await.unwrap().map_or(0, |cp| cp.step + 1);
            let writes = store.branch_writes(id, next).await.unwrap();
            if writes.iter().any(|w| w.node() == "fast") && calls.slow.load(Ordering::SeqCst) == 1 {
                break (id, next);
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    let edit = built
        .update_state(id, "clean", serde_json::json!("edited"))
        .await;
    assert!(
        matches!(&edit, Err(troupekit::KitError::Config { message, .. }) if message.contains("in flight")),
        "{edit:?}"
    );
    let writes = store.branch_writes(id, next).await.unwrap();
    assert!(
        writes.iter().any(|w| w.node() == "fast"),
        "the step in flight keeps its kept write"
    );
    assert_eq!(
        store.latest(id).await.unwrap().unwrap().step + 1,
        next,
        "no step was saved over it"
    );
    cut.abort();
    assert!(cut.await.unwrap_err().is_cancelled());
    let held = built
        .update_state(id, "clean", serde_json::json!("edited"))
        .await;
    assert!(
        matches!(&held, Err(troupekit::KitError::Config { message, .. }) if message.contains("in flight")),
        "a cut caller's step still in flight keeps the run: {held:?}"
    );
    calls.release.notify_one();
    let begin = Instant::now();
    loop {
        match built
            .update_state(id, "clean", serde_json::json!("edited"))
            .await
        {
            Ok(_) => break,
            Err(troupekit::KitError::Config { message, .. }) if message.contains("in flight") => {
                assert!(
                    begin.elapsed() < WAIT,
                    "the stopped step never let go of the run"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Err(other) => panic!("the edit after the stopped step ended failed: {other:?}"),
        }
    }
}

/// A second `build()` of the graph in the same process shares no busy set
/// with the first, so only the process-wide claim the step loops hold keeps
/// its edit off a run the first is stepping: the edit is refused, the step
/// in flight keeps its kept write, no step is saved over it, and once it
/// is let go the run finishes with that step's work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_from_a_second_build_of_a_run_in_flight_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.db");
    let calls = Arc::new(Calls::default());
    let first = fan(Storage::sqlite(&path), calls.clone())
        .build()
        .await
        .unwrap();
    let second = fan(Storage::sqlite(&path), Arc::new(Calls::default()))
        .build()
        .await
        .unwrap();
    let running = first.clone();
    let stepping = tokio::spawn(async move { running.run_with("  hi  ").await });
    let store = SqliteStore::open(&path).await.unwrap();
    let begin = Instant::now();
    let (id, next) = loop {
        assert!(begin.elapsed() < WAIT, "fast's write never became durable");
        let run = *calls.run.lock().unwrap();
        if let Some(id) = run {
            let next = store.latest(id).await.unwrap().map_or(0, |cp| cp.step + 1);
            let writes = store.branch_writes(id, next).await.unwrap();
            if writes.iter().any(|w| w.node() == "fast") && calls.slow.load(Ordering::SeqCst) == 1 {
                break (id, next);
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    let edit = second
        .update_state(id, "clean", serde_json::json!("edited"))
        .await;
    assert!(
        matches!(&edit, Err(troupekit::KitError::Config { message, .. }) if message.contains("in flight")),
        "{edit:?}"
    );
    let writes = store.branch_writes(id, next).await.unwrap();
    assert!(
        writes.iter().any(|w| w.node() == "fast"),
        "the step in flight keeps its kept write"
    );
    assert_eq!(
        store.latest(id).await.unwrap().unwrap().step + 1,
        next,
        "no step was saved over it"
    );
    calls.release.notify_one();
    let report = tokio::time::timeout(WAIT, stepping)
        .await
        .expect("the released run finishes")
        .unwrap()
        .unwrap();
    assert_eq!(report.output(), &serde_json::json!("HI|2"));
    assert_eq!(
        calls.slow.load(Ordering::SeqCst),
        1,
        "the step was not run again"
    );
}

/// Delegates to an in-memory store; while `armed`, the next `latest`
/// signals `entered` and takes one `gate` permit for good, so a test
/// holds a resume between taking the run and stepping it, and each
/// permit it adds opens exactly one held read.
struct Gated {
    inner: troupekit_core::inmem::InMemCheckpoints,
    armed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
}

#[async_trait::async_trait]
impl CheckpointStore for Gated {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.inner.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.gate.acquire().await.unwrap().forget();
        }
        self.inner.latest(run_id).await
    }

    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.inner.history(run_id).await
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.inner.save_branch(run_id, step, write).await
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.inner.branch_writes(run_id, step).await
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.inner.drop_branch_writes(run_id, below).await
    }
}

/// A resume, a timed resume or an answer holds the run from before it
/// loads it until its steps end, so an edit that lands while the resume
/// is still loading is refused instead of saving a step the resume then
/// steps over with its stale copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_during_a_resume_load_is_refused() {
    let store = Arc::new(Gated {
        inner: troupekit_core::inmem::InMemCheckpoints::default(),
        armed: std::sync::atomic::AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
    });
    let built = Graph::new("gate")
        .step("clean", trim_text)
        .approval("ok", "Ship it?")
        .step("upper", shout_clean)
        .edge("clean", "ok")
        .edge("ok", "upper")
        .checkpoints(Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let id = match built.run_with("hi").await.unwrap_err() {
        troupekit::KitError::Paused { run_id, .. } => run_id,
        other => panic!("expected a pause, got {other}"),
    };
    for timed in [false, true] {
        store.armed.store(true, Ordering::SeqCst);
        let resuming = built.clone();
        let resume = tokio::spawn(async move {
            match timed {
                false => resuming.resume(id).await.map(|_| ()),
                true => resuming.resume_for(id, WAIT).await.map(|_| ()),
            }
        });
        tokio::time::timeout(WAIT, store.entered.notified())
            .await
            .expect("the resume reads the store");
        let edit = built
            .update_state(id, "clean", serde_json::json!("edited"))
            .await;
        assert!(
            matches!(&edit, Err(troupekit::KitError::Config { message, .. }) if message.contains("in flight")),
            "timed={timed}: {edit:?}"
        );
        store.gate.add_permits(1);
        let resumed = resume.await.unwrap();
        assert!(
            matches!(resumed, Err(troupekit::KitError::Paused { .. })),
            "timed={timed}: {resumed:?}"
        );
    }
    built
        .update_state(id, "clean", serde_json::json!("edited"))
        .await
        .unwrap();
    assert_eq!(
        built
            .answer(id, "ok", serde_json::json!(true))
            .await
            .unwrap(),
        serde_json::json!("EDITED")
    );
}
