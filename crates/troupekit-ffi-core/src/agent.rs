use crate::error::{ErrorCode, FfiError};
#[cfg(feature = "knowledge")]
use crate::host::HostEmbedder;
use crate::host::{
    HostModel, HostTool, HostTransport, TraceListener, trace_categories, trace_sink,
};
use crate::host_transport::{origin, wrap_transport};
#[cfg(feature = "knowledge")]
use crate::records::{KnowledgeConfig, MemoryConfig};
use crate::records::{Progress, RunResult};
use crate::runtime::{check_input, spawn};
use crate::store::{SqliteOptions, StoreKey};
use crate::stream::RunStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use troupekit_core::ids::RunId;
use troupekit_core::secret::Secret;
use troupekit_kit::{Agent, BuiltAgent, StreamSettings};
use troupekit_providers::Catalog;
use troupekit_providers::Price;
use troupekit_providers::model::MAX_REPLY_BYTES;
use troupekit_providers::wire::AuthStyle;

/// How much the process-wide log keeps, as the kit's `LogLevel`. Each
/// level keeps what the levels before it keep: `Off` nothing, `Error`
/// failures, `Warn` also warnings, `Info` everything but debugging
/// detail, `Debug` everything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    Info,
    Debug,
}

impl From<LogLevel> for troupekit_kit::prelude::LogLevel {
    /// Maps each level to the kit level of the same name.
    /// Output: the level.
    fn from(value: LogLevel) -> Self {
        match value {
            LogLevel::Off => troupekit_kit::prelude::LogLevel::Off,
            LogLevel::Error => troupekit_kit::prelude::LogLevel::Error,
            LogLevel::Warn => troupekit_kit::prelude::LogLevel::Warn,
            LogLevel::Info => troupekit_kit::prelude::LogLevel::Info,
            LogLevel::Debug => troupekit_kit::prelude::LogLevel::Debug,
        }
    }
}

/// Builder for an agent, driven step by step from the host language.
///
/// Every setter returns the same builder, so calls chain; nothing is
/// checked until [`build`](Self::build), which consumes the settings. A
/// setter whose own input is refused breaks the builder, and `build` then
/// returns that error.
pub struct AgentBuilder {
    state: Mutex<State>,
    transport: Mutex<Option<Arc<dyn HostTransport>>>,
}

impl std::fmt::Debug for AgentBuilder {
    /// Writes the builder state and whether a host transport is set.
    /// Agent settings and keys are not shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let transport = self
            .transport
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("AgentBuilder")
            .field("state", &*state)
            .field("host_transport", &transport.is_some())
            .finish()
    }
}

#[derive(Debug)]
enum State {
    Open(Box<Agent>),
    Broken(FfiError),
    Built,
}

impl AgentBuilder {
    fn start(what: &str, text: &str, agent: impl FnOnce() -> Agent) -> Arc<AgentBuilder> {
        let state = match check_input(what, text) {
            Ok(()) => State::Open(Box::new(agent())),
            Err(err) => State::Broken(err),
        };
        Arc::new(AgentBuilder {
            state: Mutex::new(state),
            transport: Mutex::new(None),
        })
    }

