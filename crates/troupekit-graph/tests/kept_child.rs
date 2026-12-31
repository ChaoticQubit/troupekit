use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use troupekit_agent::{
    AgentError, AgentIo, Limits, MemorySource, Persona, PersonaLoader, SimpleIo,
};
use troupekit_core::error::{CoreError, ProviderError};
use troupekit_core::ids::RunId;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore};
use troupekit_graph::testing::{FnModel, GatedTool, text_reply};
use troupekit_graph::{
    Conditions, Flow, GraphError, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo,
};
use troupekit_providers::{CompletionRequest, CompletionResponse, Price, StopReason};
use troupekit_store_sqlite::SqliteStore;
use troupekit_tools::{ToolOutput, ToolRegistry};

use crate::pending::Store;
use crate::restored::{find, kept_tool, owed};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

pub(crate) fn tool(id: &str) -> String {
    format!("[[nodes]]\nid = '{id}'\nkind = 'tool'\ntool = 's'\n")
}

/// The neighbour: a tool whose write is never kept.
pub(crate) fn neighbour() -> String {
    "[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n".to_string()
}

pub(crate) fn agent(id: &str, writes: &str) -> String {
    format!(
        "[[nodes]]\nid = '{id}'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = '{writes}'\n"
    )
}

pub(crate) fn subflow(name: &str) -> String {
    format!(
        "[[nodes]]\nid = 'a'\nkind = 'flow'\nflow = '{name}'\nreturns = 'out'\nwrites = 'out'\n"
    )
}

/// A flow of `nodes` and `edges`, plus an end node `e`.
pub(crate) fn flow(
    name: &str,
    head: &str,
    start: &str,
    nodes: &[String],
    edges: &[(&str, &str)],
) -> String {
    let edges: String = edges
        .iter()
        .map(|(from, to)| format!("[[edges]]\nfrom = '{from}'\nto = '{to}'\n"))
        .collect();
    format!(
        "name = '{name}'\nstart = '{start}'\n{head}[state]\nout = 'string?'\ny = 'string?'\n{}[[nodes]]\nid = 'e'\nkind = 'end'\n{edges}",
        nodes.concat()
    )
}

fn router(id: &str) -> String {
    format!("[[nodes]]\nid = '{id}'\nkind = 'router'\ncondition = 'pick()'\n")
}

pub(crate) fn join() -> String {
    "[[nodes]]\nid = 'j'\nkind = 'join'\n".to_string()
}

/// A subflow beside a tool whose write is never kept, `depth` subflows deep.
/// With `lead`, a tool step runs before the agent in the innermost flow and
/// before the neighbour, so every child run is in the checkpoint of the step
/// that is cut. Output: each flow's name and text, the parent first.
pub(crate) fn flows(depth: usize, lead: bool) -> Vec<(String, String)> {
    let mut nodes = vec![tool("s"), subflow("f1"), neighbour(), join()];
    let mut edges = vec![("s", "a"), ("a", "j"), ("b", "j"), ("j", "e")];
    if lead {
        nodes.push(tool("p"));
        edges.extend([("s", "p"), ("p", "b")]);
    } else {
        edges.push(("s", "b"));
    }
    let parent = flow("parent", "untracked = ['y']\n", "s", &nodes, &edges);
    let mut out = vec![("parent".to_string(), parent)];
    for level in 1..depth {
        let (name, next) = (format!("f{level}"), format!("f{}", level + 1));
        let text = flow(&name, "", "a", &[subflow(&next)], &[("a", "e")]);
        out.push((name, text));
    }
    let name = format!("f{depth}");
    let leaf = match lead {
        true => flow(
            &name,
            "",
            "l",
            &[tool("l"), agent("k", "out")],
            &[("l", "k"), ("k", "e")],
        ),
        false => flow(&name, "", "k", &[agent("k", "out")], &[("k", "e")]),
    };
    out.push((name, leaf));
    out
}

/// A child that holds a subflow and, beside it, an agent of its own.
fn beside() -> Vec<(String, String)> {
    let mut out = flows(2, true);
    let nodes = [tool("p"), subflow("f2"), agent("m", "y"), join()];
    let edges = [("p", "a"), ("p", "m"), ("a", "j"), ("m", "j"), ("j", "e")];
    out[1].1 = flow("f1", "", "p", &nodes, &edges);
    out[2].1 = flows(1, false)[1].1.replace("name = 'f1'", "name = 'f2'");
    out
}

/// A parent that starts at its subflow, so the first step makes the child.
fn made() -> Vec<(String, String)> {
    let mut out = flows(1, false);
    out[0].1 = flow("parent", "", "a", &[subflow("f1")], &[("a", "e")]);
    out
}

