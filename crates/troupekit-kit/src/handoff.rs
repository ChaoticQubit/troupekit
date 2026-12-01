use super::{file, graph, graph_settings, strings, Pattern};
use crate::agent::Agent;
use crate::error::KitError;
use crate::graph::{BuiltGraph, Graph, GraphReport};
use serde_json::Value;
use toml::{Table, Value as Toml};

/// A handoff builder: a front agent that answers a request itself or hands
/// it to an agent its policy allows, which does the same, built into the
/// same flow a `[handoff]` pattern file compiles to. Each handoff leaves a
/// receipt by default and the number of handoffs is capped (8).
#[derive(Clone)]
pub struct Handoff {
    front: Agent,
    allow: Vec<(String, Vec<String>)>,
    agents: Vec<Agent>,
    max_handoffs: Option<u32>,
    receipts: Option<bool>,
    graph: Graph,
}

impl Handoff {
    /// Starts a handoff whose requests reach `front` first, named after
    /// it. Without `allow` the front agent hands off to no one; `build`
    /// checks the policy.
    pub fn new(front: Agent) -> Self {
        let graph = Graph::new(front.name());
        Handoff {
            front,
            allow: Vec::new(),
            agents: Vec::new(),
            max_handoffs: None,
            receipts: None,
            graph,
        }
    }

    /// Lets `from` hand a request to each agent of `to`. Every agent named
    /// joins the handoff; one agent passed twice is the same agent, and two
    /// different agents with one name fail `build`.
    pub fn allow(mut self, from: Agent, to: impl IntoIterator<Item = Agent>) -> Self {
        let to: Vec<Agent> = to.into_iter().collect();
        let names = to.iter().map(|a| a.name().to_string()).collect();
        let from_name = from.name().to_string();
        match self.allow.iter_mut().find(|(f, _)| *f == from_name) {
            Some((_, list)) => list.extend::<Vec<String>>(names),
            None => self.allow.push((from_name, names)),
        }
        self.agents.push(from);
        self.agents.extend(to);
        self
    }

    /// Caps the handoffs in one run, 1 to 100, checked at `build`; a run
    /// that tries one more fails. Defaults to 8.
    /// Returns the builder.
    pub fn max_handoffs(mut self, handoffs: u32) -> Self {
        self.max_handoffs = Some(handoffs);
        self
    }

    /// Turns the receipts off or on: with them each handoff appends who it
    /// went to and why to the `handoffs` key. Defaults to on.
    /// Returns the builder.
    pub fn receipts(mut self, on: bool) -> Self {
        self.receipts = Some(on);
        self
    }

    graph_settings!();

    /// Returns the handoff pattern this builder stands for.
    /// Its answer is the `output` key.
    /// Read only; `patterns::compile` lowers it to the handoff's flow.
    pub(crate) fn pattern(&self) -> Pattern {
        let mut handoff = Table::new();
        handoff.insert("start".into(), Toml::String(self.front.name().into()));
        if let Some(max) = self.max_handoffs {
            handoff.insert("max_handoffs".into(), Toml::Integer(i64::from(max)));
        }
        if let Some(on) = self.receipts {
            handoff.insert("receipts".into(), Toml::Boolean(on));
        }
        let mut allow = Table::new();
        for (from, to) in &self.allow {
            allow.insert(from.clone(), strings(to));
        }
        handoff.insert("allow".into(), Toml::Table(allow));
        Pattern {
            table: file(self.front.name(), "handoff", handoff),
            answer: "output",
            tasks: false,
            human: false,
            nullable: false,
        }
    }

    /// Returns the handoff as a graph: the front agent and every agent the
    /// policy names as agent nodes of the handoff's flow, with this
    /// builder's settings. Nothing is checked until `build`.
    pub(crate) fn into_graph(self) -> Graph {
        let pattern = self.pattern();
        let mut agents = vec![self.front];
        agents.extend(self.agents);
        graph(self.graph, agents, pattern)
    }

    /// Checks the policy, every agent and the storage, and returns a ready
    /// graph. Makes no model call. Fails with the first problem, naming
    /// the `handoff.*` field for a policy problem.
    pub async fn build(self) -> Result<BuiltGraph, KitError> {
        self.into_graph().build().await
    }

    /// Builds the handoff and runs it once on `input`.
    /// Returns the answer of the agent that answered.
    /// Fails like `build`, then like `BuiltGraph::run`.
    pub async fn run(self, input: impl Into<String>) -> Result<Value, KitError> {
        self.build().await?.run(input).await
    }

    /// Builds the handoff and runs it once on `input`.
    /// Returns the full report, with the receipts in its state.
    /// Fails like `build`, then like `BuiltGraph::run_with`.
    pub async fn run_with(self, input: impl Into<String>) -> Result<GraphReport, KitError> {
        self.build().await?.run_with(input).await
    }
}

impl Graph {
    /// Adds node `id` that runs `handoff` as one step of this graph: the
    /// front agent reads what feeds `id`, and the agent that answers gives
    /// the node's output. The handoff keeps no settings of its own; `build`
    /// refuses them.
    pub fn handoff(self, id: impl Into<String>, handoff: Handoff) -> Self {
        self.subgraph(id, handoff.into_graph())
    }
}
