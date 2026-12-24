use crate::error::KitError;
use crate::graph::{END, Graph, INPUT, MAX_NODES, Names, Node, step_name};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::BTreeMap as Flows;
use std::collections::{BTreeMap, BTreeSet};
use toml::Value as Toml;
use troupekit_graph::{Flow, Reducer};
use troupekit_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};

/// One flow part added by a builder method: a fan-out into parallel
/// branches, a join, a reducer on a join, a map, a human node (an approval
/// when `routes` is empty), a switch, or a defer or untracked flag on a node.
#[derive(Clone, Debug)]
pub(crate) enum Part {
    Switch {
        id: String,
        on: String,
        routes: Vec<(String, String)>,
    },
    Defer {
        id: String,
    },
    Goto {
        id: String,
        targets: Vec<String>,
    },
    Untracked {
        id: String,
    },
    Map {
        id: String,
        body: String,
    },
    Reducer {
        join: String,
        reducer: Reducer,
    },
    Human {
        id: String,
        prompt: String,
        routes: Vec<(String, String)>,
        question: bool,
    },
    Parallel {
        from: String,
        to: Vec<String>,
    },
    Join {
        id: String,
        from: Vec<String>,
        any: bool,
    },
}

/// When the node after `Graph::after` runs: `All` once every listed
/// branch arrives (`join`), `Any` as soon as the first one does
/// (`join_any`). The default is `All`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Trigger {
    #[default]
    All,
    Any,
}

/// The checked shape of a graph with parts: every node, join and human
/// node in topological order, the keys each one reads and writes, the
/// edges (each last node's edge goes to `end`), reducing joins, the keys
/// an any-join may leave unset and the answer nodes. Built by `topology`.
#[derive(Clone)]
pub(crate) struct Topology {
    pub(crate) order: Vec<String>,
    pub(crate) steps: Vec<String>,
    pub(crate) maps: BTreeMap<String, Mapped>,
    pub(crate) reads: BTreeMap<String, Vec<String>>,
    pub(crate) writes: BTreeMap<String, String>,
    pub(crate) reducers: BTreeMap<String, Reducer>,
    pub(crate) human_reads: BTreeMap<String, Vec<String>>,
    pub(crate) nullable: BTreeSet<String>,
    pub(crate) edges: Vec<(String, String)>,
    pub(crate) lasts: Vec<String>,
}

impl Topology {
    /// Returns the shape of a pattern graph: its agent nodes `ids`, each
    /// reading nothing the graph wires, with no joins, maps or human nodes.
    /// `register` reads it to register the agents in order.
    pub(crate) fn agents_only(ids: Vec<String>) -> Topology {
        assert!(!ids.is_empty(), "a pattern has at least one agent");
        let reads = ids.iter().map(|id| (id.clone(), Vec::new())).collect();
        Topology {
            order: ids.clone(),
            steps: ids,
            maps: BTreeMap::new(),
            reads,
            writes: BTreeMap::new(),
            reducers: BTreeMap::new(),
            human_reads: BTreeMap::new(),
            nullable: BTreeSet::new(),
            edges: Vec::new(),
            lasts: Vec::new(),
        }
    }
}

/// A map node's body (an agent or step node with no edges) and the one key
/// its feeder writes, which the hidden items step parses as a JSON array.
/// Held by `Topology::maps`, keyed by the map id.
#[derive(Clone)]
pub(crate) struct Mapped {
    pub(crate) body: String,
    pub(crate) feeder: String,
}

const GATE: &str = "__gate";
const ITEMS: &str = "__items";
const ITEM: &str = "__item";
const ROUTE: &str = "__route";
const MAX_ID: usize = 64;
const SUB_INPUT: &str = "sub__input";

/// A subgraph node: the child graph, and what `build` sets when it embeds
/// it: its flow name (its path), the key its answer is read from, the
/// parent key that feeds it and its checked shape. Held by `Node::Sub`.
#[derive(Clone)]
pub(crate) struct Sub {
    pub(crate) graph: Graph,
    pub(crate) flow: String,
    pub(crate) returns: String,
    pub(crate) feed: String,
    pub(crate) topo: Option<Topology>,
}

/// Returns the keys of `topo` that hold a list, not text: append joins
/// and map results. A step fed one of them takes a `Vec<String>`.
/// Read only.
pub(crate) fn lists_of(topo: &Topology) -> Vec<String> {
    topo.reducers
        .iter()
        .filter(|(_, r)| **r == Reducer::Append)
        .map(|(j, _)| j.clone())
        .chain(topo.maps.keys().cloned())
        .collect()
}

impl Graph {
    /// Fans node `from` out into the parallel branches `to`, which run in
    /// the same step. Each branch is a chain of nodes that ends at one
    /// `join`. Plain `.edge` calls never fan out. Returns the builder.
    pub fn parallel<I, S>(mut self, from: impl Into<String>, to: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let to = to.into_iter().map(Into::into).collect();
        self.parts.push(Part::Parallel {
            from: from.into(),
            to,
        });
        self
    }

    /// Adds join `id`, which waits for every branch in `from` and then
    /// continues on its one `.edge`. The node after a join reads each
    /// branch's output by its node id, in `from` order. Returns the builder.
    pub fn join<I, S>(mut self, id: impl Into<String>, from: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let from = from.into_iter().map(Into::into).collect();
        self.parts.push(Part::Join {
            id: id.into(),
            from,
            any: false,
        });
        self
    }

    /// Adds any-join `id`: the first branch in `from` to arrive continues
    /// on its one `.edge` and the others are dropped (on a tie, the branch
    /// listed first in `parallel` wins). The node after it reads each branch
    /// by node id; a dropped branch reads null, so steps take `Option`.
    pub fn join_any<I, S>(mut self, id: impl Into<String>, from: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let from = from.into_iter().map(Into::into).collect();
        self.parts.push(Part::Join {
            id: id.into(),
            from,
            any: true,
        });
        self
    }