    pub(crate) fn update(
        self: &Arc<Self>,
        change: impl FnOnce(Agent) -> Result<Agent, FfiError>,
    ) -> Arc<Self> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let next = match std::mem::replace(&mut *state, State::Built) {
            State::Open(agent) => match change(*agent) {
                Ok(agent) => State::Open(Box::new(agent)),
                Err(err) => State::Broken(err),
            },
            other => other,
        };
        *state = next;
        self.clone()
    }

    /// Reports whether the builder still takes settings, so host code
    /// runs only for a builder that is neither built nor broken. The
    /// lock is released before the caller runs host code.
    fn is_open(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        matches!(*state, State::Open(_))
    }

    pub(crate) fn take(&self) -> Result<Agent, FfiError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let transport = self
            .transport
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match std::mem::replace(&mut *state, State::Built) {
            State::Open(agent) => match transport {
                Some(host) => with_transport(*agent, host),
                None => Ok(*agent),
            },
            State::Broken(err) => Err(err),
            State::Built => Err(FfiError::new(
                ErrorCode::InvalidArgument,
                "builder already built",
            )),
        }
    }

    /// Starts a builder for an agent named `name`: 1 to 64 lowercase
    /// letters, digits and `-`, not starting with `-`;
    /// [`build`](Self::build) checks it. The name keys the agent in graphs
    /// and events.
    pub fn new(name: String) -> Arc<Self> {
        AgentBuilder::start("name", &name, || Agent::new(name.clone()))
    }

    /// Starts a builder from persona TOML `text`, parsed at build.
    /// Builder settings beat the TOML; at most 1 MiB.
    pub fn from_toml(text: String) -> Arc<Self> {
        AgentBuilder::start("from_toml", &text, || Agent::from_toml(text.clone()))
    }

    /// Starts a builder from the persona file at `path`, read at build.
    /// The path must have no `..`, end in `.toml` and name a file of at
    /// most 1 MiB.
    pub fn from_toml_file(path: String) -> Arc<Self> {
        AgentBuilder::start("from_toml_file", &path, || Agent::from_toml_file(&path))
    }

    /// Sets the model as `vendor/model`, resolved in the catalog at build.
    /// A host model set with `host_model` takes its place.
    pub fn model(self: &Arc<Self>, selector: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("model", &selector)?;
            Ok(agent.model(selector))
        })
    }

    /// Sets the instructions, the core of the system prompt.
    /// Needed unless the persona TOML has them.
    pub fn instructions(self: &Arc<Self>, text: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("instructions", &text)?;
            Ok(agent.instructions(text))
        })
    }

    /// Sets the name the agent introduces itself by.
    /// Defaults to the builder name.
    pub fn display_name(self: &Arc<Self>, text: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("display_name", &text)?;
            Ok(agent.display_name(text))
        })
    }

    /// Sets the one-line role in the system prompt.
    /// Has a neutral default.
    pub fn role(self: &Arc<Self>, text: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("role", &text)?;
            Ok(agent.role(text))
        })
    }

    /// Sets the goal line in the system prompt.
    /// Has a neutral default.
    pub fn goal(self: &Arc<Self>, text: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("goal", &text)?;
            Ok(agent.goal(text))
        })
    }

    /// Adds a host tool the model may call.
    /// Name and schema are checked at build; two tools may not share a name.
    pub fn tool(self: &Arc<Self>, tool: Arc<dyn HostTool>) -> Arc<Self> {
        if !self.is_open() {
            return self.clone();
        }
        let wrapped = crate::host::guarded("tool", || crate::host::wrap_tool(tool));
        self.update(|agent| Ok(agent.tool_arc(wrapped?)))
    }

    /// Adds an eval call such as `max_words(80)`, run on every answer.
    /// A failed eval asks the model for one repair.
    pub fn eval(self: &Arc<Self>, call: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("eval", &call)?;
            Ok(agent.eval(call))
        })
    }

    /// Caps the model turns of one run.
    /// Zero or a value over the engine bound is refused at build.
    pub fn max_turns(self: &Arc<Self>, turns: u32) -> Arc<Self> {
        self.update(|agent| Ok(agent.max_turns(turns)))
    }

    /// Caps the tokens of one model reply.
    /// Zero is refused at build.
    pub fn max_tokens(self: &Arc<Self>, tokens: u32) -> Arc<Self> {
        self.update(|agent| Ok(agent.max_tokens(tokens)))
    }

    /// Sets how often a transient provider failure is retried per run.
    /// At most 32; counted across resume windows.
    pub fn retries(self: &Arc<Self>, retries: u32) -> Arc<Self> {
        self.update(|agent| Ok(agent.retries(retries)))
    }

    /// Keeps checkpoints in the SQLite file at `path`, so runs survive
    /// a restart. Without it checkpoints live in memory and `start` and
    /// `resume_for` are refused.
    pub fn sqlite(self: &Arc<Self>, path: String) -> Arc<Self> {
        self.sqlite_with(path, SqliteOptions::default(), None)
    }

    /// Caps spend in one shared period: opens the SQLite file at `path` as
    /// the usage ledger and refuses a model call that would take the total
    /// recorded under `key` past `max_usd_micros` (millionths of a US
    /// dollar). Every agent, process and builder on the same file and key
    /// shares the one total. The persona's `call_usd` and `run_usd` still
    /// apply, the stricter of each.
    ///
    /// The file is opened here, so a bad path fails `build`. A run that
    /// would cross the cap pauses with `Paused` and a budget pause.
    ///
    /// # Errors
    ///
    /// `build` returns `InvalidArgument` for an empty or over-cap `path`
    /// or `key` and for a zero `max_usd_micros` or `hold_ms`, `Store` when the file
    /// cannot be opened, and `Unsupported` without the `sqlite` feature.
    ///
    /// `hold_ms` is how long a model call's hold on the cap lasts when the
    /// call never finishes; `None` keeps the store's default of one hour.
    /// Set it above the longest run, or a stalled call's room is admitted
    /// again before it ends.
    pub fn spend_ledger(
        self: &Arc<Self>,
        path: String,
        key: String,
        max_usd_micros: u64,
        hold_ms: Option<u64>,
    ) -> Arc<Self> {
        self.update(|agent| {
            check_spend_input("path", &path)?;
            check_spend_input("key", &key)?;
            if max_usd_micros == 0 {
                return Err(FfiError::new(
                    ErrorCode::InvalidArgument,
                    "spend_ledger max_usd_micros must be above zero",
                ));
            }
            if hold_ms.is_some_and(|ms| ms == 0 || i64::try_from(ms).is_err()) {
                return Err(FfiError::new(
                    ErrorCode::InvalidArgument,
                    "spend_ledger hold_ms must be 1 to i64::MAX",
                ));
            }
            spend_ledger(agent, &path, key, max_usd_micros, hold_ms)
        })
    }

    /// Sets how long this agent's lease on a run lasts, in ms, on storage
    /// with a job queue, such as `sqlite`. A killed process holds its run
    /// until the lease ends. `MIN_LEASE_MS` (1_000) to `i64::MAX`; another
    /// value fails `build` with `Config`. Default: the kit's. Output: the builder.
    pub fn lease_ms(self: &Arc<Self>, lease_ms: u64) -> Arc<Self> {
        self.update(|agent| Ok(agent.lease_ms(crate::runtime::lease_ms(lease_ms)?)))
    }

    /// Keeps checkpoints in the SQLite file at `path` like `sqlite`, with
    /// `options`, and encrypted under `key` when one is given. A key on a
    /// build without the `sqlcipher` feature fails `build` with
    /// `Unsupported`; knowledge or memory on their own files stay plain.
    /// Output: the same builder, for chaining.
    pub fn sqlite_with(
        self: &Arc<Self>,
        path: String,
        options: SqliteOptions,
        key: Option<Arc<StoreKey>>,
    ) -> Arc<Self> {
        self.update(|agent| {
            check_input("sqlite", &path)?;
            crate::store::storage(&path, options, key.as_deref()).map(|s| agent.checkpoints(s))
        })
    }

    /// Sets the vendor API key. It is held as a secret and never appears
    /// in a handle, record, debug text or error.
    pub fn api_key(self: &Arc<Self>, key: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("api_key", &key)?;
            match Secret::new(key) {
                Ok(secret) => Ok(agent.api_key(secret)),
                Err(_) => Err(FfiError::new(
                    ErrorCode::InvalidArgument,
                    "api_key is blank",
                )),
            }
        })
    }

    /// Reads the vendor API key from environment variable `name` at build.
    /// A missing variable fails with `MissingKey` naming the variable.
    pub fn api_key_env(self: &Arc<Self>, name: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("api_key_env", &name)?;
            Ok(agent.api_key_env(name))
        })
    }

    /// Replaces the model catalog with the catalog TOML `text`.
    /// Parsed at build; a bad catalog fails with `Catalog`.
    pub fn catalog_toml(self: &Arc<Self>, text: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("catalog_toml", &text)?;
            match Catalog::load(&text) {
                Ok(catalog) => Ok(agent.catalog(catalog)),
                Err(e) => Err(FfiError::new(
                    ErrorCode::Catalog,
                    format!("catalog_toml: {e}"),
                )),
            }
        })
    }

    /// Runs the agent on a model the host provides, such as the phone's
    /// built-in model. Free unless priced with `host_model_priced`.
    pub fn host_model(self: &Arc<Self>, model: Arc<dyn HostModel>) -> Arc<Self> {
        self.with_host_model(model, Price::FREE)
    }

    /// Runs the agent on a host model with a price per million tokens,
    /// in millionths of a US dollar, for input and output.
    pub fn host_model_priced(
        self: &Arc<Self>,
        model: Arc<dyn HostModel>,
        input_micros_per_mtok: u64,
        output_micros_per_mtok: u64,
    ) -> Arc<Self> {
        let price = Price {
            input_usd_micros_per_mtok: input_micros_per_mtok,
            output_usd_micros_per_mtok: output_micros_per_mtok,
            ..Price::FREE
        };
        self.with_host_model(model, price)
    }

    fn with_host_model(self: &Arc<Self>, model: Arc<dyn HostModel>, price: Price) -> Arc<Self> {
        if !self.is_open() {
            return self.clone();
        }
        let priced = price.input_usd_micros_per_mtok > 0 || price.output_usd_micros_per_mtok > 0;
        let wrapped =
            crate::host::guarded("model", || crate::host_model::wrap_model(model, priced));
        self.update(|agent| {
            let (client, id) = wrapped?;
            Ok(agent.model(id).model_client(client).price(price))
        })
    }

    /// Sends model and embedding HTTP calls through the host's client.
    /// Only the resolved vendor's origin is allowed; tools never use it.
    pub fn host_transport(self: &Arc<Self>, transport: Arc<dyn HostTransport>) -> Arc<Self> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*state, State::Open(_)) {
            *self
                .transport
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(transport);
        }
        drop(state);
        self.clone()
    }

    /// Refuses a law file: no run enforces explicit laws yet, so `build`
    /// returns `Unsupported`. An over-cap path is `InvalidArgument` and a
    /// path with `..` is `Config`, both checked first.
    pub fn laws(self: &Arc<Self>, path: String) -> Arc<Self> {
        self.update(|_| Err(refuse_law("laws", &path, true)))
    }

    /// Refuses a law given as text: no run enforces explicit laws yet,
    /// so `build` returns `Unsupported`. Over-cap text is
    /// `InvalidArgument`, checked first.
    pub fn law(self: &Arc<Self>, text: String) -> Arc<Self> {
        self.update(|_| Err(refuse_law("law", &text, false)))
    }

    /// Turns the built-in laws on or off.
    /// On by default.
    pub fn auto_laws(self: &Arc<Self>, on: bool) -> Arc<Self> {
        self.update(|agent| Ok(agent.auto_laws(on)))
    }

    /// Turns tracing on with every category, or off. Default off.
    /// Spans go to `trace_listener`, `trace_jsonl` or the default file.
    pub fn tracing(self: &Arc<Self>, on: bool) -> Arc<Self> {
        self.update(|agent| Ok(agent.tracing(on)))
    }

    /// Turns tracing on for the named categories only, such as `tools`
    /// or `models`; an empty list turns it off. An unknown name fails
    /// the build with `InvalidArgument`.
    pub fn trace(self: &Arc<Self>, categories: Vec<String>) -> Arc<Self> {
        self.update(|agent| Ok(agent.trace(trace_categories(&categories)?)))
    }

    /// Keeps prompt, reply and tool text in spans. Default off: spans
    /// then hold byte counts only. Keys are scrubbed either way.
    pub fn trace_content(self: &Arc<Self>, on: bool) -> Arc<Self> {
        self.update(|agent| Ok(agent.trace_content(on)))
    }

    /// Turns the process-wide log on at the `Info` level, or off. The same
    /// as `log_level`; the last call of either wins. Without a call the
    /// log is on at `Info`; `log_level` says what `TROUPEKIT_LOG` changes, what
    /// the log holds and where it goes.
    ///
    /// A graph does not read this setting of a node's agent; set it on the
    /// graph.
    pub fn logging(self: &Arc<Self>, on: bool) -> Arc<Self> {
        self.update(|agent| Ok(agent.logging(on)))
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
    /// `TROUPEKIT_LOG_DIR`, else by [`set_log_dir`](crate::set_log_dir), else `./logs`.
    /// `TROUPEKIT_LOG=off` turns it off whatever the code says; otherwise the
    /// code, `Off` included, wins over the variable. Without a call, the
    /// variable sets the level, and with neither the log is on at `Info`. A
    /// log that cannot be written never fails `build` or a run.
    ///
    /// A phone app has no default folder, so nothing is written there unless
    /// `TROUPEKIT_LOG_DIR` names one or the app calls [`set_log_dir`](crate::set_log_dir)
    /// before the first agent or graph is built.
    pub fn log_level(self: &Arc<Self>, level: LogLevel) -> Arc<Self> {
        self.update(|agent| Ok(agent.log_level(level.into())))
    }

    /// Writes trace records to the new JSON Lines file `path`; an
    /// existing file is refused at build. Replaces `trace_listener`.
    pub fn trace_jsonl(self: &Arc<Self>, path: String) -> Arc<Self> {
        self.update(|agent| {
            check_input("trace_jsonl", &path)?;
            Ok(agent.trace_file(path))
        })
    }

    /// Sends each trace record to `listener` instead of a file.
    /// Replaces `trace_jsonl`; takes effect only with tracing on.
    pub fn trace_listener(self: &Arc<Self>, listener: Arc<dyn TraceListener>) -> Arc<Self> {
        self.update(|agent| Ok(agent.trace_to(trace_sink(listener))))
    }

    #[cfg(feature = "knowledge")]
    /// Ingests the documents of `config` at build and gives the agent a
    /// search tool. `embedder` replaces the default cloud embedder.
    pub fn knowledge(
        self: &Arc<Self>,
        config: KnowledgeConfig,
        embedder: Option<Arc<dyn HostEmbedder>>,
    ) -> Arc<Self> {
        if !self.is_open() {
            return self.clone();
        }
        let wrapped = embedder
            .map(|host| crate::host::guarded("embedder", || crate::host::wrap_embedder(host)))
            .transpose();
        self.update(|agent| {
            check_input("knowledge dir", &config.dir)?;
            let mut knowledge =
                troupekit_kit::Knowledge::dir(&config.dir).allow_failed(config.allow_failed);
            if let Some(index) = config.index {
                check_input("knowledge index", &index)?;
                knowledge = knowledge.index(index);
            }
            if let Some(store) = config.store {
                check_input("knowledge store", &store)?;
                knowledge = knowledge.store(store);
            }
            if let Some(embedder) = wrapped? {
                knowledge = knowledge.embedder(embedder);
            }
            Ok(agent.knowledge(knowledge))
        })
    }

    #[cfg(feature = "knowledge")]
    /// Gives the agent fact memory for the user and session of `config`,
    /// with the memory tools.
    pub fn memory(self: &Arc<Self>, config: MemoryConfig) -> Arc<Self> {
        self.update(|agent| {
            check_input("memory user", &config.user)?;
            check_input("memory session", &config.session)?;
            let mut memory = troupekit_kit::AgentMemory::new(config.user, config.session)
                .preamble(config.preamble);
            if let Some(path) = config.sqlite {
                check_input("memory sqlite", &path)?;
                memory = memory.sqlite(path);
            }
            Ok(agent.memory(memory))
        })
    }

    /// Checks every setting, tool and model and returns a ready agent.
    /// Makes no model call.
    ///
    /// # Errors
    ///
    /// Returns the first problem found, with its [`ErrorCode`]:
    ///
    /// - `InvalidArgument` when the builder was already built or a setter's
    ///   input was over the `max_input_bytes` cap, and any other error a
    ///   setter recorded, such as `Unsupported` for a law.
    /// - `Config` for a host transport without a catalog model, and
    ///   `Config`, `Persona`, `Tool`, `Catalog`, `MissingKey` or `Store` as
    ///   [`Agent::build`](troupekit_kit::Agent::build) reports them.
    /// - `Panic` when the build task panicked.
    pub async fn build(self: &Arc<Self>) -> Result<Arc<AgentHandle>, FfiError> {
        let agent = self.take()?;
        let built = spawn(async move { agent.build().await.map_err(FfiError::from) }).await?;
        Ok(Arc::new(AgentHandle { agent: built }))
    }
}

