use crate::agent::Agent;
use crate::built::{
    BuiltAgent, Cancel, Input, RunOutcome, describe, member_settings, settle_if_lost, text_of,
};
use crate::error::KitError;
use crate::graph::{KitIo, cap_failed, input_state, keep_run, owed_retry_at};
use crate::patterns::{file, strings};
use async_trait::async_trait;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use toml::Value as Toml;
use troupekit_agent::delegate::{AgentTool, DelegateSettings, DelegationTools};
use troupekit_agent::{
    AgentIo, EvalFn, InMemoryLedger, MemorySource, PersonaLoader, SimpleIo, UsageLedger,
};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::message::{Message, Role};
use troupekit_core::store::{CheckpointStore, LeaseKeeper};
use troupekit_graph::flow::Flow;
use troupekit_graph::patterns;
use troupekit_graph::{GraphIo, GraphOutcome, GraphRun, SimpleGraphIo};
use troupekit_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec};

const MEMBERS_MAX: usize = 64;
const TREE_MEMBERS_MAX: usize = 256;
const NEST_MAX: u32 = 16;

/// The member agents of a leader: agents called as tools and coworkers
/// for the delegation tools, built with the leader. After the build they
/// are gone and only the names of the tools they became remain.
#[derive(Clone, Default)]
pub(crate) struct Members {
    agent_tools: Vec<Agent>,
    delegates: Vec<Agent>,
    delegating: bool,
    tool_names: Vec<String>,
    nest: u32,
    team: Option<(TeamMode, Vec<Agent>)>,
    mode_clash: Option<(TeamMode, TeamMode)>,
    tree_builds: Option<Arc<AtomicUsize>>,
    handoffs: Vec<Agent>,
}

/// How a leader works with its `members`: `Route` picks one member,
/// `Coordinate` delegates to them, `Collaborate` briefs all and combines
/// their answers, `Broadcast` briefs all and keeps every answer. `Tasks`
/// delegates in passes until the leader says it is done, at most
/// `max_iterations` passes (5); a run still not done after the last pass
/// fails. Member spend through delegation counts in the leader's run caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TeamMode {
    Route,
    #[default]
    Coordinate,
    Collaborate,
    Broadcast,
    Tasks,
}

impl TeamMode {
    /// Returns the mode as the team pattern names it.
    /// One lowercase word per mode.
    /// The inverse of the pattern's `mode` field.
    pub fn as_str(self) -> &'static str {
        match self {
            TeamMode::Route => "route",
            TeamMode::Coordinate => "coordinate",
            TeamMode::Collaborate => "collaborate",
            TeamMode::Broadcast => "broadcast",
            TeamMode::Tasks => "tasks",
        }
    }
}

impl Members {
    /// Returns true when no member waits to be built.
    /// An agent without the 0.5 methods always returns true.
    pub(crate) fn is_empty(&self) -> bool {
        !self.has_tools() && !self.is_team()
    }

    /// Returns true when agent tools or delegates wait to be built.
    /// They build before a team does, as tools of the leader.
    /// False for an agent without them.
    pub(crate) fn has_tools(&self) -> bool {
        !self.agent_tools.is_empty() || self.delegating
    }

    /// Returns true when the agent leads a team of `members` or hands
    /// off to `handoffs`. Such an agent builds into a flow run, not a
    /// single agent run. False for every other agent.
    pub(crate) fn is_team(&self) -> bool {
        self.team.is_some() || !self.handoffs.is_empty()
    }

    /// Returns the name of the first member that is not private: agent
    /// tools, then delegates, team members and handoffs. `None` when every
    /// member is private or there is none. Read only.
    pub(crate) fn first_not_private(&self) -> Option<&str> {
        self.agents().find(|a| !a.route.private).map(Agent::name)
    }

