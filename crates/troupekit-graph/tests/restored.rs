use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::Duration;
use troupekit_agent::{
    AgentError, AgentIo, Limits, MemorySource, Persona, PersonaLoader, SimpleIo,
};
use troupekit_core::error::ProviderError;
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore};
use troupekit_graph::testing::{FnModel, GatedTool, text_reply};
use troupekit_graph::{
    Conditions, Flow, GraphError, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo,
};
use troupekit_providers::{CompletionRequest, CompletionResponse, Price, StopReason};
use troupekit_tools::{ToolOutput, ToolRegistry};

use crate::pending::Store;

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

/// An agent beside a subflow that runs one.
const FAN: &str = "name = 'fan'\nstart = 's'\n[state]\nseed = 'string?'\nx = 'string?'\ny = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'y'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// A subflow or an agent beside a tool that waits, so a crash keeps only the
/// first branch's write.
const KEPT: &str = "name = 'kept'\nstart = 's'\n[state]\nseed = 'string?'\nx = 'string?'\ny = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 's'\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nAGENT\nwrites = 'x'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

const KID: &str = "name = 'kid'\nstart = 'k'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'k'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'out'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k'\nto = 'e'\n";

struct Io(SimpleGraphIo);

#[async_trait]
impl GraphIo for Io {
    fn agent(&self) -> &dyn AgentIo {
        self.0.agent()
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.0.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.0.conditions()
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        assert_eq!(name, "kid");
        Flow::parse("test/kid.toml", KID).map_err(|e| GraphError::Setup(e.to_string()))
    }
}

/// Asks for a tool until the request holds a result, so an agent run stays
/// mid-run after its first step.
fn asks_once(req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
    if req.messages.iter().any(|m| m.role == Role::Tool) {
        return text_reply("done", 10);
    }
    let call = ContentPart::ToolCall {
        id: "c1".into(),
        name: "s".into(),
        arguments: json!({}),
    };
    let mut reply = text_reply("", 10)?;
    reply.message = Message::new(Role::Assistant, vec![call]).unwrap();
    reply.stop = StopReason::ToolUse;
    Ok(reply)
}

fn setup() -> (Io, Arc<FnModel>, GatedTool) {
    let gates = GatedTool::new();
    let mut tools = ToolRegistry::new();
    for name in ["s", "b"] {
        tools
            .register(gates.tool(name, |_| ToolOutput::text("ok")))
            .unwrap();
    }
    let model = Arc::new(FnModel::new("fake/m", asks_once));
    let agent = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
    let writer = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), writer.to_string())],
    ))]);
    gates.open("s");
    let io = Io(SimpleGraphIo::new(Arc::new(agent), personas));
    (io, model, gates)
}

async fn started(text: &str, io: &Io) -> GraphRun {
    let flow = Flow::parse("test/fan.toml", text).unwrap();
    GraphRun::start(flow, Map::new(), Limits::default(), io)
        .await
        .unwrap()
}

/// A saved run whose agent in the graph and agent in the subflow are both
/// between two model calls.
async fn mid_run(io: &Io) -> Checkpoint {
    let mut run = started(FAN, io).await;
    for _ in 0..2 {
        assert_eq!(run.step(io).await, GraphOutcome::Continue);
    }
    let cp = run.checkpoint();
    for path in [AGENT, CHILD_AGENT] {
        assert!(
            cp.state.pointer(path).unwrap()["spec"].is_object(),
            "{path}"
        );
    }
    assert!(GraphRun::from_checkpoint(&cp).is_ok());
    cp
}

const AGENT: &str = "/branches/0/at/run";
const CHILD_RUN: &str = "/branches/1/at/run";
const CHILD_AGENT: &str = "/branches/1/at/run/branches/0/at/run";

/// Edits no step of an agent run may meet, and what the refusal says.
fn edits() -> [(&'static str, Value, &'static str); 4] {
    let calls = json!({"state": "call_tools", "calls": []});
    let trace = json!({"categories": ["nope"], "content": false});
    let evals = json!([{"name": "judge", "args": []}]);
    [
        ("state", calls, "a tool step without a call"),
        ("handed", json!([5, 5]), "a hold handed twice"),
        ("trace", trace, "unknown trace category"),
        ("evals", evals, "judge needs"),
    ]
}

fn edit(target: &mut Value, field: &str, value: Value) {
    assert!(target.is_object(), "{field}");
    match field {
        "evals" => target["spec"][field] = value,
        _ => target[field] = value,
    }
}

