use crate::block::{Cancel, check_runtime, flag, wait, wait_or_cancel};
use crate::host::{PyModel, PyTool, PyTraceListener, PyTransport};
use crate::records::{Checkpoint, Progress, RunResult, TeamMode, log_level_of};
use crate::records::{SqliteOptions, StoreKey};
use crate::stream::RunStream;
use pyo3::prelude::*;
use std::sync::Arc;
use troupekit_ffi_core as neutral;

#[cfg(feature = "knowledge")]
use crate::host::PyEmbedder;
#[cfg(feature = "knowledge")]
use crate::records::{KnowledgeConfig, MemoryConfig};

/// Builds one agent in code or from a persona TOML, as the kit builder does.
/// Wraps the neutral `AgentBuilder`; every setter returns a new builder and
/// forwards unchanged. `build` validates everything.
#[pyclass(frozen, module = "troupekit")]
pub struct AgentBuilder(pub(crate) Arc<neutral::AgentBuilder>);

#[pymethods]
impl AgentBuilder {
    #[new]
    fn new(name: String) -> Self {
        AgentBuilder(neutral::AgentBuilder::new(name))
    }

    #[staticmethod]
    fn from_toml(text: String) -> Self {
        AgentBuilder(neutral::AgentBuilder::from_toml(text))
    }

    #[staticmethod]
    fn from_toml_file(path: String) -> Self {
        AgentBuilder(neutral::AgentBuilder::from_toml_file(path))
    }

    fn model(&self, selector: String) -> Self {
        AgentBuilder(self.0.model(selector))
    }

    fn instructions(&self, text: String) -> Self {
        AgentBuilder(self.0.instructions(text))
    }

    fn display_name(&self, text: String) -> Self {
        AgentBuilder(self.0.display_name(text))
    }

    fn role(&self, text: String) -> Self {
        AgentBuilder(self.0.role(text))
    }

    fn goal(&self, text: String) -> Self {
        AgentBuilder(self.0.goal(text))
    }

    fn tool(&self, py: Python<'_>, tool: Py<PyAny>) -> PyResult<Self> {
        let tool = PyTool::shared(py, tool)?;
        Ok(AgentBuilder(self.0.tool(tool)))
    }

    fn eval(&self, call: String) -> Self {
        AgentBuilder(self.0.eval(call))
    }

    fn max_turns(&self, turns: u32) -> Self {
        AgentBuilder(self.0.max_turns(turns))
    }

    fn max_tokens(&self, tokens: u32) -> Self {
        AgentBuilder(self.0.max_tokens(tokens))
    }

    fn retries(&self, retries: u32) -> Self {
        AgentBuilder(self.0.retries(retries))
    }

    fn sqlite(&self, path: String) -> Self {
        AgentBuilder(self.0.sqlite(path))
    }

    #[pyo3(signature = (path, key, max_usd_micros, hold_ms=None))]
    fn spend_ledger(
        &self,
        py: Python<'_>,
        path: String,
        key: String,
        max_usd_micros: u64,
        hold_ms: Option<u64>,
    ) -> PyResult<Self> {
        check_runtime(py)?;
        Ok(AgentBuilder(self.0.spend_ledger(
            path,
            key,
            max_usd_micros,
            hold_ms,
        )))
    }

    fn lease_ms(&self, lease_ms: u64) -> Self {
        AgentBuilder(self.0.lease_ms(lease_ms))
    }

    #[pyo3(signature = (path, options=None, key=None))]
    fn sqlite_with(
        &self,
        path: String,
        options: Option<SqliteOptions>,
        key: Option<PyRef<'_, StoreKey>>,
    ) -> Self {
        let options = options.map_or_else(Default::default, Into::into);
        AgentBuilder(
            self.0
                .sqlite_with(path, options, key.map(|key| key.0.clone())),
        )
    }

    fn api_key(&self, key: String) -> Self {
        AgentBuilder(self.0.api_key(key))
    }

    fn api_key_env(&self, name: String) -> Self {
        AgentBuilder(self.0.api_key_env(name))
    }

    fn catalog_toml(&self, text: String) -> Self {
        AgentBuilder(self.0.catalog_toml(text))
    }

    fn host_model(&self, py: Python<'_>, model: Py<PyAny>) -> PyResult<Self> {
        let model = Arc::new(PyModel::new(py, model)?);
        Ok(AgentBuilder(self.0.host_model(model)))
    }

    fn host_model_priced(
        &self,
        py: Python<'_>,
        model: Py<PyAny>,
        input_micros_per_mtok: u64,
        output_micros_per_mtok: u64,
    ) -> PyResult<Self> {
        let model = Arc::new(PyModel::new(py, model)?);
        Ok(AgentBuilder(self.0.host_model_priced(
            model,
            input_micros_per_mtok,
            output_micros_per_mtok,
        )))
    }

    fn host_transport(&self, transport: Py<PyAny>) -> Self {
        AgentBuilder(self.0.host_transport(Arc::new(PyTransport(transport))))
    }

