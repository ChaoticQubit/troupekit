use crate::harness::Mode;
use crate::row;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use troupekit::agent::{PersonaLoader, SimpleIo};
use troupekit::core::event::{EventBody, PauseReason};
use troupekit::core::ids::RunId;
use troupekit::graph::{GraphRun, GraphStatus, SimpleGraphIo, Workflow};
use troupekit::host::{EventLog, TickOptions, WorkOptions};
use troupekit::tools::ToolRegistry;
use troupekit::{tool, AsTool, Json, Troupe};

const DEADLINE: Duration = Duration::from_secs(30);

const TRIAGE: &str = r#"
name = "triage"
start = "ask"
[state]
ticket = "string"
answer = "string"
urgent = "bool"
tagged = "string"
sized = "string"
reply = "string"
[[nodes]]
id = "ask"
kind = "human"
ask = "question"
prompt = "How urgent is this ticket?"
reads = ["ticket"]
writes = "answer"
[[nodes]]
id = "judge"
kind = "tool"
tool = "judge"
reads = ["answer"]
writes = "urgent"
[[nodes]]
id = "left"
kind = "tool"
tool = "tag"
reads = ["ticket"]
writes = "tagged"
[[nodes]]
id = "right"
kind = "tool"
tool = "size"
reads = ["ticket"]
writes = "sized"
[[nodes]]
id = "join"
kind = "join"
[[nodes]]
id = "route"
kind = "router"
condition = "flag(urgent)"
[[nodes]]
id = "escalate"
kind = "tool"
tool = "escalate"
reads = ["tagged", "sized"]
writes = "reply"
[[nodes]]
id = "file"
kind = "tool"
tool = "file_away"
reads = ["tagged"]
writes = "reply"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "ask"
to = "judge"
[[edges]]
from = "judge"
to = "left"
[[edges]]
from = "judge"
to = "right"
[[edges]]
from = "left"
to = "join"
[[edges]]
from = "right"
to = "join"
[[edges]]
from = "join"
to = "route"
[[edges]]
from = "route"
to = "escalate"
when = "true"
[[edges]]
from = "route"
to = "file"
when = "false"
[[edges]]
from = "escalate"
to = "done"
[[edges]]
from = "file"
to = "done"
"#;

/// Decides whether the human's answer marks the ticket urgent.
#[tool]
fn judge(answer: String) -> Json<bool> {
    Json(answer.to_lowercase().contains("urgent"))
}

/// Tags the ticket for the queue.
#[tool]
fn tag(ticket: String) -> Json<String> {
    Json(format!("tag:{}", ticket.trim()))
}

/// Measures the ticket in characters.
#[tool]
fn size(ticket: String) -> Json<String> {
    Json(ticket.trim().chars().count().to_string())
}

/// Escalates a tagged, sized ticket.
#[tool]
fn escalate(tagged: String, sized: String) -> Json<String> {
    Json(format!("ESCALATED {tagged} ({sized} chars)"))
}

/// Files a tagged ticket for later.
#[tool]
fn file_away(tagged: String) -> Json<String> {
    Json(format!("FILED {tagged}"))
}

/// Builds the engine io a host app writes for a tool-only workflow:
/// every node tool in one registry, no models, events kept in an
/// `EventLog`. Output: the graph io and its event log.
fn io() -> (Arc<SimpleGraphIo>, Arc<EventLog>) {
    let mut tools = ToolRegistry::new();
    for t in [
        judge.into_arc(),
        tag.into_arc(),
        size.into_arc(),
        escalate.into_arc(),
        file_away.into_arc(),
    ] {
        tools.register(t).expect("register a tool");
    }
    let log = Arc::new(EventLog::default());
    let mut agent_io = SimpleIo::new(tools);
    agent_io.events = log.clone();
    let io = Arc::new(SimpleGraphIo::new(
        Arc::new(agent_io),
        PersonaLoader::new(Vec::new()),
    ));
    (io, log)
}

