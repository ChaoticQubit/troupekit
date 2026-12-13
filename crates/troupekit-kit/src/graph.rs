use crate::agent::Agent;
use crate::built::{
    Cancel, Claim, Discard, Held, detached, kept_store, lease, leased, settle_if_lost, try_lease,
};
use crate::error::KitError;
use crate::flow::{InputTool, ItemsTool, Part, Sub, Topology, lists_of};
use crate::laws::Laws;
use crate::storage::Storage;
use crate::tool::AsTool;
use crate::trace::root_span;
use async_trait::async_trait;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use toml::Value as Toml;
use troupekit_agent::{
    AgentError, AgentIo, EvalFn, InMemoryLedger, Limits, MemorySource, Persona, PersonaLoader,
    SimpleIo, UsageLedger,
};
use troupekit_core::clock::Clock;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::secret::Secret;
use troupekit_core::store::{CheckpointStore, JobQueue, LeaseKeeper, check_lease_ms};
use troupekit_graph::{
    ChildStep, Conditions, Flow, GraphError, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo,
    Workflow,
};
use troupekit_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use troupekit_trace::{Trace, TraceSpec};

mod run_api;

pub(crate) const MAX_NODES: usize = 64;
const MAX_GRAPH_RETRIES: u32 = 50;
const DEFAULT_GRAPH_RETRIES: u32 = 3;

/// How long a kit graph's or agent's lease on a run's job lasts by
/// default, in ms; a host worker's lasts 300_000.
pub(crate) const DEFAULT_LEASE_MS: i64 = 30_000;
const RETRY_WAIT_CHUNK_MS: i64 = 300_000;
pub(crate) const INPUT: &str = "input";
pub(crate) const END: &str = "end";

#[derive(Clone)]
pub(crate) enum Node {
    Agent(Box<Agent>),
    Step(Arc<dyn Tool>),
    Sub(Box<Sub>),
}

/// Builds a pipeline of agents and tool fns that run one after another,
/// or a flow once `parallel` and `join` add branches. Each node reads the
/// output of the nodes that feed it, the first reads the input; the last
/// node's output is the answer. Routers stay in workflow TOML.
#[derive(Clone)]
pub struct Graph {
    pub(crate) name: String,
    pub(crate) nodes: Vec<(String, Node)>,
    pub(crate) edges: Vec<(String, String)>,
    pub(crate) parts: Vec<Part>,
    storage: Storage,
    lease_ms: i64,
    limits: Limits,
    ledger: Option<Arc<dyn UsageLedger>>,
    max_steps: Option<u32>,
    retries: u32,
    law_paths: Vec<PathBuf>,
    inline_laws: Vec<String>,
    auto_laws: bool,
    events: Option<Arc<dyn troupekit_agent::EventSink>>,
    pub(crate) trace: crate::trace::TraceConfig,
    pub(crate) private: bool,
    pub(crate) path: String,
    pub(crate) pattern: Option<Box<crate::patterns::Pattern>>,
}

impl Graph {
    /// Starts a graph builder called `name`, 1 to 64 of `[a-z0-9-]`.
    ///
    /// [`build`](Self::build) checks the name with the workflow rules.
    /// Every setting starts at its documented default.
    pub fn new(name: impl Into<String>) -> Self {
        Graph {
            name: name.into(),
            nodes: Vec::new(),
            edges: Vec::new(),
            parts: Vec::new(),
            storage: Storage::memory(),
            lease_ms: DEFAULT_LEASE_MS,
            limits: Limits::default(),
            ledger: None,
            max_steps: None,
            retries: DEFAULT_GRAPH_RETRIES,
            law_paths: Vec::new(),
            inline_laws: Vec::new(),
            auto_laws: true,
            events: None,
            trace: crate::trace::TraceConfig::default(),
            private: false,
            path: String::new(),
            pattern: None,
        }
    }

    /// Adds agent node `id` running `agent` on the previous node's output.
    ///
    /// The agent keeps its own model binding; its tools and evals join the
    /// graph, and its storage, retries and events are the graph's. An agent
    /// with its own limits, laws or ledger fails [`build`](Self::build): set
    /// them on the graph, so no spend cap or counter is dropped.
    pub fn agent(mut self, id: impl Into<String>, agent: Agent) -> Self {
        self.nodes.push((id.into(), Node::Agent(Box::new(agent))));
        self
    }

    /// Adds fn node `id` calling `step`, a `#[tool]` fn or a
    /// [`tool`](crate::tool()) value.
    ///
    /// Its argument names must equal the ids of the nodes that feed it
    /// (`input` for the first node); [`build`](Self::build) checks this.
    pub fn step(mut self, id: impl Into<String>, step: impl AsTool) -> Self {
        self.nodes.push((id.into(), Node::Step(step.into_arc())));
        self
    }

    /// Adds an edge from node `from` to node `to`.
    /// Edges must form one chain; with no edges the nodes run in the
    /// order they were added.
    pub fn edge(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        self.edges.push((from.into(), to.into()));
        self
    }

    /// Sets where graph checkpoints live. Defaults to `Storage::memory()`:
    /// one in-memory store per built graph, kept until it is dropped.
    /// Returns the builder.
    pub fn checkpoints(mut self, storage: Storage) -> Self {
        self.storage = storage;
        self
    }

    /// Sets this graph's lease on a run's job, in ms, on storage with a job
    /// queue, renewed every third of it while it holds the run; default
    /// 30_000, at least `MIN_LEASE_MS` (1_000) or `build` refuses it. A
    /// process killed holding a run holds it until the lease ends and other
    /// calls are refused until then; faster takeover is not in this release.
    pub fn lease_ms(mut self, lease_ms: i64) -> Self {
        self.lease_ms = lease_ms;
        self
    }