    /// Returns every member waiting to be built: agent tools, then
    /// delegates, team members and handoffs. Names each field, so a new
    /// kind of member cannot be left out.
    pub(crate) fn agents(&self) -> impl Iterator<Item = &Agent> {
        let Members {
            agent_tools,
            delegates,
            delegating: _,
            tool_names: _,
            nest: _,
            team,
            mode_clash: _,
            tree_builds: _,
            handoffs,
        } = self;
        let team = team.iter().flat_map(|(_, list)| list);
        agent_tools
            .iter()
            .chain(delegates)
            .chain(team)
            .chain(handoffs)
    }

    /// Returns the names of the tools the members became at build.
    /// Empty before the build and for an agent without members.
    pub(crate) fn tool_names(&self) -> &[String] {
        &self.tool_names
    }
}

impl Agent {
    /// Adds `member` as a tool named after it. The model sends `{task,
    /// context?}`; the member runs to its end inside the call, with its own
    /// model, tools and limits plus the leader's scope and user period
    /// limits, and its answer comes back fenced as untrusted text. A member
    /// with no ledger writes the leader's; one with another ledger is
    /// refused while the leader has period limits. A member with no
    /// storage checkpoints its runs in the leader's, behind the calling
    /// run's lease, so a resumed leader resumes its member runs; one with
    /// its own storage keeps it. Nested members inherit the same way.
    /// Transient member failures come back as a tool error.
    ///
    /// The member follows the leader's log setting: it holds while the
    /// member is built, and the member's own
    /// [`log_level`](Self::log_level) has no effect on its runs.
    pub fn agent_tool(mut self, member: Agent) -> Self {
        self.members.agent_tools.push(member);
        self
    }

    /// Adds `coworkers` behind two tools, `delegate_work` and
    /// `ask_question`, each naming one coworker. Coworkers run like
    /// `agent_tool` members, with the leader's ledger and, unless they set
    /// their own, its storage. `build` refuses an empty set, duplicate
    /// names and more than 64 members, or more than 256 across the member
    /// tree.
    pub fn delegates(mut self, coworkers: impl IntoIterator<Item = Agent>) -> Self {
        self.members.delegates.extend(coworkers);
        self.members.delegating = true;
        self
    }

    /// Makes this agent the leader of `members`, working in `mode`. The
    /// agent and its members build into one flow from the team pattern and
    /// run as a graph behind `run` and `run_with`. Members run under the
    /// leader's limits, ledger, storage, tracing and log setting, so `build`
    /// refuses their own.
    /// Later calls add members; one in another mode, or `manages` after a
    /// mode other than `Coordinate`, makes `build` fail.
    pub fn members(mut self, members: impl IntoIterator<Item = Agent>, mode: TeamMode) -> Self {
        let (first, mut list) = self.members.team.take().unwrap_or((mode, Vec::new()));
        if first != mode && self.members.mode_clash.is_none() {
            self.members.mode_clash = Some((first, mode));
        }
        list.extend(members);
        self.members.team = Some((first, list));
        self
    }

    /// Lets this agent answer a request itself or hand it to one of
    /// `agents`, which then answers it. The agents build into one flow from
    /// the handoff pattern, whose steps (not hops) are capped from its
    /// default `max_handoffs`, and run behind `run` and `run_with`.
    pub fn handoffs(mut self, agents: impl IntoIterator<Item = Agent>) -> Self {
        self.members.handoffs.extend(agents);
        self
    }

    /// Makes this agent the manager of `members`: it hands them work with
    /// `delegate_work` and `ask_question` as an agent node of a flow, and
    /// gives the final answer. Provisional: compiles to the team pattern's
    /// `coordinate` mode until crews with tasks reach the kit.
    pub fn manages(self, members: impl IntoIterator<Item = Agent>) -> Self {
        self.members(members, TeamMode::Coordinate)
    }

