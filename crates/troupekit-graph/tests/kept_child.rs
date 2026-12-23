use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use troupekit_agent::{
    AgentError, AgentIo, Limits, MemorySource, Persona, PersonaLoader, SimpleIo,
};
use troupekit_core::error::ProviderError;
use troupekit_core::ids::RunId;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{BranchWrite, CheckpointStore};
use troupekit_graph::testing::{FnModel, GatedTool, text_reply};
use troupekit_graph::{
    Conditions, Flow, GraphError, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo,
};
use troupekit_providers::{CompletionRequest, CompletionResponse, Price, StopReason};
use troupekit_tools::{ToolOutput, ToolRegistry};

use crate::pending::Store;
use crate::restored::{find, owed};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

fn tool(id: &str) -> String {
    format!("[[nodes]]\nid = '{id}'\nkind = 'tool'\ntool = 's'\n")
}

/// The neighbour: a tool whose write is never kept.
fn neighbour() -> String {
    "[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'b'\nwrites = 'y'\n".to_string()
}

fn agent(id: &str, writes: &str) -> String {
    format!(
        "[[nodes]]\nid = '{id}'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = '{writes}'\n"
    )
}

fn subflow(name: &str) -> String {
    format!(
        "[[nodes]]\nid = 'a'\nkind = 'flow'\nflow = '{name}'\nreturns = 'out'\nwrites = 'out'\n"
    )
}

/// A flow of `nodes` and `edges`, plus an end node `e`.
fn flow(name: &str, head: &str, start: &str, nodes: &[String], edges: &[(&str, &str)]) -> String {
    let edges: String = edges
        .iter()
        .map(|(from, to)| format!("[[edges]]\nfrom = '{from}'\nto = '{to}'\n"))
        .collect();
    format!(
        "name = '{name}'\nstart = '{start}'\n{head}[state]\nout = 'string?'\ny = 'string?'\n{}[[nodes]]\nid = 'e'\nkind = 'end'\n{edges}",
        nodes.concat()
    )
}

/// The parent, then `kid` and `grand`: a subflow beside a tool whose write is
/// never kept. With `lead`, a tool step runs before the agent in the
/// innermost flow and before the neighbour, so every child run is in the
/// checkpoint of the step that is cut.
fn flows(depth: usize, lead: bool) -> [String; 3] {
    let join = "[[nodes]]\nid = 'j'\nkind = 'join'\n".to_string();
    let mut nodes = vec![tool("s"), subflow("kid"), neighbour(), join];
    let mut edges = vec![("s", "a"), ("a", "j"), ("b", "j"), ("j", "e")];
    if lead {
        nodes.push(tool("p"));
        edges.extend([("s", "p"), ("p", "b")]);
    } else {
        edges.push(("s", "b"));
    }
    let parent = flow("parent", "untracked = ['y']\n", "s", &nodes, &edges);
    let leaf = |name: &str| match lead {
        true => flow(
            name,
            "",
            "l",
            &[tool("l"), agent("k", "out")],
            &[("l", "k"), ("k", "e")],
        ),
        false => flow(name, "", "k", &[agent("k", "out")], &[("k", "e")]),
    };
    match depth {
        1 => [parent, leaf("kid"), leaf("grand")],
        _ => [
            parent,
            flow("kid", "", "a", &[subflow("grand")], &[("a", "e")]),
            leaf("grand"),
        ],
    }
}

struct Io(SimpleGraphIo, [String; 3]);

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
        let text = match name {
            "kid" => &self.1[1],
            _ => &self.1[2],
        };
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

fn setup(depth: usize, lead: bool) -> (Io, Arc<FnModel>, GatedTool) {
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
    let graph = SimpleGraphIo::new(Arc::new(simple), personas);
    (Io(graph, flows(depth, lead)), model, gates)
}

async fn spent(io: &Io) -> u64 {
    io.agent().ledger().period_total("user:u").await.unwrap()
}