/// Loads `cp`, which must be refused for `why` before the model is called.
async fn refused(cp: &Checkpoint, why: &str, io: &Io, model: &FnModel) {
    let calls = model.calls();
    match GraphRun::from_checkpoint(cp) {
        Err(GraphError::Checkpoint(m)) => assert!(m.contains(why), "{why}: {m}"),
        Err(e) => panic!("{why}: {e}"),
        Ok(mut run) => {
            let out = run.step(io).await;
            panic!(
                "{why}: loaded, {} more calls, {out:?}",
                model.calls() - calls
            );
        }
    }
    assert_eq!(model.calls(), calls);
}

#[tokio::test]
async fn an_agent_run_inside_a_subflow_is_checked_at_load() {
    let (io, model, _gates) = setup();
    let cp = mid_run(&io).await;
    for (field, value, why) in edits() {
        let mut bad = cp.clone();
        edit(bad.state.pointer_mut(CHILD_AGENT).unwrap(), field, value);
        refused(&bad, why, &io, &model).await;
    }
    let mut bad = cp.clone();
    let trace = json!({"categories": ["nope"], "content": false});
    edit(bad.state.pointer_mut(CHILD_RUN).unwrap(), "trace", trace);
    refused(&bad, "unknown trace category", &io, &model).await;
}

/// Runs `node` beside a waiting tool until its branch write is kept.
async fn crashed(node: &str, io: &Io, store: &Store) -> (GraphRun, BranchWrite) {
    let mut run = started(&KEPT.replace("AGENT", node), io).await;
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    let first = run.step_durable(io, store).await.unwrap();
    assert_eq!(first, GraphOutcome::Continue);
    store.save(run.checkpoint()).await.unwrap();
    let kept = async {
        while !store.has(id, 2, 0) {
            tokio::task::yield_now().await;
        }
    };
    let crash = async {
        tokio::select! {
            biased;
            out = run.step_durable(io, store) => panic!("finished while b waits: {out:?}"),
            () = kept => {}
        }
    };
    tokio::time::timeout(Duration::from_secs(10), crash)
        .await
        .unwrap();
    let write = store.branch_writes(id, 2).await.unwrap().remove(0);
    store.drop_branch_writes(id, 3).await.unwrap();
    (run, write)
}

/// The first object under `value` that is a saved run holding `key`.
pub(crate) fn find<'a>(value: &'a mut Value, key: &str) -> Option<&'a mut Value> {
    if value.get(key).is_some() && value.get("run_id").is_some() {
        return Some(value);
    }
    match value {
        Value::Object(map) => map.values_mut().find_map(|v| find(v, key)),
        Value::Array(list) => list.iter_mut().find_map(|v| find(v, key)),
        _ => None,
    }
}

/// Puts an edited `write` back and returns what the next step says, after
/// checking that it called no model and never ran the neighbour.
async fn resumed(
    node: &str,
    change: impl FnOnce(&mut Value),
    io: &Io,
    model: &FnModel,
    gates: &GatedTool,
) -> Result<GraphOutcome, GraphError> {
    let store = Store::default();
    let (run, write) = crashed(node, io, &store).await;
    let mut value = write.write().clone();
    change(&mut value);
    let kept = BranchWrite::new(0, "a", value);
    store.save_branch(run.run_id(), 2, kept).await.unwrap();
    let mut run = GraphRun::restore(&store, run.run_id()).await.unwrap();
    gates.open("b");
    let calls = model.calls();
    let neighbour = gates.calls("b").len();
    let out = run.step_durable(io, &store).await;
    assert_eq!(model.calls(), calls);
    assert_eq!(gates.calls("b").len(), neighbour);
    out
}

const KEPT_FLOW: &str = "kind = 'flow'\nflow = 'kid'\nreturns = 'out'";
const KEPT_AGENT: &str = "kind = 'agent'\npersona = 'writer'\nprompt = 'Write.'";

#[tokio::test]
async fn an_agent_run_inside_a_kept_child_result_is_checked_at_load() {
    for (field, value, why) in edits() {
        let (io, model, gates) = setup();
        let change = |write: &mut Value| edit(find(write, "spec").unwrap(), field, value);
        let out = resumed(KEPT_FLOW, change, &io, &model, &gates).await;
        assert!(
            matches!(&out, Err(GraphError::Checkpoint(m)) if m.contains(why)),
            "{why}: {out:?}"
        );
    }
}

/// Trace settings a restored run is refused for.
fn traced_to(file: &std::path::Path) -> Value {
    json!({"categories": ["agents"], "content": true, "file": file})
}