    /// Builds every member and registers the tools they become. Returns
    /// the leader with no members left and the tool names recorded.
    /// Fails with the first member build error or a members limit.
    pub(crate) async fn attach_members(mut self) -> Result<Agent, KitError> {
        let mut members = std::mem::take(&mut self.members);
        let tools = members.agent_tools.iter_mut();
        for member in tools.chain(&mut members.delegates) {
            member.trace.follow_log(&self.trace);
        }
        let leader = self.name().to_string();
        let shared = self
            .ledger
            .clone()
            .or_else(|| self.leader_ledger.clone())
            .unwrap_or_else(|| Arc::new(InMemoryLedger::default()));
        self.leader_ledger = Some(shared.clone());
        let store = if self.storage.is_memory() {
            self.leader_store.clone()
        } else {
            self.storage.open().await?.0
        };
        assert!(
            members.has_tools(),
            "attach runs only for an agent with tool members"
        );
        if members.nest >= NEST_MAX {
            let m = format!("members nest deeper than {NEST_MAX} agents");
            return Err(KitError::config(&leader, m));
        }
        let count = members.agent_tools.len() + members.delegates.len();
        if count > MEMBERS_MAX {
            let m = format!("more than {MEMBERS_MAX} member agents");
            return Err(KitError::config(&leader, m));
        }
        let tree = members.tree_builds.clone().unwrap_or_default();
        if tree.fetch_add(count, Ordering::SeqCst) + count > TREE_MEMBERS_MAX {
            let m = format!("more than {TREE_MEMBERS_MAX} member agents across the member tree");
            return Err(KitError::config(&leader, m));
        }
        let mut names = Vec::new();
        for member in members.agent_tools {
            let built = build_member(
                member,
                members.nest,
                &leader,
                &shared,
                store.as_ref(),
                &tree,
            )
            .await?;
            names.push(built.persona().name.clone());
            self = self.tool_arc(built.agent_tool().clone());
        }
        if members.delegating {
            let mut coworkers = Vec::with_capacity(members.delegates.len());
            for member in members.delegates {
                let built = build_member(
                    member,
                    members.nest,
                    &leader,
                    &shared,
                    store.as_ref(),
                    &tree,
                )
                .await?;
                let persona = built.persona();
                let settings = member_settings(built.limits(), built.store());
                let tool = AgentTool::new(
                    &persona.name,
                    &describe(persona),
                    persona.clone(),
                    built.io(),
                    settings,
                )?;
                coworkers.push((persona.name.clone(), tool));
            }
            let set = DelegationTools::new(coworkers, DelegateSettings::default())?;
            for tool in set.tools() {
                names.push(tool.spec().name.clone());
                self = self.tool_arc(tool);
            }
        }
        assert!(!names.is_empty(), "every member became a tool");
        self.members = Members {
            tool_names: names,
            nest: members.nest,
            team: members.team,
            mode_clash: members.mode_clash,
            handoffs: members.handoffs,
            ..Members::default()
        };
        assert!(!self.members.has_tools());
        Ok(self)
    }
}

fn nested_build(
    member: Agent,
) -> troupekit_core::join::BoxFuture<'static, Result<BuiltAgent, KitError>> {
    troupekit_core::join::nested(Box::pin(member.build()))
}

/// Builds tool member `member` of leader `leader` at depth `nest + 1`,
/// counted in `tree`, the member builds of the whole tree.
/// A member that sets no ledger writes `shared`, the leader's, so the
/// leader's period limits hold for it; one that sets no storage keeps its
/// member runs in `store`, the leader's, when the leader has one. Fails
/// like `Agent::build`, or for a member that leads a team or has memory
/// or knowledge.
async fn build_member(
    mut member: Agent,
    nest: u32,
    leader: &str,
    shared: &Arc<dyn UsageLedger>,
    store: Option<&Arc<dyn CheckpointStore>>,
    tree: &Arc<AtomicUsize>,
) -> Result<BuiltAgent, KitError> {
    member.members.nest = nest + 1;
    member.members.tree_builds = Some(tree.clone());
    if member.ledger.is_none() {
        member.leader_ledger = Some(shared.clone());
    }
    if member.storage.is_memory() {
        member.leader_store = store.cloned();
    }
    let built = nested_build(member).await?;
    if built.is_team() {
        let m = format!(
            "member `{}` leads a team, which cannot run as a tool yet",
            built.persona().name
        );
        return Err(KitError::config(leader, m));
    }
    if built.has_preamble() {
        let m = format!(
            "member `{}` has memory or knowledge, which member runs do not read yet",
            built.persona().name
        );
        return Err(KitError::config(leader, m));
    }
    Ok(built)
}

