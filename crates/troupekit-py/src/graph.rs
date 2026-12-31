use crate::agent::AgentBuilder;
use crate::block::{Cancel, flag, wait, wait_or_cancel};
use crate::host::{PyTool, PyTraceListener};
use crate::records::log_level_of;
use crate::records::{Checkpoint, ForkLink, GraphResult, Progress, QuestionRoute, Reducer};
use crate::records::{SqliteOptions, StoreKey};
use crate::stream::RunStream;
use pyo3::prelude::*;
use std::sync::Arc;
use troupekit_ffi_core as neutral;

/// Builds a graph of agents and tool steps, as the kit's `Graph` does.
/// Wraps the neutral `GraphBuilder`; every setter returns a new builder and
/// forwards unchanged. `build` validates the graph.
#[pyclass(frozen, module = "troupekit")]
pub struct GraphBuilder(Arc<neutral::GraphBuilder>);

#[pymethods]
impl GraphBuilder {
    #[new]
    fn new(name: String) -> Self {
        GraphBuilder(neutral::GraphBuilder::new(name))
    }

    fn agent(&self, id: String, agent: PyRef<'_, AgentBuilder>) -> Self {
        GraphBuilder(self.0.agent(id, agent.0.clone()))
    }

    fn step(&self, py: Python<'_>, id: String, tool: Py<PyAny>) -> PyResult<Self> {
        let tool = Arc::new(PyTool::new(py, tool)?);
        Ok(GraphBuilder(self.0.step(id, tool)))
    }

    fn edge(&self, from: String, to: String) -> Self {
        GraphBuilder(self.0.edge(from, to))
    }

    fn parallel(&self, from: String, to: Vec<String>) -> Self {
        GraphBuilder(self.0.parallel(from, to))
    }

    fn join(&self, id: String, from: Vec<String>) -> Self {
        GraphBuilder(self.0.join(id, from))
    }

    fn join_any(&self, id: String, from: Vec<String>) -> Self {
        GraphBuilder(self.0.join_any(id, from))
    }

    fn approval(&self, id: String, prompt: String) -> Self {
        GraphBuilder(self.0.approval(id, prompt))
    }

    fn question(&self, id: String, prompt: String, routes: Vec<QuestionRoute>) -> Self {
        GraphBuilder(
            self.0
                .question(id, prompt, routes.into_iter().map(Into::into).collect()),
        )
    }

    fn reducer(&self, join: String, reducer: Reducer) -> Self {
        GraphBuilder(self.0.reducer(join, reducer.into()))
    }

    fn sqlite(&self, path: String) -> Self {
        GraphBuilder(self.0.sqlite(path))
    }

    fn lease_ms(&self, lease_ms: u64) -> Self {
        GraphBuilder(self.0.lease_ms(lease_ms))
    }

    #[pyo3(signature = (path, options=None, key=None))]
    fn sqlite_with(
        &self,
        path: String,
        options: Option<SqliteOptions>,
        key: Option<PyRef<'_, StoreKey>>,
    ) -> Self {
        let options = options.map_or_else(Default::default, Into::into);
        GraphBuilder(
            self.0
                .sqlite_with(path, options, key.map(|key| key.0.clone())),
        )
    }

    fn max_steps(&self, steps: u32) -> Self {
        GraphBuilder(self.0.max_steps(steps))
    }

    fn retries(&self, retries: u32) -> Self {
        GraphBuilder(self.0.retries(retries))
    }

    fn tracing(&self, on: bool) -> Self {
        GraphBuilder(self.0.tracing(on))
    }

    fn trace(&self, categories: Vec<String>) -> Self {
        GraphBuilder(self.0.trace(categories))
    }

    fn trace_content(&self, on: bool) -> Self {
        GraphBuilder(self.0.trace_content(on))
    }

    /// Turns the process-wide log on at `LogLevel.Info`, or off. The same as
    /// `log_level`; the last call of either wins. Without a call the
    /// log is on at `Info`; `log_level` says what `TROUPEKIT_LOG` changes, what
    /// the log holds and where it goes.
    fn logging(&self, on: bool) -> Self {
        GraphBuilder(self.0.logging(on))
    }

    /// Turns the process-wide log on at `level`, a `LogLevel`, or off with
    /// `LogLevel.Off`. The last call of this or `logging` wins. Any other
    /// value raises `TroupekitError`.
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
    /// before the first agent or graph is built.
    fn log_level(&self, level: &Bound<'_, PyAny>) -> PyResult<Self> {
        Ok(GraphBuilder(self.0.log_level(log_level_of(level)?)))
    }

