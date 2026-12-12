use async_trait::async_trait;
use std::sync::Arc;
use troupekit_agent::{
    AgentError, AgentIo, Embedder, EvalRegistry, EventSink, ModelHandle, Persona, UsageLedger,
};
use troupekit_core::clock::Clock;
use troupekit_core::store::{CheckpointStore, InteractionStore, ResponseCache, VectorStore};
use troupekit_graph::{Conditions, Flow, GraphError, GraphIo};
use troupekit_tools::ToolRegistry;
use troupekit_trace::TraceSpec;

/// The [`AgentIo`] of one job: every call goes to the runner's io, except
/// the ledger, which is the job's own.
struct JobAgentIo {
    io: Arc<dyn GraphIo>,
    ledger: Arc<dyn UsageLedger>,
}

#[async_trait]
impl AgentIo for JobAgentIo {
    async fn model(&self, selector: &str) -> Result<ModelHandle, AgentError> {
        self.io.agent().model(selector).await
    }

    fn tools(&self) -> &ToolRegistry {
        self.io.agent().tools()
    }

    fn evals(&self) -> &EvalRegistry {
        self.io.agent().evals()
    }

    fn ledger(&self) -> &dyn UsageLedger {
        self.ledger.as_ref()
    }

    fn events(&self) -> &dyn EventSink {
        self.io.agent().events()
    }

    fn clock(&self) -> &dyn Clock {
        self.io.agent().clock()
    }

    fn interactions(&self) -> Option<&dyn InteractionStore> {
        self.io.agent().interactions()
    }

    fn response_cache(&self) -> Option<&dyn ResponseCache> {
        self.io.agent().response_cache()
    }

    fn cache_embedder(&self) -> Option<&dyn Embedder> {
        self.io.agent().cache_embedder()
    }

    fn cache_vectors(&self) -> Option<&dyn VectorStore> {
        self.io.agent().cache_vectors()
    }
}

/// The [`GraphIo`] of one job: the runner's io with the job's ledger on
/// every path that reaches the ledger, the agent io of graph nodes and the
/// shared handle that delegating agent nodes and their members use.
pub(crate) struct JobIo {
    io: Arc<dyn GraphIo>,
    agent: Arc<JobAgentIo>,
}

impl JobIo {
    /// Wraps `io` so its ledger is `ledger`. Output: the job's io.
    pub(crate) fn new(io: Arc<dyn GraphIo>, ledger: Arc<dyn UsageLedger>) -> Self {
        let agent = Arc::new(JobAgentIo {
            io: io.clone(),
            ledger,
        });
        Self { io, agent }
    }
}

#[async_trait]
impl GraphIo for JobIo {
    fn agent(&self) -> &dyn AgentIo {
        self.agent.as_ref()
    }

    async fn persona(&self, name: &str) -> Result<Persona, AgentError> {
        self.io.persona(name).await
    }

    fn conditions(&self) -> &Conditions {
        self.io.conditions()
    }

    async fn persona_trace(&self, name: &str) -> Option<TraceSpec> {
        self.io.persona_trace(name).await
    }

    fn agent_arc(&self) -> Option<Arc<dyn AgentIo>> {
        self.io.agent_arc().map(|_| {
            let agent: Arc<dyn AgentIo> = self.agent.clone();
            agent
        })
    }

    fn checkpoints(&self) -> Option<Arc<dyn CheckpointStore>> {
        self.io.checkpoints()
    }

    fn allow_model(&self, node: &str, persona: &Persona, selector: &str) -> Result<(), String> {
        self.io.allow_model(node, persona, selector)
    }

    async fn flow(&self, name: &str) -> Result<Flow, GraphError> {
        self.io.flow(name).await
    }
}