    /// Adds join `id` over the branches `from` that fires on `trigger`:
    /// `Trigger::All` is `join`, `Trigger::Any` is `join_any`.
    /// Returns the builder.
    pub fn after<I, S>(self, id: impl Into<String>, from: I, trigger: Trigger) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        match trigger {
            Trigger::All => self.join(id, from),
            Trigger::Any => self.join_any(id, from),
        }
    }

    /// Makes the branches of join `join` write one shared key named after
    /// the join through `reducer`, in branch order: `Append` collects a
    /// list, `Last` keeps the last branch's text. The node after the join
    /// reads that one key. Returns the builder.
    pub fn reducer(mut self, join: impl Into<String>, reducer: Reducer) -> Self {
        self.parts.push(Part::Reducer {
            join: join.into(),
            reducer,
        });
        self
    }

    /// Adds map node `id`, which runs node `body` once per item of its
    /// feeder's output, read as a JSON array (non-text items as JSON text),
    /// and writes the list of results. `body` is an agent or step with no
    /// edges; a step body names its argument after `id`. Returns the builder.
    pub fn map(mut self, id: impl Into<String>, body: impl Into<String>) -> Self {
        self.parts.push(Part::Map {
            id: id.into(),
            body: body.into(),
        });
        self
    }

    /// Adds approval node `id`: the run pauses with `prompt`, and
    /// `BuiltGraph::answer(run, id, true)` continues on its one `.edge`;
    /// `false` ends the run, which then fails as declined. The node after
    /// it reads what fed the approval. Returns the builder.
    pub fn approval(mut self, id: impl Into<String>, prompt: impl Into<String>) -> Self {
        self.parts.push(Part::Human {
            id: id.into(),
            prompt: prompt.into(),
            routes: Vec::new(),
            question: false,
        });
        self
    }

    /// Adds question node `id`: the run pauses with `prompt`, and
    /// `BuiltGraph::answer(run, id, label)` continues at the target of
    /// that label in `routes`. A question has no `.edge`; each target reads
    /// what fed the question. Returns the builder.
    pub fn question<I, L, T>(
        mut self,
        id: impl Into<String>,
        prompt: impl Into<String>,
        routes: I,
    ) -> Self
    where
        I: IntoIterator<Item = (L, T)>,
        L: Into<String>,
        T: Into<String>,
    {
        let routes = routes
            .into_iter()
            .map(|(l, t)| (l.into(), t.into()))
            .collect();
        self.parts.push(Part::Human {
            id: id.into(),
            prompt: prompt.into(),
            routes,
            question: true,
        });
        self
    }

    /// Adds switch node `id`, which continues at the target of the label in
    /// `routes` equal to node `on`'s text output; no label matching is a run
    /// failure. A switch has no `.edge`; each target reads what fed the
    /// switch. Returns the builder.
    pub fn switch<I, L, T>(
        mut self,
        id: impl Into<String>,
        on: impl Into<String>,
        routes: I,
    ) -> Self
    where
        I: IntoIterator<Item = (L, T)>,
        L: Into<String>,
        T: Into<String>,
    {
        let routes = routes
            .into_iter()
            .map(|(l, t)| (l.into(), t.into()))
            .collect();
        self.parts.push(Part::Switch {
            id: id.into(),
            on: on.into(),
            routes,
        });
        self
    }

    /// Adds agent node `id` that picks the next node itself: its reply names
    /// one of `targets`, which the run enters next. It writes no output and
    /// takes no `.edge`; each target reads what fed it. Targets come later
    /// in the graph. Returns the builder.
    pub fn goto<I, S>(
        mut self,
        id: impl Into<String>,
        agent: crate::agent::Agent,
        targets: I,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let id = id.into();
        let targets = targets.into_iter().map(Into::into).collect();
        self.parts.push(Part::Goto {
            id: id.clone(),
            targets,
        });
        self.agent(id, agent)
    }

    /// Defers agent or step node `id`: in a fan-out its branch waits until
    /// every other branch has reached its join, then runs last.
    /// Returns the builder.
    pub fn defer(mut self, id: impl Into<String>) -> Self {
        self.parts.push(Part::Defer { id: id.into() });
        self
    }

    /// Keeps the output of step node `id` out of every checkpoint: the
    /// run reads it in this process only, so after `resume` it is null and
    /// a step reading it must take `Option<String>`, or the build fails. The
    /// build also fails when the node is not a step, ends the graph or feeds
    /// a map, which keeps its items in the checkpoint. Returns the builder.
    pub fn untracked(mut self, id: impl Into<String>) -> Self {
        self.parts.push(Part::Untracked { id: id.into() });
        self
    }

    /// Adds node `id` that runs `graph` as one step of this graph: the child
    /// reads what feeds `id` as its input and answers with its one last
    /// node's output. The child keeps no storage, limits, ledger, laws,
    /// tracing, log setting or human nodes of its own; `build` refuses them.
    pub fn subgraph(mut self, id: impl Into<String>, graph: Graph) -> Self {
        let sub = Sub {
            graph,
            flow: String::new(),
            returns: String::new(),
            feed: String::new(),
            topo: None,
        };
        self.nodes.push((id.into(), Node::Sub(Box::new(sub))));
        self
    }

    /// Embeds each subgraph node of this graph, shaped as `topo`: names its
    /// flow after its path, checks what the child would drop, feeds it the
    /// one text key its node reads and adds its flow to `flows`, nested
    /// children first. Returns the first problem, naming the subgraph.
    pub(crate) fn embed_subs(
        &mut self,
        owner: &str,
        topo: &Topology,
        flows: &mut Flows<String, Flow>,
    ) -> Result<(), KitError> {
        let lists = lists_of(topo);
        let parent = self.path.clone();
        let mut k = 0;
        for (id, node) in &mut self.nodes {
            let Node::Sub(sub) = node else {
                continue;
            };
            let fail = |m: String| KitError::config(owner, format!("subgraph `{id}`: {m}"));
            let path = if parent.is_empty() {
                format!("sub-{k}")
            } else {
                format!("{parent}-{k}")
            };
            k += 1;
            let feed = match &topo.reads[id.as_str()][..] {
                [one] if !lists.contains(one) => one.clone(),
                many => {
                    return Err(fail(format!(
                        "is fed by {}; it needs one text feeder, so give its join a last reducer",
                        many.join(", ")
                    )));
                }
            };
            let child = &mut sub.graph;
            if let Some(what) = child.dropped() {
                return Err(fail(format!(
                    "sets its own {what}; set it on the outer graph"
                )));
            }
            let (mut table, returns, shape) = if let Some(pattern) = child.pattern.clone() {
                if pattern.human {
                    return Err(fail(
                        "has a human node; answers do not reach into a subgraph yet".into(),
                    ));
                }
                if pattern.nullable {
                    return Err(fail(
                        "can end without an answer: its last task has `when`".into(),
                    ));
                }
                if pattern.tasks || pattern.answer != "output" {
                    return Err(fail(
                        "is a tasks or broadcast team, which cannot be a graph node yet".into(),
                    ));
                }
                if let Some(m) = crate::patterns::mixed_privacy(child) {
                    return Err(fail(m));
                }
                child.path = path.clone();
                let table = pattern.flow_table(owner, &path, child.retry_budget())?;
                let ids: Vec<String> = child.nodes.iter().map(|(id, _)| id.clone()).collect();
                (
                    table,
                    pattern.answer.to_string(),
                    Topology::agents_only(ids),
                )
            } else {
                if child.parts.iter().any(|p| matches!(p, Part::Human { .. })) {
                    return Err(fail(
                        "has a human node; answers do not reach into a subgraph yet".into(),
                    ));
                }
                child.path = path.clone();
                child.link_chain();
                let shape = child.topology().map_err(fail)?;
                let last = match &shape.lasts[..] {
                    [one]
                        if shape.writes.get(one) == Some(one) && !shape.nullable.contains(one) =>
                    {
                        one.clone()
                    }
                    _ => {
                        return Err(fail(format!(
                            "ends at {}; it needs one last agent, step or subgraph node, whose output it answers",
                            shape.lasts.join(", ")
                        )));
                    }
                };
                child.embed_subs(owner, &shape, flows)?;
                let mut table = child.flow_table(&shape)?;
                table.insert("name".into(), text(&path));
                (table, last, shape)
            };
            if feed != INPUT {
                feed_input(&mut table, &child.tool_prefix(), &feed).map_err(fail)?;
            }
            let file = toml::to_string(&table)
                .map_err(|e| fail(format!("flow does not serialize: {e}")))?;
            let flow = Flow::parse(owner, &file)?;
            assert!(
                flows.insert(path.clone(), flow).is_none(),
                "subgraph paths are unique"
            );
            sub.flow = path;
            sub.returns = returns;
            sub.feed = feed;
            sub.topo = Some(shape);
        }
        Ok(())
    }

    /// Checks the nodes, joins, human nodes and edges of a graph with parts
    /// and orders them. A node fans out only through `parallel`, merges only
    /// at a `join` and branches only at a `question`; one node starts it.
    /// Returns the shape or the first problem found.
    pub(crate) fn topology(&self) -> Result<Topology, String> {
        let nodes = self.ids()?;
        let mut joins: BTreeMap<&str, &[String]> = BTreeMap::new();
        let mut humans: BTreeMap<&str, &[(String, String)]> = BTreeMap::new();
        let mut maps: BTreeMap<&str, &str> = BTreeMap::new();
        for part in &self.parts {
            let Part::Map { id, body } = part else {
                continue;
            };
            let clash = id == INPUT || id == END || nodes.contains(&id.as_str());
            if clash || maps.contains_key(id.as_str()) || id.len() + ITEMS.len() > MAX_ID {
                return Err(format!("map id `{id}` is taken or too long"));
            }
            if !nodes.contains(&body.as_str()) || maps.values().any(|b| b == body) {
                return Err(format!(
                    "map `{id}` body `{body}` is not a free agent or step node"
                ));
            }
            maps.insert(id, body);
        }
        let reserved = [GATE, ROUTE, ITEMS, ITEM];
        if let Some(n) = nodes
            .iter()
            .find(|n| reserved.iter().any(|r| n.ends_with(r)))
        {
            return Err(format!(
                "node id `{n}` ends with a suffix kept for generated nodes ({})",
                reserved.join(", ")
            ));
        }
        let bodies: BTreeSet<&str> = maps.values().copied().collect();
        let linked = |n: &str| {
            self.edges.iter().any(|e| e.0 == n || e.1 == n)
                || self.parts.iter().any(|p| match p {
                    Part::Parallel { from, to } => from == n || to.iter().any(|t| t == n),
                    Part::Join { from, .. } => from.iter().any(|f| f == n),
                    Part::Human { routes, .. } | Part::Switch { routes, .. } => {
                        routes.iter().any(|(_, t)| t == n)
                    }
                    Part::Defer { id } | Part::Untracked { id } => id == n,
                    Part::Goto { id, targets } => id == n || targets.iter().any(|t| t == n),
                    _ => false,
                })
        };
        if let Some(body) = bodies.iter().find(|b| linked(b)) {
            return Err(format!("map body `{body}` takes no edges; the map runs it"));
        }
        let mut edges: Vec<(String, String)> = self.edges.clone();
        let mut sources: BTreeSet<&str> = BTreeSet::new();
        let mut gotos: BTreeSet<&str> = BTreeSet::new();
        let taken = |id: &str,
                     joins: &BTreeMap<&str, &[String]>,
                     humans: &BTreeMap<&str, &[(String, String)]>| {
            id == INPUT
                || id == END
                || nodes.contains(&id)
                || maps.contains_key(id)
                || id.ends_with(ITEMS)
                || id.ends_with(ITEM)
                || joins.contains_key(id)
                || humans.contains_key(id)
                || id.ends_with(GATE)
                || id.ends_with(ROUTE)
        };
        for part in &self.parts {
            match part {
                Part::Parallel { from, to } => {
                    if to.len() < 2 {
                        return Err(format!(
                            "parallel from `{from}` needs at least two branches"
                        ));
                    }
                    if !sources.insert(from) {
                        return Err(format!("node `{from}` fans out twice"));
                    }
                    edges.extend(to.iter().map(|t| (from.clone(), t.clone())));
                }
                Part::Join { id, from, .. } => {
                    if taken(id, &joins, &humans) {
                        return Err(format!("join id `{id}` is taken"));
                    }
                    if from.len() < 2 {
                        return Err(format!("join `{id}` needs at least two branches"));
                    }
                    joins.insert(id, from);
                    edges.extend(from.iter().map(|f| (f.clone(), id.clone())));
                }
                Part::Human {
                    id,
                    routes,
                    question,
                    ..
                } => {
                    if taken(id, &joins, &humans) || id.len() + GATE.len().max(ROUTE.len()) > MAX_ID
                    {
                        return Err(format!("human node id `{id}` is taken or too long"));
                    }
                    let mut labels = BTreeSet::new();
                    let mut targets = BTreeSet::new();
                    for (label, target) in routes {
                        if !labels.insert(label) || !targets.insert(target) {
                            return Err(format!(
                                "question `{id}` repeats label `{label}` or target `{target}`"
                            ));
                        }
                    }
                    if *question && routes.len() < 2 {
                        return Err(format!("question `{id}` needs at least two routes"));
                    }
                    if !routes.is_empty() && self.edges.iter().any(|e| e.0 == *id) {
                        return Err(format!(
                            "question `{id}` routes by its answers; give it no .edge"
                        ));
                    }
                    humans.insert(id, routes);
                    edges.extend(routes.iter().map(|(_, t)| (id.clone(), t.clone())));
                }
                Part::Switch { id, on, routes } => {
                    if taken(id, &joins, &humans) || id.len() > MAX_ID {
                        return Err(format!("switch id `{id}` is taken or too long"));
                    }
                    if !nodes.contains(&on.as_str()) || bodies.contains(on.as_str()) {
                        return Err(format!(
                            "switch `{id}` routes on `{on}`, which is not an agent or step node"
                        ));
                    }
                    let labels: BTreeSet<&String> = routes.iter().map(|(l, _)| l).collect();
                    let targets: BTreeSet<&String> = routes.iter().map(|(_, t)| t).collect();
                    if routes.len() < 2
                        || labels.len() != routes.len()
                        || targets.len() != routes.len()
                    {
                        return Err(format!(
                            "switch `{id}` needs at least two routes with distinct labels and targets"
                        ));
                    }
                    if self.edges.iter().any(|e| e.0 == *id) {
                        return Err(format!("switch `{id}` routes by `{on}`; give it no .edge"));
                    }
                    humans.insert(id, routes);
                    edges.extend(routes.iter().map(|(_, t)| (id.clone(), t.clone())));
                }
                Part::Defer { id } | Part::Untracked { id } => {
                    if !nodes.contains(&id.as_str()) || bodies.contains(id.as_str()) {
                        return Err(format!(
                            "`{id}` is not an agent or step node; defer takes one of them, untracked a step node"
                        ));
                    }
                }
                Part::Goto { id, targets } => {
                    let distinct: BTreeSet<&String> = targets.iter().collect();
                    if targets.len() < 2 || distinct.len() != targets.len() {
                        return Err(format!("goto `{id}` needs at least two distinct targets"));
                    }
                    if self.edges.iter().any(|e| e.0 == *id) || sources.contains(id.as_str()) {
                        return Err(format!(
                            "goto `{id}` picks its next node; give it no .edge or .parallel"
                        ));
                    }
                    if gotos.insert(id.as_str()) {
                        edges.extend(targets.iter().map(|t| (id.clone(), t.clone())));
                    } else {
                        return Err(format!("node `{id}` is a goto twice"));
                    }
                }
                Part::Reducer { .. } | Part::Map { .. } => {}
            }
        }
        let mut reducers: BTreeMap<String, Reducer> = BTreeMap::new();
        let mut writes: BTreeMap<String, String> = nodes
            .iter()
            .filter(|n| !gotos.contains(*n))
            .map(|n| (n.to_string(), n.to_string()))
            .collect();
        for part in &self.parts {
            let Part::Reducer { join, reducer } = part else {
                continue;
            };
            let Some(branches) = joins.get(join.as_str()) else {
                return Err(format!("`{join}` is not a join; .reducer takes a join id"));
            };
            if !matches!(reducer, Reducer::Append | Reducer::Last) {
                return Err(format!(
                    "the reducer of `{join}` must be append or last; kit state is text"
                ));
            }
            if reducers.insert(join.clone(), *reducer).is_some() {
                return Err(format!("join `{join}` has two reducers"));
            }
            for b in branches.iter() {
                if self
                    .parts
                    .iter()
                    .any(|p| matches!(p, Part::Untracked { id } if id == b))
                {
                    return Err(format!(
                        "branch `{b}` of reducing join `{join}` cannot be untracked"
                    ));
                }
                let Some(key) = writes.get_mut(b) else {
                    return Err(format!(
                        "branch `{b}` of reducing join `{join}` must be an agent or step node"
                    ));
                };
                *key = join.clone();
            }
        }
        let all: Vec<&str> = nodes
            .iter()
            .copied()
            .filter(|n| !bodies.contains(n))
            .chain(maps.keys().copied())
            .chain(joins.keys().copied())
            .chain(humans.keys().copied())
            .collect();
        if all.len() > MAX_NODES {
            return Err(format!(
                "takes at most {MAX_NODES} nodes, joins and human nodes, got {}",
                all.len()
            ));
        }
        for (from, to) in &edges {
            if let Some(unknown) = [from, to].into_iter().find(|n| !all.contains(&n.as_str())) {
                return Err(format!("edge names unknown node `{unknown}`"));
            }
        }
        let outs = |id: &str| edges.iter().filter(|e| e.0 == id).count();
        let ins = |id: &str| edges.iter().filter(|e| e.1 == id).count();
        for id in &all {
            let explicit = self.edges.iter().filter(|e| e.0 == *id).count();
            if explicit > 1 || (explicit == 1 && sources.contains(id)) {
                return Err(format!(
                    "node `{id}` has two outgoing edges; use .parallel(from, [..]) for fan-out"
                ));
            }
            if ins(id) > 1 && !joins.contains_key(id) {
                return Err(format!(
                    "node `{id}` has two incoming edges; use .join(id, [..]) to merge branches"
                ));
            }
        }
        let starts: Vec<&str> = all.iter().copied().filter(|id| ins(id) == 0).collect();
        let start = match starts[..] {
            [] => return Err("edges form a cycle".into()),
            [one] if joins.contains_key(one) => {
                return Err(format!("join `{one}` has no branches"));
            }
            [one] => one,
            _ => {
                return Err(format!(
                    "nodes {} start the graph; one node starts it",
                    starts.join(", ")
                ));
            }
        };
        let mut order: Vec<String> = Vec::with_capacity(all.len());
        let mut left: BTreeMap<&str, usize> = all.iter().map(|id| (*id, ins(id))).collect();
        let mut ready = vec![start];
        while let Some(id) = ready.pop() {
            order.push(id.to_string());
            for (_, to) in edges.iter().filter(|e| e.0 == id) {
                let n = left.get_mut(to.as_str()).expect("edge ends are known");
                *n -= 1;
                if *n == 0 {
                    ready.push(to);
                }
            }
        }
        if order.len() != all.len() {
            return Err("edges form a cycle".into());
        }
        let sinks: Vec<&str> = all.iter().copied().filter(|id| outs(id) == 0).collect();
        if let Some(open) = sinks
            .iter()
            .find(|id| joins.contains_key(*id) || humans.contains_key(*id))
        {
            return Err(format!("`{open}` needs an .edge to the node after it"));
        }
        let questions = humans.values().any(|r| !r.is_empty()) || !gotos.is_empty();
        if sinks.len() > 1 && !questions {
            return Err(format!(
                "nodes {} end the graph; join their branches",
                sinks.join(", ")
            ));
        }
        assert!(!sinks.is_empty(), "an acyclic graph has a last node");
        let mut pass: BTreeMap<&str, Vec<String>> = joins
            .iter()
            .filter(|(j, _)| !reducers.contains_key(**j))
            .map(|(j, b)| (*j, b.to_vec()))
            .collect();
        for h in humans.keys().chain(gotos.iter()) {
            let feeds: Vec<String> = edges
                .iter()
                .filter(|e| e.1 == *h)
                .map(|e| e.0.clone())
                .collect();
            pass.insert(
                h,
                if feeds.is_empty() {
                    vec![INPUT.to_string()]
                } else {
                    feeds
                },
            );
        }
        let reads_of = |id: &str| {
            let mut keys = Vec::new();
            for (from, _) in edges.iter().filter(|e| e.1 == id) {
                expand(from, &pass, &mut keys, 0);
            }
            if keys.is_empty() {
                keys.push(INPUT.to_string());
            }
            keys
        };
        let mut reads: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut mapped = BTreeMap::new();
        for id in nodes.iter().filter(|n| !bodies.contains(*n)) {
            reads.insert(id.to_string(), reads_of(id));
        }
        for (id, body) in &maps {
            let feeder = match &reads_of(id)[..] {
                [one] => one.clone(),
                many => {
                    return Err(format!(
                        "map `{id}` is fed by {}; it needs one feeder, so give its join a reducer",
                        many.join(", ")
                    ));
                }
            };
            reads.insert(body.to_string(), vec![id.to_string()]);
            mapped.insert(
                id.to_string(),
                Mapped {
                    body: body.to_string(),
                    feeder,
                },
            );
        }
        self.check_untracked(&sinks, &mapped)?;
        let steps: Vec<String> = order
            .iter()
            .filter(|id| reads.contains_key(*id))
            .cloned()
            .chain(mapped.values().map(|m| m.body.clone()))
            .collect();
        let human_reads = humans
            .keys()
            .map(|id| (id.to_string(), reads_of(id)))
            .collect();
        let mut nullable = BTreeSet::new();
        for part in &self.parts {
            match part {
                Part::Join { id, any: true, .. } => {
                    let mut keys = Vec::new();
                    expand(id, &pass, &mut keys, 0);
                    nullable.extend(keys);
                }
                Part::Untracked { id } => {
                    nullable.insert(id.clone());
                }
                _ => {}
            }
        }
        let lasts: Vec<String> = sinks.iter().map(|s| s.to_string()).collect();
        edges.extend(lasts.iter().map(|l| (l.clone(), END.to_string())));
        assert_eq!(order.len(), all.len(), "every node is ordered once");
        Ok(Topology {
            order,
            steps,
            maps: mapped,
            reads,
            writes,
            reducers,
            human_reads,
            nullable,
            edges,
            lasts,
        })
    }

    /// Refuses an untracked node whose output is kept anyway or that nobody
    /// could read: one that is not a step, one of the last nodes `sinks`,
    /// or the feeder of a map in `maps`.
    fn check_untracked(
        &self,
        sinks: &[&str],
        maps: &BTreeMap<String, Mapped>,
    ) -> Result<(), String> {
        for part in &self.parts {
            let Part::Untracked { id } = part else {
                continue;
            };
            if !matches!(self.node(id), Node::Step(_)) {
                return Err(format!(
                    "untracked node `{id}` is not a step; the checkpoint keeps the answer of an agent, goto or subgraph node"
                ));
            }
            if sinks.contains(&id.as_str()) {
                return Err(format!(
                    "untracked step `{id}` ends the graph, so its output is the answer; put a step after it"
                ));
            }
            if let Some((map, _)) = maps.iter().find(|(_, m)| m.feeder == *id) {
                return Err(format!(
                    "map `{map}` is fed by untracked step `{id}`, and a map keeps its items in the checkpoint; put a step between them that passes on what may be kept"
                ));
            }
        }
        Ok(())
    }

    /// Serializes the graph with parts as flow TOML and parses it, so the
    /// engine checks fan-outs, joins, routes and state. Each node writes
    /// its own id; an approval gates on a router, a question on a switch.
    /// Returns the flow.
    pub(crate) fn flow(&self, topo: &Topology) -> Result<Flow, KitError> {
        let owner = format!("graph:{}", self.name);
        let table = self.flow_table(topo)?;
        let text = toml::to_string(&table)
            .map_err(|e| KitError::config(&owner, format!("flow does not serialize: {e}")))?;
        Ok(Flow::parse(&owner, &text)?)
    }

    /// Builds the flow TOML table of a graph with parts, shaped as `topo`,
    /// with tool names under this graph's tool prefix. Used by `flow` and,
    /// for a subgraph, by `embed_subs`. Agent nodes use their TOML persona
    /// name; a typed `[output]` types the node's own key and is refused
    /// where a join, map or goto takes text. Returns the table.
    pub(crate) fn flow_table(&self, topo: &Topology) -> Result<toml::Table, KitError> {
        let (names, outputs) = self.persona_names(&topo.steps)?;
        let names = &names;
        let joined = |id: &String| topo.writes.get(id).is_some_and(|key| key != id);
        let mapped = |id: &String| topo.maps.values().any(|m| &m.body == id);
        let goes = |id: &String| {
            self.parts
                .iter()
                .any(|p| matches!(p, Part::Goto { id: g, .. } if g == id))
        };
        if let Some(id) = outputs
            .keys()
            .find(|id| joined(id) || mapped(id) || goes(id))
        {
            return Err(KitError::config(
                &format!("graph:{}", self.name),
                format!(
                    "agent node `{id}` has typed output; a join, map or goto takes text, \
                     so use an agent without [output] there"
                ),
            ));
        }
        let mut state = toml::Table::new();
        state.insert(INPUT.into(), text("string"));
        let mut nodes = Vec::with_capacity(topo.order.len() + 1);
        let mut edges = Vec::with_capacity(topo.edges.len());
        let human = |id: &str| {
            self.parts.iter().find_map(|p| match p {
                Part::Human {
                    id: h,
                    prompt,
                    routes,
                    ..
                } if h == id => Some((prompt, routes)),
                _ => None,
            })
        };
        let join = |id: &str| {
            self.parts.iter().find_map(|p| match p {
                Part::Join { id: j, any, .. } if j == id => Some(*any),
                _ => None,
            })
        };
        let switch = |id: &str| {
            self.parts.iter().find_map(|p| match p {
                Part::Switch { id: w, on, routes } if w == id => Some((on, routes)),
                _ => None,
            })
        };
        let flagged = |id: &str, untracked: bool| {
            self.parts.iter().any(|p| match p {
                Part::Defer { id: d } => !untracked && d == id,
                Part::Untracked { id: u } => untracked && u == id,
                _ => false,
            })
        };
        let goto = |id: &str| {
            self.parts.iter().find_map(|p| match p {
                Part::Goto { id: g, targets } if g == id => Some(targets),
                _ => None,
            })
        };
        let mut untracked = Vec::new();
        let target = |to: &str| match topo.maps.contains_key(to) {
            true => format!("{to}{ITEMS}"),
            false => to.to_string(),
        };
        for id in &topo.order {
            let mut node = toml::Table::new();
            node.insert("id".into(), text(id));
            if let Some(m) = topo.maps.get(id) {
                let items = format!("{id}{ITEMS}");
                let item = format!("{id}{ITEM}");
                let mut parse = toml::Table::new();
                parse.insert("id".into(), text(&items));
                parse.insert("kind".into(), text("tool"));
                parse.insert(
                    "tool".into(),
                    text(&format!("{}{}", self.tool_prefix(), items_tool(id))),
                );
                parse.insert("reads".into(), keys(std::slice::from_ref(&m.feeder)));
                parse.insert("writes".into(), text(&items));
                node.insert("kind".into(), text("map"));
                node.insert("over".into(), text(&items));
                node.insert("item".into(), text(&item));
                node.insert("body".into(), text(&m.body));
                node.insert("writes".into(), text(id));
                let mut body = toml::Table::new();
                body.insert("id".into(), text(&m.body));
                self.node_table(&m.body, &mut body, names);
                body.insert("reads".into(), keys(std::slice::from_ref(&item)));
                body.insert("writes".into(), text(&m.body));
                for (key, kind) in [
                    (&items, "list"),
                    (id, "list"),
                    (&item, "string"),
                    (&m.body, "string"),
                ] {
                    state.insert(key.clone(), text(kind));
                }
                edges.push(edge(&items, id, None));
                nodes.extend([parse, node, body].map(Toml::Table));
                continue;
            }
            if let Some((on, _)) = switch(id) {
                node.insert("kind".into(), text("switch"));
                node.insert("on".into(), text(on));
            } else if let Some(any) = join(id) {
                node.insert("kind".into(), text("join"));
                if any {
                    node.insert("mode".into(), text("any"));
                }
            } else if let Some((prompt, routes)) = human(id) {
                node.insert("kind".into(), text("human"));
                node.insert("prompt".into(), text(prompt));
                node.insert("reads".into(), keys(&topo.human_reads[id]));
                node.insert("writes".into(), text(id));
                let mut next = toml::Table::new();
                if routes.is_empty() {
                    node.insert("ask".into(), text("approval"));
                    state.insert(id.clone(), text("bool"));
                    next.insert("id".into(), text(&format!("{id}{GATE}")));
                    next.insert("kind".into(), text("router"));
                    next.insert("condition".into(), text(&format!("flag({id})")));
                    edges.push(edge(id, &format!("{id}{GATE}"), None));
                    edges.push(edge(&format!("{id}{GATE}"), END, Some("false")));
                } else {
                    node.insert("ask".into(), text("question"));
                    let labels: Vec<&str> = routes.iter().map(|(l, _)| l.as_str()).collect();
                    state.insert(id.clone(), text(&format!("enum({})", labels.join(", "))));
                    next.insert("id".into(), text(&format!("{id}{ROUTE}")));
                    next.insert("kind".into(), text("switch"));
                    next.insert("on".into(), text(id));
                    edges.push(edge(id, &format!("{id}{ROUTE}"), None));
                }
                nodes.push(Toml::Table(node));
                nodes.push(Toml::Table(next));
                continue;
            } else if let Some(targets) = goto(id) {
                self.node_table(id, &mut node, names);
                node.insert("reads".into(), keys(&topo.reads[id]));
                node.insert(
                    "goto".into(),
                    keys(&targets.iter().map(|t| target(t)).collect::<Vec<_>>()),
                );
            } else {
                self.node_table(id, &mut node, names);
                node.insert("reads".into(), keys(&topo.reads[id]));
                let key = &topo.writes[id];
                node.insert("writes".into(), text(key));
                if flagged(id, false) {
                    node.insert("defer".into(), Toml::Boolean(true));
                }
                if flagged(id, true) {
                    assert_eq!(key, id, "an untracked node writes its own key");
                    untracked.push(id.clone());
                }
                if key == id {
                    let base = outputs.get(id).map_or("string", String::as_str);
                    let kind = if topo.nullable.contains(id) {
                        format!("{base}?")
                    } else {
                        base.to_string()
                    };
                    state.insert(id.clone(), text(&kind));
                }
            }
            nodes.push(Toml::Table(node));
        }
        let mut end = toml::Table::new();
        end.insert("id".into(), text(END));
        end.insert("kind".into(), text("end"));
        nodes.push(Toml::Table(end));
        for (from, to) in &topo.edges {
            if goto(from).is_some() {
                continue;
            }
            if let Some((_, routes)) = switch(from) {
                let label = &routes
                    .iter()
                    .find(|(_, t)| t == to)
                    .expect("switch edges come from routes")
                    .0;
                edges.push(edge(from, &target(to), Some(label)));
                continue;
            }
            match human(from) {
                Some((_, routes)) if routes.is_empty() => {
                    edges.push(edge(&format!("{from}{GATE}"), &target(to), Some("true")));
                }
                Some((_, routes)) => {
                    let label = &routes
                        .iter()
                        .find(|(_, t)| t == to)
                        .expect("route edges come from routes")
                        .0;
                    edges.push(edge(&format!("{from}{ROUTE}"), &target(to), Some(label)));
                }
                None => edges.push(edge(from, &target(to), None)),
            }
        }
        let mut reducers = toml::Table::new();
        for (join, reducer) in &topo.reducers {
            let (kind, name) = match reducer {
                Reducer::Append => ("list", "append"),
                Reducer::Last => ("string", "last"),
                _ => unreachable!("topology keeps append and last only"),
            };
            state.insert(join.clone(), text(kind));
            reducers.insert(join.clone(), text(name));
        }
        let mut table = self.file_table(&target(&topo.order[0]), state, nodes, edges);
        if !reducers.is_empty() {
            table.insert("reducers".into(), Toml::Table(reducers));
        }
        if !untracked.is_empty() {
            table.insert("untracked".into(), keys(&untracked));
        }
        Ok(table)
    }

    pub(crate) fn node_table(&self, id: &str, node: &mut toml::Table, names: &Names) {
        match self.node(id) {
            Node::Agent(_) => {
                node.insert("kind".into(), Toml::String("agent".into()));
                let name = names.get(id).expect("every agent node has a persona name");
                node.insert("persona".into(), Toml::String(name.clone()));
            }
            Node::Step(_) => {
                node.insert("kind".into(), Toml::String("tool".into()));
                let name = format!("{}{}", self.tool_prefix(), step_name(id));
                node.insert("tool".into(), Toml::String(name));
            }
            Node::Sub(sub) => {
                node.insert("kind".into(), Toml::String("flow".into()));
                node.insert("flow".into(), Toml::String(sub.flow.clone()));
                node.insert("returns".into(), Toml::String(sub.returns.clone()));
            }
        }
    }
}

