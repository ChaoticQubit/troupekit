use crate::agent::AgentBuilder;
use crate::error::TroupekitError;
use crate::host::{HostTool, ToolBridge, TraceBridge, TraceListener};
use crate::records::{GraphResult, Progress};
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
    /// Starts a builder for a graph named `name`, shown in events and
    /// errors.
    #[uniffi::constructor]
    pub fn new(name: String) -> Arc<Self> {
        Self::wrap(neutral::GraphBuilder::new(name))
    }

    /// Adds node `id` that runs `agent` on the text its feeder wrote.
    /// The agent builder's settings are taken now, so it cannot be built
    /// on its own afterwards.
    pub fn agent(&self, id: String, agent: Arc<AgentBuilder>) -> Arc<Self> {
        Self::wrap(self.0.agent(id, agent.0.clone()))
    }

    /// Adds node `id` that calls host tool `tool`; its argument names
    /// must be the ids of the nodes that feed it (`input` for the first).
    pub fn step(&self, id: String, tool: Arc<dyn HostTool>) -> Arc<Self> {
        Self::wrap(self.0.step(id, Arc::new(ToolBridge(tool))))
    }

    /// Connects node `from` to node `to`. Without edges the nodes run in
    /// the order they were added.
    pub fn edge(&self, from: String, to: String) -> Arc<Self> {
        Self::wrap(self.0.edge(from, to))
    }

    /// Keeps graph checkpoints in the SQLite file at `path`, so runs
    /// survive a restart. Needed by `start` and `resume_for`.
    pub fn sqlite(&self, path: String) -> Arc<Self> {
        Self::wrap(self.0.sqlite(path))
    }

    /// Caps the steps of one graph run.
    /// Zero is refused at build.
    pub fn max_steps(&self, steps: u32) -> Arc<Self> {
        Self::wrap(self.0.max_steps(steps))
    }

    /// Sets how often a failed node is retried.
    /// Bounded by the graph engine; checked at build.
    pub fn retries(&self, retries: u32) -> Arc<Self> {
        Self::wrap(self.0.retries(retries))
    }

    /// Turns tracing on with every category, or off. Default off.
    /// Spans go to `trace_listener`, `trace_jsonl` or the default file.
    pub fn tracing(&self, on: bool) -> Arc<Self> {
        Self::wrap(self.0.tracing(on))
    }

    /// Turns tracing on for the named categories only, such as `tools`
    /// or `models`; an empty list turns it off. An unknown name fails
    /// the build with `InvalidArgument`.
    pub fn trace(&self, categories: Vec<String>) -> Arc<Self> {
        Self::wrap(self.0.trace(categories))
    }

    /// Keeps prompt, reply and tool text in spans. Default off: spans
    /// then hold byte counts only. Keys are scrubbed either way.
    pub fn trace_content(&self, on: bool) -> Arc<Self> {
        Self::wrap(self.0.trace_content(on))
    }

    /// Writes trace records to the new JSON Lines file `path`; an
    /// existing file is refused at build. Replaces `trace_listener`.
    pub fn trace_jsonl(&self, path: String) -> Arc<Self> {
        Self::wrap(self.0.trace_jsonl(path))
    }

    /// Sends each trace record to `listener` instead of a file.
    /// Replaces `trace_jsonl`; takes effect only with tracing on.
    pub fn trace_listener(&self, listener: Arc<dyn TraceListener>) -> Arc<Self> {
        Self::wrap(self.0.trace_listener(Arc::new(TraceBridge(listener))))
    }

    /// Refuses a law file: no run enforces explicit laws yet, so `build`
    /// returns `Unsupported`. An over-cap path is `InvalidArgument` and a
    /// path with `..` is `Config`, both checked first.
    pub fn laws(&self, path: String) -> Arc<Self> {
        Self::wrap(self.0.laws(path))
    }

    /// Refuses a law given as text: no run enforces explicit laws yet,
    /// so `build` returns `Unsupported`. Over-cap text is
    /// `InvalidArgument`, checked first.
    pub fn law(&self, text: String) -> Arc<Self> {
        Self::wrap(self.0.law(text))
    }

    /// Turns the built-in laws on or off.
    /// On by default.
    pub fn auto_laws(&self, on: bool) -> Arc<Self> {
        Self::wrap(self.0.auto_laws(on))
    }

    /// Checks the nodes, edges, agents, tools and storage and returns a ready graph.
    ///
    /// Wraps [`neutral::GraphBuilder::build`].
    ///
    /// # Errors
    ///
    /// The errors of [`neutral::GraphBuilder::build`], as
    /// [`TroupekitError::Failure`] with the code as a number.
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
    /// Runs the graph on `input` to the end and returns the last output as JSON text.
    ///
    /// Wraps [`neutral::GraphHandle::run`].
    ///
    /// # Errors
    ///
    /// The errors of [`neutral::GraphHandle::run`], as
    /// [`TroupekitError::Failure`] with the code as a number.
    pub async fn run(&self, input: String) -> Result<String, TroupekitError> {
        Ok(self.0.run(input).await?)
    }

    /// Runs the graph on `input` to the end and returns the whole result.
    ///
    /// Wraps [`neutral::GraphHandle::run_result`].
    ///
    /// # Errors
    ///
    /// The errors of [`neutral::GraphHandle::run_result`], as
    /// [`TroupekitError::Failure`] with the code as a number.
    pub async fn run_result(&self, input: String) -> Result<GraphResult, TroupekitError> {
        Ok(self.0.run_result(input).await?.into())
    }

    /// Starts a graph run on `input` and returns its run id.
    ///
    /// Wraps [`neutral::GraphHandle::start`].
    ///
    /// # Errors
    ///
    /// The errors of [`neutral::GraphHandle::start`], as
    /// [`TroupekitError::Failure`] with the code as a number.
    pub async fn start(&self, input: String) -> Result<String, TroupekitError> {
        Ok(self.0.start(input).await?)
    }

    /// Continues graph run `run_id` from its last checkpoint to the end.
    ///
    /// Wraps [`neutral::GraphHandle::resume`].
    ///
    /// # Errors
    ///
    /// The errors of [`neutral::GraphHandle::resume`], as
    /// [`TroupekitError::Failure`] with the code as a number.
    pub async fn resume(&self, run_id: String) -> Result<String, TroupekitError> {
        Ok(self.0.resume(run_id).await?)
    }

    /// Continues graph run `run_id` for about `budget_ms` milliseconds.
    ///
    /// Wraps [`neutral::GraphHandle::resume_for`].
    ///
    /// # Errors
    ///
    /// The errors of [`neutral::GraphHandle::resume_for`], as
    /// [`TroupekitError::Failure`] with the code as a number.
    pub async fn resume_for(
        &self,
        run_id: String,
        budget_ms: u64,
    ) -> Result<Progress, TroupekitError> {
        Ok(self.0.resume_for(run_id, budget_ms).await?.into())
    }

    /// Starts a graph run on `input` and returns its event stream.
    ///
    /// Wraps [`neutral::GraphHandle::stream`].
    ///
    /// # Errors
    ///
    /// The errors of [`neutral::GraphHandle::stream`], as
    /// [`TroupekitError::Failure`] with the code as a number.
    pub async fn stream(&self, input: String) -> Result<Arc<RunStream>, TroupekitError> {
        Ok(Arc::new(RunStream(self.0.stream(input).await?)))
    }
}