#[async_trait]
impl Tool for BuiltAgent {
    fn spec(&self) -> &ToolSpec {
        self.agent_tool().spec()
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if self.is_team() {
            return Err(ToolError::Failed(format!(
                "agent `{}` leads a team, which cannot run as a tool yet",
                self.persona().name
            )));
        }
        if self.has_preamble() {
            return Err(ToolError::Failed(format!(
                "agent `{}` has memory or knowledge, which a tool call does not read yet",
                self.persona().name
            )));
        }
        let call = self.agent_tool().call(args, ctx);
        crate::trace::in_trace(self.run_trace().bare_scope(), call).await
    }

    fn uses_network(&self) -> bool {
        !self.is_private()
    }

    fn needs_held_room(&self) -> bool {
        false
    }
}

const TEAM_MEMBERS_MAX: usize = 32;
const RETRY_WAIT_MAX_MS: i64 = 30_000;

/// A team agent's flow and the graph io its nodes run on: the leader's
/// and members' personas, models, tools and evals, the leader's ledger and
/// events, the leader's route ledger, which every member's route
/// records in, and the state key that holds the answer: `answers` for
/// broadcast, which keeps every member's answer, else `output`, and for
/// `tasks` that a run ending with `done` false fails. Built once at
/// `build`, shared by every run.
pub(crate) struct TeamFlow {
    flow: Flow,
    io: KitIo,
    pub(crate) route_ledger: Arc<dyn UsageLedger>,
    answer: &'static str,
    tasks: bool,
}

impl Agent {
    /// Builds a team agent: the leader alone, for its persona, limits and
    /// storage, then the team flow over leader and members. Fails on the
    /// first problem: mode, members, a member's own settings, or the flow.
    pub(crate) async fn build_team(
        mut self,
        traced: Option<crate::trace::Traced>,
    ) -> Result<BuiltAgent, KitError> {
        let name = self.name().to_string();
        let (text, members, answer, tasks) = self.pattern()?;
        assert!(!self.members.is_team(), "the pattern took every member");
        if members.is_empty() || members.len() > TEAM_MEMBERS_MAX {
            let m = format!(
                "a team takes 1 to {TEAM_MEMBERS_MAX} members, got {}",
                members.len()
            );
            return Err(KitError::config(&name, m));
        }
        for m in &members {
            if let Some(what) = m.graph_conflict() {
                let what = what.replace("the graph", "the leader");
                return Err(KitError::config(
                    &name,
                    format!("member `{}` sets its own {what}", m.name()),
                ));
            }
            if !m.storage.is_memory() {
                let what = "checkpoint storage; set it on the leader";
                return Err(KitError::config(
                    &name,
                    format!("member `{}` sets its own {what}", m.name()),
                ));
            }
        }
        #[cfg(feature = "local")]
        if let Some(agent) = std::iter::once(&self)
            .chain(&members)
            .find(|a| a.wants_local())
        {
            let m = format!(
                "team agent `{}` runs an on-device model, which a team does not load yet: give it a cloud model",
                agent.name()
            );
            return Err(KitError::config(&name, m));
        }
        let leader = Box::pin(self.clone().build_in(traced)).await?;
        if leader.has_preamble() {
            let m = "a team leader with memory or knowledge is not built yet";
            return Err(KitError::config(&name, m));
        }
        let mut all: Vec<&Agent> = vec![&self];
        all.extend(members.iter());
        let route_ledger = leader.route_ledger().clone();
        let base = team_io(&name, &all, &leader, &route_ledger)?;
        let io = KitIo::new(base, BTreeMap::new(), leader.store().cloned());
        let retries = self.retries_set.then_some(self.retries);
        let flow = team_flow(&format!("agent:{name}"), &text, retries)?;
        let probe = input_state("build check");
        GraphRun::start(flow.clone(), probe, leader.limits().clone(), &io).await?;
        assert!(!flow.workflow().nodes.is_empty());
        Ok(leader.with_team(TeamFlow {
            flow,
            io,
            route_ledger,
            answer,
            tasks,
        }))
    }