    /// Sets the spend limits for the whole graph run.
    /// Defaults to [`Limits::default`](troupekit_agent::Limits), no limit.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the usage ledger that period limits (`scope`, `user`) and the
    /// agent nodes' route daily cloud spend count in.
    ///
    /// By default limits count in memory per build, and route spend goes to
    /// the `Storage::sqlite` file, else in memory per build.
    pub fn ledger(mut self, ledger: Arc<dyn UsageLedger>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// Caps graph steps per run; 1 to 10000, checked at
    /// [`build`](Self::build). Defaults to the workflow default.
    pub fn max_steps(mut self, steps: u32) -> Self {
        self.max_steps = Some(steps);
        self
    }

    /// Sets how often a transient failure is retried per run.
    /// At most 50, checked at [`build`](Self::build); defaults to 3.
    pub fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    /// Adds a `.bend` law file, checked at [`build`](Self::build).
    /// Laws are stored and validated; no run proves them yet.
    pub fn laws(mut self, path: impl AsRef<Path>) -> Self {
        self.law_paths.push(path.as_ref().to_path_buf());
        self
    }

    /// Adds one inline law, checked at [`build`](Self::build).
    /// Laws are stored and validated; no run proves them yet.
    pub fn law(mut self, law: impl Into<String>) -> Self {
        self.inline_laws.push(law.into());
        self
    }

    /// Asks for laws derived from the code as well. Defaults to `true`.
    /// Only the choice is recorded; nothing derives laws yet.
    pub fn auto_laws(mut self, on: bool) -> Self {
        self.auto_laws = on;
        self
    }

    /// Checks the nodes, edges, workflow, every agent and tool, and the
    /// storage, then returns a ready graph. Makes no model call.
    ///
    /// # Errors
    ///
    /// Returns the first problem found, including:
    ///
    /// - [`KitError::Config`] for a bad graph: no nodes or too many, a
    ///   reserved or duplicate node id, edges that do not form one chain,
    ///   more than 50 retries, an agent node with its own limits, laws,
    ///   ledger, tracing, memory or knowledge, two different agents under
    ///   one name, a step whose arguments do not match the nodes that feed
    ///   it, or an invalid law.
    /// - [`KitError::Workflow`] when the generated workflow is invalid,
    ///   such as a bad graph name or step cap.
    /// - Any error [`Agent::build`](crate::Agent::build) returns for an
    ///   agent node, such as [`KitError::Persona`], [`KitError::Catalog`] or
    ///   [`KitError::MissingKey`].
    /// - [`KitError::Store`] when the checkpoint store cannot be opened.
    pub async fn build(self) -> Result<BuiltGraph, KitError> {
        let owner = format!("graph:{}", self.name);
        check_lease_ms(self.lease_ms).map_err(|m| KitError::config(&owner, m))?;
        let secrets: Vec<Secret> = self
            .agents()
            .iter()
            .filter_map(|agent| agent.trace_secret())
            .collect();
        let traced = self.trace.open(&owner, &self.name, &secrets)?;
        match traced {
            Some(t) => {
                let tracer = t.tracer.clone();
                tracer.in_scope(self.build_in(owner, Some(t))).await
            }
            None => self.build_in(owner, None).await,
        }
    }

    async fn build_in(
        mut self,
        owner: String,
        traced: Option<crate::trace::Traced>,
    ) -> Result<BuiltGraph, KitError> {
        self.apply_private(false);
        #[cfg(feature = "local")]
        {
            let mut loads = crate::local::Loads::new();
            for agent in self.agents_mut() {
                let loaded = agent.clone().load_local(&mut loads).await?;
                *agent = loaded;
            }
        }
        let fail = |m: String| KitError::config(&owner, m);
        if self.retries > MAX_GRAPH_RETRIES {
            return Err(fail(format!(
                "retries must be at most {MAX_GRAPH_RETRIES}, got {}",
                self.retries
            )));
        }
        let pattern = self.pattern.take();
        if let Some(m) = pattern
            .as_ref()
            .and_then(|_| crate::patterns::mixed_privacy(&self))
        {
            return Err(fail(m));
        }
        let (order, reads, lasts, topo) = if let Some(p) = &pattern {
            let order: Vec<String> = self.nodes.iter().map(|(id, _)| id.clone()).collect();
            let reads = order.iter().map(|id| (id.clone(), Vec::new())).collect();
            (order, reads, vec![p.answer.to_string()], None)
        } else if self.parts.is_empty() && !self.has_sub() {
            let order = self.chain().map_err(fail)?;
            let reads: BTreeMap<String, Vec<String>> = (0..order.len())
                .map(|i| (order[i].clone(), vec![feeder(&order, i).to_string()]))
                .collect();
            let last = order.last().expect("chain has a node").clone();
            (order, reads, vec![last], None)
        } else {
            self.link_chain();
            let topo = self.topology().map_err(fail)?;
            let order = topo.steps.clone();
            (order, topo.reads.clone(), topo.lasts.clone(), Some(topo))
        };
        let mut flows = BTreeMap::new();
        if let Some(topo) = &topo {
            self.embed_subs(&owner, topo, &mut flows)?;
        }
        let laws = Laws::check(&owner, &self.law_paths, &self.inline_laws, self.auto_laws)?;
        let (names, outputs) = self.persona_names(&order)?;
        let flow = match (&pattern, &topo) {
            (Some(p), _) => {
                let table = p.flow_table(&owner, &self.name, self.retries)?;
                let text = toml::to_string(&table)
                    .map_err(|e| fail(format!("pattern flow does not serialize: {e}")))?;
                Some(Flow::parse(&owner, &text)?)
            }
            (None, Some(topo)) => Some(self.flow(topo)?),
            (None, None) => None,
        };
        let workflow = match &flow {
            Some(flow) => flow.workflow().clone(),
            None => self.workflow(&order, &names, &outputs)?,
        };
        let (opened, durable_ledger, _, _, queue) = self.storage.open().await?;
        let ledger: Arc<dyn UsageLedger> = self
            .ledger
            .clone()
            .unwrap_or_else(|| Arc::new(InMemoryLedger::default()));
        let route_ledger = self
            .ledger
            .clone()
            .or(durable_ledger)
            .unwrap_or_else(|| ledger.clone());
        let mut reg = Reg {
            owner: &owner,
            registry: ToolRegistry::new(),
            agent_io: SimpleIo::new(ToolRegistry::new()),
            files: HashMap::new(),
            keys: HashMap::new(),
            evals: HashMap::new(),
            route_ledger,
        };
        self.register(&mut reg, &order, &reads, topo.as_ref())?;
        let Reg {
            registry,
            mut agent_io,
            files,
            ..
        } = reg;
        agent_io.tools = registry;
        agent_io.events = self.events.clone().unwrap_or_else(|| Arc::new(Discard));
        agent_io.ledger = ledger;
        let agent_io: Arc<dyn AgentIo> = Arc::new(agent_io);
        let loader = PersonaLoader::new(vec![Arc::new(MemorySource::new("graph", files))]);
        let io = KitIo::new(SimpleGraphIo::new(agent_io, loader), flows, opened.clone());
        start(
            &workflow,
            flow.as_ref(),
            input_state("build check"),
            self.limits.clone(),
            &io,
        )
        .await?;
        let durable = opened.is_some();
        let store = opened.unwrap_or_else(|| Arc::new(InMemCheckpoints::with_history()));
        Ok(BuiltGraph {
            inner: Arc::new(Inner {
                owner,
                workflow,
                flow,
                io,
                limits: self.limits,
                store,
                durable,
                lasts,
                laws,
                tasks: pattern.is_some_and(|p| p.tasks),
                trace: traced,
                busy: std::sync::Mutex::new(std::collections::BTreeSet::new()),
                queue,
                lease_ms: self.lease_ms,
            }),
        })
    }

    /// Builds the graph and runs it once on `input`, returning the last
    /// node's output.
    ///
    /// # Errors
    ///
    /// Fails as [`build`](Self::build) does, then as [`BuiltGraph::run`].
    pub async fn run(self, input: impl Into<String>) -> Result<Value, KitError> {
        self.build().await?.run(input).await
    }

    /// Builds the graph and runs it once on `input`, returning the full
    /// report.
    ///
    /// # Errors
    ///
    /// Fails as [`build`](Self::build) does, then as
    /// [`BuiltGraph::run_with`].
    pub async fn run_with(self, input: impl Into<String>) -> Result<GraphReport, KitError> {
        self.build().await?.run_with(input).await
    }

    pub(crate) fn node(&self, id: &str) -> &Node {
        let found = self.nodes.iter().find(|(n, _)| n == id);
        &found.expect("chain ids come from the nodes").1
    }

    pub(crate) fn ids(&self) -> Result<Vec<&str>, String> {
        if self.nodes.is_empty() {
            return Err("needs at least one node".into());
        }
        if self.nodes.len() > MAX_NODES {
            return Err(format!(
                "takes at most {MAX_NODES} nodes, got {}",
                self.nodes.len()
            ));
        }
        let mut ids: Vec<&str> = Vec::with_capacity(self.nodes.len());
        for (id, _) in &self.nodes {
            if id == INPUT || id == END {
                return Err(format!("node id `{id}` is reserved"));
            }
            if ids.contains(&id.as_str()) {
                return Err(format!("duplicate node id `{id}`"));
            }
            ids.push(id);
        }
        Ok(ids)
    }

    fn chain(&self) -> Result<Vec<String>, String> {
        let ids = self.ids()?;
        if self.edges.is_empty() {
            return Ok(ids.iter().map(|s| s.to_string()).collect());
        }
        for (from, to) in &self.edges {
            if let Some(unknown) = [from, to].into_iter().find(|n| !ids.contains(&n.as_str())) {
                return Err(format!("edge names unknown node `{unknown}`"));
            }
        }
        let count = |pick: &dyn Fn(&(String, String)) -> &str, id: &str| {
            self.edges.iter().filter(|e| pick(e) == id).count()
        };
        for id in &ids {
            if count(&|e| e.0.as_str(), id) > 1 {
                return Err(format!(
                    "node `{id}` has two outgoing edges; fan-out needs workflow TOML"
                ));
            }
            if count(&|e| e.1.as_str(), id) > 1 {
                return Err(format!(
                    "node `{id}` has two incoming edges; joins need workflow TOML"
                ));
            }
        }
        let Some(start) = ids.iter().find(|id| count(&|e| e.1.as_str(), id) == 0) else {
            return Err("edges form a cycle".into());
        };
        let mut order = vec![start.to_string()];
        while order.len() <= ids.len() {
            let last = order.last().expect("order starts non-empty");
            let Some((_, next)) = self.edges.iter().find(|(from, _)| from == last) else {
                break;
            };
            if order.contains(next) {
                return Err("edges form a cycle".into());
            }
            order.push(next.clone());
        }
        if let Some(lone) = ids.iter().find(|id| !order.iter().any(|o| o == *id)) {
            return Err(format!("node `{lone}` is not on the chain"));
        }
        assert_eq!(order.len(), ids.len());
        Ok(order)
    }

    pub(crate) fn persona_names(&self, order: &[String]) -> Result<(Names, Outputs), KitError> {
        let mut names = HashMap::with_capacity(order.len());
        let mut outputs = HashMap::new();
        for id in order {
            if let Node::Agent(agent) = self.node(id) {
                let (name, output) = agent.persona_identity()?;
                names.insert(id.clone(), name);
                if let Some(output) = output.as_ref().and_then(object_type) {
                    outputs.insert(id.clone(), output);
                }
            }
        }
        assert!(names.len() <= order.len());
        assert!(outputs.keys().all(|id| names.contains_key(id)));
        Ok((names, outputs))
    }

    fn workflow(
        &self,
        order: &[String],
        names: &Names,
        outputs: &Outputs,
    ) -> Result<Workflow, KitError> {
        let mut state = toml::Table::new();
        state.insert(INPUT.into(), Toml::String("string".into()));
        let mut nodes = Vec::with_capacity(order.len() + 1);
        for (i, id) in order.iter().enumerate() {
            let kind = outputs.get(id).map_or("string", String::as_str);
            state.insert(id.clone(), Toml::String(kind.into()));
            let mut node = toml::Table::new();
            node.insert("id".into(), Toml::String(id.clone()));
            match self.node(id) {
                Node::Agent(_) => {
                    node.insert("kind".into(), Toml::String("agent".into()));
                    let name = names.get(id).expect("every agent node has a persona name");
                    node.insert("persona".into(), Toml::String(name.clone()));
                }
                Node::Step(_) => {
                    node.insert("kind".into(), Toml::String("tool".into()));
                    node.insert("tool".into(), Toml::String(step_name(id)));
                }
                Node::Sub(_) => unreachable!("a graph with a subgraph builds a flow"),
            }
            let reads = vec![Toml::String(feeder(order, i).to_string())];
            node.insert("reads".into(), Toml::Array(reads));
            node.insert("writes".into(), Toml::String(id.clone()));
            nodes.push(Toml::Table(node));
        }
        let mut end = toml::Table::new();
        end.insert("id".into(), Toml::String(END.into()));
        end.insert("kind".into(), Toml::String("end".into()));
        nodes.push(Toml::Table(end));
        let mut edges = Vec::with_capacity(order.len());
        for (i, from) in order.iter().enumerate() {
            let to = order.get(i + 1).map_or(END, String::as_str);
            let mut edge = toml::Table::new();
            edge.insert("from".into(), Toml::String(from.clone()));
            edge.insert("to".into(), Toml::String(to.to_string()));
            edges.push(Toml::Table(edge));
        }
        let table = self.file_table(&order[0], state, nodes, edges);
        let text = toml::to_string(&table).map_err(|e| {
            KitError::config(
                &format!("graph:{}", self.name),
                format!("workflow does not serialize: {e}"),
            )
        })?;
        Ok(Workflow::parse(&format!("graph:{}", self.name), &text)?)
    }
}

impl Graph {
    /// Builds the top-level TOML table of the graph file: name, `start`,
    /// step and retry caps, and the given state, nodes and edges.
    /// Shared by the chain workflow and the flow. Returns the table.
    pub(crate) fn file_table(
        &self,
        start: &str,
        state: toml::Table,
        nodes: Vec<Toml>,
        edges: Vec<Toml>,
    ) -> toml::Table {
        let mut table = toml::Table::new();
        table.insert("name".into(), Toml::String(self.name.clone()));
        table.insert("start".into(), Toml::String(start.to_string()));
        if let Some(steps) = self.max_steps {
            table.insert("max_steps".into(), Toml::Integer(i64::from(steps)));
        }
        table.insert("max_retries".into(), Toml::Integer(i64::from(self.retries)));
        table.insert("state".into(), Toml::Table(state));
        table.insert("nodes".into(), Toml::Array(nodes));
        table.insert("edges".into(), Toml::Array(edges));
        table
    }
}

/// Starts a run of `flow` when the graph has parts, else of `workflow`
/// exactly as 0.2 did, so a chain run keeps its checkpoint format.
/// Returns the new run or the setup error.
async fn start(
    workflow: &Workflow,
    flow: Option<&Flow>,
    input: Map<String, Value>,
    limits: Limits,
    io: &dyn GraphIo,
) -> Result<GraphRun, troupekit_graph::GraphError> {
    match flow {
        Some(flow) => GraphRun::start(flow.clone(), input, limits, io).await,
        None => GraphRun::new(workflow.clone(), input, limits, io).await,
    }
}

/// What `register` fills while it walks a graph and its subgraphs: the
/// shared tool registry and agent io, persona files, agent keys by name
/// and evals by name, all checked for clashes. Built once per `build`.
struct Reg<'a> {
    owner: &'a str,
    registry: ToolRegistry,
    agent_io: SimpleIo,
    files: HashMap<String, String>,
    keys: HashMap<String, (String, &'a Agent)>,
    evals: HashMap<String, EvalFn>,
    route_ledger: Arc<dyn UsageLedger>,
}

impl Graph {
    /// Registers every node of this graph in `reg` in `order`: agents with
    /// their tools, evals and persona files, steps under this graph's tool
    /// prefix checked against what feeds them (`reads`), map items steps
    /// and each subgraph's nodes in turn. Returns the first clash found.
    fn register<'a>(
        &'a self,
        reg: &mut Reg<'a>,
        order: &[String],
        reads: &BTreeMap<String, Vec<String>>,
        topo: Option<&Topology>,
    ) -> Result<(), KitError> {
        let owner = reg.owner;
        let fail = |m: String| KitError::config(owner, m);
        let (names, outputs) = self.persona_names(order)?;
        let lists: Vec<String> = topo.map(lists_of).unwrap_or_default();
        let body_of: HashMap<&str, &str> = topo
            .iter()
            .flat_map(|t| t.maps.iter().map(|(m, b)| (b.body.as_str(), m.as_str())))
            .collect();
        if let Some(topo) = topo {
            for (map, m) in &topo.maps {
                let name = format!("{}{}", self.tool_prefix(), crate::flow::items_tool(map));
                reg.registry
                    .register(Arc::new(ItemsTool::new(name, map, &m.feeder)))?;
            }
        }
        for id in order {
            let feeds = &reads[id];
            let lists: &[String] = if body_of.contains_key(id.as_str()) {
                &[]
            } else {
                &lists
            };
            match self.node(id) {
                Node::Agent(agent) => {
                    if let Some(what) = agent.graph_conflict() {
                        return Err(fail(format!("agent node `{id}` sets its own {what}")));
                    }
                    let name = &names[id];
                    let key = match reg.keys.get(name) {
                        Some((key, first)) if first.same_model(agent) => key.clone(),
                        Some(_) => {
                            return Err(fail(format!("two different agents are named `{name}`")));
                        }
                        None => {
                            let key = format!("agent-{}", reg.keys.len());
                            reg.keys.insert(name.clone(), (key.clone(), agent));
                            key
                        }
                    };
                    let prepared = agent.prepare(Some(&key), &reg.route_ledger)?;
                    if prepared.persona.name != *name {
                        return Err(fail(format!(
                            "agent node `{id}` persona name changed from `{name}` to `{}` during build",
                            prepared.persona.name
                        )));
                    }
                    let shown = format!("{}.toml", prepared.persona.name);
                    if troupekit_agent::persona::trace_spec(&shown, &prepared.persona_text)
                        .map_err(|e| fail(e.to_string()))?
                        .is_some()
                    {
                        return Err(fail(format!(
                            "agent node `{id}` turns on tracing in its persona; drop its trace keys and set tracing on the graph"
                        )));
                    }
                    for tool in &prepared.tools {
                        share(&mut reg.registry, tool.clone()).map_err(fail)?;
                    }
                    reg.agent_io.models.entry(key).or_insert(prepared.handle);
                    for (eval, f) in prepared.eval_fns {
                        match reg.evals.get(&eval) {
                            Some(first) if Arc::ptr_eq(first, &f) => {}
                            Some(_) => {
                                return Err(fail(format!(
                                    "eval `{eval}` has two different callbacks; pass one shared EvalFn"
                                )));
                            }
                            None => {
                                reg.agent_io.evals.register(&eval, f.clone())?;
                                reg.evals.insert(eval, f);
                            }
                        }
                    }
                    let file = format!("{}.toml", prepared.persona.name);
                    match reg.files.get(&file) {
                        Some(text) if *text != prepared.persona_text => {
                            return Err(fail(format!(
                                "two different agents are named `{}`",
                                prepared.persona.name
                            )));
                        }
                        Some(_) => {}
                        None => {
                            reg.files.insert(file, prepared.persona_text);
                        }
                    }
                }
                Node::Step(tool) => {
                    if let Some(feeder) = feeds.iter().find(|f| outputs.contains_key(f.as_str())) {
                        return Err(fail(format!(
                            "step `{id}` is fed by agent node `{feeder}`, which has typed \
                             output; steps take text, so feed it from an agent without [output]"
                        )));
                    }
                    let args = arg_names(tool.spec());
                    let (mut got, mut want) = (args.clone(), feeds.clone());
                    got.sort();
                    want.sort();
                    if got != want {
                        return Err(fail(format!(
                            "step `{id}` takes ({}) but is fed by ({}); name its arguments after the nodes that feed it",
                            args.join(", "),
                            feeds.join(", ")
                        )));
                    }
                    let schema = |f: &str| &tool.spec().schema["properties"][f];
                    if let Some(feeder) = feeds
                        .iter()
                        .find(|f| lists.contains(f) && !takes_list(schema(f)))
                    {
                        return Err(fail(format!(
                            "step `{id}` argument `{feeder}` must accept a list; an append join passes a list"
                        )));
                    }
                    if let Some(feeder) = feeds
                        .iter()
                        .find(|f| !lists.contains(f) && !takes_text(schema(f)))
                    {
                        return Err(fail(format!(
                            "step `{id}` argument `{feeder}` must accept a string; every graph node is fed text"
                        )));
                    }
                    let dropped = |f: &String| topo.is_some_and(|t| t.nullable.contains(f));
                    if let Some(feeder) = feeds
                        .iter()
                        .find(|f| dropped(f) && !takes_type(schema(f), "null"))
                    {
                        return Err(fail(format!(
                            "step `{id}` argument `{feeder}` must take an Option; an any-join may drop it, and an untracked node is null after resume"
                        )));
                    }
                    let name = format!("{}{}", self.tool_prefix(), step_name(id));
                    let step = match body_of.get(id.as_str()) {
                        Some(map) => {
                            StepTool::renamed(name, tool.clone(), map, &format!("{map}__item"))
                        }
                        None => StepTool::new(name, tool.clone()),
                    };
                    reg.registry.register(Arc::new(step))?;
                }
                Node::Sub(sub) => {
                    let topo = sub
                        .topo
                        .as_ref()
                        .expect("build embeds every subgraph first");
                    if sub.feed != INPUT {
                        let name = format!("{}{}", sub.graph.tool_prefix(), INPUT);
                        reg.registry
                            .register(Arc::new(InputTool::new(name, &sub.feed)))?;
                    }
                    sub.graph
                        .register(reg, &topo.steps, &topo.reads, Some(topo))?;
                }
            }
        }
        Ok(())
    }

