use crate::cancel::{CancelToken, neutral as neutral_token};
use crate::error::TroupekitError;
use crate::host::{
    HostModel, HostTool, HostTransport, ModelBridge, ToolBridge, TraceBridge, TraceListener,
    TransportBridge,
};
use crate::records::{Checkpoint, Progress, RunResult, TeamMode};
use crate::store::{SqliteOptions, StoreKey};
use crate::stream::RunStream;
use std::sync::Arc;
use troupekit_ffi_core as neutral;

#[cfg(feature = "knowledge")]
use crate::host::{EmbedderBridge, HostEmbedder};
#[cfg(feature = "knowledge")]
use crate::records::{KnowledgeConfig, MemoryConfig};

/// How much the process-wide log keeps, mirrored from `LogLevel`. Each
/// level keeps what the levels before it keep: `Off` nothing, `Error`
/// failures, `Warn` also warnings, `Info` everything but debugging
/// detail, `Debug` everything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    Info,
    Debug,
}

impl From<LogLevel> for neutral::LogLevel {
    fn from(value: LogLevel) -> Self {
        match value {
            LogLevel::Off => neutral::LogLevel::Off,
            LogLevel::Error => neutral::LogLevel::Error,
            LogLevel::Warn => neutral::LogLevel::Warn,
            LogLevel::Info => neutral::LogLevel::Info,
            LogLevel::Debug => neutral::LogLevel::Debug,
        }
    }
}

/// Builds one agent in code or from a persona TOML, as the kit builder does.
/// Wraps the neutral `AgentBuilder`; every setter returns a new builder and
/// forwards unchanged. `build` validates everything.
#[derive(Debug, uniffi::Object)]
pub struct AgentBuilder(pub(crate) Arc<neutral::AgentBuilder>);

impl AgentBuilder {
    fn wrap(inner: Arc<neutral::AgentBuilder>) -> Arc<AgentBuilder> {
        Arc::new(AgentBuilder(inner))
    }
}

#[uniffi::export]
impl AgentBuilder {
    /// Starts a builder for an agent named `name`: 1 to 64 lowercase
    /// letters, digits and `-`, not starting with `-`;
    /// `build` checks it. The name keys the agent in graphs
    /// and events.
    #[uniffi::constructor]
    pub fn new(name: String) -> Arc<Self> {
        Self::wrap(neutral::AgentBuilder::new(name))
    }

    /// Starts a builder from persona TOML `text`, parsed at build.
    /// Builder settings beat the TOML; at most 1 MiB.
    #[uniffi::constructor]
    pub fn from_toml(text: String) -> Arc<Self> {
        Self::wrap(neutral::AgentBuilder::from_toml(text))
    }

    /// Starts a builder from the persona file at `path`, read at build.
    /// The path must have no `..`, end in `.toml` and name a file of at
    /// most 1 MiB.
    #[uniffi::constructor]
    pub fn from_toml_file(path: String) -> Arc<Self> {
        Self::wrap(neutral::AgentBuilder::from_toml_file(path))
    }

    /// Sets the model as `vendor/model`, resolved in the catalog at build.
    /// A host model set with `host_model` takes its place.
    pub fn model(&self, selector: String) -> Arc<Self> {
        Self::wrap(self.0.model(selector))
    }

    /// Sets the instructions, the core of the system prompt.
    /// Needed unless the persona TOML has them.
    pub fn instructions(&self, text: String) -> Arc<Self> {
        Self::wrap(self.0.instructions(text))
    }

    /// Sets the name the agent introduces itself by.
    /// Defaults to the builder name.
    pub fn display_name(&self, text: String) -> Arc<Self> {
        Self::wrap(self.0.display_name(text))
    }

    /// Sets the one-line role in the system prompt.
    /// Has a neutral default.
    pub fn role(&self, text: String) -> Arc<Self> {
        Self::wrap(self.0.role(text))
    }

    /// Sets the goal line in the system prompt.
    /// Has a neutral default.
    pub fn goal(&self, text: String) -> Arc<Self> {
        Self::wrap(self.0.goal(text))
    }

    /// Adds a host tool the model may call.
    /// Name and schema are checked at build; two tools may not share a name.
    pub fn tool(&self, tool: Arc<dyn HostTool>) -> Arc<Self> {
        Self::wrap(self.0.tool(Arc::new(ToolBridge(tool))))
    }

    /// Adds an eval call such as `max_words(80)`, run on every answer.
    /// A failed eval asks the model for one repair.
    pub fn eval(&self, call: String) -> Arc<Self> {
        Self::wrap(self.0.eval(call))
    }

    /// Caps the model turns of one run.
    /// Zero or a value over the engine bound is refused at build.
    pub fn max_turns(&self, turns: u32) -> Arc<Self> {
        Self::wrap(self.0.max_turns(turns))
    }

