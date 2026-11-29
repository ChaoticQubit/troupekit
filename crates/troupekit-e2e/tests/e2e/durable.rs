use crate::harness::{child, is_role, Mode, Spend, ANTHROPIC};
use crate::row;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use troupekit::core::ids::RunId;
use troupekit::prelude::*;

const DB: &str = "E2E_DURABLE_DB";
const MARKER: &str = "E2E_DURABLE_MARKER";
const OUT: &str = "E2E_DURABLE_OUT";
const GATE: &str = "E2E_DURABLE_GATE";
const STAMP: &str = "E2E_DURABLE_STAMP";
const DEADLINE: Duration = Duration::from_secs(180);

/// Appends one line to the stamp file and passes the input on, so the
/// test can count how often the first step ran across both processes.
#[tool]
fn stamp(input: String) -> String {
    use std::io::Write;
    let path = std::env::var(STAMP).expect("stamp path");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the stamp file");
    file.write_all(b"ran\n").expect("stamp");
    input
}

/// Passes the draft on. With the gate set it first writes the draft to
/// the marker file and then never returns, so the test kills the worker
/// inside it and knows which draft the model wrote before the kill.
#[tool]
async fn hold(draft: String) -> String {
    if let Ok(marker) = std::env::var(MARKER) {
        if std::env::var(GATE).is_ok() {
            std::fs::write(marker, draft.as_bytes()).expect("write the marker");
            std::future::pending::<()>().await;
        }
    }
    draft
}

/// Wraps the kept draft in brackets.
#[tool]
fn seal(keep: String) -> String {
    format!("[{}]", keep.trim())
}

/// Builds the graph a developer would write for a durable pipeline:
/// `note` stamps, a model drafts, step `keep` (tool `hold`) passes the
/// draft on and `seal` wraps it, all saved to one SQLite file.
/// Input: the file and the spend. Output: the graph.
fn pipeline(db: &Path, spend: &Spend) -> Graph {
    let draft = ANTHROPIC.agent(
        Agent::new("draft").instructions("Write one short sentence about the sea. No preamble."),
        spend,
    );
    Graph::new("durable")
        .step("note", stamp)
        .agent("draft", draft)
        .step("keep", hold)
        .step("seal", seal)
        .edge("note", "draft")
        .edge("draft", "keep")
        .edge("keep", "seal")
        .checkpoints(Storage::sqlite(db))
        .ledger(spend.ledger.clone())
        .limits(spend.limits.clone())
}

/// Waits until `path` exists or the deadline passes.
/// Input: the file to watch. Output: true when it appeared.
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
async fn killed_graph_resumes_in_a_new_process() {
    let row = row!(
        "graph.kill_resume",
        "durable::killed_graph_resumes_in_a_new_process",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("durable.db");
    let marker = dir.path().join("marker");
    let out = dir.path().join("out");
    let stamps = dir.path().join("stamps");
    let mut first = child("durable::durable_worker", "durable-first", &spend)
        .env(DB, &db)
        .env(MARKER, &marker)
        .env(OUT, &out)
        .env(GATE, "1")
        .env(STAMP, &stamps)
        .spawn()
        .expect("spawn the first worker");
    let inside = appeared(&marker).await;
    first.kill().expect("kill the first worker");
    let _ = first.wait();
    assert!(inside, "the first worker never reached `hold`");
    let run_id = std::fs::read_to_string(&out).expect("the first worker saved its run id");
    std::fs::remove_file(&out).expect("clear the out file");
    let status = child("durable::durable_worker", "durable-second", &spend)
        .env(DB, &db)
        .env(OUT, &out)
        .env(STAMP, &stamps)
        .env("E2E_DURABLE_RUN", run_id.trim())
        .status()
        .expect("run the second worker");
    assert!(status.success(), "the second worker failed: {status}");
    let answer = std::fs::read_to_string(&out).expect("the second worker wrote the answer");
    let draft = std::fs::read_to_string(&marker).expect("the draft from before the kill");
    assert!(
        !draft.trim().is_empty(),
        "the model wrote a draft before the kill"
    );
    assert_eq!(
        answer,
        format!("[{}]", draft.trim()),
        "resume kept the saved draft instead of asking the model again"
    );
    let ran = std::fs::read_to_string(&stamps).expect("stamps");
    assert_eq!(
        ran.lines().count(),
        1,
        "the first step ran once across both processes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of killed_graph_resumes_in_a_new_process"]
async fn durable_worker() {
    let first = is_role("durable-first");
    if !first && !is_role("durable-second") {
        return;
    }
    let spend = Spend::open().await;
    let db = PathBuf::from(std::env::var(DB).expect("db path"));
    let out = PathBuf::from(std::env::var(OUT).expect("out path"));
    let built = pipeline(&db, &spend).build().await.expect("build");
    if first {
        let run_id = built.start("the sea").await.expect("start");
        std::fs::write(&out, run_id.to_string()).expect("save the run id");
        let _ = built.resume(run_id).await;
        panic!("the gate should have held the run");
    }
    let run_id: RunId = std::env::var("E2E_DURABLE_RUN")
        .expect("run id")
        .parse()
        .expect("a run id");
    let answer = built.resume(run_id).await.expect("resume finishes the run");
    std::fs::write(&out, answer.as_str().expect("a text answer")).expect("write the answer");
}
