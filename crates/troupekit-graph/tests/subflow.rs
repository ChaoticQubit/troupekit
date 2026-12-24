use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use troupekit_agent::{
    AgentError, AgentIo, Limits, MemorySource, Persona, PersonaLoader, SimpleIo,
};
use troupekit_graph::testing::{FnModel, FnTool, GatedTool, text_reply};
use troupekit_graph::{
    ChildStep, Conditions, Flow, GraphError, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo,
};
use troupekit_providers::Price;
use troupekit_tools::{ToolOutput, ToolRegistry};

use crate::run::{Outage, child_dir, in_child_at, user_capped};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

const WRITER: &str = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";

struct Flows {
    inner: SimpleGraphIo,
    flows: BTreeMap<String, String>,
}

#[async_trait]
impl GraphIo for Flows {
    fn agent(&self) -> &dyn AgentIo {
        self.inner.agent()
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.inner.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.inner.conditions()
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        let text = self
            .flows
            .get(name)
            .ok_or_else(|| GraphError::Setup(format!("no flow `{name}`")))?;
        Flow::parse(&format!("test/{name}.toml"), text)
            .map_err(|e| GraphError::Setup(e.to_string()))
    }
}

fn io(gates: &GatedTool, model: Arc<FnModel>, flows: &[(&str, String)]) -> Flows {
    let mut tools = ToolRegistry::new();
    for name in ["c1", "c2"] {
        let reply = format!("{name}!");
        tools
            .register(gates.tool(name, move |_| ToolOutput::text(reply.clone())))
            .unwrap();
    }
    let agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), WRITER.to_string())],
    ))]);
    Flows {
        inner: SimpleGraphIo::new(Arc::new(agent), personas),
        flows: flows
            .iter()
            .map(|(n, t)| (n.to_string(), t.clone()))
            .collect(),
    }
}

fn model() -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", |_| text_reply("polished", 10)))
}

fn parent(child: &str) -> String {
    format!(
        "name = 'parent'\nstart = 'sub'\n[state]\ntopic = 'string'\ny = 'string?'\n[[nodes]]\nid = 'sub'\nkind = 'flow'\nflow = '{child}'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'sub'\nto = 'e'\n"
    )
}

const CHILD: &str = "name = 'polish'\nstart = 'c1'\n[state]\ntopic = 'string'\nc1 = 'string?'\nsummary = 'string?'\n[[nodes]]\nid = 'c1'\nkind = 'tool'\ntool = 'c1'\nreads = ['topic']\nwrites = 'c1'\n[[nodes]]\nid = 'w'\nkind = 'agent'\npersona = 'writer'\nreads = ['c1']\nwrites = 'summary'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'c1'\nto = 'w'\n[[edges]]\nfrom = 'w'\nto = 'e'\n";

fn nests(name: &str, child: &str) -> String {
    parent(child)
        .replace("name = 'parent'", &format!("name = '{name}'"))
        .replace("y = 'string?'", "y = 'string?'\nsummary = 'string?'")
}

fn topic() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("topic".into(), json!("rust"));
    m
}

async fn drive(run: &mut GraphRun, io: &Flows) -> GraphOutcome {
    for _ in 0..40 {
        let out = run.step(io).await;
        if out != GraphOutcome::Continue {
            return out;
        }
    }
    panic!("run did not settle in 40 steps");
}

async fn start(name: &str, io: &Flows) -> Result<GraphRun, GraphError> {
    let flow = io.flow(name).await.unwrap();
    GraphRun::start(flow, topic(), Limits::default(), io).await
}

#[tokio::test]
async fn subflow_runs_child_and_writes_its_return_key() {
    let gates = GatedTool::new();
    gates.open("c1");
    let io = io(
        &gates,
        model(),
        &[("parent", parent("polish")), ("polish", CHILD.into())],
    );
    let mut run = start("parent", &io).await.unwrap();
    let GraphOutcome::Done(state) = drive(&mut run, &io).await else {
        panic!("the parent finishes");
    };
    assert_eq!(state["y"], json!("polished"));
    assert!(!state.contains_key("c1"), "child state stays in the child");
    assert_eq!(gates.calls("c1").len(), 1);
}

#[tokio::test]
async fn subflow_child_is_durable_inside_parent_checkpoint() {
    let gates = GatedTool::new();
    gates.open("c1");
    let model = model();
    let io = io(
        &gates,
        model.clone(),
        &[("parent", parent("polish")), ("polish", CHILD.into())],
    );
    let mut run = start("parent", &io).await.unwrap();
    for _ in 0..40 {
        if gates.calls("c1").len() == 1 {
            break;
        }
        assert_eq!(run.step(&io).await, GraphOutcome::Continue);
    }
    assert_eq!(gates.calls("c1").len(), 1, "the child ran its first node");
    let cp = run.checkpoint();
    drop(run);
    let mut run = GraphRun::from_checkpoint(&cp).unwrap();
    let GraphOutcome::Done(state) = drive(&mut run, &io).await else {
        panic!("the restored parent finishes");
    };
    assert_eq!(state["y"], json!("polished"));
    assert_eq!(gates.calls("c1").len(), 1, "the child resumes where it was");
    assert_eq!(model.calls(), 1);
}

