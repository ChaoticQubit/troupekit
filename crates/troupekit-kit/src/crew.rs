use super::{Pattern, file, graph, graph_settings, strings};
use crate::agent::Agent;
use crate::error::KitError;
use crate::graph::{BuiltGraph, Graph, GraphReport};
use serde_json::Value;
use toml::{Table, Value as Toml};

const CREW_NAME: &str = "crew";

/// One crew task: its id, the agent that does it and what to do, with the
/// optional expected output, the earlier tasks whose results it reads
/// (`context`), whether it runs beside the next task (`run_async`), a
/// human review of its result (`human_input`) and a condition (`when`).
#[derive(Clone)]
pub struct Task {
    id: String,
    agent: Agent,
    description: String,
    expected_output: Option<String>,
    context: Vec<String>,
    run_async: bool,
    human_input: bool,
    when: Option<String>,
}

impl Task {
    /// Starts task `id` done by `agent` as `description` says.
    /// `build` checks the id and that the task reads only earlier tasks.
    /// Every other setting starts off.
    pub fn new(id: impl Into<String>, agent: Agent, description: impl Into<String>) -> Self {
        Task {
            id: id.into(),
            agent,
            description: description.into(),
            expected_output: None,
            context: Vec::new(),
            run_async: false,
            human_input: false,
            when: None,
        }
    }

    /// Says what a good result looks like; the agent is told it.
    /// Not set by default.
    /// Returns the task.
    pub fn expected_output(mut self, text: impl Into<String>) -> Self {
        self.expected_output = Some(text.into());
        self
    }

    /// Makes the task read the results of the earlier tasks `ids`.
    /// Without it a task reads the crew input only.
    /// Returns the task.
    pub fn context<I, S>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.context.extend(ids.into_iter().map(Into::into));
        self
    }

    /// Runs the task beside the tasks after it, until one reads its result.
    /// Off by default: tasks run one after another.
    /// Returns the task.
    pub fn run_async(mut self, on: bool) -> Self {
        self.run_async = on;
        self
    }

    /// Pauses the run for a human review of the task's result, answered
    /// with `BuiltGraph::answer`. Off by default.
    /// Returns the task.
    pub fn human_input(mut self, on: bool) -> Self {
        self.human_input = on;
        self
    }

    /// Runs the task only when `condition`, over the crew state, holds.
    /// Not set by default: the task always runs.
    /// Returns the task.
    pub fn when(mut self, condition: impl Into<String>) -> Self {
        self.when = Some(condition.into());
        self
    }

    /// Returns the task as a `[[crew.tasks]]` table of a crew pattern.
    /// Fields left at their default are left out, as a file leaves them.
    /// Read only.
    fn table(&self) -> Table {
        let mut t = Table::new();
        t.insert("id".into(), Toml::String(self.id.clone()));
        t.insert("agent".into(), Toml::String(self.agent.name().into()));
        t.insert("description".into(), Toml::String(self.description.clone()));
        if let Some(out) = &self.expected_output {
            t.insert("expected_output".into(), Toml::String(out.clone()));
        }
        if !self.context.is_empty() {
            t.insert("context".into(), strings(&self.context));
        }
        if self.run_async {
            t.insert("async".into(), Toml::Boolean(true));
        }
        if self.human_input {
            t.insert("human_input".into(), Toml::Boolean(true));
        }
        if let Some(when) = &self.when {
            t.insert("when".into(), Toml::String(when.clone()));
        }
        t
    }
}

/// A crew builder: tasks done by agents, built into the same flow a
/// `[crew]` pattern file compiles to. `sequential` chains the tasks;
/// `hierarchical` hands them all to a manager agent with the task agents
/// as its coworkers. The last task's result, or the manager's, answers.
#[derive(Clone)]
pub struct Crew {
    manager: Option<Agent>,
    tasks: Vec<Task>,
    graph: Graph,
}

impl Crew {
    /// Starts a crew whose tasks run in order, each on its own agent.
    /// Add tasks with `task`; `build` refuses a crew without one.
    /// Named `crew`; every setting starts at its documented default.
    pub fn sequential() -> Self {
        Crew {
            manager: None,
            tasks: Vec::new(),
            graph: Graph::new(CREW_NAME),
        }
    }

    /// Starts a crew whose `manager` runs every task by delegating it to
    /// the task's agent, then gives the final answer. The manager is an
    /// agent like any other: its model is its own.
    pub fn hierarchical(manager: Agent) -> Self {
        Crew {
            manager: Some(manager),
            tasks: Vec::new(),
            graph: Graph::new(CREW_NAME),
        }
    }

    /// Adds `task` after the tasks added before it.
    /// A crew takes 1 to 64 tasks, checked at `build`.
    /// Returns the builder.
    pub fn task(mut self, task: Task) -> Self {
        self.tasks.push(task);
        self
    }

    graph_settings!();

    /// Returns the crew pattern this builder stands for.
    /// Its answer is the `output` key.
    /// Read only; `patterns::compile` lowers it to the crew's flow.
    pub(crate) fn pattern(&self) -> Pattern {
        let mut crew = Table::new();
        let process = if self.manager.is_some() {
            "hierarchical"
        } else {
            "sequential"
        };
        crew.insert("process".into(), Toml::String(process.into()));
        if let Some(manager) = &self.manager {
            crew.insert("manager".into(), Toml::String(manager.name().into()));
        }
        let tasks = self.tasks.iter().map(|t| Toml::Table(t.table())).collect();
        crew.insert("tasks".into(), Toml::Array(tasks));
        Pattern {
            table: file(CREW_NAME, "crew", crew),
            answer: "output",
            tasks: false,
            human: self.tasks.iter().any(|t| t.human_input),
            nullable: self.manager.is_none() && self.tasks.last().is_some_and(|t| t.when.is_some()),
        }
    }

    /// Returns the crew as a graph: the manager, when there is one, and
    /// each task's agent as agent nodes of the crew's flow, with this
    /// builder's settings. Nothing is checked until `build`.
    pub(crate) fn into_graph(self) -> Graph {
        let pattern = self.pattern();
        let mut agents: Vec<Agent> = self.manager.into_iter().collect();
        agents.extend(self.tasks.into_iter().map(|t| t.agent));
        graph(self.graph, agents, pattern)
    }

    /// Checks the crew, its tasks, every agent and the storage, and returns
    /// a ready graph whose `replay_from` reruns a crew from a task. Makes
    /// no model call. Fails with the first problem, naming the field.
    pub async fn build(self) -> Result<BuiltGraph, KitError> {
        self.into_graph().build().await
    }

    /// Builds the crew and runs it once on `input`.
    /// Returns the crew's answer.
    /// Fails like `build`, then like `BuiltGraph::run`.
    pub async fn run(self, input: impl Into<String>) -> Result<Value, KitError> {
        self.build().await?.run(input).await
    }

    /// Builds the crew and runs it once on `input`.
    /// Returns the full report.
    /// Fails like `build`, then like `BuiltGraph::run_with`.
    pub async fn run_with(self, input: impl Into<String>) -> Result<GraphReport, KitError> {
        self.build().await?.run_with(input).await
    }
}

impl Graph {
    /// Adds node `id` that runs `crew` as one step of this graph: the crew
    /// reads what feeds `id` as its input and answers with its last result.
    /// The crew keeps no settings or human reviews of its own, and its last
    /// task has no `when`, so it always answers; `build` refuses the rest.
    pub fn crew(self, id: impl Into<String>, crew: Crew) -> Self {
        self.subgraph(id, crew.into_graph())
    }
}