fn with_transport(agent: Agent, host: Arc<dyn HostTransport>) -> Result<Agent, FfiError> {
    let Some(vendor) = troupekit_kit::__private::vendor_of(&agent) else {
        let named = match troupekit_kit::__private::selector_of(&agent) {
            Some(selector) => format!("model `{selector}` names no catalog vendor"),
            None => "no model is set".to_string(),
        };
        return Err(FfiError::new(
            ErrorCode::Config,
            format!("host_transport needs a catalog .model(\"vendor/model\"): {named}"),
        ));
    };
    if origin(&vendor.base_url).is_none() {
        return Err(FfiError::new(
            ErrorCode::Config,
            format!("vendor `{}` base_url has no plain origin", vendor.id),
        ));
    }
    let plain_ok = vendor.base_url.starts_with("http://") && vendor.auth == AuthStyle::NoKey;
    let transport = wrap_transport(host, &vendor.base_url, plain_ok, MAX_REPLY_BYTES);
    Ok(agent.transport(transport))
}

/// A built agent, ready to run many times, also at once.
/// Run ids cross as text; store one to resume the run after the app
/// restarts.
#[derive(Debug)]
pub struct AgentHandle {
    pub(crate) agent: BuiltAgent,
}

impl AgentHandle {
    /// Runs the agent on `input` to the end and returns the answer text.
    /// Other runs on the same handle are not affected.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `input` is over the `max_input_bytes` cap.
    /// Otherwise the run's error with its [`ErrorCode`] and, for a run
    /// outcome, its run id: `Failed`, `HostCallback`, `Paused`, `Retries`,
    /// `Agent` or `Store`. `Panic` when the run's task panicked.
    pub async fn run(&self, input: String) -> Result<String, FfiError> {
        check_input("input", &input)?;
        let agent = self.agent.clone();
        spawn(async move { agent.run(input).await.map_err(FfiError::from) }).await
    }