    /// Returns the prefix of every tool this graph registers: empty for
    /// the built graph, `<path>__` for a subgraph, so a child's steps never
    /// clash with the parent's. Read only.
    pub(crate) fn tool_prefix(&self) -> String {
        if self.path.is_empty() {
            String::new()
        } else {
            format!("{}__", self.path)
        }
    }

    /// Names the first setting a subgraph would drop: its own storage,
    /// limits, ledger, laws or tracing, which only the outer graph applies.
    /// Returns `None` when the child sets none of them.
    pub(crate) fn dropped(&self) -> Option<&'static str> {
        if !self.storage.is_memory() {
            Some("storage")
        } else if self.limits != Limits::default() {
            Some("limits")
        } else if self.ledger.is_some() {
            Some("ledger")
        } else if !self.law_paths.is_empty() || !self.inline_laws.is_empty() {
            Some("laws")
        } else if self.trace.is_on() {
            Some("tracing")
        } else {
            None
        }
    }

    /// Returns how often a transient failure is retried per run.
    /// Set by `retries`; 3 by default.
    /// Read only.
    pub(crate) fn retry_budget(&self) -> u32 {
        self.retries
    }

    pub(crate) fn has_sub(&self) -> bool {
        self.nodes.iter().any(|(_, n)| matches!(n, Node::Sub(_)))
    }

    /// Chains the nodes of a graph with no parts and no edges in the order
    /// they were added, so a chain holding a subgraph builds as a flow.
    /// Other graphs are left as they are.
    pub(crate) fn link_chain(&mut self) {
        if self.parts.is_empty() && self.edges.is_empty() {
            let ids: Vec<String> = self.nodes.iter().map(|(id, _)| id.clone()).collect();
            self.edges = ids
                .windows(2)
                .map(|w| (w[0].clone(), w[1].clone()))
                .collect();
        }
    }

    /// Marks every agent of this graph and its subgraphs private when this
    /// graph, a graph around it (`outer`) or its own subgraph says so.
    /// Changes the agents' routes only.
    fn apply_private(&mut self, outer: bool) {
        let on = outer || self.private;
        for (_, node) in &mut self.nodes {
            match node {
                Node::Agent(agent) if on => agent.route.private = true,
                Node::Sub(sub) => sub.graph.apply_private(on),
                _ => {}
            }
        }
    }

    /// Returns every agent of this graph and its subgraphs, in node order.
    /// Read only.
    fn agents(&self) -> Vec<&Agent> {
        let mut out = Vec::new();
        for (_, node) in &self.nodes {
            match node {
                Node::Agent(agent) => out.push(agent.as_ref()),
                Node::Sub(sub) => out.extend(sub.graph.agents()),
                Node::Step(_) => {}
            }
        }
        out
    }

    #[cfg(feature = "local")]
    fn agents_mut(&mut self) -> Vec<&mut Agent> {
        let mut out = Vec::new();
        for (_, node) in &mut self.nodes {
            match node {
                Node::Agent(agent) => out.push(agent.as_mut()),
                Node::Sub(sub) => out.extend(sub.graph.agents_mut()),
                Node::Step(_) => {}
            }
        }
        out
    }
}