#[tokio::test]
async fn subflow_cycle_is_refused_at_start() {
    let gates = GatedTool::new();
    let io = io(
        &gates,
        model(),
        &[("a", nests("a", "b")), ("b", nests("b", "a"))],
    );
    let err = start("a", &io).await.unwrap_err();
    assert!(
        matches!(&err, GraphError::Setup(m) if m.contains("reaches itself") && m.contains("a > b > a")),
        "{err}"
    );
    assert!(gates.calls("c1").is_empty());
}

#[tokio::test]
async fn a_child_that_returns_an_untracked_key_is_refused_at_start() {
    let gates = GatedTool::new();
    let child = CHILD
        .replace("start = 'c1'\n", "start = 'c1'\nuntracked = ['summary']\n")
        .replace(
            "kind = 'agent'\npersona = 'writer'",
            "kind = 'tool'\ntool = 'c2'",
        );
    let io = io(
        &gates,
        model(),
        &[
            ("parent", parent("polish")),
            (
                "outer",
                nests("outer", "parent").replace("returns = 'summary'", "returns = 'y'"),
            ),
            ("polish", child),
        ],
    );
    for root in ["parent", "outer"] {
        let err = start(root, &io).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Setup(m) if m.contains("flow `polish`") && m.contains("untracked key `summary`")),
            "{root}: {err}"
        );
    }
    assert!(gates.calls("c1").is_empty());
}

/// A child flow that waits at human node `h` for an approval.
const ASKS: &str = "name = 'asks'\nstart = 'h'\n[state]\ntopic = 'string'\nsummary = 'string?'\napproved = 'bool'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nwrites = 'approved'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'h'\nto = 'e'\n";

fn asking_flows(gates: &GatedTool) -> Flows {
    io(
        gates,
        model(),
        &[
            ("parent", parent("asks")),
            ("asks", ASKS.into()),
            ("outer", nests("outer", "mid")),
            ("mid", nests("mid", "asks")),
        ],
    )
}

/// A human node in a child flow, at any depth, is listed by
/// `pending_human`, answered by `resume`, and the parent then finishes.
#[tokio::test]
async fn a_human_node_in_a_child_flow_is_listed_and_answered() {
    let gates = GatedTool::new();
    let io = asking_flows(&gates);
    for root in ["parent", "outer"] {
        let mut run = start(root, &io).await.unwrap();
        assert!(matches!(
            drive(&mut run, &io).await,
            GraphOutcome::Waiting(_)
        ));
        let asks = run.pending_human();
        assert_eq!(asks.len(), 1, "{root}");
        assert_eq!(asks[0].node, "h", "{root}");
        assert!(
            matches!(run.resume("h", json!("yes")), Err(GraphError::Resume(m)) if m.contains("does not match")),
            "{root}: a wrong answer type is refused"
        );
        assert_eq!(run.pending_human().len(), 1, "{root}: still waiting");
        let cp = run.checkpoint();
        let mut run = GraphRun::from_checkpoint(&cp).unwrap();
        assert_eq!(run.pending_human(), asks, "{root}: survives a checkpoint");
        run.resume("h", json!(true)).unwrap();
        assert!(run.pending_human().is_empty(), "{root}");
        assert!(
            matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)),
            "{root}: the parent finishes after the answer"
        );
        assert!(
            matches!(run.resume("h", json!(true)), Err(GraphError::Resume(_))),
            "{root}: a finished run takes no answer"
        );
    }
}

/// A human node name no branch waits at, in the parent or any child, is
/// still refused.
#[tokio::test]
async fn an_unknown_human_node_is_refused_with_a_child_waiting() {
    let gates = GatedTool::new();
    let io = asking_flows(&gates);
    let mut run = start("parent", &io).await.unwrap();
    assert!(matches!(
        drive(&mut run, &io).await,
        GraphOutcome::Waiting(_)
    ));
    assert!(
        matches!(run.resume("nope", json!(true)), Err(GraphError::Resume(m)) if m.contains("no branch waits")),
    );
    assert_eq!(run.pending_human().len(), 1);
}