/// A router before the subflow in the child and before the agent below it.
fn routed() -> Vec<(String, String)> {
    let mut out = flows(2, false);
    let child = [router("r"), subflow("f2")];
    out[1].1 = flow("f1", "", "r", &child, &[("r", "a"), ("a", "e")])
        .replace("to = 'a'\n", "to = 'a'\nwhen = 'go'\n");
    let leaf = [router("r"), agent("k", "out")];
    out[2].1 = flow("f2", "", "r", &leaf, &[("r", "k"), ("k", "e")])
        .replace("to = 'k'\n", "to = 'k'\nwhen = 'go'\n");
    out
}

/// What the graph io was asked for.
#[derive(Default)]
struct Asked {
    personas: AtomicUsize,
    flows: AtomicUsize,
    conditions: Arc<AtomicUsize>,
}

pub(crate) struct Io(SimpleGraphIo, pub(crate) Vec<(String, String)>, Asked);

#[async_trait]
impl GraphIo for Io {
    fn agent(&self) -> &dyn AgentIo {
        self.0.agent()
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.2.personas.fetch_add(1, Ordering::SeqCst);
        self.0.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.0.conditions()
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        self.2.flows.fetch_add(1, Ordering::SeqCst);
        let text = &self.1.iter().find(|(n, _)| n == name).unwrap().1;
        Flow::parse("test/child.toml", text).map_err(|e| GraphError::Setup(e.to_string()))
    }
}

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

pub(crate) fn setup(flows: Vec<(String, String)>) -> (Io, Arc<FnModel>, GatedTool) {
    let gates = GatedTool::new();
    let mut tools = ToolRegistry::new();
    for name in ["s", "b"] {
        tools
            .register(gates.tool(name, |_| ToolOutput::text("ok")))
            .unwrap();
        gates.open(name);
    }
    let model = Arc::new(FnModel::new("fake/m", asks_once));
    let simple = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
    let writer = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), writer.to_string())],
    ))]);
    let mut graph = SimpleGraphIo::new(Arc::new(simple), personas);
    let asked = Asked::default();
    let count = asked.conditions.clone();
    graph
        .conditions
        .register(
            "pick",
            Arc::new(move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok("go".to_string())
            }),
        )
        .unwrap();
    (Io(graph, flows, asked), model, gates)
}

pub(crate) async fn spent(io: &Io) -> u64 {
    io.agent().ledger().period_total("user:u").await.unwrap()
}

/// Where a kept write is.
type At = (RunId, u64, u32);

/// How a run is cut: `steps` whole steps, then one whose save is lost, with
/// its writes of the nodes in `lost`; the run's own writes go too unless
/// `parent` keeps them.
struct Cut<'a> {
    steps: u64,
    lost: &'a [&'a str],
    parent: bool,
    plant: &'a dyn Fn(&mut Value),
}

fn plain(lead: bool) -> Cut<'static> {
    Cut {
        steps: if lead { 2 } else { 1 },
        lost: &["a"],
        parent: false,
        plant: &|_| {},
    }
}

/// The state of the child run at subflow node `node` of the run state `run`.
fn child<'a>(run: &'a mut Value, node: &str) -> &'a mut Value {
    let branches = run["branches"].as_array_mut().unwrap();
    let branch = branches.iter_mut().find(|b| b["node"] == node).unwrap();
    &mut branch["at"]["run"]
}

/// Keeps the writes of `run` at `step` that `change` does not remove.
pub(crate) async fn rewrite(
    store: &dyn CheckpointStore,
    (run, step): (RunId, u64),
    change: impl Fn(u32, &str, &mut Value) -> Option<String>,
) {
    let rows = store.branch_writes(run, step).await.unwrap();
    store.drop_branch_writes(run, step + 1).await.unwrap();
    for row in rows {
        let mut value = row.write().clone();
        if let Some(node) = change(row.branch(), row.node(), &mut value) {
            let write = BranchWrite::new(row.branch(), node, value);
            store.save_branch(run, step, write).await.unwrap();
        }
    }
}