/// Pushes the keys a node fed by `from` reads: `from` itself, or for a
/// join or human node what it passes through, in order (nested ones
/// expand in turn). A key already pushed is skipped. Depth is bounded.
fn expand(from: &str, pass: &BTreeMap<&str, Vec<String>>, keys: &mut Vec<String>, depth: usize) {
    assert!(
        depth <= MAX_NODES,
        "pass-through nesting is bounded by the node count"
    );
    match pass.get(from) {
        Some(through) => {
            for t in through {
                expand(t, pass, keys, depth + 1);
            }
        }
        None if !keys.iter().any(|k| k == from) => keys.push(from.to_string()),
        None => {}
    }
}

pub(crate) fn text(s: &str) -> Toml {
    Toml::String(s.to_string())
}

fn keys(list: &[String]) -> Toml {
    Toml::Array(list.iter().map(|k| text(k)).collect())
}

pub(crate) fn edge(from: &str, to: &str, when: Option<&str>) -> Toml {
    let mut edge = toml::Table::new();
    edge.insert("from".into(), text(from));
    edge.insert("to".into(), text(to));
    if let Some(when) = when {
        edge.insert("when".into(), text(when));
    }
    Toml::Table(edge)
}

/// Returns the name of the hidden tool that parses the items of map `id`.
/// It cannot clash with a step tool, which starts with `step__`.
/// Used by `flow` and by `build` when it registers the tool.
pub(crate) fn items_tool(id: &str) -> String {
    format!("map__{id}")
}