/// Waits until run `id`'s saved status matches `want`, the way a host
/// that only has the troupe's stores watches a run.
/// Input: the troupe, the run and the check. Output: the saved run.
async fn wait_for(troupe: &Troupe, id: RunId, want: impl Fn(&GraphStatus) -> bool) -> GraphRun {
    let start = Instant::now();
    loop {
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
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs the triage workflow on an in-memory troupe: asks the question,
/// answers it with `answer`, lets a `Runner::work` loop finish the run
/// and stops the loop. Input: the answer. Output: the final reply.
async fn triage(answer: &str) -> String {
    let troupe = Troupe::builder().build().await.expect("in-memory troupe");
    let (io, log) = io();
    let runner = troupe.runner(io.clone());
    let wf = Workflow::parse("triage.toml", TRIAGE).expect("valid workflow");
    let input: Map<String, Value> = [("ticket".to_string(), json!(" printer on fire "))]
        .into_iter()
        .collect();
    let run = GraphRun::new(wf, input, Default::default(), io.as_ref())
        .await
        .expect("new run");
    let id = run.run_id();
    runner.enqueue(&run).await.expect("enqueue");
    runner.tick(TickOptions::default()).await.expect("tick");
    let paused = wait_for(&troupe, id, |s| {
        matches!(s, GraphStatus::WaitingHuman { .. })
    })
    .await;
    assert_eq!(
        paused.status(),
        &GraphStatus::WaitingHuman {
            reason: PauseReason::Question { node: "ask".into() }
        }
    );
    assert_eq!(paused.pending_human()[0].node, "ask");
    runner
        .resume(id, "ask", json!(answer))
        .await
        .expect("answer the question");
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let worker = troupe.runner(io.clone());
    let work = tokio::spawn(async move { worker.work(WorkOptions::default(), shutdown).await });
    let done = wait_for(&troupe, id, |s| *s == GraphStatus::Done).await;
    stop.send(true).expect("stop the worker");
    tokio::time::timeout(DEADLINE, work)
        .await
        .expect("the worker loop stops on shutdown")
        .expect("the worker task");
    assert_eq!(done.status(), &GraphStatus::Done);
    assert_eq!(done.state()["answer"], json!(answer));
    let events = log.events(id);
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "one event per seq, in order, across the pause: {seqs:?}"
    );
    assert_eq!(
        seqs.windows(2).filter(|w| w[1] - w[0] > 1).count(),
        1,
        "only the resume lifts the seq to a fresh range: {seqs:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::RunPaused { .. })),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::RunFinished { .. })),
        "{events:?}"
    );
    done.state()["reply"].as_str().expect("a reply").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn urgent_answer_escalates_after_both_branches() {
    let _rows = [
        row!(
            "workflow.question",
            "engine::urgent_answer_escalates_after_both_branches",
            Mode::Offline
        ),
        row!(
            "workflow.join",
            "engine::urgent_answer_escalates_after_both_branches",
            Mode::Offline
        ),
        row!(
            "workflow.router",
            "engine::urgent_answer_escalates_after_both_branches",
            Mode::Offline
        ),
        row!(
            "host.work",
            "engine::urgent_answer_escalates_after_both_branches",
            Mode::Offline
        ),
        row!(
            "host.event_log",
            "engine::urgent_answer_escalates_after_both_branches",
            Mode::Offline
        ),
        row!(
            "troupe.memory",
            "engine::urgent_answer_escalates_after_both_branches",
            Mode::Offline
        ),
    ];
    assert_eq!(
        triage("This is urgent").await,
        "ESCALATED tag:printer on fire (15 chars)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calm_answer_takes_the_other_route() {
    let _row = row!(
        "workflow.router",
        "engine::calm_answer_takes_the_other_route",
        Mode::Offline
    );
    assert_eq!(
        triage("whenever you can").await,
        "FILED tag:printer on fire"
    );
}

const BAD_EDGE: &str = r#"
name = "broken"
start = "a"
[state]
x = "string"
[[nodes]]
id = "a"
kind = "tool"
tool = "tag"
reads = ["x"]
writes = "x"
[[nodes]]
id = "done"
kind = "end"
[[edges]]
from = "a"
to = "nowhere"
"#;

#[tokio::test]
async fn setup_mistakes_come_back_as_named_errors() {
    let _row = row!(
        "engine.errors",
        "engine::setup_mistakes_come_back_as_named_errors",
        Mode::Offline
    );
    let persona = troupekit::Agent::from_toml(
        "name = 'x'\ndisplay_name = 'X'\nrole = 'r'\ngoal = 'g'\ninstructions = 'i'\nmodel = 'not a model'\n",
    )
    .build()
    .await;
    let error = persona.expect_err("a persona with a bad model selector never builds");
    assert!(
        error.to_string().contains("not a model"),
        "the error names the bad selector: {error}"
    );
    let workflow = Workflow::parse("broken.toml", BAD_EDGE).expect_err("an edge to a missing node");
    assert!(workflow.to_string().contains("nowhere"), "{workflow}");
    let troupe = Troupe::builder().build().await.expect("in-memory troupe");
    let (io, _) = io();
    let unknown = RunId::new();
    match troupe.runner(io).resume(unknown, "ask", json!("hi")).await {
        Err(troupekit::host::HostError::NoCheckpoint(id)) => assert_eq!(id, unknown),
        other => panic!("resuming an unknown run is NoCheckpoint: {other:?}"),
    }
}
