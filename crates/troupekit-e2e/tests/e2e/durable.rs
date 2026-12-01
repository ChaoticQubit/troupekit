use crate::harness::{child, is_role, Mode, Spend, ANTHROPIC};
use crate::row;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use troupekit::core::ids::RunId;
use troupekit::prelude::*;
use troupekit::ToolContext;

const DB: &str = "E2E_DURABLE_DB";
const MARKER: &str = "E2E_DURABLE_MARKER";
const OUT: &str = "E2E_DURABLE_OUT";
const GATE: &str = "E2E_DURABLE_GATE";
const STAMP: &str = "E2E_DURABLE_STAMP";
const LOCAL: &str = "E2E_DURABLE_LOCAL";
const KEYS: &str = "E2E_DURABLE_KEYS";

/// Puts the draft agent on the device model at `path`.
/// Input: the agent and the GGUF. Output: the agent.
#[cfg(feature = "local")]
fn local_draft(agent: Agent, path: PathBuf) -> Agent {
    agent
        .max_tokens(crate::harness::LOCAL_MAX_TOKENS)
        .local(path)
        .local_settings(crate::harness::greedy())
}

/// Without feature `local` no worker is started with `E2E_DURABLE_LOCAL`.
/// Input: the agent and the path. Output: never returns.
#[cfg(not(feature = "local"))]
fn local_draft(_agent: Agent, _path: PathBuf) -> Agent {
    unreachable!("E2E_DURABLE_LOCAL needs feature local")
}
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

/// Appends `step key` to the keys file, so the test can compare the
/// idempotency key a step saw before the kill with the one after it.
/// Input: the step name and its tool context. Output: none.
fn log_key(step: &str, ctx: &ToolContext) {
    use std::io::Write;
    let Ok(path) = std::env::var(KEYS) else {
        return;
    };
    let key = ctx
        .idempotency_key
        .clone()
        .expect("graph steps carry a key");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the keys file");
    writeln!(file, "{step} {key}").expect("write the key");
}

/// Passes the draft on. With the gate set it first writes the draft to
/// the marker file and then never returns, so the test kills the worker
/// inside it and knows which draft the model wrote before the kill.
#[tool]
async fn hold(draft: String, ctx: ToolContext) -> String {
    log_key("hold", &ctx);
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
fn seal(keep: String, ctx: ToolContext) -> String {
    log_key("seal", &ctx);
    format!("[{}]", keep.trim())
}

/// Builds the graph a developer would write for a durable pipeline:
/// `note` stamps, a model drafts, step `keep` (tool `hold`) passes the
/// draft on and `seal` wraps it, all saved to one SQLite file.
/// The draft agent runs on the GGUF named by `E2E_DURABLE_LOCAL` when it
/// is set, else on the cloud model.
/// Input: the file and the spend. Output: the graph.
fn pipeline(db: &Path, spend: &Spend) -> Graph {
    let writer = Agent::new("draft")
        .instructions("Write one short sentence about the sea. No preamble. /no_think");
    let draft = match std::env::var_os(LOCAL) {
        Some(path) => local_draft(writer, PathBuf::from(path)),
        None => ANTHROPIC.node(writer),
    };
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
    kill_then_resume(&Spend::open().await, None).await;
}

#[cfg(feature = "local")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_local_graph_resumes_in_a_new_process() {
    let row = row!(
        "graph.kill_resume",
        "durable::killed_local_graph_resumes_in_a_new_process",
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
    kill_then_resume(&Spend::open().await, path).await;
}

/// Starts the durable pipeline in one worker, kills it inside `hold`,
/// resumes it in a second worker and checks the run went on from the
/// saved draft. Input: the spend and the GGUF for the draft agent, if
/// local. Output: none; panics on a broken resume.
async fn kill_then_resume(spend: &Spend, local: Option<PathBuf>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("durable.db");
    let marker = dir.path().join("marker");
    let out = dir.path().join("out");
    let stamps = dir.path().join("stamps");
    let keys = dir.path().join("keys");
    let mut first = child("durable::durable_worker", "durable-first", spend);
    let mut second = child("durable::durable_worker", "durable-second", spend);
    if let Some(path) = &local {
        first.env(LOCAL, path);
        second.env(LOCAL, path);
    }
    let mut first = first
        .env(DB, &db)
        .env(MARKER, &marker)
        .env(OUT, &out)
        .env(GATE, "1")
        .env(STAMP, &stamps)
        .env(KEYS, &keys)
        .spawn()
        .expect("spawn the first worker");
    let inside = appeared(&marker).await;
    first.kill().expect("kill the first worker");
    let _ = first.wait();
    assert!(inside, "the first worker never reached `hold`");
    let run_id = std::fs::read_to_string(&out).expect("the first worker saved its run id");
    std::fs::remove_file(&out).expect("clear the out file");
    let status = second
        .env(DB, &db)
        .env(OUT, &out)
        .env(STAMP, &stamps)
        .env(KEYS, &keys)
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
    let logged = std::fs::read_to_string(&keys).expect("keys");
    let of = |step: &str| -> Vec<&str> {
        logged
            .lines()
            .filter_map(|l| l.strip_prefix(step).map(str::trim))
            .collect()
    };
    let (held, sealed) = (of("hold "), of("seal "));
    assert_eq!(
        held.len(),
        2,
        "hold ran before the kill and again on resume: {logged}"
    );
    assert_eq!(
        held[0], held[1],
        "the replayed step got a new idempotency key after the kill: {logged}"
    );
    assert_eq!(sealed.len(), 1, "seal ran once: {logged}");
    assert_ne!(sealed[0], held[0], "the next step reused the key: {logged}");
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