/// Runs `io` as `how` says, so the saved run owes `owes` and a crash lost the
/// last step. Returns the run id and each child run made.
async fn cut(
    io: &Io,
    store: &dyn CheckpointStore,
    owes: &[u64],
    how: Cut<'_>,
) -> (RunId, Vec<RunId>) {
    let parent = Flow::parse("test/parent.toml", &io.1[0].1).unwrap();
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user:u".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let mut run = GraphRun::start(parent, Map::new(), limits, io)
        .await
        .unwrap();
    let id = run.run_id();
    let planted = |mut cp: Checkpoint| {
        if !owes.is_empty() {
            cp.state["owed"] = owed(owes);
        }
        (how.plant)(&mut cp.state);
        cp
    };
    let first = run.checkpoint();
    let made = how.steps == 0;
    store
        .save(if made { planted(first) } else { first })
        .await
        .unwrap();
    for _ in 0..how.steps {
        let out = run.step_durable(io, store).await.unwrap();
        assert_eq!(out, GraphOutcome::Continue);
        store.save(planted(run.checkpoint())).await.unwrap();
    }
    run.step_durable(io, store).await.unwrap();
    let children: Vec<RunId> = run.child_writes().into_iter().map(|w| w.0).collect();
    let lost =
        |_: u32, node: &str, _: &mut Value| (!how.lost.contains(&node)).then(|| node.to_string());
    for step in 1..=how.steps + 1 {
        if step == how.steps + 1 {
            if !how.parent {
                store.drop_branch_writes(id, step + 1).await.unwrap();
            } else {
                rewrite(store, (id, step), lost).await;
            }
        }
        for &c in &children {
            let rows = store.branch_writes(c, step).await.unwrap();
            if rows.iter().any(|w| how.lost.contains(&w.node())) {
                rewrite(store, (c, step), lost).await;
            }
        }
    }
    (id, children)
}

/// The first kept write of `node` among the child runs.
async fn find_write(store: &dyn CheckpointStore, children: &[RunId], node: &str) -> At {
    for &run in children {
        for step in (1..=5).rev() {
            let rows = store.branch_writes(run, step).await.unwrap();
            if let Some(row) = rows.iter().find(|w| w.node() == node) {
                return (run, step, row.branch());
            }
        }
    }
    panic!("no kept write of `{node}`");
}

/// Changes the node and value of the kept write at `at`.
async fn edit(store: &dyn CheckpointStore, at: At, change: impl Fn(&mut String, &mut Value)) {
    rewrite(store, (at.0, at.1), |branch, node, value| {
        let mut node = node.to_string();
        if branch == at.2 {
            change(&mut node, value);
        }
        Some(node)
    })
    .await;
}

fn spoil(_: &mut String, write: &mut Value) {
    let agent = find(write, "spec").unwrap();
    agent["state"] = json!({"state": "call_tools", "calls": []});
    agent["unrecorded"] = owed(&[20, 30]);
}

async fn drive(run: &mut GraphRun, io: &Io, store: &Store) -> GraphOutcome {
    for _ in 0..20 {
        match run.step_durable(io, store).await.unwrap() {
            GraphOutcome::Continue => store.save(run.checkpoint()).await.unwrap(),
            out => return out,
        }
    }
    panic!("the run never ended");
}

/// Restores run `id` three times: each must be refused for `why`, naming
/// `entries` entries of `sum`, before the neighbour or a model is called.
async fn refused(
    io: &Io,
    store: &dyn CheckpointStore,
    id: RunId,
    (model, gates): (&FnModel, &GatedTool),
    (why, entries, sum): (&str, usize, u64),
    case: &str,
) {
    let (calls, paid) = (model.calls(), spent(io).await);
    let neighbour = gates.calls("b").len();
    for _ in 0..3 {
        let out = match GraphRun::restore(store, id).await {
            Ok(mut run) => run.step_durable(io, store).await,
            Err(e) => Err(e),
        };
        let Err(GraphError::Checkpoint(said)) = out else {
            panic!("{case}: {out:?}");
        };
        assert_eq!(gates.calls("b").len(), neighbour, "{case}: {said}");
        assert_eq!(model.calls(), calls, "{case}");
        assert_eq!(spent(io).await, paid, "{case}");
        assert!(said.contains(why), "{case}: {said}");
        let named = format!(
            "; this checkpoint lists {entries} owed entries of {sum} micro-USD, one for \
             each call and ledger key"
        );
        assert!(said.ends_with(&named), "{case}: {said}");
        assert_eq!(said.matches("owed entries").count(), 1, "{case}: {said}");
    }
}

const SHAPES: [(usize, bool); 6] = [
    (1, false),
    (1, true),
    (2, false),
    (2, true),
    (3, false),
    (3, true),
];

type Edit = fn(&mut String, &mut Value);

