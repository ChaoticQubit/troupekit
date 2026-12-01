use super::{file, graph, graph_settings, strings, Pattern};
use crate::agent::Agent;
use crate::error::KitError;
use crate::graph::{BuiltGraph, Graph, GraphReport};
use crate::team_agent::TeamMode;
use serde_json::Value;
use toml::{Table, Value as Toml};

/// A team builder: a leader and its members working in one `TeamMode`,
/// built into the same flow a `[team]` pattern file compiles to. `route`
/// picks one member, `coordinate` delegates, `collaborate` and `broadcast`
/// brief every member, `tasks` delegates in passes until the leader is done.
#[derive(Clone)]
pub struct Team {
    lead: Agent,
    mode: TeamMode,
    members: Vec<Agent>,
    approve: Vec<String>,
    max_iterations: Option<u32>,
    graph: Graph,
}

impl Team {
    /// Starts a team led by `lead` in `mode`, named after the leader.
    /// Add members with `member` or `members`; `build` refuses a team
    /// without one. Every setting starts at its documented default.
    pub fn new(lead: Agent, mode: TeamMode) -> Self {
        let graph = Graph::new(lead.name());
        Team {
            lead,
            mode,
            members: Vec::new(),
            approve: Vec::new(),
            max_iterations: None,
            graph,
        }
    }

    /// Starts a team whose leader picks the one member that answers.
    /// Same as `Team::new(lead, TeamMode::Route)`.
    /// Returns the builder.
    pub fn route(lead: Agent) -> Self {
        Team::new(lead, TeamMode::Route)
    }

    /// Starts a team whose leader delegates work and asks questions.
    /// Same as `Team::new(lead, TeamMode::Coordinate)`.
    /// Returns the builder.
    pub fn coordinate(lead: Agent) -> Self {
        Team::new(lead, TeamMode::Coordinate)
    }

    /// Starts a team whose leader briefs every member and combines answers.
    /// Same as `Team::new(lead, TeamMode::Collaborate)`.
    /// Returns the builder.
    pub fn collaborate(lead: Agent) -> Self {
        Team::new(lead, TeamMode::Collaborate)
    }

    /// Starts a team whose leader briefs every member and keeps each answer.
    /// The run answers with the list of member answers.
    /// Same as `Team::new(lead, TeamMode::Broadcast)`.
    pub fn broadcast(lead: Agent) -> Self {
        Team::new(lead, TeamMode::Broadcast)
    }

    /// Starts a team whose leader delegates in passes until it is done, at
    /// most `max_iterations` passes (5). A run not done after its last pass
    /// fails. Same as `Team::new(lead, TeamMode::Tasks)`.
    pub fn tasks(lead: Agent) -> Self {
        Team::new(lead, TeamMode::Tasks)
    }

    /// Adds `member` to the team.
    /// A team takes the leader plus the members the team pattern allows.
    /// Returns the builder.
    pub fn member(mut self, member: Agent) -> Self {
        self.members.push(member);
        self
    }

    /// Adds every agent of `members` to the team, in order.
    /// Same as calling `member` for each.
    /// Returns the builder.
    pub fn members(mut self, members: impl IntoIterator<Item = Agent>) -> Self {
        self.members.extend(members);
        self
    }

    /// Puts a human approval in front of the member named `member` (mode
    /// `route` only): the run pauses until `BuiltGraph::answer` approves it,
    /// and a declined approval ends the run with no answer.
    pub fn approve(mut self, member: impl Into<String>) -> Self {
        self.approve.push(member.into());
        self
    }

    /// Caps the leader's passes in mode `tasks`, 1 to 100, checked at
    /// `build`; other modes refuse it. Defaults to 5.
    /// Returns the builder.
    pub fn max_iterations(mut self, passes: u32) -> Self {
        self.max_iterations = Some(passes);
        self
    }

    graph_settings!();

    /// Returns the team pattern this builder stands for, with the state
    /// key of its answer (`answers` for broadcast, else `output`).
    /// Read only; `patterns::compile` lowers it to the team's flow.
    pub(crate) fn pattern(&self) -> Pattern {
        let mut team = Table::new();
        team.insert("mode".into(), Toml::String(self.mode.as_str().into()));
        team.insert("leader".into(), Toml::String(self.lead.name().into()));
        let names: Vec<&str> = self.members.iter().map(Agent::name).collect();
        team.insert("members".into(), strings(&names));
        if !self.approve.is_empty() {
            team.insert("approve".into(), strings(&self.approve));
        }
        if let Some(passes) = self.max_iterations {
            team.insert("max_iterations".into(), Toml::Integer(i64::from(passes)));
        }
        let answer = if self.mode == TeamMode::Broadcast {
            "answers"
        } else {
            "output"
        };
        Pattern {
            table: file(self.lead.name(), "team", team),
            answer,
            tasks: self.mode == TeamMode::Tasks,
            human: !self.approve.is_empty(),
            nullable: false,
        }
    }

    /// Returns the team as a graph: the leader and the members as agent
    /// nodes of the team's flow, with this builder's settings.
    /// Nothing is checked until `build`.
    pub(crate) fn into_graph(self) -> Graph {
        let pattern = self.pattern();
        let mut agents = vec![self.lead];
        agents.extend(self.members);
        graph(self.graph, agents, pattern)
    }

    /// Checks the team, its pattern, every agent and the storage, and
    /// returns a ready graph. Makes no model call. Fails with the first
    /// problem, naming the `team.*` field for a pattern problem.
    pub async fn build(self) -> Result<BuiltGraph, KitError> {
        self.into_graph().build().await
    }

    /// Builds the team and runs it once on `input`.
    /// Returns the team's answer.
    /// Fails like `build`, then like `BuiltGraph::run`.
    pub async fn run(self, input: impl Into<String>) -> Result<Value, KitError> {
        self.build().await?.run(input).await
    }

    /// Builds the team and runs it once on `input`.
    /// Returns the full report.
    /// Fails like `build`, then like `BuiltGraph::run_with`.
    pub async fn run_with(self, input: impl Into<String>) -> Result<GraphReport, KitError> {
        self.build().await?.run_with(input).await
    }
}

impl Graph {
    /// Adds node `id` that runs `team` as one step of this graph: the team
    /// reads what feeds `id` as its input and answers with its leader's
    /// output. The team keeps no settings or approvals of its own, and a
    /// `broadcast` or `tasks` team cannot be a node yet; `build` refuses them.
    pub fn team(self, id: impl Into<String>, team: Team) -> Self {
        self.subgraph(id, team.into_graph())
    }
}