/// The graph io of a built graph: the simple io its nodes run on, the
/// flows of its subgraphs by name, which the engine loads for subflow
/// nodes, and the durable store delegated members checkpoint to, so a
/// member resumes after a restart instead of paying again. Every other
/// call goes to the simple io unchanged.
#[derive(Clone)]
pub(crate) struct KitIo {
    pub(crate) base: Arc<SimpleGraphIo>,
    flows: Arc<BTreeMap<String, Flow>>,
    store: Option<Arc<dyn CheckpointStore>>,
}

impl KitIo {
    /// Builds the io over `base`, the subflows `flows` and the durable
    /// `store`, `None` when the graph or team keeps no durable runs.
    /// Output: the io.
    pub(crate) fn new(
        base: SimpleGraphIo,
        flows: BTreeMap<String, Flow>,
        store: Option<Arc<dyn CheckpointStore>>,
    ) -> KitIo {
        KitIo {
            base: Arc::new(base),
            flows: Arc::new(flows),
            store,
        }
    }

    /// Returns this io with its members' store behind `keeper`, the lease
    /// of the run they step under, so a member never saves after that run
    /// was lost. Output: the io for one held run.
    pub(crate) fn kept(&self, keeper: Option<LeaseKeeper>) -> KitIo {
        let store = self.store.clone().map(|store| kept_store(store, keeper));
        KitIo {
            store,
            ..self.clone()
        }
    }
}