    fn trace_jsonl(&self, path: String) -> Self {
        GraphBuilder(self.0.trace_jsonl(path))
    }

    fn trace_listener(&self, listener: Py<PyAny>) -> Self {
        GraphBuilder(self.0.trace_listener(Arc::new(PyTraceListener(listener))))
    }

    fn laws(&self, path: String) -> Self {
        GraphBuilder(self.0.laws(path))
    }

    fn law(&self, text: String) -> Self {
        GraphBuilder(self.0.law(text))
    }

    fn auto_laws(&self, on: bool) -> Self {
        GraphBuilder(self.0.auto_laws(on))
    }

    fn build(&self, py: Python<'_>) -> PyResult<GraphHandle> {
        wait(py, self.0.build()).map(GraphHandle)
    }
}

/// A built graph: runs, starts, resumes and streams, as the kit's `BuiltGraph`.
/// Every call blocks with the GIL released; `troupekit.aio` has async forms.
/// Safe to share between Python threads.
#[pyclass(frozen, module = "troupekit")]
pub struct GraphHandle(Arc<neutral::GraphHandle>);

#[pymethods]
impl GraphHandle {
    #[pyo3(signature = (input, *, _cancel=None))]
    fn run(
        &self,
        py: Python<'_>,
        input: String,
        _cancel: Option<PyRef<'_, Cancel>>,
    ) -> PyResult<String> {
        wait_or_cancel(py, self.0.run(input), flag(_cancel))
    }

    #[pyo3(signature = (input, *, _cancel=None))]
    fn run_result(
        &self,
        py: Python<'_>,
        input: String,
        _cancel: Option<PyRef<'_, Cancel>>,
    ) -> PyResult<GraphResult> {
        wait_or_cancel(py, self.0.run_result(input), flag(_cancel)).map(Into::into)
    }

    fn start(&self, py: Python<'_>, input: String) -> PyResult<String> {
        wait(py, self.0.start(input))
    }

    #[pyo3(signature = (run_id, *, _cancel=None))]
    fn resume(
        &self,
        py: Python<'_>,
        run_id: String,
        _cancel: Option<PyRef<'_, Cancel>>,
    ) -> PyResult<String> {
        wait_or_cancel(py, self.0.resume(run_id), flag(_cancel))
    }

    #[pyo3(signature = (run_id, budget_ms, *, _cancel=None))]
    fn resume_for(
        &self,
        py: Python<'_>,
        run_id: String,
        budget_ms: u64,
        _cancel: Option<PyRef<'_, Cancel>>,
    ) -> PyResult<Progress> {
        wait_or_cancel(py, self.0.resume_for(run_id, budget_ms), flag(_cancel)).map(Into::into)
    }

    fn history(&self, py: Python<'_>, run_id: String) -> PyResult<Vec<Checkpoint>> {
        wait(py, self.0.history(run_id)).map(|h| h.into_iter().map(Into::into).collect())
    }

    fn fork(&self, py: Python<'_>, run_id: String, step: u64) -> PyResult<String> {
        wait(py, self.0.fork(run_id, step))
    }

    fn forks(&self, py: Python<'_>, run_id: String) -> PyResult<Vec<ForkLink>> {
        wait(py, self.0.forks(run_id)).map(|l| l.into_iter().map(Into::into).collect())
    }

    fn replay_from(&self, py: Python<'_>, run_id: String, node: String) -> PyResult<String> {
        wait(py, self.0.replay_from(run_id, node))
    }

    #[pyo3(signature = (run_id, node, value_json, *, _cancel=None))]
    fn answer(
        &self,
        py: Python<'_>,
        run_id: String,
        node: String,
        value_json: String,
        _cancel: Option<PyRef<'_, Cancel>>,
    ) -> PyResult<String> {
        wait_or_cancel(py, self.0.answer(run_id, node, value_json), flag(_cancel))
    }

    fn update_state(
        &self,
        py: Python<'_>,
        run_id: String,
        node: String,
        value_json: String,
    ) -> PyResult<()> {
        wait(py, self.0.update_state(run_id, node, value_json))
    }

    fn stream(&self, py: Python<'_>, input: String) -> PyResult<RunStream> {
        wait(py, self.0.stream(input)).map(RunStream)
    }
}
