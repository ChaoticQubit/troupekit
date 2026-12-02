use crate::agent::AgentBuilder;
use crate::cancel::{neutral as neutral_token, CancelToken};
use crate::error::TroupekitError;
use crate::host::{HostTool, ToolBridge, TraceBridge, TraceListener};
use crate::records::{Checkpoint, ForkLink, GraphResult, Progress, QuestionRoute, Reducer};
use crate::store::{SqliteOptions, StoreKey};
use crate::stream::RunStream;
use std::sync::Arc;
use troupekit_ffi_core as neutral;

/// Builds a graph of agents and tool steps, as the kit's `Graph` does.
/// Wraps the neutral `GraphBuilder`; every setter returns a new builder and
/// forwards unchanged. `build` validates the graph.
#[derive(Debug, uniffi::Object)]
pub struct GraphBuilder(Arc<neutral::GraphBuilder>);

impl GraphBuilder {
    fn wrap(inner: Arc<neutral::GraphBuilder>) -> Arc<GraphBuilder> {
        Arc::new(GraphBuilder(inner))
    }
}

#[uniffi::export]
impl GraphBuilder {
    #[uniffi::constructor]
    pub fn new(name: String) -> Arc<Self> {
        Self::wrap(neutral::GraphBuilder::new(name))
    }

    pub fn agent(&self, id: String, agent: Arc<AgentBuilder>) -> Arc<Self> {
        Self::wrap(self.0.agent(id, agent.0.clone()))
    }

    pub fn step(&self, id: String, tool: Arc<dyn HostTool>) -> Arc<Self> {
        Self::wrap(self.0.step(id, Arc::new(ToolBridge(tool))))
    }

    pub fn edge(&self, from: String, to: String) -> Arc<Self> {
        Self::wrap(self.0.edge(from, to))
    }

    pub fn parallel(&self, from: String, to: Vec<String>) -> Arc<Self> {
        Self::wrap(self.0.parallel(from, to))
    }

    pub fn join(&self, id: String, from: Vec<String>) -> Arc<Self> {
        Self::wrap(self.0.join(id, from))
    }

    pub fn join_any(&self, id: String, from: Vec<String>) -> Arc<Self> {
        Self::wrap(self.0.join_any(id, from))
    }

    pub fn approval(&self, id: String, prompt: String) -> Arc<Self> {
        Self::wrap(self.0.approval(id, prompt))
    }

    pub fn question(&self, id: String, prompt: String, routes: Vec<QuestionRoute>) -> Arc<Self> {
        Self::wrap(
            self.0
                .question(id, prompt, routes.into_iter().map(Into::into).collect()),
        )
    }

    pub fn reducer(&self, join: String, reducer: Reducer) -> Arc<Self> {
        Self::wrap(self.0.reducer(join, reducer.into()))
    }

    pub fn sqlite(&self, path: String) -> Arc<Self> {
        Self::wrap(self.0.sqlite(path))
    }

    pub fn lease_ms(&self, lease_ms: u64) -> Arc<Self> {
        Self::wrap(self.0.lease_ms(lease_ms))
    }

    #[uniffi::method(default(key = None))]
    pub fn sqlite_with(
        &self,
        path: String,
        options: SqliteOptions,
        key: Option<Arc<StoreKey>>,
    ) -> Arc<Self> {
        let options = options.into();
        let key = key.map(|key| key.0.clone());
        Self::wrap(self.0.sqlite_with(path, options, key))
    }

    pub fn max_steps(&self, steps: u32) -> Arc<Self> {
        Self::wrap(self.0.max_steps(steps))
    }

    pub fn retries(&self, retries: u32) -> Arc<Self> {
        Self::wrap(self.0.retries(retries))
    }

    pub fn tracing(&self, on: bool) -> Arc<Self> {
        Self::wrap(self.0.tracing(on))
    }

    pub fn trace(&self, categories: Vec<String>) -> Arc<Self> {
        Self::wrap(self.0.trace(categories))
    }