/// The hidden step before a map node: takes the feeder's list, or parses
/// its text as a JSON array, and answers the items as a list of text
/// (non-text items as JSON text). Else an error output naming the map.
pub(crate) struct ItemsTool {
    spec: ToolSpec,
    map: String,
    feeder: String,
}

impl ItemsTool {
    /// Builds items step `name` of map `map` fed by state key `feeder`.
    /// Its schema takes one text or list argument named after the feeder.
    /// Returns the tool, registered by `build`.
    pub(crate) fn new(name: String, map: &str, feeder: &str) -> Self {
        let spec = ToolSpec {
            name,
            description: format!("parses the items of map `{map}`"),
            schema: json!({
                "type": "object",
                "properties": { feeder: { "type": ["string", "array"] } },
                "required": [feeder],
            }),
            hosted: None,
        };
        ItemsTool {
            spec,
            map: map.to_string(),
            feeder: feeder.to_string(),
        }
    }
}

#[async_trait]
impl Tool for ItemsTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed = match args.get(&self.feeder) {
            Some(Value::String(raw)) => serde_json::from_str::<Value>(raw).ok(),
            other => other.cloned(),
        };
        let Some(Value::Array(items)) = parsed else {
            return Ok(ToolOutput::error(format!(
                "map `{}`: the output of `{}` is not a JSON array",
                self.map, self.feeder
            )));
        };
        let texts: Vec<String> = items
            .into_iter()
            .map(|v| match v {
                Value::String(s) => s,
                other => other.to_string(),
            })
            .collect();
        Ok(ToolOutput::text(
            serde_json::to_string(&texts).expect("a list of text serializes"),
        ))
    }

    fn needs_held_room(&self) -> bool {
        false
    }
}