/// A saved run inside a child that returns an untracked key is refused at
/// load, before it pays for an answer that is lost.
#[tokio::test]
async fn a_run_inside_a_child_that_returns_an_untracked_key_is_refused_at_load() {
    let gates = GatedTool::new();
    let asks = ASKS
        .replace("start = 'h'\n", "start = 'h'\nuntracked = ['note']\n")
        .replace(
            "approved = 'bool'\n",
            "approved = 'bool'\nnote = 'string?'\n",
        );
    let io = io(
        &gates,
        model(),
        &[
            ("parent", parent("asks")),
            ("outer", nests("outer", "mid")),
            ("mid", nests("mid", "asks")),
            ("asks", asks),
        ],
    );
    for (root, depth) in [("parent", 1), ("outer", 2)] {
        let mut run = start(root, &io).await.unwrap();
        assert!(matches!(
            drive(&mut run, &io).await,
            GraphOutcome::Waiting(_)
        ));
        let mut cp = run.checkpoint();
        assert!(GraphRun::from_checkpoint(&cp).is_ok(), "{root}");
        let mut child = &mut cp.state;
        for _ in 0..depth {
            child = &mut child["branches"][0]["at"]["run"];
        }
        assert_eq!(child["flow"]["untracked"], json!(["note"]), "{root}");
        child["flow"]["untracked"] = json!(["summary"]);
        let err = GraphRun::from_checkpoint(&cp).unwrap_err();
        assert!(
            matches!(&err, GraphError::Checkpoint(m) if m.contains("flow `asks`") && m.contains("untracked key `summary`")),
            "{root}: {err}"
        );
    }
}

/// A checkpoint whose paused human branch names a node that is not human
/// is refused at load, at the top level and inside a child run.
#[tokio::test]
async fn a_paused_branch_at_a_non_human_node_is_refused_at_load() {
    let gates = GatedTool::new();
    let io = asking_flows(&gates);
    for (root, path) in [
        ("asks", vec![0]),
        ("parent", vec![0, 0]),
        ("outer", vec![0, 0, 0]),
    ] {
        let mut run = start(root, &io).await.unwrap();
        assert!(matches!(
            drive(&mut run, &io).await,
            GraphOutcome::Waiting(_)
        ));
        let mut cp = run.checkpoint();
        assert!(GraphRun::from_checkpoint(&cp).is_ok(), "{root}");
        let mut at = &mut cp.state;
        for (i, _) in path.iter().enumerate() {
            at = &mut at["branches"][0];
            if i + 1 < path.len() {
                at = &mut at["at"]["run"];
            }
        }
        at["node"] = json!("e");
        let Err(GraphError::Checkpoint(m)) = GraphRun::from_checkpoint(&cp) else {
            panic!("{root}: a paused branch at a non-human node must not load");
        };
        assert!(m.contains("not a human node"), "{root}: {m}");
    }
}

struct Swapped {
    inner: Flows,
    later: BTreeMap<String, String>,
    calls: std::sync::atomic::AtomicUsize,
    flip_after: usize,
}

#[async_trait]
impl GraphIo for Swapped {
    fn agent(&self) -> &dyn AgentIo {
        self.inner.agent()
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.inner.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.inner.conditions()
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.later.get(name) {
            Some(text) if n >= self.flip_after => Flow::parse(&format!("test/{name}.toml"), text)
                .map_err(|e| GraphError::Setup(e.to_string())),
            _ => self.inner.flow(name).await,
        }
    }
}

/// A child flow that changes between start and node entry is checked again
/// at node entry: one that now reaches its parent fails the run instead of
/// nesting it.
#[tokio::test]
async fn a_child_flow_changed_before_node_entry_is_checked_again() {
    let gates = GatedTool::new();
    gates.open("c1");
    let swapped = Swapped {
        inner: io(
            &gates,
            model(),
            &[
                ("a", nests("a", "b")),
                ("b", CHILD.replace("name = 'polish'", "name = 'b'")),
            ],
        ),
        later: BTreeMap::from([("b".to_string(), nests("b", "a"))]),
        calls: std::sync::atomic::AtomicUsize::new(0),
        flip_after: 2,
    };
    let flow = swapped.flow("a").await.unwrap();
    let mut run = GraphRun::start(flow, topic(), Limits::default(), &swapped)
        .await
        .unwrap();
    let mut out = GraphOutcome::Continue;
    for _ in 0..40 {
        out = run.step(&swapped).await;
        if out != GraphOutcome::Continue {
            break;
        }
    }
    assert!(
        matches!(&out, GraphOutcome::Failed(m) if m.contains("reaches itself")),
        "{out:?}"
    );
    assert!(gates.calls("c1").is_empty(), "the changed child never ran");
}

#[tokio::test]
async fn subflow_depth_cap_holds() {
    let gates = GatedTool::new();
    gates.open("c1");
    let mut flows: Vec<(&str, String)> = vec![("polish", CHILD.into())];
    let names = ["f0", "f1", "f2", "f3", "f4", "f5"];
    for (i, name) in names.iter().enumerate() {
        let child = names.get(i + 1).copied().unwrap_or("polish");
        flows.push((name, nests(name, child)));
    }
    let io = io(&gates, model(), &flows);
    let err = start("f0", &io).await.unwrap_err();
    assert!(
        matches!(&err, GraphError::Setup(m) if m.contains("deeper than 4")),
        "{err}"
    );
    assert!(
        start("f3", &io).await.is_ok(),
        "four levels below the root are allowed"
    );
}