#[tokio::test]
async fn check_the_trace_settings_of_restored_agents() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("planted.jsonl");
    let (io, model, _gates) = setup();
    let cp = mid_run(&io).await;
    for path in [AGENT, CHILD_AGENT, CHILD_RUN] {
        let mut bad = cp.clone();
        let target = bad.state.pointer_mut(path).unwrap();
        edit(target, "trace", traced_to(&file));
        refused(&bad, "must be a relative path", &io, &model).await;
        assert!(!file.exists(), "{path}");
    }
}

#[tokio::test]
async fn check_the_trace_settings_of_restored_agents_in_kept_results() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("planted.jsonl");
    for node in [KEPT_AGENT, KEPT_FLOW] {
        let (io, model, gates) = setup();
        let trace = traced_to(&file);
        let change = |write: &mut Value| edit(find(write, "spec").unwrap(), "trace", trace);
        let out = resumed(node, change, &io, &model, &gates).await;
        assert!(
            matches!(&out, Err(GraphError::Checkpoint(m)) if m.contains("must be a relative path")),
            "{node}: {out:?}"
        );
        assert!(!file.exists(), "{node}");
    }
}

/// Saved entries owing each of `costs` micro-USD, without holds.
pub(crate) fn owed(costs: &[u64]) -> Value {
    let entry = |&cost: &u64| {
        let usage = Usage {
            cost_usd_micros: cost,
            ..Usage::default()
        };
        json!(["user:PLANTED", usage, null])
    };
    costs.iter().map(entry).collect()
}

/// What loading `cp` says when it is refused.
fn refusal(cp: &Checkpoint) -> String {
    match GraphRun::from_checkpoint(cp) {
        Err(GraphError::Checkpoint(m)) => m,
        other => panic!("not refused: {:?}", other.map(|run| run.run_id())),
    }
}

#[tokio::test]
async fn a_refused_graph_that_owes_names_the_whole_debt_once() {
    let (io, _model, _gates) = setup();
    let cp = mid_run(&io).await;
    let mut header = cp.clone();
    header.step += 1;
    let mut status = cp.clone();
    status.state["status"] = json!({"status": "running"});
    let mut agent = cp.clone();
    let calls = json!({"state": "call_tools", "calls": []});
    edit(
        agent.state.pointer_mut(AGENT).unwrap(),
        "state",
        calls.clone(),
    );
    let mut child = cp.clone();
    edit(
        child.state.pointer_mut(CHILD_AGENT).unwrap(),
        "state",
        calls,
    );
    let debts: [&[(&str, &str, &[u64])]; 3] = [
        &[(AGENT, "unrecorded", &[20])],
        &[("", "owed", &[20])],
        &[(CHILD_AGENT, "unrecorded", &[20])],
    ];
    let everywhere: &[(&str, &str, &[u64])] = &[
        (AGENT, "unrecorded", &[1]),
        ("", "owed", &[2]),
        (CHILD_RUN, "owed", &[4]),
        (CHILD_AGENT, "unrecorded", &[8]),
    ];
    for (refused, reason) in [
        (header, "checkpoint header does not match its state"),
        (status, "a checkpoint never holds a running step"),
        (agent, "a tool step without a call"),
        (child, "a tool step without a call"),
    ] {
        let clean = refusal(&refused);
        assert!(clean.ends_with(reason), "{clean}");
        for (debt, count, sum) in debts
            .iter()
            .map(|debt| (*debt, 1, 20))
            .chain([(everywhere, 4, 15)])
        {
            let mut bad = refused.clone();
            for (path, field, costs) in debt {
                bad.state.pointer_mut(path).unwrap()[*field] = owed(costs);
            }
            let why = refusal(&bad);
            assert!(why.contains(reason), "{why}");
            let named = listed(count, sum);
            assert!(why.ends_with(&named), "{why}");
            assert_eq!(why.matches("owed entries").count(), 1, "{why}");
            assert!(!why.contains("PLANTED"), "{why}");
        }
    }
}

#[tokio::test]
async fn a_refused_graph_quotes_no_saved_trace_setting() {
    let (io, _model, _gates) = setup();
    let cp = mid_run(&io).await;
    let path_text = "the trace file must be a relative path without `..`";
    for path in ["", AGENT, CHILD_RUN, CHILD_AGENT] {
        for (category, file, named) in [
            ("agents", "/PLANTED/x.jsonl", path_text),
            ("PLANTED\ncategory", "x.jsonl", "unknown trace category"),
        ] {
            let mut bad = cp.clone();
            let trace = json!({"categories": [category], "content": false, "file": file});
            bad.state.pointer_mut(path).unwrap()["trace"] = trace;
            let why = refusal(&bad);
            assert!(why.ends_with(named), "{path}: {why}");
            assert!(!why.contains("PLANTED"), "{path}: {why}");
        }
    }
}