/// Makes subgraph flow `table` start at a hidden step that copies parent
/// key `feed` into the child's `input`, under tool `<prefix>input`. A
/// child node named `feed` overwrites it later, so only a text key may
/// share the name. Returns why not, or when the child uses the step's id.
fn feed_input(table: &mut toml::Table, prefix: &str, feed: &str) -> Result<(), String> {
    let Some(Toml::Table(state)) = table.get_mut("state") else {
        unreachable!("a flow table has a state table");
    };
    match state.get(feed).and_then(Toml::as_str) {
        None => {
            state.insert(feed.to_string(), text("string"));
        }
        Some("string") => {}
        Some(kind) => {
            return Err(format!(
                "its key `{feed}` is `{kind}`, not text, and `{feed}` feeds it; rename that node"
            ));
        }
    }
    if state.contains_key(SUB_INPUT) {
        return Err(format!("its nodes use `{SUB_INPUT}`; rename that node"));
    }
    let start = table
        .get("start")
        .and_then(Toml::as_str)
        .expect("a flow table has a start")
        .to_string();
    let mut node = toml::Table::new();
    node.insert("id".into(), text(SUB_INPUT));
    node.insert("kind".into(), text("tool"));
    node.insert("tool".into(), text(&format!("{prefix}{INPUT}")));
    node.insert("reads".into(), keys(&[feed.to_string()]));
    node.insert("writes".into(), text(INPUT));
    let Some(Toml::Array(nodes)) = table.get_mut("nodes") else {
        unreachable!("a flow table has nodes");
    };
    if nodes
        .iter()
        .any(|n| n.get("id").and_then(Toml::as_str) == Some(SUB_INPUT))
    {
        return Err(format!("its nodes use `{SUB_INPUT}`; rename that node"));
    }
    nodes.insert(0, Toml::Table(node));
    let Toml::Array(edges) = table
        .entry("edges")
        .or_insert_with(|| Toml::Array(Vec::new()))
    else {
        unreachable!("a flow table's edges are a list");
    };
    edges.push(edge(SUB_INPUT, &start, None));
    table.insert("start".into(), text(SUB_INPUT));
    Ok(())
}

/// The hidden first step of a subgraph fed by parent key `feed`: copies
/// that text into the child's `input`, so the child runs exactly as it
/// would on its own. Registered by `build` under the child's prefix.
pub(crate) struct InputTool {
    spec: ToolSpec,
    feed: String,
}

impl InputTool {
    /// Builds input step `name` reading parent key `feed`, one text
    /// argument named after it. Returns the tool.
    /// Registered once per subgraph.
    pub(crate) fn new(name: String, feed: &str) -> Self {
        let spec = ToolSpec {
            name,
            description: format!("passes `{feed}` to a subgraph as its input"),
            schema: json!({
                "type": "object",
                "properties": { feed: { "type": "string" } },
                "required": [feed],
            }),
            hosted: None,
        };
        InputTool {
            spec,
            feed: feed.to_string(),
        }
    }
}

#[async_trait]
impl Tool for InputTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        match args.get(&self.feed) {
            Some(Value::String(input)) => {
                Ok(ToolOutput::text(Value::String(input.clone()).to_string()))
            }
            _ => Ok(ToolOutput::error(format!(
                "subgraph input `{}` is not text",
                self.feed
            ))),
        }
    }

    fn needs_held_room(&self) -> bool {
        false
    }
}