/// Each bad kept result of the innermost agent: the edit, the reason the
/// refusal gives and the debt it names beside the run's own 1.
fn kinds() -> [(&'static str, Edit, &'static str, usize, u64); 5] {
    [
        ("state", spoil, "a tool step without a call", 3, 51),
        (
            "unread",
            |_, w| *w = json!({"kind": "nope"}),
            "branch write 0 of",
            1,
            1,
        ),
        (
            "no node",
            |node, w| {
                spoil(node, w);
                *node = "zz".into();
            },
            "is not in the workflow",
            3,
            51,
        ),
        (
            "wrong kind",
            |_, w| *w = kept_tool(&[4]),
            "its kind does not fit",
            2,
            5,
        ),
        (
            "other agent",
            |_, w| {
                let agent = find(w, "spec").unwrap();
                agent["spec"]["system"] = json!("Other.");
                agent["unrecorded"] = owed(&[20, 30]);
            },
            "it is not this branch's agent run",
            3,
            51,
        ),
    ]
}

async fn every_bad_kind_is_refused(open: impl AsyncFn() -> Box<dyn CheckpointStore>) {
    for (depth, lead) in SHAPES {
        for (kind, change, why, entries, sum) in kinds() {
            let case = format!("{kind} at depth {depth}, lead {lead}");
            let (io, model, gates) = setup(flows(depth, lead));
            let store = open().await;
            let (id, children) = cut(&io, &*store, &[1], plain(lead)).await;
            let at = find_write(&*store, &children, "k").await;
            edit(&*store, at, change).await;
            assert!(spent(&io).await > 0, "the ledger counts the agent");
            let asked = (&*model, &gates);
            refused(&io, &*store, id, asked, (why, entries, sum), &case).await;
        }
    }
}

#[tokio::test]
async fn a_bad_kept_child_result_is_refused_before_a_neighbour_pays() {
    every_bad_kind_is_refused(async || Box::new(Store::default()) as _).await;
}

#[tokio::test]
async fn sqlite_refuses_a_bad_kept_child_result_before_a_neighbour_pays() {
    let dir = tempfile::tempdir().unwrap();
    let made = AtomicUsize::new(0);
    every_bad_kind_is_refused(async || {
        let file = format!("{}.db", made.fetch_add(1, Ordering::SeqCst));
        Box::new(SqliteStore::open(dir.path().join(file)).await.unwrap()) as _
    })
    .await;
}

/// Each refusal of a child the step itself makes again: the writes lost,
/// the node whose write is edited, the edit and the reason.
fn made_again() -> [(&'static [&'static str], &'static str, Edit, &'static str); 3] {
    [
        (
            &["a"],
            "k",
            |_, w| *w = json!({"kind": "nope"}),
            "branch write 0 of",
        ),
        (
            &["a"],
            "k",
            |_, w| w["flow"] = json!("other"),
            "its flow changed since its kept write",
        ),
        (
            &[],
            "#child",
            |_, w| w["nth"] = json!(7),
            "made a different child here",
        ),
    ]
}

#[tokio::test]
async fn a_refused_child_of_this_step_names_the_debt() {
    for (lost, node, change, why) in made_again() {
        let (io, model, gates) = setup(made());
        let store = Store::default();
        let how = Cut {
            steps: 0,
            lost,
            parent: lost.is_empty(),
            plant: &|_| {},
        };
        let (id, mut runs) = cut(&io, &store, &[1], how).await;
        if node == "#child" {
            runs = vec![id];
        }
        let at = find_write(&store, &runs, node).await;
        edit(&store, at, change).await;
        refused(&io, &store, id, (&model, &gates), (why, 1, 1), why).await;
    }
}

#[tokio::test]
async fn a_live_neighbour_that_owes_inside_a_child_is_named_once() {
    let (io, model, gates) = setup(beside());
    let store = Store::default();
    let how = Cut {
        steps: 3,
        lost: &["a", "m"],
        parent: false,
        plant: &|state| {
            let kid = child(state, "a");
            let branches = kid["branches"].as_array_mut().unwrap();
            if let Some(m) = branches.iter_mut().find(|b| b["node"] == "m") {
                m["at"]["run"]["unrecorded"] = owed(&[8]);
            }
        },
    };
    let (id, children) = cut(&io, &store, &[1], how).await;
    let at = find_write(&store, &children, "k").await;
    edit(&store, at, spoil).await;
    let why = ("a tool step without a call", 4, 59);
    refused(&io, &store, id, (&model, &gates), why, "beside").await;
}

#[tokio::test]
async fn a_kept_child_run_inside_a_child_replaces_the_live_one_in_the_debt() {
    let (io, model, gates) = setup(flows(2, true));
    let store = Store::default();
    let how = Cut {
        lost: &[],
        plant: &|state| {
            let kid = child(state, "a");
            if kid["branches"][0]["node"] == "a" {
                child(kid, "a")["owed"] = owed(&[5]);
            }
        },
        ..plain(true)
    };
    let (id, children) = cut(&io, &store, &[1], how).await;
    let at = find_write(&store, &children[..1], "a").await;
    edit(&store, at, |_, w| {
        let kept = find(w, "branches").unwrap();
        kept["owed"] = owed(&[5]);
        kept["status"] = json!({"status": "running"});
    })
    .await;
    let why = ("it is not this branch's child run", 2, 6);
    refused(&io, &store, id, (&model, &gates), why, "kept flow").await;
}