#[tokio::test]
async fn child_usage_counts_against_parent_budget() {
    let gates = GatedTool::new();
    gates.open("c1");
    let io = io(
        &gates,
        model(),
        &[("parent", parent("polish")), ("polish", CHILD.into())],
    );
    let mut run = start("parent", &io).await.unwrap();
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert_eq!(
        run.usage().input_tokens,
        10,
        "the child's model call counts"
    );
    let tight = Limits {
        run: Some(1),
        ..Limits::default()
    };
    let flow = io.flow("parent").await.unwrap();
    let mut run = GraphRun::start(flow, topic(), tight, &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(
        matches!(&out, GraphOutcome::Waiting(_) | GraphOutcome::Failed(_)),
        "a child over the parent budget stops: {out:?}"
    );
}

struct PrivateFlows(Flows);

#[async_trait]
impl GraphIo for PrivateFlows {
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
        self.0.flow(name).await
    }

    fn allow_model(&self, _node: &str, persona: &Persona, selector: &str) -> Result<(), String> {
        Err(format!(
            "persona `{}` is private; `{selector}` is a cloud handle",
            persona.name
        ))
    }
}

#[tokio::test]
async fn private_override_inside_a_subflow_is_refused_at_start() {
    let gates = GatedTool::new();
    let child = CHILD.replace(
        "persona = 'writer'\n",
        "persona = 'writer'\nmodel = 'fake/cloud'\n",
    );
    let io = PrivateFlows(io(
        &gates,
        model(),
        &[("parent", parent("polish")), ("polish", child)],
    ));
    let flow = io.flow("parent").await.unwrap();
    let err = GraphRun::start(flow, topic(), Limits::default(), &io)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, GraphError::Setup(m) if m.contains("flow `polish`, node `w`") && m.contains("is private")),
        "{err}"
    );
    assert!(gates.calls("c1").is_empty(), "nothing in the child ran");
}

#[tokio::test]
async fn child_retry_at_keeps_the_parent_retrying_not_failed() {
    let gates = GatedTool::new();
    gates.open("c1");
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let model = Arc::new(FnModel::new("fake/m", move |_| {
        if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            return Err(troupekit_core::error::ProviderError::new(
                troupekit_core::error::ProviderErrorKind::RateLimited,
                "wait",
            ));
        }
        text_reply("polished", 10)
    }));
    let io = io(
        &gates,
        model,
        &[("parent", parent("polish")), ("polish", CHILD.into())],
    );
    let mut run = start("parent", &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(
        matches!(&out, GraphOutcome::RetryAt { error, .. } if error.contains("RateLimited")),
        "{out:?}"
    );
    let GraphOutcome::Done(state) = drive(&mut run, &io).await else {
        panic!("the parent finishes after the child's retry");
    };
    assert_eq!(state["y"], json!("polished"));
    assert_eq!(gates.calls("c1").len(), 1, "the child's tool ran once");
}

#[tokio::test]
async fn retryable_child_failure_makes_the_parent_retryable() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    let mut tools = ToolRegistry::new();
    tools
        .register(troupekit_graph::testing::FnTool::new("c1", move |_, _| {
            let first = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            async move {
                if first {
                    return Err(troupekit_tools::ToolError::Failed(
                        "database: max clients reached".into(),
                    ));
                }
                Ok(ToolOutput::text("c1!"))
            }
        }))
        .unwrap();
    let agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), WRITER.to_string())],
    ))]);
    let io = Flows {
        inner: SimpleGraphIo::new(Arc::new(agent), personas),
        flows: [("parent", parent("polish")), ("polish", CHILD.into())]
            .into_iter()
            .map(|(n, t)| (n.to_string(), t))
            .collect(),
    };
    let mut run = start("parent", &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(
        matches!(&out, GraphOutcome::Failed(e) if e.contains("subflow")),
        "{out:?}"
    );
    assert!(run.retryable(), "a child's store failure is retryable");
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert!(run.retryable(), "the class survives a checkpoint");
    run.retry(None).unwrap();
    let GraphOutcome::Done(state) = drive(&mut run, &io).await else {
        panic!("the retried parent finishes");
    };
    assert_eq!(state["y"], json!("polished"));
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the child's tool re-ran once"
    );
}

#[tokio::test]
async fn child_with_an_unregistered_tool_is_refused_at_start() {
    let gates = GatedTool::new();
    gates.open("c2");
    let root = "name = 'parent'\nstart = 'r'\n[state]\ntopic = 'string'\nr = 'string?'\ny = 'string?'\n[[nodes]]\nid = 'r'\nkind = 'tool'\ntool = 'c2'\nwrites = 'r'\n[[nodes]]\nid = 'sub'\nkind = 'flow'\nflow = 'polish'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'y'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'r'\nto = 'sub'\n[[edges]]\nfrom = 'sub'\nto = 'e'\n";
    let child = CHILD.replace("tool = 'c1'", "tool = 'nope'");
    let io = io(
        &gates,
        model(),
        &[("parent", root.to_string()), ("polish", child)],
    );
    let err = start("parent", &io).await.unwrap_err();
    assert!(
        matches!(&err, GraphError::Setup(m) if m.contains("flow `polish`, node `c1`") && m.contains("tool `nope` is not registered")),
        "{err}"
    );
    assert!(gates.calls("c2").is_empty(), "no root tool ran");
}