    /// Caps the tokens of one model reply.
    /// Zero is refused at build.
    pub fn max_tokens(&self, tokens: u32) -> Arc<Self> {
        Self::wrap(self.0.max_tokens(tokens))
    }

    /// Sets how often a transient provider failure is retried per run.
    /// At most 32; counted across resume windows.
    pub fn retries(&self, retries: u32) -> Arc<Self> {
        Self::wrap(self.0.retries(retries))
    }

    /// Keeps checkpoints in the SQLite file at `path`, so runs survive
    /// a restart. Without it checkpoints live in memory and `start` and
    /// `resume_for` are refused.
    pub fn sqlite(&self, path: String) -> Arc<Self> {
        Self::wrap(self.0.sqlite(path))
    }

    /// Caps spend in one shared period: opens the SQLite file at `path` as
    /// the usage ledger and refuses a model call that would take the total
    /// under `key` past `max_usd_micros` (millionths of a US dollar). Agents
    /// on the same file and key share one total. The persona's `call_usd`
    /// and `run_usd` still apply. Empty `path` or `key`, or a zero cap,
    /// fails `build` with `InvalidArgument`. `hold_ms` is how long a call's
    /// hold on the cap lasts if it never finishes; a zero value fails
    /// `build` too, and the default is the store's one hour.
    #[uniffi::method(default(hold_ms = None))]
    pub fn spend_ledger(
        &self,
        path: String,
        key: String,
        max_usd_micros: u64,
        hold_ms: Option<u64>,
    ) -> Arc<Self> {
        Self::wrap(self.0.spend_ledger(path, key, max_usd_micros, hold_ms))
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

    /// Sets the vendor API key. It is held as a secret and never appears
    /// in a handle, record, debug text or error.
    pub fn api_key(&self, key: String) -> Arc<Self> {
        Self::wrap(self.0.api_key(key))
    }

    /// Reads the vendor API key from environment variable `name` at build.
    /// A missing variable fails with `MissingKey` naming the variable.
    pub fn api_key_env(&self, name: String) -> Arc<Self> {
        Self::wrap(self.0.api_key_env(name))
    }

    /// Replaces the model catalog with the catalog TOML `text`.
    /// Parsed at build; a bad catalog fails with `Catalog`.
    pub fn catalog_toml(&self, text: String) -> Arc<Self> {
        Self::wrap(self.0.catalog_toml(text))
    }

    /// Runs the agent on a model the host provides, such as the phone's
    /// built-in model. Free unless priced with `host_model_priced`.
    pub fn host_model(&self, model: Arc<dyn HostModel>) -> Arc<Self> {
        Self::wrap(self.0.host_model(Arc::new(ModelBridge(model))))
    }

    /// Runs the agent on a host model with a price per million tokens,
    /// in millionths of a US dollar, for input and output.
    pub fn host_model_priced(
        &self,
        model: Arc<dyn HostModel>,
        input_micros_per_mtok: u64,
        output_micros_per_mtok: u64,
    ) -> Arc<Self> {
        let model = Arc::new(ModelBridge(model));
        Self::wrap(
            self.0
                .host_model_priced(model, input_micros_per_mtok, output_micros_per_mtok),
        )
    }

    /// Sends model and embedding HTTP calls through the host's client.
    /// Only the resolved vendor's origin is allowed; tools never use it.
    pub fn host_transport(&self, transport: Arc<dyn HostTransport>) -> Arc<Self> {
        Self::wrap(self.0.host_transport(Arc::new(TransportBridge(transport))))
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
    ///
    /// A graph does not read this setting of a node's agent; set it on the
    /// graph.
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

    pub fn agent_tool(&self, member: Arc<AgentBuilder>) -> Arc<Self> {
        Self::wrap(self.0.agent_tool(member.0.clone()))
    }

    pub fn delegates(&self, coworkers: Vec<Arc<AgentBuilder>>) -> Arc<Self> {
        Self::wrap(self.0.delegates(inner(&coworkers)))
    }

    pub fn members(&self, members: Vec<Arc<AgentBuilder>>, mode: TeamMode) -> Arc<Self> {
        Self::wrap(self.0.members(inner(&members), mode.into()))
    }

    pub fn manages(&self, members: Vec<Arc<AgentBuilder>>) -> Arc<Self> {
        Self::wrap(self.0.manages(inner(&members)))
    }

    pub fn handoffs(&self, agents: Vec<Arc<AgentBuilder>>) -> Arc<Self> {
        Self::wrap(self.0.handoffs(inner(&agents)))
    }

    /// Checks every setting, tool and model and returns a ready agent.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `AgentBuilder.build`, as a
    /// `TroupekitError` failure with the code as a number.
    pub async fn build(&self) -> Result<Arc<AgentHandle>, TroupekitError> {
        Ok(Arc::new(AgentHandle(self.0.build().await?)))
    }
}

#[cfg(feature = "knowledge")]
#[uniffi::export]
impl AgentBuilder {
    /// Ingests the documents of `config` at build and gives the agent a
    /// search tool. `embedder` replaces the default cloud embedder.
    pub fn knowledge(
        &self,
        config: KnowledgeConfig,
        embedder: Option<Arc<dyn HostEmbedder>>,
    ) -> Arc<Self> {
        let embedder = embedder.map(|e| {
            let bridge: Arc<dyn neutral::HostEmbedder> = Arc::new(EmbedderBridge(e));
            bridge
        });
        Self::wrap(self.0.knowledge(config.into(), embedder))
    }

    /// Gives the agent fact memory for the user and session of `config`,
    /// with the memory tools.
    pub fn memory(&self, config: MemoryConfig) -> Arc<Self> {
        Self::wrap(self.0.memory(config.into()))
    }
}

/// A built agent: runs, starts, resumes and streams, as the kit's `BuiltAgent`.
/// The neutral builders behind `builders`, in order, so a member list
/// forwards unchanged. Output: the neutral builders.
fn inner(builders: &[Arc<AgentBuilder>]) -> Vec<Arc<neutral::AgentBuilder>> {
    builders.iter().map(|b| b.0.clone()).collect()
}

/// Wraps the neutral `AgentHandle`; every method forwards unchanged.
/// Safe to share between threads and to run concurrently.
#[derive(Debug, uniffi::Object)]
pub struct AgentHandle(Arc<neutral::AgentHandle>);

#[uniffi::export]
impl AgentHandle {
    /// Runs the agent on `input` to the end and returns the answer text.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `AgentHandle.run`, as a
    /// `TroupekitError` failure with the code as a number.
    #[uniffi::method(default(cancel = None))]
    pub async fn run(
        &self,
        input: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<String, TroupekitError> {
        Ok(neutral::until_cancelled(neutral_token(&cancel), self.0.run(input)).await?)
    }

    /// Runs the agent on `input` to the end and returns the whole result.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `AgentHandle.run_outcome`, as a
    /// `TroupekitError` failure with the code as a number.
    #[uniffi::method(default(cancel = None))]
    pub async fn run_outcome(
        &self,
        input: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<RunResult, TroupekitError> {
        Ok(
            neutral::until_cancelled(neutral_token(&cancel), self.0.run_outcome(input))
                .await?
                .into(),
        )
    }

    /// Starts a run on `input` with no model call and returns its run id.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `AgentHandle.start`, as a
    /// `TroupekitError` failure with the code as a number.
    pub async fn start(&self, input: String) -> Result<String, TroupekitError> {
        Ok(self.0.start(input).await?)
    }

    /// Continues run `run_id` from its last checkpoint to the end.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `AgentHandle.resume`, as a
    /// `TroupekitError` failure with the code as a number.
    #[uniffi::method(default(cancel = None))]
    pub async fn resume(
        &self,
        run_id: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<String, TroupekitError> {
        Ok(neutral::until_cancelled(neutral_token(&cancel), self.0.resume(run_id)).await?)
    }

    /// Continues run `run_id` for about `budget_ms` milliseconds.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `AgentHandle.resume_for`, as a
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

    #[uniffi::method(default(cancel = None))]
    pub async fn continue_from(
        &self,
        run_id: String,
        message_index: u64,
        input: String,
        cancel: Option<Arc<CancelToken>>,
    ) -> Result<RunResult, TroupekitError> {
        Ok(neutral::until_cancelled(
            neutral_token(&cancel),
            self.0.continue_from(run_id, message_index, input),
        )
        .await?
        .into())
    }

    /// Starts a run on `input` and returns its event stream.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `AgentHandle.stream`, as a
    /// `TroupekitError` failure with the code as a number.
    pub async fn stream(&self, input: String) -> Result<Arc<RunStream>, TroupekitError> {
        Ok(Arc::new(RunStream(self.0.stream(input).await?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_log_level_maps_to_its_own_neutral_level() {
        for (level, core) in [
            (LogLevel::Off, neutral::LogLevel::Off),
            (LogLevel::Error, neutral::LogLevel::Error),
            (LogLevel::Warn, neutral::LogLevel::Warn),
            (LogLevel::Info, neutral::LogLevel::Info),
            (LogLevel::Debug, neutral::LogLevel::Debug),
        ] {
            assert_eq!(neutral::LogLevel::from(level), core);
        }
    }
}