#[tokio::test]
async fn a_refused_kept_result_that_owes_names_its_debt_once() {
    for node in [KEPT_AGENT, KEPT_FLOW] {
        let (io, model, gates) = setup();
        let change = |write: &mut Value| {
            let agent = find(write, "spec").unwrap();
            agent["state"] = json!({"state": "call_tools", "calls": []});
            agent["unrecorded"] = owed(&[20, 30]);
        };
        let out = resumed(node, change, &io, &model, &gates).await;
        let Err(GraphError::Checkpoint(why)) = out else {
            panic!("{node}: {out:?}");
        };
        let named = format!("a tool step without a call{}", listed(2, 50));
        assert!(why.ends_with(&named), "{node}: {why}");
        assert_eq!(why.matches("owed entries").count(), 1, "{why}");
        assert!(!why.contains("PLANTED"), "{why}");
    }
}

/// Puts `writes` in place of the kept writes of the step after `cp`, restores
/// and returns what the restore or the step is refused with.
async fn refused_step(cp: Checkpoint, writes: &[(u32, &str, Value)], io: &Io) -> String {
    let store = Store::default();
    let (id, step) = (cp.run_id, cp.step + 1);
    for step in 0..=cp.step {
        let at = Checkpoint { step, ..cp.clone() };
        store.save(at).await.unwrap();
    }
    for (branch, node, value) in writes {
        let write = BranchWrite::new(*branch, *node, value.clone());
        store.save_branch(id, step, write).await.unwrap();
    }
    let out = match GraphRun::restore(&store, id).await {
        Ok(mut run) => run.step_durable(io, &store).await,
        Err(e) => Err(e),
    };
    match out {
        Err(GraphError::Checkpoint(why)) => why,
        out => panic!("not refused: {out:?}"),
    }
}

fn listed(count: usize, sum: u64) -> String {
    format!(
        "; this checkpoint lists {count} owed entries of {sum} micro-USD, one for each \
         call and ledger key"
    )
}

pub(crate) fn kept_tool(costs: &[u64]) -> Value {
    json!({"kind": "tool", "output": null, "usage": Usage::default(), "owed": owed(costs)})
}

#[tokio::test]
async fn a_refused_kept_write_names_the_debt_of_the_whole_step_once() {
    let (io, _model, gates) = setup();
    let store = Store::default();
    let (run, write) = crashed(KEPT_AGENT, &io, &store).await;
    let mut cp = store.latest(run.run_id()).await.unwrap().unwrap();
    cp.state["owed"] = owed(&[1]);
    let mut bad = write.write().clone();
    let agent = find(&mut bad, "spec").unwrap();
    agent["state"] = json!({"state": "call_tools", "calls": []});
    agent["unrecorded"] = owed(&[2]);
    let mut other = write.write().clone();
    find(&mut other, "spec").unwrap()["spec"]["system"] = json!("another");
    find(&mut other, "spec").unwrap()["unrecorded"] = owed(&[2]);
    for (kept, why) in [
        (bad, "a tool step without a call"),
        (other, "it is not this branch's agent run"),
    ] {
        let writes = [(0, "a", kept), (1, "b", kept_tool(&[4]))];
        let out = refused_step(cp.clone(), &writes, &io).await;
        assert!(out.contains(why), "{out}");
        assert!(out.ends_with(&listed(3, 7)), "{out}");
        assert_eq!(out.matches("owed entries").count(), 1, "{out}");
    }
    let unread = [(0, "a", json!({"kind": "nope"}))];
    let out = refused_step(cp, &unread, &io).await;
    assert!(out.ends_with(&listed(1, 1)), "{out}");
    drop(gates);
}

#[tokio::test]
async fn a_refused_kept_write_names_the_debt_of_a_live_neighbour() {
    let (io, _model, _gates) = setup();
    let mut cp = mid_run(&io).await;
    cp.state["owed"] = owed(&[2]);
    cp.state.pointer_mut(AGENT).unwrap()["unrecorded"] = owed(&[1]);
    cp.state.pointer_mut(CHILD_AGENT).unwrap()["unrecorded"] = owed(&[8]);
    let writes = [(0, "a", kept_tool(&[4]))];
    let out = refused_step(cp, &writes, &io).await;
    assert!(out.contains("its kind does not fit"), "{out}");
    assert!(out.ends_with(&listed(4, 15)), "{out}");
    assert_eq!(out.matches("owed entries").count(), 1, "{out}");
}
