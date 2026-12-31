use crate::agent::{AgentBuilder, LogLevel};
use crate::cancel::{CancelToken, neutral as neutral_token};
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

    /// Keeps graph checkpoints in the SQLite file at `path`, so runs
    /// survive a restart. Needed by `start` and `resume_for`.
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

    /// Turns the process-wide log on at the `Info` level, or off. The same
    /// as `log_level`; the last call of either wins. Without a call the
    /// log is on at `Info`; `log_level` says what `TROUPEKIT_LOG` changes, what
    /// the log holds and where it goes.
    pub fn logging(&self, on: bool) -> Arc<Self> {
        Self::wrap(self.0.logging(on))
    }

    /// Turns the process-wide log on at `level`, or off with `Off`. The last
    /// call of this or `logging` wins.
    ///
    /// The log holds one JSON line per record of every trace category at or
    /// above `level`, whatever `trace` lists: runs, model calls, tool calls
    /// and failures. Prompts, replies and tool text are withheld, also with
    /// `trace_content` on, and keys are removed. Warnings and errors also go
    /// to stderr.
    ///
    /// It is one log per process, in the folder named by
    /// `TROUPEKIT_LOG_DIR`, else by `set_log_dir`, else `./logs`.
    /// `TROUPEKIT_LOG=off` turns it off whatever the code says; otherwise the
    /// code, `Off` included, wins over the variable. Without a call, the
    /// variable sets the level, and with neither the log is on at `Info`. A
    /// log that cannot be written never fails `build` or a run.
    ///
    /// A phone app has no default folder, so nothing is written there unless
    /// `TROUPEKIT_LOG_DIR` names one or the app calls `set_log_dir`
    /// (`setLogDir` in Swift and Kotlin) before the first agent or graph is
    /// built.
    pub fn log_level(&self, level: LogLevel) -> Arc<Self> {
        Self::wrap(self.0.log_level(level.into()))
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
    /// # Errors
    ///
    /// The errors of the neutral `GraphBuilder.build`, as a
    /// `TroupekitError` failure with the code as a number.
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
    /// # Errors
    ///
    /// The errors of the neutral `GraphHandle.run`, as a
    /// `TroupekitError` failure with the code as a number.
    #[uniffi::method(default(cancel = None))]
    pub async fn run(
        &self,
        input: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<String, TroupekitError> {
        Ok(neutral::until_cancelled(neutral_token(&cancel), self.0.run(input)).await?)
    }

    /// Runs the graph on `input` to the end and returns the whole result.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `GraphHandle.run_result`, as a
    /// `TroupekitError` failure with the code as a number.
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

    /// Starts a graph run on `input` and returns its run id.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `GraphHandle.start`, as a
    /// `TroupekitError` failure with the code as a number.
    pub async fn start(&self, input: String) -> Result<String, TroupekitError> {
        Ok(self.0.start(input).await?)
    }

    /// Continues graph run `run_id` from its last checkpoint to the end.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `GraphHandle.resume`, as a
    /// `TroupekitError` failure with the code as a number.
    #[uniffi::method(default(cancel = None))]
    pub async fn resume(
        &self,
        run_id: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<String, TroupekitError> {
        Ok(neutral::until_cancelled(neutral_token(&cancel), self.0.resume(run_id)).await?)
    }

    /// Continues graph run `run_id` for about `budget_ms` milliseconds.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `GraphHandle.resume_for`, as a
    /// `TroupekitError` failure with the code as a number.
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

    /// Starts a graph run on `input` and returns its event stream.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `GraphHandle.stream`, as a
    /// `TroupekitError` failure with the code as a number.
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