#[tokio::test]
async fn an_owed_slot_with_a_kept_child_run_is_refused_at_any_depth() {
    let taken = json!([{"node": "a", "item": null, "nth": 0}]);
    for inner in [false, true] {
        let (io, model, gates) = setup(flows(2, true));
        let store = Store::default();
        let slot = taken.clone();
        let plant = move |state: &mut Value| {
            let run = if inner { child(state, "a") } else { state };
            if run["branches"][0]["node"] == "a" {
                run["owed_taken"] = slot.clone();
            }
        };
        let how = Cut {
            lost: &[],
            parent: !inner,
            plant: &plant,
            ..plain(true)
        };
        let (id, _) = cut(&io, &store, &[1], how).await;
        let why = ("holds a kept flow result", 1, 1);
        let case = format!("inside a child: {inner}");
        refused(&io, &store, id, (&model, &gates), why, &case).await;
    }
}

#[tokio::test]
async fn a_child_that_would_make_another_grandchild_is_refused_before_a_neighbour_pays() {
    let (io, model, gates) = setup(flows(2, false));
    let store = Store::default();
    let (id, children) = cut(&io, &store, &[1], plain(false)).await;
    let at = find_write(&store, &children, "#child").await;
    edit(&store, at, |_, w| w["nth"] = json!(7)).await;
    let why = ("made a different child here", 1, 1);
    refused(&io, &store, id, (&model, &gates), why, "other child").await;
}

#[tokio::test]
async fn a_bad_kept_child_result_can_still_be_dropped() {
    for (depth, lead) in SHAPES {
        let (io, _model, _gates) = setup(flows(depth, lead));
        let store = Store::default();
        let (id, children) = cut(&io, &store, &[], plain(lead)).await;
        let at = find_write(&store, &children, "k").await;
        edit(&store, at, spoil).await;
        let (mut run, _) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        store
            .drop_branch_writes(id, run.kept_writes_from())
            .await
            .unwrap();
        let out = drive(&mut run, &io, &store).await;
        assert!(
            matches!(out, GraphOutcome::Done(_)),
            "{depth} {lead}: {out:?}"
        );
    }
}

#[tokio::test]
async fn a_good_kept_child_result_is_used_as_before() {
    for (depth, lead) in SHAPES {
        let (io, model, gates) = setup(flows(depth, lead));
        let store = Store::default();
        let (id, _) = cut(&io, &store, &[], plain(lead)).await;
        let (calls, neighbour) = (model.calls(), gates.calls("b").len());
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        let out = run.step_durable(&io, &store).await.unwrap();
        assert_eq!(out, GraphOutcome::Continue, "{depth} {lead}");
        assert_eq!(
            model.calls(),
            calls,
            "the kept agent is not called: {depth} {lead}"
        );
        assert_eq!(gates.calls("b").len(), neighbour + 1, "{depth} {lead}");
    }
}

/// A store that counts the reads of branch writes and the owner bindings.
#[derive(Default)]
struct Counted {
    store: Store,
    reads: AtomicUsize,
    adopted: AtomicUsize,
    down: AtomicBool,
    child_saves: AtomicUsize,
}

#[async_trait]
impl CheckpointStore for Counted {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.store.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.store.latest(run_id).await
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        if write.node() == "#child" {
            self.child_saves.fetch_add(1, Ordering::SeqCst);
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(CoreError::Store("down".into()));
        }
        self.store.save_branch(run_id, step, write).await
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.store.branch_writes(run_id, step).await
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.store.drop_branch_writes(run_id, below).await
    }

    async fn adopt_child(
        &self,
        parent: RunId,
        key: Option<&str>,
        child: RunId,
    ) -> Result<(), CoreError> {
        self.adopted.fetch_add(1, Ordering::SeqCst);
        self.store.adopt_child(parent, key, child).await
    }
}

/// What the io and the store were asked for, and the graph edges traced.
async fn counted(io: &Io, store: &Counted, run: impl Future<Output = ()>) -> [usize; 6] {
    let asked = &io.2;
    let read = || {
        [
            &*asked.conditions,
            &asked.personas,
            &asked.flows,
            &store.reads,
            &store.adopted,
        ]
        .map(|n| n.load(Ordering::SeqCst))
    };
    let before = read();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .sink(sink.clone())
        .build()
        .unwrap();
    tracer.in_scope(run).await;
    drop(tracer);
    let edges = sink
        .lines()
        .iter()
        .filter(|l| l.contains("\"graph.edge\""))
        .count();
    let [conditions, personas, flows, reads, adopted] =
        std::array::from_fn(|i| read()[i] - before[i]);
    [conditions, edges, personas, flows, reads, adopted]
}