    /// Takes the team or the handoffs off this agent and returns the
    /// pattern TOML, the other agents, the state key of the answer
    /// (`answers` for broadcast, else `output`) and whether the mode is
    /// `tasks`. Names leader and members by persona, the TOML `name` of a
    /// `from_toml` agent, as their persona files are named. Fails for
    /// members and handoffs at once, or for a persona TOML with no name.
    fn pattern(&mut self) -> Result<(String, Vec<Agent>, &'static str, bool), KitError> {
        let name = self.name().to_string();
        let leader = self.persona_identity()?.0;
        let team = self.members.team.take();
        if let Some((a, b)) = self.members.mode_clash.take() {
            let m = format!(
                "members were set in modes `{}` and `{}`; an agent leads its team in one mode",
                a.as_str(),
                b.as_str()
            );
            return Err(KitError::config(&name, m));
        }
        let handoffs = std::mem::take(&mut self.members.handoffs);
        match (team, handoffs.is_empty()) {
            (Some(_), false) => {
                let m = "an agent takes members or handoffs, not both";
                Err(KitError::config(&name, m))
            }
            (Some((mode, members)), true) => {
                let text = team_text(&leader, mode, &persona_names(&members)?)?;
                let answer = if mode == TeamMode::Broadcast {
                    "answers"
                } else {
                    "output"
                };
                Ok((text, members, answer, mode == TeamMode::Tasks))
            }
            (None, false) => {
                let text = handoff_text(&leader, &persona_names(&handoffs)?)?;
                Ok((text, handoffs, "output", false))
            }
            (None, true) => panic!("build_team runs for a team or handoffs"),
        }
    }
}

/// Compiles the team or handoff pattern `text` into its flow, with the
/// leader's `retries`, when set, as the flow's `max_retries`, the run's
/// budget for transient node failures; unset keeps the flow default.
/// Returns the flow, or the pattern error.
fn team_flow(file: &str, text: &str, retries: Option<u32>) -> Result<Flow, KitError> {
    let mut table = patterns::compile(file, text)?;
    assert!(
        !table.contains_key("max_retries"),
        "patterns leave retries to the builder"
    );
    if let Some(r) = retries {
        table.insert("max_retries".into(), Toml::Integer(i64::from(r)));
    }
    let flow_text = toml::to_string(&table)
        .map_err(|e| KitError::config(file, format!("team flow does not serialize: {e}")))?;
    let flow = Flow::parse(file, &flow_text)?;
    assert!(
        retries.is_none_or(|r| flow.max_retries() == r),
        "the flow keeps the leader's retries"
    );
    Ok(flow)
}

/// Returns the persona name of each of `agents`, in order: the TOML
/// `name` of a `from_toml` agent, else its builder name. Output: the
/// names, or the first persona TOML error.
fn persona_names(agents: &[Agent]) -> Result<Vec<String>, KitError> {
    let names = agents
        .iter()
        .map(|a| a.persona_identity().map(|(name, _)| name))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(names.len(), agents.len());
    Ok(names)
}

fn handoff_text(name: &str, agents: &[String]) -> Result<String, KitError> {
    let mut allow = toml::Table::new();
    allow.insert(name.into(), strings(agents));
    let mut handoff = toml::Table::new();
    handoff.insert("start".into(), Toml::String(name.into()));
    handoff.insert("allow".into(), Toml::Table(allow));
    toml::to_string(&file(name, "handoff", handoff))
        .map_err(|e| KitError::config(name, format!("handoffs do not serialize: {e}")))
}