/// Saves `run`'s checkpoint to `store`, then drops the branch writes
/// below the lowest step the saved run still reads, and the writes of the
/// child runs it settles. Input: a run between steps. Output: the error.
pub(crate) async fn keep_run(store: &dyn CheckpointStore, run: &GraphRun) -> Result<(), KitError> {
    store.save(run.checkpoint()).await?;
    let _dropped = store
        .drop_branch_writes(run.run_id(), run.kept_writes_from())
        .await?;
    for (child, below) in run.child_writes() {
        let _dropped = store.drop_branch_writes(child, below).await?;
    }
    Ok(())
}

#[async_trait]
impl GraphIo for KitIo {
    fn agent(&self) -> &dyn AgentIo {
        self.base.agent()
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.base.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.base.conditions()
    }

    fn agent_arc(&self) -> Option<Arc<dyn AgentIo>> {
        self.base.agent_arc()
    }

    fn checkpoints(&self) -> Option<Arc<dyn CheckpointStore>> {
        self.store.clone().or_else(|| self.base.checkpoints())
    }

    fn allow_model(&self, node: &str, persona: &Persona, selector: &str) -> Result<(), String> {
        self.base.allow_model(node, persona, selector)
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        match self.flows.get(name) {
            Some(flow) => Ok(flow.clone()),
            None => self.base.flow(name).await,
        }
    }

    async fn persona_trace(&self, name: &str) -> Option<TraceSpec> {
        self.base.persona_trace(name).await
    }
}

impl fmt::Debug for Graph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<&str> = self.nodes.iter().map(|(id, _)| id.as_str()).collect();
        f.debug_struct("Graph")
            .field("name", &self.name)
            .field("nodes", &ids)
            .field("edges", &self.edges)
            .field("storage", &self.storage)
            .field("retries", &self.retries)
            .field("ledger", &self.ledger.is_some())
            .field("private", &self.private)
            .finish_non_exhaustive()
    }
}

/// The result of one finished graph run: the last node's output, the
/// whole state, usage, steps and the run id.
/// Read it through the getters.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct GraphReport {
    output: Value,
    state: Map<String, Value>,
    usage: Usage,
    steps: u64,
    run_id: RunId,
    trace_path: Option<PathBuf>,
}

impl GraphReport {
    /// Returns the last node's output, the answer of the graph.
    /// A string for text nodes.
    /// The same value `run` returns.
    pub fn output(&self) -> &Value {
        &self.output
    }

    /// Returns the final state: `input` plus one entry per node id.
    /// Each value is that node's output.
    /// Read only.
    pub fn state(&self) -> &Map<String, Value> {
        &self.state
    }

    /// Returns the tokens and cost every agent node used, summed.
    /// Cost is in millionths of a US dollar.
    /// Tool nodes add nothing.
    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// Returns how many graph steps the run took.
    /// Bounded by the workflow's `max_steps`.
    /// At least one.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// Returns the id of the run, for `resume` and logs.
    /// Unique per run.
    /// Stable across checkpoints.
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Returns the trace file this run was written to.
    /// `None` when tracing is off or goes to a custom sink.
    /// Every run of one built graph shares the file.
    pub fn trace_path(&self) -> Option<&Path> {
        self.trace_path.as_deref()
    }
}

/// A graph that passed every `build` check, ready to run many times.
/// Cheap to clone and safe to share across tasks; with memory storage
/// every run's checkpoints stay until the last clone is dropped.
#[derive(Clone)]
pub struct BuiltGraph {
    inner: Arc<Inner>,
}

struct Inner {
    owner: String,
    workflow: Workflow,
    flow: Option<Flow>,
    io: KitIo,
    limits: Limits,
    store: Arc<dyn CheckpointStore>,
    durable: bool,
    lasts: Vec<String>,
    laws: Laws,
    tasks: bool,
    trace: Option<crate::trace::Traced>,
    busy: std::sync::Mutex<std::collections::BTreeSet<RunId>>,
    queue: Option<Arc<dyn JobQueue>>,
    lease_ms: i64,
}

/// Holds run `run_id` as stepped or edited by one call of this graph in
/// this process; dropping it lets the next call take the run.
pub(crate) struct Busy {
    inner: Arc<Inner>,
    run_id: RunId,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut busy = self.inner.busy.lock().unwrap_or_else(|p| p.into_inner());
        let held = busy.remove(&self.run_id);
        assert!(held, "a busy run is in the set until its guard drops");
    }
}

impl BuiltGraph {
    /// Takes run `run_id` for one step loop or edit in this process, so an
    /// edit never saves over a step in flight and drops its kept branch
    /// writes. Output: the guard, or `Config` while another call holds it.
    pub(crate) fn busy(&self, run_id: RunId) -> Result<Busy, KitError> {
        let mut busy = self.inner.busy.lock().unwrap_or_else(|p| p.into_inner());
        if !busy.insert(run_id) {
            return Err(self.in_flight(run_id));
        }
        Ok(Busy {
            inner: self.inner.clone(),
            run_id,
        })
    }