    /// Runs the agent on `input` to the end and returns the whole result:
    /// text, typed output as JSON text, usage, model calls and run id.
    ///
    /// # Errors
    ///
    /// Same as [`run`](Self::run).
    pub async fn run_outcome(&self, input: String) -> Result<RunResult, FfiError> {
        check_input("input", &input)?;
        let agent = self.agent.clone();
        let outcome =
            spawn(async move { agent.run_with(input).await.map_err(FfiError::from) }).await?;
        Ok(RunResult::from_outcome(&outcome))
    }

    /// Starts a run on `input` with no model call, saves its first
    /// checkpoint and returns the run id text, to continue with
    /// [`resume`](Self::resume) or [`resume_for`](Self::resume_for).
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `input` is over the cap, `Config` when the
    /// agent has no `sqlite` checkpoints, `Agent` when the input cannot
    /// start a run, and `Store` when the checkpoint cannot be saved.
    pub async fn start(&self, input: String) -> Result<String, FfiError> {
        check_input("input", &input)?;
        let agent = self.agent.clone();
        let run_id = spawn(async move { agent.start(input).await.map_err(FfiError::from) }).await?;
        Ok(run_id.to_string())
    }

    /// Continues run `run_id` from its last checkpoint to the end and
    /// returns the answer text. A finished run returns its stored answer.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `run_id` is not a run id a handle returned.
    /// `Config` without `sqlite` checkpoints, for a run with no checkpoint
    /// or one another agent started. Otherwise as [`run`](Self::run).
    pub async fn resume(&self, run_id: String) -> Result<String, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let agent = self.agent.clone();
        spawn(async move { agent.resume(run_id).await.map_err(FfiError::from) }).await
    }

    /// Continues run `run_id` for about `budget_ms` milliseconds, saving
    /// after every step.
    ///
    /// Returns [`Progress::Done`] with the text, or [`Progress::Pending`]
    /// when time ran out; a step in flight finishes first.
    ///
    /// # Errors
    ///
    /// Same as [`resume`](Self::resume).
    pub async fn resume_for(&self, run_id: String, budget_ms: u64) -> Result<Progress, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let agent = self.agent.clone();
        let budget = Duration::from_millis(budget_ms);
        let progress = spawn(async move {
            agent
                .resume_for(run_id, budget)
                .await
                .map_err(FfiError::from)
        })
        .await?;
        Progress::from_kit(progress)
    }

    /// Starts a run on `input` and returns its event stream once the
    /// run id is known.
    ///
    /// # Errors
    ///
    /// The setup error with its code: `InvalidArgument` when `input` is
    /// over the cap, `Agent` when the input cannot start a run, and `Store`
    /// when the first checkpoint cannot be saved. Errors of the run itself
    /// come from [`RunStream::result`].
    pub async fn stream(&self, input: String) -> Result<Arc<RunStream>, FfiError> {
        check_input("input", &input)?;
        let agent = self.agent.clone();
        let mut settings = StreamSettings::default();
        settings.capacity = crate::runtime::settings().event_buffer;
        let stream = spawn(async move {
            agent
                .stream_with(input, settings)
                .await
                .map_err(FfiError::from)
        })
        .await?;
        Ok(RunStream::agent(stream))
    }
}