    fn tracing(&self, on: bool) -> Self {
        AgentBuilder(self.0.tracing(on))
    }

    fn trace(&self, categories: Vec<String>) -> Self {
        AgentBuilder(self.0.trace(categories))
    }

    fn trace_content(&self, on: bool) -> Self {
        AgentBuilder(self.0.trace_content(on))
    }

    /// Turns the process-wide log on at `LogLevel.Info`, or off. The same as
    /// `log_level`; the last call of either wins. Without a call the
    /// log is on at `Info`; `log_level` says what `TROUPEKIT_LOG` changes, what
    /// the log holds and where it goes.
    ///
    /// A graph does not read this setting of a node's agent; set it on the
    /// graph.
    fn logging(&self, on: bool) -> Self {
        AgentBuilder(self.0.logging(on))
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
        Ok(AgentBuilder(self.0.log_level(log_level_of(level)?)))
    }

    fn trace_jsonl(&self, path: String) -> Self {
        AgentBuilder(self.0.trace_jsonl(path))
    }

    fn trace_listener(&self, listener: Py<PyAny>) -> Self {
        AgentBuilder(self.0.trace_listener(Arc::new(PyTraceListener(listener))))
    }

    fn laws(&self, path: String) -> Self {
        AgentBuilder(self.0.laws(path))
    }

    fn law(&self, text: String) -> Self {
        AgentBuilder(self.0.law(text))
    }

    fn auto_laws(&self, on: bool) -> Self {
        AgentBuilder(self.0.auto_laws(on))
    }

    #[cfg(feature = "knowledge")]
    #[pyo3(signature = (config, embedder=None))]
    fn knowledge(
        &self,
        py: Python<'_>,
        config: KnowledgeConfig,
        embedder: Option<Py<PyAny>>,
    ) -> PyResult<Self> {
        let embedder = match embedder {
            Some(object) => {
                let bridge: Arc<dyn neutral::HostEmbedder> = Arc::new(PyEmbedder::new(py, object)?);
                Some(bridge)
            }
            None => None,
        };
        Ok(AgentBuilder(self.0.knowledge(config.into(), embedder)))
    }

    #[cfg(feature = "knowledge")]
    fn memory(&self, config: MemoryConfig) -> Self {
        AgentBuilder(self.0.memory(config.into()))
    }

    fn agent_tool(&self, member: PyRef<'_, AgentBuilder>) -> Self {
        AgentBuilder(self.0.agent_tool(member.0.clone()))
    }

    fn delegates(&self, coworkers: Vec<PyRef<'_, AgentBuilder>>) -> Self {
        AgentBuilder(self.0.delegates(inner(&coworkers)))
    }

    fn members(&self, members: Vec<PyRef<'_, AgentBuilder>>, mode: TeamMode) -> Self {
        AgentBuilder(self.0.members(inner(&members), mode.into()))
    }

    fn manages(&self, members: Vec<PyRef<'_, AgentBuilder>>) -> Self {
        AgentBuilder(self.0.manages(inner(&members)))
    }

    fn handoffs(&self, agents: Vec<PyRef<'_, AgentBuilder>>) -> Self {
        AgentBuilder(self.0.handoffs(inner(&agents)))
    }

    fn build(&self, py: Python<'_>) -> PyResult<AgentHandle> {
        wait(py, self.0.build()).map(AgentHandle)
    }
}

/// The neutral builders behind `builders`, in order, so a member list
/// forwards unchanged. Output: the neutral builders.
fn inner(builders: &[PyRef<'_, AgentBuilder>]) -> Vec<Arc<neutral::AgentBuilder>> {
    builders.iter().map(|b| b.0.clone()).collect()
}

/// A built agent: runs, starts, resumes and streams, as the kit's `BuiltAgent`.
/// Every call blocks with the GIL released; `troupekit.aio` has async forms.
/// Safe to share between Python threads.
#[pyclass(frozen, module = "troupekit")]
pub struct AgentHandle(Arc<neutral::AgentHandle>);

#[pymethods]
impl AgentHandle {
    fn run(&self, py: Python<'_>, input: String) -> PyResult<String> {
        wait(py, self.0.run(input))
    }

    fn run_outcome(&self, py: Python<'_>, input: String) -> PyResult<RunResult> {
        wait(py, self.0.run_outcome(input)).map(Into::into)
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

    #[pyo3(signature = (run_id, message_index, input, *, _cancel=None))]
    fn continue_from(
        &self,
        py: Python<'_>,
        run_id: String,
        message_index: u64,
        input: String,
        _cancel: Option<PyRef<'_, Cancel>>,
    ) -> PyResult<RunResult> {
        wait_or_cancel(
            py,
            self.0.continue_from(run_id, message_index, input),
            flag(_cancel),
        )
        .map(Into::into)
    }

    fn stream(&self, py: Python<'_>, input: String) -> PyResult<RunStream> {
        wait(py, self.0.stream(input)).map(RunStream)
    }
}
