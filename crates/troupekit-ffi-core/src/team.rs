use crate::agent::AgentBuilder;
use crate::error::{ErrorCode, FfiError};
use crate::records::FfiTeamMode;
use std::sync::Arc;
use troupekit_kit::Agent;

impl AgentBuilder {
    /// Takes the settings of every builder in `members`, as
    /// `GraphBuilder.agent` does, before this builder's lock is held.
    /// Output: the member agents, or `InvalidArgument` when this builder
    /// is among them, or the first member's own error.
    fn take_members(
        self: &Arc<Self>,
        members: &[Arc<AgentBuilder>],
    ) -> Result<Vec<Agent>, FfiError> {
        if members.iter().any(|m| Arc::ptr_eq(m, self)) {
            return Err(FfiError::new(
                ErrorCode::InvalidArgument,
                "an agent cannot be its own member",
            ));
        }
        let taken: Vec<Agent> = members.iter().map(|m| m.take()).collect::<Result<_, _>>()?;
        assert_eq!(taken.len(), members.len(), "one agent per member builder");
        Ok(taken)
    }

    /// Adds `member` as a tool named after it; the member runs to its end
    /// inside the call and its answer comes back as untrusted text. Its
    /// settings are taken now. Output: the same builder, for chaining.
    pub fn agent_tool(self: &Arc<Self>, member: Arc<AgentBuilder>) -> Arc<Self> {
        let taken = self.take_members(std::slice::from_ref(&member));
        self.update(|agent| Ok(taken?.into_iter().fold(agent, Agent::agent_tool)))
    }

    /// Adds `coworkers` behind the `delegate_work` and `ask_question`
    /// tools. Their settings are taken now; `build` refuses an empty set,
    /// duplicate names and more than 64. Output: the same builder.
    pub fn delegates(self: &Arc<Self>, coworkers: Vec<Arc<AgentBuilder>>) -> Arc<Self> {
        let taken = self.take_members(&coworkers);
        self.update(|agent| Ok(agent.delegates(taken?)))
    }

    /// Makes this agent the leader of a team of `members` working in
    /// `mode`; members run under the leader's limits, ledger and storage.
    /// Their settings are taken now. Output: the same builder.
    pub fn members(
        self: &Arc<Self>,
        members: Vec<Arc<AgentBuilder>>,
        mode: FfiTeamMode,
    ) -> Arc<Self> {
        let taken = self.take_members(&members);
        self.update(|agent| Ok(agent.members(taken?, mode.into())))
    }

    /// Makes this agent the manager of a crew of `members`: it hands them
    /// work and gives the final answer. Same as `members` in `Coordinate`
    /// mode until the kit's crew builder lands. Output: the same builder.
    pub fn manages(self: &Arc<Self>, members: Vec<Arc<AgentBuilder>>) -> Arc<Self> {
        let taken = self.take_members(&members);
        self.update(|agent| Ok(agent.manages(taken?)))
    }

    /// Lets this agent answer itself or hand the request to one of
    /// `agents`, which then answers it. Their settings are taken now.
    /// Output: the same builder, for chaining.
    pub fn handoffs(self: &Arc<Self>, agents: Vec<Arc<AgentBuilder>>) -> Arc<Self> {
        let taken = self.take_members(&agents);
        self.update(|agent| Ok(agent.handoffs(taken?)))
    }
}
