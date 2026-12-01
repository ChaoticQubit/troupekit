use crate::harness::{child, is_role, Mode, Spend};
use crate::row;
use std::path::PathBuf;
use troupekit::core::ids::RunId;
use troupekit::prelude::*;
use troupekit::ToolContext;

const DIR: &str = "E2E_PANIC_DIR";

/// The run's scratch folder, set by the parent. Output: its path.
fn dir() -> PathBuf {
    PathBuf::from(std::env::var(DIR).expect("panic dir"))
}

/// Appends `step` to the step log both processes share.
fn log(step: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir().join("steps"))
        .expect("open the step log");
    writeln!(file, "{step}").expect("log the step");
}

/// The first step: logs, saves the run id and passes the input on.
#[tool]
fn gather(input: String, ctx: ToolContext) -> String {
    log("gather");
    let id = ctx.run_id.expect("graph steps carry their run id");
    std::fs::write(dir().join("run-id"), id.to_string()).expect("save the run id");
    format!("notes on {input}")
}

/// The middle step. The first time it runs it fails an assertion, the
/// way a broken invariant stops a release build; later runs pass.
#[tool]
fn check(notes: String) -> String {
    log("check");
    let tripped = dir().join("tripped");
    if !tripped.exists() {
        std::fs::write(&tripped, b"1").expect("mark the trip");
        assert!(tripped.ends_with("never"), "invariant broken mid-step");
    }
    format!("checked {notes}")
}

/// The last step: logs and wraps the result.
#[tool]
fn publish(checked: String) -> String {
    log("publish");
    format!("[{checked}]")
}

/// The pipeline, checkpointed to one SQLite file in the scratch folder.
/// Output: the graph.
fn pipeline() -> Graph {
    Graph::new("panic")
        .step("gather", gather)
        .step("check", check)
        .step("publish", publish)
        .checkpoints(Storage::sqlite(dir().join("runs.db")))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn assertion_panic_mid_step_leaves_a_resumable_checkpoint() {
    let _row = row!(
        "graph.panic_resume",
        "panic::assertion_panic_mid_step_leaves_a_resumable_checkpoint",
        Mode::Offline
    );
    let spend = Spend::open().await;
    let scratch = tempfile::tempdir().expect("temp dir");
    let first = child("panic::panic_worker", "panic-first", &spend)
        .env(DIR, scratch.path())
        .status()
        .expect("run the first worker");
    assert!(
        !first.success(),
        "the first worker finished although its step panicked"
    );
    let second = child("panic::panic_worker", "panic-second", &spend)
        .env(DIR, scratch.path())
        .status()
        .expect("run the second worker");
    assert!(
        second.success(),
        "the run did not resume after the panic: {second}"
    );
    let answer = std::fs::read_to_string(scratch.path().join("answer")).expect("answer");
    assert_eq!(answer, "[checked notes on panic]");
    let logged = std::fs::read_to_string(scratch.path().join("steps")).expect("steps");
    let count = |s: &str| logged.lines().filter(|l| *l == s).count();
    assert_eq!(
        (count("gather"), count("check"), count("publish")),
        (1, 2, 1),
        "only the panicked step runs again: {logged}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of assertion_panic_mid_step_leaves_a_resumable_checkpoint"]
async fn panic_worker() {
    if is_role("panic-first") {
        let built = pipeline().build().await.expect("build");
        let result = built.run("panic").await;
        panic!("the step's assertion should have stopped the run: {result:?}");
    }
    if !is_role("panic-second") {
        return;
    }
    let id: RunId = std::fs::read_to_string(dir().join("run-id"))
        .expect("the first worker saved the run id")
        .trim()
        .parse()
        .expect("a run id");
    let built = pipeline().build().await.expect("build");
    let output = built.resume(id).await.expect("resume after the panic");
    std::fs::write(dir().join("answer"), output.as_str().expect("text")).expect("answer");
}