fn team_text(name: &str, mode: TeamMode, members: &[String]) -> Result<String, KitError> {
    let mut team = toml::Table::new();
    team.insert("mode".into(), Toml::String(mode.as_str().into()));
    team.insert("leader".into(), Toml::String(name.into()));
    team.insert("members".into(), strings(members));
    toml::to_string(&file(name, "team", team))
        .map_err(|e| KitError::config(name, format!("team does not serialize: {e}")))
}

fn team_io(
    name: &str,
    agents: &[&Agent],
    leader: &BuiltAgent,
    route_ledger: &Arc<dyn UsageLedger>,
) -> Result<SimpleGraphIo, KitError> {
    let fail = |m: String| KitError::config(name, m);
    let mut registry = ToolRegistry::new();
    let mut agent_io = SimpleIo::new(ToolRegistry::new());
    let mut files: HashMap<String, String> = HashMap::new();
    let mut evals: HashMap<String, EvalFn> = HashMap::new();
    for (i, agent) in agents.iter().enumerate() {
        let key = format!("agent-{i}");
        let prepared = agent.prepare(Some(&key), route_ledger)?;
        let file = format!("{}.toml", prepared.persona.name);
        if troupekit_agent::persona::trace_spec(&file, &prepared.persona_text)
            .map_err(|e| fail(e.to_string()))?
            .is_some()
        {
            return Err(fail(format!(
                "team agent `{}` turns on tracing in its persona; drop its trace keys and set tracing on the team",
                prepared.persona.name
            )));
        }
        if files.insert(file, prepared.persona_text).is_some() {
            return Err(fail(format!(
                "two team agents are named `{}`",
                prepared.persona.name
            )));
        }
        for tool in &prepared.tools {
            share(&mut registry, tool.clone()).map_err(fail)?;
        }
        agent_io.models.insert(key, prepared.handle);
        for (eval, f) in prepared.eval_fns {
            match evals.get(&eval) {
                Some(first) if Arc::ptr_eq(first, &f) => {}
                Some(_) => return Err(fail(format!("eval `{eval}` has two different callbacks"))),
                None => {
                    agent_io.evals.register(&eval, f.clone())?;
                    evals.insert(eval, f);
                }
            }
        }
    }
    assert_eq!(files.len(), agents.len(), "one persona file per team agent");
    let own = leader.io();
    agent_io.tools = registry;
    agent_io.ledger = own.ledger.clone();
    agent_io.events = own.events.clone();
    let agent_io: Arc<dyn AgentIo> = Arc::new(agent_io);
    let loader = PersonaLoader::new(vec![Arc::new(MemorySource::new("team", files))]);
    Ok(SimpleGraphIo::new(agent_io, loader))
}

fn share(registry: &mut ToolRegistry, tool: Arc<dyn Tool>) -> Result<(), String> {
    let name = tool.spec().name.clone();
    match registry.get(&name) {
        Some(existing) if Arc::ptr_eq(&existing, &tool) => Ok(()),
        Some(_) => Err(format!(
            "tool `{name}` is registered by two team agents; pass one shared tool"
        )),
        None => registry.register(tool).map_err(|e| e.to_string()),
    }
}

impl TeamFlow {
    /// Returns the team's io with its members' store behind `keeper`, the
    /// lease of the team run they step under. Output: the io for one run.
    pub(crate) fn kept_io(&self, keeper: Option<LeaseKeeper>) -> KitIo {
        self.io.kept(keeper)
    }

    /// Starts a team run on `input`, one user text, for `finish` to run
    /// under the run's claim and lease. Output: the run and the input text,
    /// or `Config` for an input that is not one text.
    pub(crate) async fn start(
        &self,
        agent: &BuiltAgent,
        input: Input,
    ) -> Result<(GraphRun, String), KitError> {
        let name = &agent.persona().name;
        let messages = input.into_messages();
        let text = match messages.as_slice() {
            [m] if m.role == Role::User && !m.text_content().is_empty() => m.text_content(),
            _ => return Err(KitError::config(name, "a team agent runs on one user text")),
        };
        let state = input_state(&text);
        let limits = agent.limits().clone();
        let run = GraphRun::start(self.flow.clone(), state, limits, &self.io).await?;
        Ok((run, text))
    }