    /// Takes run `run_id` for one edit: the process-wide claim the step
    /// loops hold, so no build of any graph in this process steps it
    /// meanwhile, then this graph's busy set. Output: the guards, which
    /// drop busy first, or `Config` while any caller steps or edits it.
    pub(crate) fn hold_for_edit(&self, run_id: RunId) -> Result<(Busy, Claim), KitError> {
        let Some(claim) = Claim::try_take(run_id) else {
            return Err(self.in_flight(run_id));
        };
        let busy = self.busy(run_id)?;
        Ok((busy, claim))
    }

    /// The error for run `run_id` taken by another call in this process.
    fn in_flight(&self, run_id: RunId) -> KitError {
        KitError::config(
            &self.inner.owner,
            format!("run {run_id} is in flight in this process; wait for it or cancel it first"),
        )
    }

    /// Returns the trace file this graph writes, one root span per run.
    /// `None` when tracing is off or goes to a custom sink.
    /// The file is created at `build`.
    pub fn trace_path(&self) -> Option<&Path> {
        crate::trace::path_of(&self.inner.trace)
    }

    async fn traced<T>(
        &self,
        run_id: Option<RunId>,
        work: impl Future<Output = Result<T, KitError>>,
        id_of: impl Fn(&T) -> RunId,
    ) -> Result<T, KitError> {
        let owner = self.inner.workflow.name.as_str();
        let traced = self.inner.trace.as_ref();
        root_span(
            traced,
            Trace::Graphs,
            "graph.run",
            owner,
            run_id,
            work,
            id_of,
        )
        .await
    }

    /// Runs the graph once on `input` and returns the last node's output.
    ///
    /// Transient failures are retried by the graph engine. Dropping the
    /// future stops the run after the node in flight.
    ///
    /// # Errors
    ///
    /// - [`KitError::Graph`] when the run cannot start.
    /// - [`KitError::Failed`] or [`KitError::HostFailed`] when the run
    ///   failed or did not finish within its step cap, and
    ///   [`KitError::Paused`] when it waits on something.
    /// - [`KitError::InRun`] when a checkpoint save failed; it names the
    ///   run so it can be resumed.
    pub async fn run(&self, input: impl Into<String>) -> Result<Value, KitError> {
        Ok(self.run_with(input).await?.output)
    }

    /// Runs the graph once on `input` and returns the full report.
    ///
    /// The run id in the report works with [`resume`](Self::resume).
    ///
    /// # Errors
    ///
    /// Same as [`run`](Self::run).
    pub async fn run_with(&self, input: impl Into<String>) -> Result<GraphReport, KitError> {
        let input = input.into();
        self.traced(None, self.run_untraced(input), GraphReport::run_id)
            .await
    }

    async fn run_untraced(&self, input: String) -> Result<GraphReport, KitError> {
        let inner = &self.inner;
        let run = start(
            &inner.workflow,
            inner.flow.as_ref(),
            input_state(&input),
            inner.limits.clone(),
            &inner.io,
        )
        .await?;
        let claim = Claim::wait(run.run_id()).await;
        let busy = self.busy(run.run_id())?;
        let graph = self.clone();
        detached(claim, move |stop| async move {
            let lessor = graph.clone();
            lessor
                .with_lease(run.run_id(), move |keeper| async move {
                    let mut run = run;
                    let io = graph.inner.io.kept(keeper.clone());
                    graph.finish(&io, &mut run, &stop, busy, keeper).await
                })
                .await
        })
        .await
    }

    /// Continues graph run `run_id` from its latest checkpoint and its kept
    /// branch writes, and returns the last node's output; a finished run
    /// returns it again. Needs a run this graph's storage kept and this
    /// same workflow started; memory storage keeps runs of this graph only.
    /// Limits become the stricter of the run's and this graph's. Waits while
    /// another call in this process steps the run.
    pub async fn resume(&self, run_id: RunId) -> Result<Value, KitError> {
        self.traced(Some(run_id), self.resume_untraced(run_id), |_| run_id)
            .await
    }

    async fn resume_untraced(&self, run_id: RunId) -> Result<Value, KitError> {
        let claim = Claim::wait(run_id).await;
        let busy = self.busy(run_id)?;
        let graph = self.clone();
        let report = detached(claim, move |stop| async move {
            let lessor = graph.clone();
            lessor
                .with_lease(run_id, move |keeper| async move {
                    let mut run = graph.load(run_id).await?;
                    let io = graph.inner.io.kept(keeper.clone());
                    graph.finish(&io, &mut run, &stop, busy, keeper).await
                })
                .await
        })
        .await?;
        Ok(report.output)
    }

    /// Answers human node `node` of paused run `run_id` with `value` (a
    /// bool for an approval, a route label for a question), keeps it and
    /// continues the run. Returns the output like `resume`; an answer that
    /// does not fit returns the graph error. Needs a run `resume` can load.
    pub async fn answer(&self, run_id: RunId, node: &str, value: Value) -> Result<Value, KitError> {
        self.traced(
            Some(run_id),
            self.answer_untraced(run_id, None, node, value),
            |_| run_id,
        )
        .await
    }

    /// Answers human node `node` of the child run reached by `path` in
    /// paused run `run_id`, as [`answer`](Self::answer) does, for the case
    /// where two child runs wait at the same node id. Take `path` and
    /// `node` from the [`HumanAsk`](troupekit_graph::HumanAsk) of the
    /// run's `pending_human`; an empty `path` is the run's own node.
    ///
    /// # Errors
    ///
    /// Returns the graph error when no branch waits at `node` on `path`
    /// (an answer is never routed to another path), the answer does not
    /// fit the node, or the run is finished; and `Config` for a run
    /// `resume` cannot load.
    pub async fn answer_at(
        &self,
        run_id: RunId,
        path: &[ChildStep],
        node: &str,
        value: Value,
    ) -> Result<Value, KitError> {
        self.traced(
            Some(run_id),
            self.answer_untraced(run_id, Some(path.to_vec()), node, value),
            |_| run_id,
        )
        .await
    }

    async fn answer_untraced(
        &self,
        run_id: RunId,
        path: Option<Vec<ChildStep>>,
        node: &str,
        value: Value,
    ) -> Result<Value, KitError> {
        let claim = Claim::wait(run_id).await;
        let busy = self.busy(run_id)?;
        let node = node.to_string();
        let graph = self.clone();
        let report = detached(claim, move |stop| async move {
            let lessor = graph.clone();
            lessor
                .with_lease(run_id, move |keeper| async move {
                    let mut run = graph.load(run_id).await?;
                    match &path {
                        Some(path) => run.resume_at(path, &node, value)?,
                        None => run.resume(&node, value)?,
                    }
                    graph.keep_held(&run, keeper.as_ref()).await?;
                    let io = graph.inner.io.kept(keeper.clone());
                    graph.finish(&io, &mut run, &stop, busy, keeper).await
                })
                .await
        })
        .await?;
        Ok(report.output)
    }

    /// Loads run `run_id` from this graph's store with `GraphRun::restore`,
    /// so its kept branch writes apply on the next step, and tightens its
    /// limits to the stricter of the run's and this graph's. Returns
    /// `Config` for an unknown run or one another workflow started.
    pub(crate) async fn load(&self, run_id: RunId) -> Result<GraphRun, KitError> {
        let inner = &self.inner;
        if inner.store.latest(run_id).await?.is_none() {
            return Err(KitError::config(
                &inner.owner,
                format!("no checkpoint for run {run_id}"),
            ));
        }
        let mut run = GraphRun::restore(inner.store.as_ref(), run_id).await?;
        if run.workflow() != &inner.workflow {
            return Err(KitError::config(
                &inner.owner,
                format!(
                    "run {run_id} was started by a different workflow; resume it with the graph that started it"
                ),
            ));
        }
        run.tighten(&inner.limits);
        assert_eq!(run.run_id(), run_id);
        Ok(run)
    }