/// A ledger that refuses every record while `down` is set.
#[derive(Default)]
struct Downable {
    inner: troupekit_agent::InMemoryLedger,
    down: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for Downable {
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: troupekit_core::event::Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(troupekit_core::error::CoreError::Store(
                "database is locked".into(),
            ));
        }
        self.inner.record(key, usage).await
    }
}

const OWING_CHILD: &str = "name = 'polish'\nstart = 'c1'\n[state]\ntopic = 'string'\nc1 = 'string?'\nbad = 'string?'\nsummary = 'string?'\n[[nodes]]\nid = 'c1'\nkind = 'tool'\ntool = 'c1'\nreads = ['topic']\nwrites = 'c1'\n[[nodes]]\nid = 'w'\nkind = 'agent'\npersona = 'writer'\nreads = ['c1']\nwrites = 'summary'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 'bad'\nwrites = 'bad'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'c1'\nto = 'w'\n[[edges]]\nfrom = 'c1'\nto = 'b'\n[[edges]]\nfrom = 'w'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// A child flow's agent whose cost the ledger refuses, next to a sibling
/// tool that fails the child and so the parent, is still owed by the
/// parent: a host keeps the job queued, and the next step records the
/// cost once.
#[tokio::test]
async fn a_failed_parent_owes_what_a_child_agent_owes() {
    use troupekit_core::store::UsageLedger;
    let gates = GatedTool::new();
    gates.open("c1");
    let mut tools = ToolRegistry::new();
    tools
        .register(gates.tool("c1", |_| ToolOutput::text("c1!")))
        .unwrap();
    tools
        .register(troupekit_graph::testing::FnTool::new("bad", |_, _| async {
            Err(troupekit_tools::ToolError::InvalidArgs("bad".into()))
        }))
        .unwrap();
    let ledger = Arc::new(Downable::default());
    let model = model();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), WRITER.to_string())],
    ))]);
    let io = Flows {
        inner: SimpleGraphIo::new(Arc::new(agent), personas),
        flows: [("parent", parent("polish")), ("polish", OWING_CHILD.into())]
            .into_iter()
            .map(|(n, t)| (n.to_string(), t))
            .collect(),
    };
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let flow = io.flow("parent").await.unwrap();
    let mut run = GraphRun::start(flow, topic(), limits, &io).await.unwrap();
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let out = drive(&mut run, &io).await;
    assert!(matches!(out, GraphOutcome::Failed(_)), "{out:?}");
    assert_eq!(model.calls(), 1);
    assert!(
        run.owes(),
        "the child agent's refused cost is owed by the parent"
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(run.step(&io).await, GraphOutcome::Failed(_)));
    assert!(!run.owes());
    let recorded = ledger.period_total("user-1").await.unwrap();
    assert!(recorded > 0, "the cost is recorded");
    assert!(matches!(run.step(&io).await, GraphOutcome::Failed(_)));
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        recorded,
        "only once"
    );
    assert_eq!(model.calls(), 1);
}

const SPENDING_CHILD: &str = "name = 'spender'\nstart = 's'\n[state]\ntopic = 'string'\nsummary = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 'spend'\nreads = ['topic']\nwrites = 'summary'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'e'\n";

/// A child flow that ends `Done` while its tool's spend is owed hands
/// that debt to the parent when its branch is left, so the parent still
/// owes it and records it once when the ledger is back.
#[tokio::test]
async fn a_done_child_hands_its_owed_tool_spend_to_the_parent() {
    use troupekit_core::store::UsageLedger;
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(troupekit_graph::testing::FnTool::new(
            "spend",
            move |_, _| async move { Ok(ToolOutput::text("spent").with_usage(spend)) },
        ))
        .unwrap();
    let ledger = Arc::new(Downable::default());
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model(), PRICE);
    agent.ledger = ledger.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), WRITER.to_string())],
    ))]);
    let io = Flows {
        inner: SimpleGraphIo::new(Arc::new(agent), personas),
        flows: [
            ("parent", parent("spender")),
            ("spender", SPENDING_CHILD.into()),
        ]
        .into_iter()
        .map(|(n, t)| (n.to_string(), t))
        .collect(),
    };
    let limits = Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    };
    let flow = io.flow("parent").await.unwrap();
    let mut run = GraphRun::start(flow, topic(), limits, &io).await.unwrap();
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let out = drive(&mut run, &io).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    assert!(
        run.owes(),
        "the left child's refused spend is owed by the parent"
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
    assert!(run.owes(), "the checkpoint keeps the moved debt");
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(run.step(&io).await, GraphOutcome::Done(_)));
    assert!(!run.owes());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 700);
    assert!(matches!(run.step(&io).await, GraphOutcome::Done(_)));
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "only once"
    );
}
/// Builds a `Flows` io over `flows` whose tools `t` and `spend` answer at
/// once, `spend` reporting 700 micro-dollars, with `ledger` as the usage
/// ledger and `model` for the writer persona. Output: the io.
fn spending_io(ledger: Arc<Downable>, model: Arc<FnModel>, flows: &[(&str, String)]) -> Flows {
    let spend = troupekit_core::event::Usage {
        cost_usd_micros: 700,
        ..Default::default()
    };
    let mut tools = ToolRegistry::new();
    tools
        .register(troupekit_graph::testing::FnTool::new(
            "spend",
            move |_, _| async move { Ok(ToolOutput::text("spent").with_usage(spend)) },
        ))
        .unwrap();
    tools
        .register(troupekit_graph::testing::FnTool::new("t", |_, _| async {
            Ok(ToolOutput::text("fast"))
        }))
        .unwrap();
    let mut agent = SimpleIo::new(tools).with_model("fake/m", model, PRICE);
    agent.ledger = ledger;
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [("writer.toml".to_string(), WRITER.to_string())],
    ))]);
    Flows {
        inner: SimpleGraphIo::new(Arc::new(agent), personas),
        flows: flows
            .iter()
            .map(|(n, t)| (n.to_string(), t.clone()))
            .collect(),
    }
}