/// Conditions, edges, personas, flows, branch write reads and owner bindings
/// of a whole run restored before every step, as at 348da5e8.
const HEALTHY: [usize; 6] = [2, 9, 8, 3, 13, 47];

#[tokio::test]
async fn a_restored_run_with_nothing_kept_asks_no_more_than_before() {
    let (io, _model, _gates) = setup(routed());
    let store = Counted::default();
    let parent = Flow::parse("test/parent.toml", &io.1[0].1).unwrap();
    let run = GraphRun::start(parent, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    let id = run.run_id();
    store.save(run.checkpoint()).await.unwrap();
    let got = counted(&io, &store, async {
        for _ in 0..20 {
            let mut run = GraphRun::restore(&store, id).await.unwrap();
            match run.step_durable(&io, &store).await.unwrap() {
                GraphOutcome::Continue => store.save(run.checkpoint()).await.unwrap(),
                GraphOutcome::Done(_) => return,
                out => panic!("{out:?}"),
            }
        }
        panic!("the run never ended");
    })
    .await;
    assert_eq!(got, HEALTHY);
}

/// The graph edges of one restored step that applies a good kept result of a
/// grandchild, as at 348da5e8.
const KEPT_EDGES: usize = 3;

#[tokio::test]
async fn the_look_ahead_of_a_kept_result_traces_no_edge() {
    let (io, _model, _gates) = setup(routed());
    let store = Counted::default();
    let how = Cut {
        steps: 1,
        ..plain(false)
    };
    let (id, _) = cut(&io, &store, &[], how).await;
    let got = counted(&io, &store, async {
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        let out = run.step_durable(&io, &store).await.unwrap();
        assert_eq!(out, GraphOutcome::Continue);
    })
    .await;
    assert_eq!(got[1], KEPT_EDGES, "{got:?}");
}

/// A first step that maps two items onto a subflow, so it makes two children.
fn mapped() -> Vec<(String, String)> {
    let parent = "name = 'parent'\nstart = 'm'\n[state]\nxs = 'list'\nx = 'string?'\ny = 'string?'\nout = 'list?'\n[[nodes]]\nid = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'x'\nbody = 'w'\nwrites = 'out'\n[[nodes]]\nid = 'w'\nkind = 'flow'\nflow = 'f1'\nreads = ['x']\nreturns = 'out'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'm'\nto = 'e'\n";
    let leaf = flows(1, false)[1]
        .1
        .replace("[state]\n", "[state]\nx = 'string?'\n");
    vec![("parent".into(), parent.into()), ("f1".into(), leaf)]
}

/// Starts `mapped` and saves it before its first step.
async fn start_mapped(io: &Io, store: &dyn CheckpointStore) -> GraphRun {
    let parent = Flow::parse("test/parent.toml", &io.1[0].1).unwrap();
    let mut input = Map::new();
    input.insert("xs".into(), json!(["1", "2"]));
    let run = GraphRun::start(parent, input, Limits::default(), io)
        .await
        .unwrap();
    store.save(run.checkpoint()).await.unwrap();
    run
}

#[tokio::test]
async fn an_unreadable_made_child_still_names_the_debt_of_the_next() {
    let (io, model, gates) = setup(mapped());
    let store = Store::default();
    let mut run = start_mapped(&io, &store).await;
    let id = run.run_id();
    run.step_durable(&io, &store).await.unwrap();
    store.drop_branch_writes(id, 2).await.unwrap();
    let kids = [0, 1].map(|n| RunId::derived(id, &format!("w:child:{n}")));
    let first = find_write(&store, &kids[..1], "k").await;
    edit(&store, first, |_, w| *w = json!({"kind": "nope"})).await;
    let second = find_write(&store, &kids[1..], "k").await;
    edit(&store, second, |_, w| {
        find(w, "spec").unwrap()["unrecorded"] = owed(&[20, 30]);
    })
    .await;
    let why = ("branch write 0 of", 2, 50);
    refused(&io, &store, id, (&model, &gates), why, "two made").await;
}

#[tokio::test]
async fn a_store_that_is_down_is_asked_once() {
    let (io, _model, _gates) = setup(mapped());
    let store = Counted::default();
    let mut run = start_mapped(&io, &store).await;
    store.down.store(true, Ordering::SeqCst);
    let out = run.step_durable(&io, &store).await;
    assert!(matches!(out, Err(GraphError::Store(_))), "{out:?}");
    assert_eq!(store.child_saves.load(Ordering::SeqCst), 1);
}

/// A subflow beside an agent, so the parent can keep two results of a step.
fn paired() -> Vec<(String, String)> {
    let mut out = flows(1, false);
    let nodes = [tool("s"), subflow("f1"), agent("b", "y"), join()];
    let edges = [("s", "a"), ("s", "b"), ("a", "j"), ("b", "j"), ("j", "e")];
    out[0].1 = flow("parent", "", "s", &nodes, &edges);
    out
}

/// The live branch of `run` at node `node`.
fn branch<'a>(run: &'a mut Value, node: &str) -> &'a mut Value {
    let branches = run["branches"].as_array_mut().unwrap();
    branches.iter_mut().find(|b| b["node"] == node).unwrap()
}