    /// Continues team run `run_id` from its latest checkpoint in `store`
    /// on `io`, under the stricter of its saved limits and the agent's
    /// current ones, and stops once `cancel` is set. Output: the answer,
    /// or `Config` when the checkpoint is not a run of this team's flow.
    pub(crate) async fn resume(
        &self,
        io: &KitIo,
        agent: &BuiltAgent,
        store: &dyn CheckpointStore,
        run_id: RunId,
        cancel: &Cancel,
    ) -> Result<String, KitError> {
        let mut run = GraphRun::restore(store, run_id).await?;
        if run.flow() != self.flow {
            let m =
                format!("run {run_id} was not started by this team; resume it with its own agent");
            return Err(KitError::config(&agent.persona().name, m));
        }
        run.tighten(agent.limits());
        let input = run
            .state()
            .get("input")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let input = input.to_string();
        Ok(self
            .finish(io, &mut run, store, &input, cancel)
            .await?
            .text()
            .to_string())
    }

    /// Steps team run `run` on `io` to its end, saving each step to
    /// `store`, and stops between member steps and during waits once
    /// `cancel` is set. A step another holder took is settled as
    /// `settle_if_lost` does. Output: the outcome, or an error naming the
    /// run: its pause, failure, cancel, lost lease or store error.
    pub(crate) async fn finish(
        &self,
        io: &KitIo,
        run: &mut GraphRun,
        store: &dyn CheckpointStore,
        input: &str,
        cancel: &Cancel,
    ) -> Result<RunOutcome, KitError> {
        let run_id = run.run_id();
        let in_run = |e: CoreError| KitError::in_run(run_id, e.into());
        if store.latest(run_id).await.map_err(in_run)?.is_none() {
            store.save(run.checkpoint()).await.map_err(in_run)?;
        }
        let workflow = self.flow.workflow();
        let cap = 2 * u64::from(workflow.max_steps) + u64::from(workflow.max_retries) + 8;
        let cancelled = || Err(KitError::Cancelled { run_id });
        run.set_stop(cancel.stop());
        cancel.stepped(run.owes(), None);
        for _ in 0..cap {
            if cancel.is_set() {
                return cancelled();
            }
            let before = run.steps();
            let stepped = match run.step_durable(io, store).await {
                Ok(outcome) if run.steps() == before => Ok(outcome),
                Ok(outcome) => keep_run(store, run).await.map(|()| outcome),
                Err(e) => Err(e.into()),
            };
            let outcome = match stepped {
                Ok(outcome) => outcome,
                Err(e) => {
                    let ledger = io.agent().ledger();
                    let e = settle_if_lost(run_id, ledger, run.owed_entries(), e).await;
                    return Err(KitError::in_run(run_id, e));
                }
            };
            cancel.stepped(run.owes(), crate::graph::step_word(&outcome));
            if cancel.is_set() {
                return cancelled();
            }
            let clock = io.base.agent.clock();
            if let Some(at_ms) = owed_retry_at(run, &outcome, workflow.max_retries, clock)? {
                if cancel.sleep(retry_wait(at_ms, clock.now_ms())).await {
                    return cancelled();
                }
                continue;
            }
            match outcome {
                GraphOutcome::Continue => {}
                GraphOutcome::RetryAt { at_ms, .. } => {
                    if cancel.sleep(retry_wait(at_ms, clock.now_ms())).await {
                        return cancelled();
                    }
                }
                GraphOutcome::Waiting(reason) => {
                    return Err(KitError::Paused {
                        run_id: run.run_id(),
                        reason,
                    });
                }
                GraphOutcome::Failed(reason) => {
                    return Err(KitError::Failed {
                        run_id: run.run_id(),
                        reason,
                    });
                }
                GraphOutcome::Done(state) => {
                    if self.tasks && state.get("done") != Some(&Value::Bool(true)) {
                        return Err(KitError::Failed {
                            run_id: run.run_id(),
                            reason: "the tasks leader was not done after its last pass".into(),
                        });
                    }
                    return Ok(team_outcome(run, state, self.answer, input));
                }
            }
        }
        Err(cap_failed(run, cap))
    }
}