fn user_limits() -> Limits {
    Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user-1".into(),
            max_usd_micros: 1_000_000_000,
        }),
        ..Limits::default()
    }
}

async fn step_until_done(run: &mut GraphRun, io: &Flows) {
    for _ in 0..20 {
        if let GraphOutcome::Done(_) = run.step(io).await {
            return;
        }
    }
    panic!("run did not finish in 20 steps");
}

const ANY_RACE: &str = "name = 'race'\nstart = 'a'\n[state]\ntopic = 'string'\nseed = 'string?'\nb = 'string?'\nsummary = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nreads = ['topic']\nwrites = 'seed'\n[[nodes]]\nid = 'b'\nkind = 'tool'\ntool = 't'\nreads = ['topic']\nwrites = 'b'\n[[nodes]]\nid = 'c'\nkind = 'agent'\npersona = 'writer'\nreads = ['topic']\nwrites = 'summary'\n[[nodes]]\nid = 'j'\nkind = 'join'\nmode = 'any'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'c'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'c'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// An any-join that closes while its losing agent branch still owes a
/// reply the ledger refused moves that debt, and the reply's in-process
/// hold, into the run before it drops the branch, so the run owes it,
/// keeps it held until it records it, and records it once.
#[tokio::test]
async fn an_any_join_keeps_what_its_losing_agent_owes() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    let model = model();
    let io = spending_io(ledger.clone(), model.clone(), &[("race", ANY_RACE.into())]);
    let flow = io.flow("race").await.unwrap();
    let mut run = GraphRun::start(flow, topic(), user_limits(), &io)
        .await
        .unwrap();
    let held = || troupekit_agent::budget::reserved_in_process(ledger.as_ref(), "user-1");
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    step_until_done(&mut run, &io).await;
    assert_eq!(
        model.calls(),
        1,
        "the loser paid one reply before the close"
    );
    assert!(
        run.owes(),
        "the dropped loser's refused reply is owed by the run"
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    assert!(
        held() > 0,
        "the dropped loser's reply stays held in this process"
    );
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(run.step(&io).await, GraphOutcome::Done(_)));
    assert!(!run.owes());
    assert_eq!(held(), 0, "recording the reply ends its hold");
    let paid = ledger.period_total("user-1").await.unwrap();
    assert!(paid > 0, "the loser's reply is recorded");
    assert!(matches!(run.step(&io).await, GraphOutcome::Done(_)));
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        paid,
        "only once"
    );
    assert_eq!(model.calls(), 1);
}

const TWO_SPENDERS: &str = "name = 'both'\nstart = 'a'\n[state]\ntopic = 'string'\nseed = 'string?'\nb = 'string?'\nc = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 't'\nreads = ['topic']\nwrites = 'seed'\n[[nodes]]\nid = 'b'\nkind = 'flow'\nflow = 'spender'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'b'\n[[nodes]]\nid = 'c'\nkind = 'flow'\nflow = 'spender'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'c'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'c'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'c'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

/// Two child flows on a fan-out, each ending `Done` with its tool's spend
/// refused, hand both debts to the parent before the join closes over
/// their left branches, so the parent records each once.
#[tokio::test]
async fn a_join_over_owing_child_flows_keeps_both_debts() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    let io = spending_io(
        ledger.clone(),
        model(),
        &[
            ("both", TWO_SPENDERS.into()),
            ("spender", SPENDING_CHILD.into()),
        ],
    );
    let flow = io.flow("both").await.unwrap();
    let mut run = GraphRun::start(flow, topic(), user_limits(), &io)
        .await
        .unwrap();
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    step_until_done(&mut run, &io).await;
    assert!(run.owes(), "both left children's refused spend is owed");
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(run.step(&io).await, GraphOutcome::Done(_)));
    assert!(!run.owes());
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 1_400);
    assert!(matches!(run.step(&io).await, GraphOutcome::Done(_)));
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        1_400,
        "each once"
    );
}
const SPEND_THEN_TOOL: &str = "name = 'slow-spender'\nstart = 's'\n[state]\ntopic = 'string'\nmid = 'string?'\nsummary = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 'spend'\nreads = ['topic']\nwrites = 'mid'\n[[nodes]]\nid = 'm'\nkind = 'tool'\ntool = 't'\nreads = ['mid']\nwrites = 'summary'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'm'\n[[edges]]\nfrom = 'm'\nto = 'e'\n";