    /// Returns the checkpoint store this graph keeps its runs in, and the
    /// owner name its `Config` errors carry. Used by the time-travel calls.
    /// Read only.
    pub(crate) fn kept_in(&self) -> (&dyn CheckpointStore, &str) {
        (self.inner.store.as_ref(), &self.inner.owner)
    }

    /// Saves `run`'s checkpoint, then drops the branch writes below the
    /// lowest step the saved run still reads, so a step bump never loses
    /// a kept branch result, and the writes of its child runs the saved
    /// state settles. Returns the store error.
    pub(crate) async fn keep(&self, run: &GraphRun) -> Result<(), KitError> {
        keep_run(self.inner.store.as_ref(), run).await
    }

    /// Keeps `run` as `keep` does once `keeper`, its job lease if any, is
    /// renewed, so a step is never saved after the lease was lost. Output:
    /// the store error, or `Conflict` for a lost lease.
    pub(crate) async fn keep_held(
        &self,
        run: &GraphRun,
        keeper: Option<&LeaseKeeper>,
    ) -> Result<(), KitError> {
        if let Some(keeper) = keeper {
            keeper.check().await?;
        }
        self.keep(run).await
    }

    /// Leases run `run_id`'s job when this graph's storage has a job queue.
    /// Output: the lease, `None` without a queue, or `Config` while another
    /// process or host worker holds it or for a queue that cannot renew.
    pub(crate) async fn hold(&self, run_id: RunId) -> Result<Option<Held>, KitError> {
        let inner = &self.inner;
        let io = inner.io.base.agent.clone();
        lease(
            &inner.owner,
            inner.queue.as_ref(),
            run_id,
            inner.lease_ms,
            io,
        )
        .await
    }

    /// Leases run `run_id` as `hold` does and runs `work`, given the
    /// lease's keeper, under `leased`. Called inside `detached`, so the
    /// lease is taken and ended on the detached task even after the caller
    /// drops. Output: `work`'s result, or the lease error.
    pub(crate) async fn with_lease<T, F>(
        &self,
        run_id: RunId,
        work: impl FnOnce(Option<LeaseKeeper>) -> F,
    ) -> Result<T, KitError>
    where
        F: std::future::Future<Output = Result<T, KitError>> + Send + 'static,
        T: Send + 'static,
    {
        let held = self.hold(run_id).await?;
        let keeper = held.as_ref().map(Held::keeper);
        leased(run_id, held, work(keeper)).await
    }

    /// Leases run `run_id`'s job as `hold` does. Output: `Some` lease, or
    /// `Some(None)` without a queue, or `None` while another holder's lease
    /// is live.
    pub(crate) async fn try_hold(&self, run_id: RunId) -> Result<Option<Option<Held>>, KitError> {
        let inner = &self.inner;
        let io = inner.io.base.agent.clone();
        try_lease(
            &inner.owner,
            inner.queue.as_ref(),
            run_id,
            inner.lease_ms,
            io,
        )
        .await
    }

    /// Returns the validated workflow this graph runs: for a chain, built
    /// by `Workflow::parse`; with parts, the outline of its flow.
    /// Read only.
    pub fn workflow(&self) -> &Workflow {
        &self.inner.workflow
    }

    /// Returns the laws checked at [`Graph::build`].
    /// Runs do not prove them yet.
    pub fn laws(&self) -> &Laws {
        &self.inner.laws
    }

    /// Steps `run` until it ends, saving after each step, under `busy`:
    /// the guard its caller took before loading or starting the run, so no
    /// edit saves a step between that load and these steps, and `keeper`,
    /// its job lease, checked before each save. Output: the report, or the
    /// run's pause, failure, cancel or lost-lease error.
    pub(crate) async fn finish(
        &self,
        io: &dyn GraphIo,
        run: &mut GraphRun,
        cancel: &Cancel,
        busy: Busy,
        keeper: Option<LeaseKeeper>,
    ) -> Result<GraphReport, KitError> {
        let inner = &self.inner;
        let run_id = run.run_id();
        let in_run = |e: KitError| KitError::in_run(run_id, e);
        let keeper = keeper.as_ref();
        assert_eq!(busy.run_id, run_id, "a run is stepped under its own guard");
        if inner
            .store
            .latest(run_id)
            .await
            .map_err(|e| in_run(e.into()))?
            .is_none()
        {
            self.keep_held(run, keeper).await.map_err(in_run)?;
        }
        run.set_stop(cancel.stop());
        let cap =
            2 * u64::from(inner.workflow.max_steps) + u64::from(inner.workflow.max_retries) + 8;
        for _ in 0..cap {
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
            }
            let before = run.steps();
            let stepped = match run.step_durable(io, inner.store.as_ref()).await {
                Ok(outcome) if run.steps() == before => Ok(outcome),
                Ok(outcome) => self.keep_held(run, keeper).await.map(|()| outcome),
                Err(e) => Err(e.into()),
            };
            let outcome = match stepped {
                Ok(outcome) => outcome,
                Err(e) => {
                    let owed = run.owed_entries();
                    let e = settle_if_lost(run_id, io.agent().ledger(), owed, e).await;
                    return Err(in_run(e));
                }
            };
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
            }
            let clock = io.agent().clock();
            if let Some(at_ms) = owed_retry_at(run, &outcome, inner.workflow.max_retries, clock)? {
                if wait_until(clock, at_ms, RETRY_WAIT_CHUNK_MS, cancel).await {
                    return Err(KitError::Cancelled { run_id });
                }
                continue;
            }
            match outcome {
                GraphOutcome::Continue => {}
                GraphOutcome::RetryAt { at_ms, .. } => {
                    if wait_until(clock, at_ms, RETRY_WAIT_CHUNK_MS, cancel).await {
                        return Err(KitError::Cancelled { run_id });
                    }
                }
                GraphOutcome::Waiting(reason) => {
                    return Err(KitError::Paused {
                        run_id: run.run_id(),
                        reason,
                    });
                }
                GraphOutcome::Failed(reason) => {
                    return Err(KitError::failed(run.run_id(), reason, run.host_failed()));
                }
                GraphOutcome::Done(state) => {
                    if inner.tasks && state.get("done") != Some(&Value::Bool(true)) {
                        return Err(KitError::Failed {
                            run_id: run.run_id(),
                            reason: "the tasks leader was not done after its last pass".into(),
                        });
                    }
                    let found = inner.lasts.iter().find_map(|l| state.get(l));
                    let Some(output) = found.cloned() else {
                        assert!(
                            inner.flow.is_some(),
                            "a finished chain run wrote its last node"
                        );
                        return Err(KitError::Failed {
                            run_id: run.run_id(),
                            reason: "the run ended before its last node: an approval was declined"
                                .into(),
                        });
                    };
                    return Ok(GraphReport {
                        output,
                        state,
                        usage: run.usage(),
                        steps: run.steps(),
                        run_id: run.run_id(),
                        trace_path: self.trace_path().map(Path::to_path_buf),
                    });
                }
            }
        }
        Err(cap_failed(run, cap))
    }
}

impl fmt::Debug for BuiltGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = &self.inner;
        f.debug_struct("BuiltGraph")
            .field("name", &inner.workflow.name)
            .field("nodes", &inner.workflow.nodes.len())
            .field("durable", &inner.durable)
            .field("laws", &inner.laws)
            .finish_non_exhaustive()
    }
}