/// Returns the wait from `now_ms` to `at_ms`, at most `RETRY_WAIT_MAX_MS`
/// and never below zero. Output: the wait.
fn retry_wait(at_ms: i64, now_ms: i64) -> Duration {
    let wait = at_ms.saturating_sub(now_ms).clamp(0, RETRY_WAIT_MAX_MS);
    Duration::from_millis(u64::try_from(wait).expect("clamped to a non-negative wait"))
}

fn team_outcome(
    run: &GraphRun,
    mut state: Map<String, Value>,
    key: &str,
    input: &str,
) -> RunOutcome {
    let output = state.remove(key).unwrap_or(Value::Null);
    assert!(!state.contains_key(key));
    let text = text_of(&output);
    let messages = vec![
        Message::text(Role::User, input),
        Message::text(Role::Assistant, text.clone()),
    ];
    RunOutcome::team(text, output, run.usage(), run.run_id(), messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit_core::error::CoreError;
    use troupekit_core::event::Usage;
    use troupekit_core::inmem::InMemCheckpoints;
    use troupekit_core::store::UsageLedger;
    use troupekit_graph::testing::{FnModel, text_reply};

    #[derive(Default)]
    struct DownLedger(troupekit_agent::InMemoryLedger);

    #[async_trait]
    impl UsageLedger for DownLedger {
        fn instance_id(&self) -> Option<u64> {
            self.0.instance_id()
        }

        async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
            self.0.period_total(key).await
        }

        async fn record(&self, _key: &str, _usage: Usage) -> Result<(), CoreError> {
            Err(CoreError::Store("database is locked".into()))
        }
    }

    /// A team run stopped at the step cap while it still owes names the key
    /// and amount in its `Failed` reason, as `Retries` does.
    #[tokio::test]
    async fn the_step_cap_error_of_an_owing_team_run_names_its_debt() {
        let model = || -> Arc<dyn troupekit_providers::Model> {
            Arc::new(FnModel::new("fake/m", |_| text_reply("ok", 10)))
        };
        let agent = |name: &str| {
            crate::Agent::new(name)
                .instructions("Do the work.")
                .model("fake/m")
                .model_client(model())
                .price(troupekit_providers::Price {
                    input_usd_micros_per_mtok: 1_000_000,
                    output_usd_micros_per_mtok: 2_000_000,
                    verified: true,
                    long_context: None,
                    search_usd_micros: 0,
                    cache_read_usd_micros_per_mtok: None,
                    cache_write_usd_micros_per_mtok: None,
                })
        };
        let store = Arc::new(InMemCheckpoints::default());
        let built = agent("lead")
            .limits(troupekit_agent::Limits {
                user: Some(troupekit_agent::PeriodLimit {
                    key: "user:u".into(),
                    max_usd_micros: 1_000_000,
                }),
                ..troupekit_agent::Limits::default()
            })
            .ledger(Arc::new(DownLedger::default()))
            .retries(0)
            .checkpoints(crate::Storage::custom(store.clone()))
            .members([agent("a")], crate::TeamMode::Route)
            .build()
            .await
            .unwrap();
        let err = built.run_with("Fix it").await.unwrap_err();
        let KitError::Retries { run_id, .. } = err else {
            panic!("the leader's refused cost ends the run owing: {err:?}");
        };
        let run = GraphRun::restore(store.as_ref(), run_id).await.unwrap();
        assert!(run.owes(), "the saved run keeps the debt");
        let KitError::Failed { reason, .. } = cap_failed(&run, 7) else {
            panic!("the cap error stays Failed");
        };
        assert!(
            reason.starts_with("did not finish within 7 steps; usage ledger: "),
            "{reason}"
        );
        assert!(reason.contains("user:u 20 micro-USD"), "{reason}");
        assert!(
            reason.contains(&run.debt_text(run.owed_tries())),
            "{reason}"
        );
    }
}