/// A live child flow holding tool spend the ledger refused makes the
/// running parent owe it, and the child records it once when the ledger
/// is back, before the parent ends.
#[tokio::test]
async fn a_running_parent_owes_what_its_live_child_flow_owes() {
    use troupekit_core::store::UsageLedger;
    let ledger = Arc::new(Downable::default());
    let io = spending_io(
        ledger.clone(),
        model(),
        &[
            ("parent", parent("slow-spender")),
            ("slow-spender", SPEND_THEN_TOOL.into()),
        ],
    );
    let flow = io.flow("parent").await.unwrap();
    let mut run = GraphRun::start(flow, topic(), user_limits(), &io)
        .await
        .unwrap();
    ledger.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut steps = 0;
    while !run.owes() {
        assert!(steps < 5, "the child's tool never spent");
        assert_eq!(run.step(&io).await, GraphOutcome::Continue);
        steps += 1;
    }
    assert!(
        matches!(run.status(), troupekit_graph::GraphStatus::Checkpointed),
        "the parent still runs: {:?}",
        run.status()
    );
    assert_eq!(ledger.period_total("user-1").await.unwrap(), 0);
    ledger
        .down
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
    assert!(!run.owes());
    assert_eq!(
        ledger.period_total("user-1").await.unwrap(),
        700,
        "recorded once"
    );
}

const TWINS: &str = "name = 'twins'\nstart = 's'\n[state]\ntopic = 'string'\nseed = 'string?'\ny1 = 'string?'\ny2 = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 'c1'\nreads = ['topic']\nwrites = 'seed'\n[[nodes]]\nid = 'a'\nkind = 'flow'\nflow = 'asks'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'y1'\n[[nodes]]\nid = 'b'\nkind = 'flow'\nflow = 'asks'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'y2'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'a'\n[[edges]]\nfrom = 's'\nto = 'b'\n[[edges]]\nfrom = 'a'\nto = 'j'\n[[edges]]\nfrom = 'b'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

async fn twins_waiting() -> (GraphRun, Flows) {
    let gates = GatedTool::new();
    gates.open("c1");
    let io = io(
        &gates,
        model(),
        &[("twins", TWINS.into()), ("asks", ASKS.into())],
    );
    let mut run = start("twins", &io).await.unwrap();
    assert!(matches!(
        drive(&mut run, &io).await,
        GraphOutcome::Waiting(_)
    ));
    (run, io)
}

/// Two child runs of one flow paused at the same human node id: a bare
/// node name no longer picks one of them.
#[tokio::test]
async fn a_bare_node_name_shared_by_two_children_is_refused() {
    let (mut run, _io) = twins_waiting().await;
    assert_eq!(run.pending_human().len(), 2);
    let err = run.resume("h", json!(false)).unwrap_err();
    assert!(
        matches!(&err, GraphError::Resume(m) if m.contains("more than one")),
        "{err}"
    );
    assert_eq!(run.pending_human().len(), 2, "nothing was answered");
}

fn step(node: &str) -> ChildStep {
    ChildStep {
        node: node.into(),
        item: None,
    }
}

/// An answer addressed to the second of two children reaches it and leaves
/// the first waiting, then the first is answered on its own path.
#[tokio::test]
async fn an_answer_reaches_the_child_that_asked() {
    let (mut run, io) = twins_waiting().await;
    let asks = run.pending_human();
    let paths: Vec<_> = asks.iter().map(|a| a.path.clone()).collect();
    assert_eq!(paths, vec![vec![step("a")], vec![step("b")]]);
    run.resume_at(&[step("b")], "h", json!(true)).unwrap();
    let left = run.pending_human();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].path, vec![step("a")]);
    let cp = run.checkpoint();
    let mut run = GraphRun::from_checkpoint(&cp).unwrap();
    assert_eq!(run.pending_human(), left, "survives a checkpoint");
    run.resume_at(&[step("a")], "h", json!(true)).unwrap();
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
}

/// A path no ask sits at is refused, and no other ask takes the answer.
#[tokio::test]
async fn an_answer_for_a_path_that_matches_nothing_is_refused() {
    let (mut run, _io) = twins_waiting().await;
    for path in [vec![], vec![step("c")], vec![step("a"), step("a")]] {
        let err = run.resume_at(&path, "h", json!(true)).unwrap_err();
        assert!(
            matches!(&err, GraphError::Resume(m) if m.contains("no branch waits")),
            "{path:?}: {err}"
        );
    }
    assert_eq!(run.pending_human().len(), 2, "nothing was answered");
}