struct StepTool {
    spec: ToolSpec,
    inner: Arc<dyn Tool>,
    rename: Option<(String, String)>,
}

impl StepTool {
    fn new(name: String, inner: Arc<dyn Tool>) -> Self {
        let spec = ToolSpec {
            name,
            ..inner.spec().clone()
        };
        StepTool {
            spec,
            inner,
            rename: None,
        }
    }

    /// Wraps a step as map body tool `name`: the engine passes the item as
    /// argument `outer`, the step names it `inner` (the map id), so the
    /// schema shows `outer` and each call renames it back. Returns the tool.
    fn renamed(name: String, inner: Arc<dyn Tool>, arg: &str, outer: &str) -> Self {
        let mut step = StepTool::new(name, inner);
        let schema = &mut step.spec.schema;
        if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut)
            && let Some(p) = props.remove(arg)
        {
            props.insert(outer.to_string(), p);
        }
        if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
            for r in required.iter_mut().filter(|r| r.as_str() == Some(arg)) {
                *r = Value::String(outer.to_string());
            }
        }
        step.rename = Some((outer.to_string(), arg.to_string()));
        step
    }
}

#[async_trait]
impl Tool for StepTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, mut args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if let (Some((outer, inner)), Some(map)) = (&self.rename, args.as_object_mut())
            && let Some(v) = map.remove(outer)
        {
            map.insert(inner.clone(), v);
        }
        let mut out = self.inner.call(args, ctx).await?;
        if out.is_error {
            return Ok(out);
        }
        out.content = Value::String(std::mem::take(&mut out.content)).to_string();
        Ok(out)
    }

    fn needs_held_room(&self) -> bool {
        self.inner.needs_held_room()
    }
}

/// The error of `run` stopped after `cap` steps without finishing:
/// `Failed` naming the cap and, while the run owes, the debt text that
/// `Retries` carries. The cap is above what an owing run can reach while
/// every retry moves its step, so the debt is named if that ever changes.
/// Output: the error.
pub(crate) fn cap_failed(run: &GraphRun, cap: u64) -> KitError {
    let mut reason = format!("did not finish within {cap} steps");
    if run.owes() {
        reason.push_str("; usage ledger: ");
        reason.push_str(&run.debt_text(run.owed_tries()));
    }
    assert!(
        !run.owes() || reason.contains("micro-USD"),
        "an owing cap error names its debt"
    );
    KitError::Failed {
        run_id: run.run_id(),
        reason,
    }
}

/// Returns when to step `run` again because `outcome` ended it while it
/// still owes a cost the ledger refused: the next step records it first.
/// `None` when the run goes on or owes nothing, so no call reports an
/// ended run while its cost is outside the ledger. Fails with `Retries`
/// once the run has owed for more than `max_retries` steps in a row,
/// naming the run and each key and amount it owes; the checkpoint keeps
/// the debt for a later resume.
pub(crate) fn owed_retry_at(
    run: &GraphRun,
    outcome: &GraphOutcome,
    max_retries: u32,
    clock: &dyn Clock,
) -> Result<Option<i64>, KitError> {
    let ended = !matches!(
        outcome,
        GraphOutcome::Continue | GraphOutcome::RetryAt { .. }
    );
    if !ended || !run.owes() {
        return Ok(None);
    }
    let tries = run.owed_tries();
    assert!(tries > 0, "an ended run that owes counted its ending step");
    if tries > max_retries {
        return Err(KitError::Retries {
            run_id: run.run_id(),
            attempts: tries,
            last_error: format!("usage ledger: {}", run.debt_text(tries)),
        });
    }
    let wait = crate::built::retry_delay(tries - 1, None);
    let wait_ms = i64::try_from(wait.as_millis()).expect("a retry wait is capped");
    Ok(Some(clock.now_ms().saturating_add(wait_ms)))
}

async fn wait_until(clock: &dyn Clock, at_ms: i64, chunk_ms: i64, cancel: &Cancel) -> bool {
    assert!(chunk_ms > 0, "a wait chunk lasts some time");
    let first = at_ms.saturating_sub(clock.now_ms());
    let rounds = first.max(0) / chunk_ms + 2;
    for _ in 0..rounds {
        let left = at_ms.saturating_sub(clock.now_ms());
        if left <= 0 {
            return false;
        }
        let ms = u64::try_from(left.min(chunk_ms)).expect("left is positive");
        if cancel.sleep(Duration::from_millis(ms)).await {
            return true;
        }
    }
    false
}

pub(crate) fn step_name(id: &str) -> String {
    format!("step__{id}")
}

fn feeder(order: &[String], i: usize) -> &str {
    if i == 0 { INPUT } else { &order[i - 1] }
}

fn input_state(text: &str) -> Map<String, Value> {
    let mut state = Map::new();
    state.insert(INPUT.into(), Value::String(text.to_string()));
    state
}

pub(crate) type Names = HashMap<String, String>;
pub(crate) type Outputs = HashMap<String, String>;

/// Writes a persona `[output]` table as one workflow state type, the
/// object form `{field: type, ..}`. Returns `None` when a field type is
/// not text, so the persona check at `prepare` reports it instead.
fn object_type(output: &toml::Table) -> Option<String> {
    let mut fields = Vec::with_capacity(output.len());
    for (field, kind) in output {
        fields.push(format!("{field}: {}", kind.as_str()?));
    }
    assert_eq!(fields.len(), output.len());
    Some(format!("{{{}}}", fields.join(", ")))
}

fn takes_list(schema: &Value) -> bool {
    takes_type(schema, "array")
}

fn takes_text(schema: &Value) -> bool {
    takes_type(schema, "string")
}

fn takes_type(schema: &Value, want: &str) -> bool {
    match schema {
        Value::Bool(any) => *any,
        Value::Object(map) => match map.get("type") {
            Some(Value::String(t)) => t == want,
            Some(Value::Array(types)) => types.iter().any(|t| t == want),
            Some(_) => false,
            None => !["$ref", "anyOf", "oneOf", "allOf", "enum", "const", "not"]
                .iter()
                .any(|k| map.contains_key(*k)),
        },
        _ => false,
    }
}

fn arg_names(spec: &ToolSpec) -> Vec<String> {
    let mut names: Vec<String> = spec.schema["properties"]
        .as_object()
        .map(|p| p.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

fn share(registry: &mut ToolRegistry, tool: Arc<dyn Tool>) -> Result<(), String> {
    let name = tool.spec().name.clone();
    match registry.get(&name) {
        Some(existing) if Arc::ptr_eq(&existing, &tool) => Ok(()),
        Some(existing) if existing.spec() == tool.spec() => Err(format!(
            "tool `{name}` has two different implementations; pass one shared tool to both agents"
        )),
        Some(_) => Err(format!(
            "tool `{name}` is registered twice with different specs"
        )),
        None => registry.register(tool).map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::wait_until;
    use troupekit_core::clock::{Clock, SystemClock};

    #[tokio::test]
    async fn retry_wait_reaches_a_deadline_past_one_chunk() {
        let clock = SystemClock;
        let at = clock.now_ms() + 25;
        wait_until(&clock, at, 10, &crate::built::Cancel::default()).await;
        assert!(clock.now_ms() >= at);
        let before = clock.now_ms();
        wait_until(&clock, before - 1_000, 10, &crate::built::Cancel::default()).await;
        assert!(clock.now_ms() - before < 10);
    }
}