    pub fn trace_content(&self, on: bool) -> Arc<Self> {
        Self::wrap(self.0.trace_content(on))
    }

    pub fn trace_jsonl(&self, path: String) -> Arc<Self> {
        Self::wrap(self.0.trace_jsonl(path))
    }

    pub fn trace_listener(&self, listener: Arc<dyn TraceListener>) -> Arc<Self> {
        Self::wrap(self.0.trace_listener(Arc::new(TraceBridge(listener))))
    }

    pub fn laws(&self, path: String) -> Arc<Self> {
        Self::wrap(self.0.laws(path))
    }

    pub fn law(&self, text: String) -> Arc<Self> {
        Self::wrap(self.0.law(text))
    }

    pub fn auto_laws(&self, on: bool) -> Arc<Self> {
        Self::wrap(self.0.auto_laws(on))
    }

    pub async fn build(&self) -> Result<Arc<GraphHandle>, TroupekitError> {
        Ok(Arc::new(GraphHandle(self.0.build().await?)))
    }
}

/// A built graph: runs, starts, resumes and streams, as the kit's `BuiltGraph`.
/// Wraps the neutral `GraphHandle`; every method forwards unchanged.
/// Safe to share between threads.
#[derive(Debug, uniffi::Object)]
pub struct GraphHandle(Arc<neutral::GraphHandle>);

#[uniffi::export]
impl GraphHandle {
    #[uniffi::method(default(cancel = None))]
    pub async fn run(
        &self,
        input: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<String, TroupekitError> {
        Ok(neutral::until_cancelled(neutral_token(&cancel), self.0.run(input)).await?)
    }

    #[uniffi::method(default(cancel = None))]
    pub async fn run_result(
        &self,
        input: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<GraphResult, TroupekitError> {
        Ok(
            neutral::until_cancelled(neutral_token(&cancel), self.0.run_result(input))
                .await?
                .into(),
        )
    }

    pub async fn start(&self, input: String) -> Result<String, TroupekitError> {
        Ok(self.0.start(input).await?)
    }

    #[uniffi::method(default(cancel = None))]
    pub async fn resume(
        &self,
        run_id: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<String, TroupekitError> {
        Ok(neutral::until_cancelled(neutral_token(&cancel), self.0.resume(run_id)).await?)
    }

    #[uniffi::method(default(cancel = None))]
    pub async fn resume_for(
        &self,
        run_id: String,
        budget_ms: u64,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<Progress, TroupekitError> {
        Ok(
            neutral::until_cancelled(neutral_token(&cancel), self.0.resume_for(run_id, budget_ms))
                .await?
                .into(),
        )
    }

    pub async fn stream(&self, input: String) -> Result<Arc<RunStream>, TroupekitError> {
        Ok(Arc::new(RunStream(self.0.stream(input).await?)))
    }

    pub async fn history(&self, run_id: String) -> Result<Vec<Checkpoint>, TroupekitError> {
        Ok(self
            .0
            .history(run_id)
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    pub async fn fork(&self, run_id: String, step: u64) -> Result<String, TroupekitError> {
        Ok(self.0.fork(run_id, step).await?)
    }

    pub async fn forks(&self, run_id: String) -> Result<Vec<ForkLink>, TroupekitError> {
        Ok(self
            .0
            .forks(run_id)
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    pub async fn replay_from(
        &self,
        run_id: String,
        node: String,
    ) -> Result<String, TroupekitError> {
        Ok(self.0.replay_from(run_id, node).await?)
    }

    #[uniffi::method(default(cancel = None))]
    pub async fn answer(
        &self,
        run_id: String,
        node: String,
        value_json: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<String, TroupekitError> {
        Ok(neutral::until_cancelled(
            neutral_token(&cancel),
            self.0.answer(run_id, node, value_json),
        )
        .await?)
    }

    pub async fn update_state(
        &self,
        run_id: String,
        node: String,
        value_json: String,
    ) -> Result<(), TroupekitError> {
        Ok(self.0.update_state(run_id, node, value_json).await?)
    }
}