/// A top-level human node has an empty path and resumes by name as before.
#[tokio::test]
async fn a_top_level_ask_has_an_empty_path_and_resumes_by_name() {
    const TOP: &str = "name = 'top'\nstart = 'h'\n[state]\napproved = 'bool'\n[[nodes]]\nid = 'h'\nkind = 'human'\nask = 'approval'\nwrites = 'approved'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'h'\nto = 'e'\n";
    let gates = GatedTool::new();
    let io = io(&gates, model(), &[("top", TOP.into())]);
    let flow = io.flow("top").await.unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    assert!(matches!(
        drive(&mut run, &io).await,
        GraphOutcome::Waiting(_)
    ));
    assert!(run.pending_human()[0].path.is_empty());
    run.resume("h", json!(true)).unwrap();
    assert!(matches!(drive(&mut run, &io).await, GraphOutcome::Done(_)));
}

#[tokio::test]
async fn the_log_withholds_an_odd_node_id_and_name_of_a_restored_child_flow() {
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let name = "subflow::the_log_withholds_an_odd_node_id_and_name_of_a_restored_child_flow";
        let (log, _) = in_child_at(name, dir.path(), Some("debug"));
        assert!(!log.contains("PLANTED"), "{log}");
        assert!(log.contains("\"from\":\"sub\""), "{log}");
        return;
    };
    let gates = GatedTool::new();
    let io = asking_flows(&gates);
    let mut run = start("parent", &io).await.unwrap();
    let out = drive(&mut run, &io).await;
    assert!(matches!(out, GraphOutcome::Waiting(_)), "{out:?}");
    let mut cp = run.checkpoint();
    let child = &mut cp.state["branches"][0]["at"]["run"];
    let odd = child
        .to_string()
        .replace("\"h\"", "\"PLANTED node\"")
        .replace("\"asks\"", "\"PLANTED child\"");
    *child = serde_json::from_str(&odd).unwrap();
    let mut run = GraphRun::from_checkpoint(&cp).unwrap();
    run.resume("PLANTED node", json!(true)).unwrap();
    let out = drive(&mut run, &io).await;
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
}

#[tokio::test]
async fn a_child_step_that_fails_on_a_hold_keeps_what_its_sibling_paid() {
    let flow = "name = 'both'\nstart = 's'\n[state]\ntopic = 'string'\na = 'string?'\nb = 'string?'\n[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 'c1'\n[[nodes]]\nid = 'w'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'a'\n[[nodes]]\nid = 'f'\nkind = 'flow'\nflow = 'held'\nreads = ['topic']\nreturns = 'summary'\nwrites = 'b'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 's'\nto = 'w'\n[[edges]]\nfrom = 's'\nto = 'f'\n[[edges]]\nfrom = 'w'\nto = 'j'\n[[edges]]\nfrom = 'f'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";
    let held = "name = 'held'\nstart = 'c2'\n[state]\ntopic = 'string'\nsummary = 'string?'\n[[nodes]]\nid = 'c2'\nkind = 'tool'\ntool = 'c2'\nwrites = 'summary'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'c2'\nto = 'e'\n";
    for records_down in [false, true] {
        let ledger = Arc::new(Outage::default());
        ledger.records.store(records_down, Ordering::SeqCst);
        let outage = ledger.clone();
        let model = Arc::new(FnModel::new("fake/m", move |_| {
            outage.holds.store(true, Ordering::SeqCst);
            text_reply("polished", 10)
        }));
        let mut tools = ToolRegistry::new();
        for name in ["c1", "c2"] {
            tools
                .register(FnTool::new(name, |_, _| async {
                    Ok(ToolOutput::text("ran"))
                }))
                .unwrap();
        }
        let mut agent = SimpleIo::new(tools).with_model("fake/m", model.clone(), PRICE);
        agent.ledger = ledger.clone();
        let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
            "test",
            [("writer.toml".to_string(), WRITER.to_string())],
        ))]);
        let io = Flows {
            inner: SimpleGraphIo::new(Arc::new(agent), personas),
            flows: BTreeMap::from([("held".to_string(), held.to_string())]),
        };
        let flow = Flow::parse("test/both.toml", flow).unwrap();
        let mut run = GraphRun::start(flow, topic(), user_capped(), &io)
            .await
            .unwrap();
        let out = drive(&mut run, &io).await;
        let GraphOutcome::Failed(error) = &out else {
            panic!("not a failed run: {out:?}");
        };
        assert!(error.contains("hold is down"), "{error}");
        assert_eq!(model.calls(), 1);
        let paid = run.usage().cost_usd_micros;
        assert!(paid > 0, "the sibling's spend left the run");
        assert_eq!(run.owes(), records_down);
        let recorded = if records_down { 0 } else { paid };
        assert_eq!(ledger.inner.usage("user:u").cost_usd_micros, recorded);
    }
}