/// Parses run id `text`, the hyphenated UUID form a handle returned.
/// Fails with `InvalidArgument` that does not echo the text, since a
/// caller may pass anything there.
pub(crate) fn parse_run_id(text: &str) -> Result<RunId, FfiError> {
    check_input("run_id", text)?;
    match serde_json::from_value::<RunId>(serde_json::Value::String(text.to_string())) {
        Ok(run_id) => Ok(run_id),
        Err(_) => Err(FfiError::new(
            ErrorCode::InvalidArgument,
            "run_id is not a run id returned by start or a stream",
        )),
    }
}

/// Builds the error for an explicit law given to setter `what`, which no
/// run enforces yet: the input check error if one fails, `Config` for a
/// path with `..`, else `Unsupported`.
pub(crate) fn refuse_law(what: &str, text: &str, is_path: bool) -> FfiError {
    if let Err(err) = check_input(what, text) {
        return err;
    }
    let parent = std::path::Path::new(text)
        .components()
        .any(|c| c == std::path::Component::ParentDir);
    if is_path && parent {
        return FfiError::new(
            ErrorCode::Config,
            format!("law file `{text}` must not contain `..`"),
        );
    }
    FfiError::new(
        ErrorCode::Unsupported,
        format!("{what}: explicit laws are not enforced by runs yet"),
    )
}