/// Which kept write of a `paired` cut a case changes, and how.
type Change = (bool, &'static str, Edit);

fn unread(_: &mut String, write: &mut Value) {
    *write = json!({"kind": "nope"});
}

fn owes(_: &mut String, write: &mut Value) {
    find(write, "spec").unwrap()["unrecorded"] = owed(&[20, 30]);
}

#[tokio::test]
async fn an_unreadable_kept_write_names_the_debt_of_the_whole_step() {
    let cases: [(&str, &[&str], [Change; 2]); 3] = [
        ("own write", &[], [(true, "a", unread), (true, "b", owes)]),
        (
            "held child write",
            &["a"],
            [(false, "k", unread), (true, "b", owes)],
        ),
        (
            "child's kept debt",
            &["a"],
            [(true, "b", unread), (false, "k", owes)],
        ),
    ];
    for (case, lost, changes) in cases {
        let (io, model, gates) = setup(paired());
        let store = Store::default();
        let how = Cut {
            lost,
            parent: true,
            ..plain(false)
        };
        let (id, children) = cut(&io, &store, &[], how).await;
        for (own, node, change) in changes {
            let runs = if own { vec![id] } else { children.clone() };
            let at = find_write(&store, &runs, node).await;
            edit(&store, at, change).await;
        }
        let why = ("branch write ", 2, 50);
        refused(&io, &store, id, (&model, &gates), why, case).await;
    }
}

#[tokio::test]
async fn a_debt_the_run_already_lists_is_not_named_again_from_a_kept_result() {
    let (io, model, gates) = setup(paired());
    let store = Store::default();
    let how = Cut {
        lost: &["a"],
        parent: true,
        plant: &|state| {
            let kid = child(state, "a");
            kid["owed"] = owed(&[20, 30]);
            kid["owed_taken"] = json!([{"node": "k", "item": null, "nth": 0}]);
        },
        ..plain(false)
    };
    let (id, children) = cut(&io, &store, &[], how).await;
    let at = find_write(&store, &children, "k").await;
    edit(&store, at, |_, w| *w = kept_tool(&[20, 30])).await;
    let at = find_write(&store, &[id], "b").await;
    edit(&store, at, unread).await;
    let why = ("branch write ", 2, 50);
    refused(&io, &store, id, (&model, &gates), why, "owed taken").await;
}

#[tokio::test]
async fn a_kept_result_of_another_run_leaves_the_live_debt_named() {
    for (node, why) in [
        ("b", "it is not this branch's agent run"),
        ("a", "does not derive agent run"),
    ] {
        let (io, model, gates) = setup(paired());
        let store = Store::default();
        let how = Cut {
            lost: &[],
            parent: true,
            plant: &|state| {
                branch(state, "b")["at"]["run"]["unrecorded"] = owed(&[8]);
                child(state, "a")["owed"] = owed(&[5]);
            },
            ..plain(false)
        };
        let (id, _) = cut(&io, &store, &[], how).await;
        let calls = model.calls();
        let at = find_write(&store, &[id], node).await;
        edit(&store, at, |node, w| {
            let key = if node == "b" { "spec" } else { "branches" };
            find(w, key).unwrap()["run_id"] = json!(RunId::new());
        })
        .await;
        let said = match GraphRun::restore(&store, id).await {
            Ok(mut run) => run.step_durable(&io, &store).await.unwrap_err().to_string(),
            Err(e) => e.to_string(),
        };
        assert!(said.contains(why), "{said}");
        let live = if node == "b" { 8 } else { 5 };
        let named = format!("lists 1 owed entries of {live} micro-USD");
        assert!(said.contains(&named), "{said}");
        assert_eq!(model.calls(), calls, "{said}");
        assert_eq!(gates.calls("b").len(), 0, "{said}");
    }
}

#[tokio::test]
async fn a_child_the_parents_kept_result_replaces_is_not_looked_at() {
    let (io, model, _gates) = setup(flows(1, false));
    let store = Store::default();
    let how = Cut {
        lost: &[],
        parent: true,
        ..plain(false)
    };
    let (id, children) = cut(&io, &store, &[], how).await;
    let at = find_write(&store, &children, "k").await;
    edit(&store, at, spoil).await;
    let calls = model.calls();
    let mut run = GraphRun::restore(&store, id).await.unwrap();
    let out = run.step_durable(&io, &store).await.unwrap();
    assert_eq!(out, GraphOutcome::Continue);
    assert_eq!(model.calls(), calls);
}

#[tokio::test]
async fn a_held_childs_kept_child_run_is_counted_in_a_refusal_at_restore() {
    let mut deep = flows(2, false);
    deep[0].1.clone_from(&paired()[0].1);
    let (io, model, gates) = setup(deep);
    let store = Store::default();
    let how = Cut {
        lost: &[],
        parent: true,
        ..plain(false)
    };
    let (id, children) = cut(&io, &store, &[], how).await;
    let own = find_write(&store, &[id], "a").await;
    rewrite(&store, (id, own.1), |_, node, _| {
        (node != "a").then(|| node.to_string())
    })
    .await;
    let at = find_write(&store, &[id], "b").await;
    edit(&store, at, unread).await;
    let at = find_write(&store, &children[..1], "a").await;
    edit(&store, at, |_, w| {
        find(w, "branches").unwrap()["owed"] = owed(&[20, 30]);
    })
    .await;
    let why = ("branch write ", 2, 50);
    refused(&io, &store, id, (&model, &gates), why, "held kept flow").await;
}

#[tokio::test]
async fn an_unreadable_kept_write_of_a_held_child_names_the_debt_beside_it() {
    let mut split = flows(1, true);
    let nodes = [tool("l"), agent("k", "out"), agent("m", "y"), join()];
    let edges = [("l", "k"), ("l", "m"), ("k", "j"), ("m", "j"), ("j", "e")];
    split[1].1 = flow("f1", "", "l", &nodes, &edges);
    let (io, model, gates) = setup(split);
    let store = Store::default();
    let how = Cut {
        parent: true,
        ..plain(true)
    };
    let (id, children) = cut(&io, &store, &[], how).await;
    for (node, change) in [("k", unread as Edit), ("m", owes)] {
        let at = find_write(&store, &children, node).await;
        edit(&store, at, change).await;
    }
    let why = ("of child step ", 2, 50);
    refused(&io, &store, id, (&model, &gates), why, "held child sibling").await;
}

#[tokio::test]
async fn an_unreadable_write_of_a_child_still_names_the_debt_of_its_child() {
    let (io, model, gates) = setup(beside());
    let store = Store::default();
    let how = Cut {
        parent: true,
        ..plain(true)
    };
    let (id, children) = cut(&io, &store, &[], how).await;
    for (node, change) in [("m", unread as Edit), ("k", owes)] {
        let at = find_write(&store, &children, node).await;
        edit(&store, at, change).await;
    }
    let why = ("branch write ", 2, 50);
    refused(&io, &store, id, (&model, &gates), why, "grandchild").await;
}

#[tokio::test]
async fn an_exhausted_event_seq_is_refused_with_the_debt_named() {
    for unreadable in [false, true] {
        let (io, model, gates) = setup(paired());
        let store = Store::default();
        let how = Cut {
            lost: &[],
            parent: true,
            ..plain(false)
        };
        let (id, _) = cut(&io, &store, &[], how).await;
        let own = find_write(&store, &[id], "b").await;
        edit(&store, own, owes).await;
        if unreadable {
            let at = find_write(&store, &[id], "a").await;
            edit(&store, at, unread).await;
        }
        let row = json!({"from": u64::MAX - 1, "by": null});
        let last = BranchWrite::new(u32::MAX, "#seq", row);
        store.save_branch(id, own.1, last).await.unwrap();
        let text = if unreadable {
            "branch write "
        } else {
            "event seq "
        };
        let shape = "exhausted seq";
        refused(&io, &store, id, (&model, &gates), (text, 2, 50), shape).await;
    }
}

#[tokio::test]
async fn recovered_steps_out_of_order_are_refused_with_the_saved_debt_named() {
    let (io, model, gates) = setup(paired());
    let store = Store::default();
    let how = Cut {
        parent: true,
        plant: &|state| state["recovered"] = json!([9]),
        ..plain(false)
    };
    let (id, _) = cut(&io, &store, &[20, 30], how).await;
    let why = ("recovered steps ", 2, 50);
    refused(&io, &store, id, (&model, &gates), why, "recovered").await;
}