/// Runs until the innermost agent's write is kept, then drops the parent's
/// save and writes of that step and every write holding that result, as a
/// crash before them would. The saved run owes `owes`. Returns the run id and where the kept write is.
async fn cut(io: &Io, store: &Store, lead: bool, owes: &[u64]) -> (RunId, (RunId, u64, u32)) {
    let parent = Flow::parse("test/parent.toml", &io.1[0]).unwrap();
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
    store.save(run.checkpoint()).await.unwrap();
    let steps = if lead { 2 } else { 1 };
    for _ in 0..steps {
        let out = run.step_durable(io, store).await.unwrap();
        assert_eq!(out, GraphOutcome::Continue);
        let mut cp = run.checkpoint();
        if !owes.is_empty() {
            cp.state["owed"] = owed(owes);
        }
        store.save(cp).await.unwrap();
    }
    run.step_durable(io, store).await.unwrap();
    store.drop_branch_writes(id, steps + 2).await.unwrap();
    let mut writes = store.writes.lock().unwrap();
    writes.retain(|at, w| at.0 == id || w.node() != "a");
    let at = writes
        .iter()
        .find(|(at, w)| at.0 != id && w.node() == "k")
        .map(|(at, _)| *at)
        .unwrap();
    (id, at)
}

fn edit(store: &Store, at: (RunId, u64, u32), change: impl FnOnce(&mut Value)) {
    let mut writes = store.writes.lock().unwrap();
    let write = writes.get_mut(&at).unwrap();
    let mut value = write.write().clone();
    change(&mut value);
    *write = BranchWrite::new(at.2, write.node(), value);
}

fn spoil(write: &mut Value) {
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

const SHAPES: [(usize, bool); 4] = [(1, false), (1, true), (2, false), (2, true)];

#[tokio::test]
async fn a_bad_kept_child_result_is_refused_before_a_neighbour_pays() {
    for shape @ (depth, lead) in SHAPES {
        let (io, model, gates) = setup(depth, lead);
        let store = Store::default();
        let (id, at) = cut(&io, &store, lead, &[1]).await;
        edit(&store, at, spoil);
        let (calls, paid) = (model.calls(), spent(&io).await);
        let neighbour = gates.calls("b").len();
        assert!(paid > 0, "the ledger counts the agent");
        for _ in 0..3 {
            let mut run = GraphRun::restore(&store, id).await.unwrap();
            let out = run.step_durable(&io, &store).await;
            let Err(GraphError::Checkpoint(why)) = out else {
                panic!("{shape:?}: {out:?}");
            };
            assert_eq!(gates.calls("b").len(), neighbour, "{shape:?}");
            assert_eq!(model.calls(), calls, "{shape:?}");
            assert_eq!(spent(&io).await, paid, "{shape:?}");
            assert!(why.contains("a tool step without a call"), "{why}");
            let named = "; this checkpoint lists 3 owed entries of 51 micro-USD, one for \
                         each call and ledger key";
            assert!(why.ends_with(named), "{shape:?}: {why}");
            assert_eq!(why.matches("owed entries").count(), 1, "{why}");
        }
    }
}

#[tokio::test]
async fn a_bad_kept_child_result_can_still_be_dropped() {
    for shape @ (depth, lead) in SHAPES {
        let (io, _model, _gates) = setup(depth, lead);
        let store = Store::default();
        let (id, at) = cut(&io, &store, lead, &[]).await;
        edit(&store, at, spoil);
        let (mut run, _) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        store
            .drop_branch_writes(id, run.kept_writes_from())
            .await
            .unwrap();
        let out = drive(&mut run, &io, &store).await;
        assert!(matches!(out, GraphOutcome::Done(_)), "{shape:?}: {out:?}");
    }
}

#[tokio::test]
async fn a_good_kept_child_result_is_used_as_before() {
    for shape @ (depth, lead) in SHAPES {
        let (io, model, gates) = setup(depth, lead);
        let store = Store::default();
        let (id, _) = cut(&io, &store, lead, &[]).await;
        let (calls, neighbour) = (model.calls(), gates.calls("b").len());
        let mut run = GraphRun::restore(&store, id).await.unwrap();
        let out = run.step_durable(&io, &store).await.unwrap();
        assert_eq!(out, GraphOutcome::Continue, "{shape:?}");
        assert_eq!(
            model.calls(),
            calls,
            "the kept agent is not called: {shape:?}"
        );
        assert_eq!(gates.calls("b").len(), neighbour + 1, "{shape:?}");
    }
}