fn check_spend_input(what: &str, text: &str) -> Result<(), FfiError> {
    if text.trim().is_empty() {
        return Err(FfiError::new(
            ErrorCode::InvalidArgument,
            format!("spend_ledger {what} is empty"),
        ));
    }
    check_input(&format!("spend_ledger {what}"), text)
}

#[cfg(feature = "sqlite")]
fn spend_ledger(
    agent: Agent,
    path: &str,
    key: String,
    max_usd_micros: u64,
    hold_ms: Option<u64>,
) -> Result<Agent, FfiError> {
    use troupekit_agent::{Limits, PeriodLimit};
    let runtime = crate::runtime::handle()?;
    let target = path.to_owned();
    let opened = std::thread::Builder::new()
        .name("troupekit-spend-ledger-open".to_owned())
        .spawn(move || {
            let mut builder = troupekit_store_sqlite::SqliteStore::builder(target);
            if let Some(ms) = hold_ms {
                builder = builder.hold_ms(ms);
            }
            runtime.block_on(builder.open())
        })
        .map_err(|e| {
            FfiError::new(
                ErrorCode::Internal,
                format!("spend_ledger open thread not started: {e}"),
            )
        })?
        .join()
        .map_err(|_| FfiError::new(ErrorCode::Panic, "spend_ledger open panicked"))?;
    let store =
        opened.map_err(|e| FfiError::new(ErrorCode::Store, format!("spend_ledger {path}: {e}")))?;
    let limits = Limits {
        scope: Some(PeriodLimit {
            key,
            max_usd_micros,
        }),
        ..Limits::default()
    };
    Ok(agent.ledger(Arc::new(store)).limits(limits))
}

#[cfg(not(feature = "sqlite"))]
fn spend_ledger(
    _agent: Agent,
    _path: &str,
    _key: String,
    _max_usd_micros: u64,
    _hold_ms: Option<u64>,
) -> Result<Agent, FfiError> {
    Err(FfiError::new(
        ErrorCode::Unsupported,
        "spend_ledger needs troupekit built with the sqlite feature",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit_kit::prelude::LogLevel as Kit;

    #[test]
    fn every_log_level_maps_to_its_own_kit_level() {
        for (level, kit) in [
            (LogLevel::Off, Kit::Off),
            (LogLevel::Error, Kit::Error),
            (LogLevel::Warn, Kit::Warn),
            (LogLevel::Info, Kit::Info),
            (LogLevel::Debug, Kit::Debug),
        ] {
            assert_eq!(Kit::from(level), kit);
        }
    }
}
