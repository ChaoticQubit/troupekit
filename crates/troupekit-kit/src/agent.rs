use crate::built::{BuiltAgent, Discard, Input, RunOutcome};
use crate::error::KitError;
use crate::laws::Laws;
use crate::model::{ModelChoice, builtin_catalog, resolve};
use crate::route::same_arc;
use crate::storage::Storage;
use crate::tool::AsTool;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use toml::Value as Toml;
use troupekit_agent::persona::CacheMatch;
use troupekit_agent::{
    AgentRun, Embedder, EvalFn, EventSink, InMemoryLedger, Limits, ModelHandle, Persona, SimpleIo,
    UsageLedger,
};
use troupekit_core::inmem::{InMemInteractions, InMemResponseCache, InMemVectors};
use troupekit_core::message::{Message, Role};
use troupekit_core::redact::RedactConfig;
use troupekit_core::secret::Secret;
use troupekit_core::store::{CheckpointStore, InteractionStore, ResponseCache, VectorStore};
use troupekit_providers::catalog::VendorSpec;
use troupekit_providers::{CacheMode, Catalog, Model, Price, Transport};
use troupekit_tools::{Tool, ToolRegistry, Toolkit};

mod from_toml;
mod start;
mod stream;

pub use from_toml::MAX_PERSONA_BYTES;

const MAX_RETRIES: u32 = 32;

pub(crate) struct Prepared {
    pub persona: Persona,
    pub persona_text: String,
    pub tools: Vec<Arc<dyn Tool>>,
    pub registry: ToolRegistry,
    pub handle: ModelHandle,
    pub eval_fns: Vec<(String, EvalFn)>,
    pub laws: Laws,
}
const DEFAULT_RETRIES: u32 = 3;
const DEFAULT_ROLE: &str = "An assistant.";
const DEFAULT_GOAL: &str = "Answer the user's request.";

/// Builder for one agent: model, instructions, tools, evals, limits,
/// storage and laws.
///
/// Setters never fail; [`build`](Self::build) checks everything, reports
/// the first problem and makes no model call. [`run`](Self::run) and
/// [`run_with`](Self::run_with) build and run in one call; keep the
/// [`BuiltAgent`] instead to run many times.
///
/// # Examples
///
/// ```no_run
/// use troupekit_kit::{Agent, KitError};
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), KitError> {
/// let agent = Agent::new("explainer")
///     .model("anthropic/claude-haiku-5-5")
///     .instructions("Explain the user's topic in three short sentences.")
///     .max_turns(2)
///     .build()
///     .await?;
/// let outcome = agent.run_with("What is a checkpoint?").await?;
/// println!("{} ({} model calls)", outcome.text(), outcome.model_calls());
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Agent {
    name: String,
    model: Option<String>,
    instructions: Option<String>,
    display_name: Option<String>,
    role: Option<String>,
    goal: Option<String>,
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    evals: Vec<String>,
    eval_fns: Vec<(String, EvalFn)>,
    limits: Limits,
    max_turns: Option<u32>,
    max_tokens: Option<u32>,
    pub(crate) storage: Storage,
    #[cfg(feature = "knowledge")]
    pub(crate) memory: Option<crate::memory::AgentMemory>,
    #[cfg(feature = "knowledge")]
    pub(crate) knowledge: Option<crate::knowledge::Knowledge>,
    #[cfg(feature = "knowledge")]
    recovery: crate::IngestRecovery,
    catalog: Option<Catalog>,
    api_key: Option<Secret>,
    api_key_env: Option<String>,
    transport: Option<Arc<dyn Transport>>,
    model_client: Option<Arc<dyn Model>>,
    price: Option<Price>,
    events: Option<Arc<dyn EventSink>>,
    pub(crate) ledger: Option<Arc<dyn UsageLedger>>,
    pub(crate) leader_ledger: Option<Arc<dyn UsageLedger>>,
    pub(crate) leader_store: Option<Arc<dyn CheckpointStore>>,
    pub(crate) retries: u32,
    pub(crate) retries_set: bool,
    lease_ms: i64,
    law_paths: Vec<PathBuf>,
    inline_laws: Vec<String>,
    auto_laws: bool,
    persona_source: Option<from_toml::PersonaSource>,
    pub(crate) trace: crate::trace::TraceConfig,
    pub(crate) route: crate::route::RouteConfig,
    #[cfg(feature = "local")]
    pub(crate) local: Option<crate::local::LocalChoice>,
    #[cfg(feature = "local")]
    pub(crate) download: bool,
    #[cfg(feature = "local")]
    pub(crate) local_settings: troupekit_local::LocalChatSettings,
    pub(crate) members: crate::team_agent::Members,
    record: Option<RedactConfig>,
    record_file: Option<PathBuf>,
    interactions: Option<Arc<dyn InteractionStore>>,
    cache_mode: Option<CacheMode>,
    cache_ttl: Option<Duration>,
    cache_similar: Option<f32>,
    response_cache: Option<Arc<dyn ResponseCache>>,
    cache_embedder: Option<(Arc<dyn Embedder>, bool)>,
    cache_vectors: Option<Arc<dyn VectorStore>>,
}

impl Agent {
    /// Starts a builder for the agent called `name`.
    ///
    /// The name must be 1 to 64 of `[a-z0-9-]`; [`build`](Self::build)
    /// checks it. Every other setting starts at its documented default.
    pub fn new(name: impl Into<String>) -> Self {
        Agent {
            name: name.into(),
            model: None,
            instructions: None,
            display_name: None,
            role: None,
            goal: None,
            tools: Vec::new(),
            evals: Vec::new(),
            eval_fns: Vec::new(),
            limits: Limits::default(),
            max_turns: None,
            max_tokens: None,
            storage: Storage::memory(),
            #[cfg(feature = "knowledge")]
            memory: None,
            #[cfg(feature = "knowledge")]
            knowledge: None,
            #[cfg(feature = "knowledge")]
            recovery: crate::IngestRecovery::default(),
            catalog: None,
            api_key: None,
            api_key_env: None,
            transport: None,
            model_client: None,
            price: None,
            events: None,
            ledger: None,
            leader_ledger: None,
            leader_store: None,
            retries: DEFAULT_RETRIES,
            retries_set: false,
            lease_ms: crate::graph::DEFAULT_LEASE_MS,
            law_paths: Vec::new(),
            inline_laws: Vec::new(),
            auto_laws: true,
            persona_source: None,
            trace: crate::trace::TraceConfig::default(),
            route: crate::route::RouteConfig::default(),
            #[cfg(feature = "local")]
            local: None,
            #[cfg(feature = "local")]
            download: false,
            #[cfg(feature = "local")]
            local_settings: troupekit_local::LocalChatSettings::default(),
            members: crate::team_agent::Members::default(),
            record: None,
            record_file: None,
            interactions: None,
            cache_mode: None,
            cache_ttl: None,
            cache_similar: None,
            response_cache: None,
            cache_embedder: None,
            cache_vectors: None,
        }
    }

    /// Sets the model: `vendor/model` from the catalog, or an alias that
    /// needs [`model_client`](Self::model_client). Required.
    pub fn model(mut self, selector: impl Into<String>) -> Self {
        self.model = Some(selector.into());
        self
    }

    /// Sets the system instructions. Required; the `#[agent]` macro uses
    /// the doc comment. The text is kept exactly, never parsed as TOML.
    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = Some(text.into());
        self
    }

    /// Sets the display name shown in the system prompt.
    /// Defaults to the agent name.
    pub fn display_name(mut self, text: impl Into<String>) -> Self {
        self.display_name = Some(text.into());
        self
    }

    /// Sets the role line of the system prompt.
    /// Defaults to `"An assistant."`.
    pub fn role(mut self, text: impl Into<String>) -> Self {
        self.role = Some(text.into());
        self
    }

    /// Sets the goal line of the system prompt.
    /// Defaults to `"Answer the user's request."`.
    pub fn goal(mut self, text: impl Into<String>) -> Self {
        self.goal = Some(text.into());
        self
    }

    /// Adds a tool: a `#[tool]` fn or a [`tool`](crate::tool()) value.
    /// A second tool under a taken name fails at [`build`](Self::build).
    pub fn tool(mut self, tool: impl AsTool) -> Self {
        self.tools.push(tool.into_arc());
        self
    }

    /// Adds a tool already behind an `Arc<dyn Tool>`.
    /// Same checks as [`tool`](Self::tool) at [`build`](Self::build).
    pub fn tool_arc(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// Adds every tool of `tools`, in order.
    /// Same checks as [`tool`](Self::tool) at [`build`](Self::build).
    pub fn tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools.extend(tools);
        self
    }

    /// Adds every tool of `toolkit`, in order.
    /// Same checks as [`tool`](Self::tool) at [`build`](Self::build).
    pub fn toolkit(mut self, toolkit: Toolkit) -> Self {
        self.tools.extend(toolkit.tools().iter().cloned());
        self
    }

    /// Adds one persona eval call, such as `min_items(items, 2)`.
    /// Parsed and checked against registered evals at [`build`](Self::build).
    pub fn eval(mut self, call: impl Into<String>) -> Self {
        self.evals.push(call.into());
        self
    }

    /// Adds every eval call of `calls`, in order.
    /// Same checks as [`eval`](Self::eval) at [`build`](Self::build).
    pub fn evals<S: Into<String>>(mut self, calls: impl IntoIterator<Item = S>) -> Self {
        self.evals.extend(calls.into_iter().map(Into::into));
        self
    }

    /// Registers custom eval `name` running `f`, next to the built-ins.
    /// An invalid, reserved or taken name fails at [`build`](Self::build).
    pub fn eval_fn(mut self, name: impl Into<String>, f: EvalFn) -> Self {
        self.eval_fns.push((name.into(), f));
        self
    }

    /// Gives the agent long-term memory for one user and session: the five
    /// memory tools, bound to them, and a preamble of facts and summary.
    /// Needs [`AgentMemory::sqlite`](crate::AgentMemory::sqlite) or
    /// [`knowledge`](Self::knowledge).
    #[cfg(feature = "knowledge")]
    pub fn memory(mut self, memory: crate::memory::AgentMemory) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Lets the agent search a folder: ingested at [`build`](Self::build)
    /// (unchanged files skipped) and served by the `search_knowledge` tool,
    /// fenced as untrusted text. Takes
    /// [`Knowledge::dir`](crate::Knowledge::dir) or a path.
    #[cfg(feature = "knowledge")]
    pub fn knowledge(mut self, knowledge: impl Into<crate::knowledge::Knowledge>) -> Self {
        self.knowledge = Some(knowledge.into());
        self.recovery = crate::IngestRecovery::default();
        self
    }

    /// Keep this handle after configuring knowledge, ledger and limits.
    /// A cancelled build returns its pending charges through the handle.
    /// A clone's next build returns a pending error before a new ingest.
    /// Clones share the handle until one replaces any of those settings.
    #[cfg(feature = "knowledge")]
    pub fn ingest_recovery(&self) -> crate::IngestRecovery {
        self.recovery.clone()
    }

    /// Sets the spend limits checked before every model call.
    /// Defaults to [`Limits::default`](troupekit_agent::Limits), no limit.
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        #[cfg(feature = "knowledge")]
        {
            self.recovery = crate::IngestRecovery::default();
        }
        self
    }

    /// Caps model turns per run; 2 to 50, checked at [`build`](Self::build).
    /// Defaults to `DEFAULT_MAX_TURNS`.
    pub fn max_turns(mut self, turns: u32) -> Self {
        self.max_turns = Some(turns);
        self
    }

    /// Caps output tokens per model call; 1 to 200000, checked at
    /// [`build`](Self::build). Defaults to `DEFAULT_MAX_TOKENS`.
    pub fn max_tokens(mut self, tokens: u32) -> Self {
        self.max_tokens = Some(tokens);
        self
    }

    /// Turns on the interaction record: every model and tool call of a run
    /// is stored after `redact` removes personal data. Off by default.
    /// `RedactConfig::default()` records with no redaction rules.
    pub fn record(mut self, redact: RedactConfig) -> Self {
        self.record = Some(redact);
        self.record_file = None;
        self
    }

    /// Turns the interaction record on with no redaction rules, or off.
    /// `#[agent(record = true)]` calls it. Default off.
    pub fn record_enabled(mut self, on: bool) -> Self {
        self.record_file = None;
        self.record = match (on, self.record.take()) {
            (true, kept) => Some(kept.unwrap_or_default()),
            (false, _) => None,
        };
        self
    }

    /// Turns the interaction record on with the redaction rules in the
    /// TOML file at `path` (the keys of `[record.redact]`), read at
    /// `build`. `#[agent(record = "redact.toml")]` calls it.
    pub fn record_file(mut self, path: impl AsRef<Path>) -> Self {
        self.record = None;
        self.record_file = Some(path.as_ref().to_path_buf());
        self
    }

    /// Writes the interaction record to `store`. Default: the `sqlite`
    /// storage file, or memory for `memory` storage; `custom` storage
    /// needs this when the record is on, or `build` fails.
    pub fn interactions(mut self, store: Arc<dyn InteractionStore>) -> Self {
        self.interactions = Some(store);
        self
    }

    /// Sets which caches the agent uses: `Off`, `Local`, `Provider` (the
    /// default) or `Both`. The local cache also needs the record on and
    /// `cache_ttl`; without them it does nothing.
    pub fn cache_mode(mut self, mode: CacheMode) -> Self {
        self.cache_mode = Some(mode);
        self
    }

    /// Sets how long a local cache entry answers. No default; whole
    /// seconds, at least one, checked at `build`.
    pub fn cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = Some(ttl);
        self
    }

    /// Matches local cache entries by meaning: a hit needs a similarity
    /// of at least `threshold`, between 0.0 and 1.0. Needs an embedder.
    pub fn cache_similar(mut self, threshold: f32) -> Self {
        self.cache_similar = Some(threshold);
        self
    }

    /// Embeds request text for `cache_similar` with `embedder`, a cloud
    /// one, so a private agent refuses it at `build`. Each embed is billed
    /// to the run and its ledger keys. Returns the builder.
    pub fn cache_embedder(mut self, embedder: Arc<dyn Embedder>) -> Self {
        self.cache_embedder = Some((embedder, false));
        self
    }

    /// Embeds request text for `cache_similar` with `embedder`, which runs
    /// on this device, so a private agent may use it. Returns the builder.
    pub fn on_device_cache_embedder(mut self, embedder: Arc<dyn Embedder>) -> Self {
        self.cache_embedder = Some((embedder, true));
        self
    }

    /// Keeps the vectors of `cache_similar` in `store`, which should hold
    /// nothing else. Default: the `sqlite` storage file, in an index per
    /// cache embedder, so matches by meaning outlive the process; memory
    /// for other storage. Returns the builder.
    pub fn cache_vectors(mut self, store: Arc<dyn VectorStore>) -> Self {
        self.cache_vectors = Some(store);
        self
    }

    /// Keeps the local response cache in `store`. Default: the `sqlite`
    /// storage file, or memory for `memory` storage; `custom` storage
    /// needs this when the local cache is on, or `build` fails.
    pub fn response_cache(mut self, store: Arc<dyn ResponseCache>) -> Self {
        self.response_cache = Some(store);
        self
    }

    /// Sets where run checkpoints live.
    /// Defaults to [`Storage::memory`], fresh per run.
    pub fn checkpoints(mut self, storage: Storage) -> Self {
        self.storage = storage;
        self
    }

    /// Replaces the built-in provider catalog.
    /// Model selectors and prices resolve against it at [`build`](Self::build).
    pub fn catalog(mut self, catalog: Catalog) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// Sets the API key, beating any environment variable.
    /// The key never appears in `Debug` or an error.
    pub fn api_key(mut self, key: Secret) -> Self {
        self.api_key = Some(key);
        self
    }

    /// Reads the API key from environment variable `name` at
    /// [`build`](Self::build). Defaults to `<VENDOR>_API_KEY`.
    pub fn api_key_env(mut self, name: impl Into<String>) -> Self {
        self.api_key_env = Some(name.into());
        self
    }

    /// Sets the HTTP transport for catalog models.
    /// Defaults to a new reqwest transport (feature `reqwest`).
    pub fn transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Serves `model` for the selector instead of connecting one.
    /// For tests, aliases and custom hosts; needs no key or network.
    /// With a key from [`api_key`](Self::api_key) or the environment (for a
    /// selector without a vendor, only the variable that
    /// [`api_key_env`](Self::api_key_env) names), the messages of its errors
    /// have that key replaced by `[redacted]`.
    pub fn model_client(mut self, model: Arc<dyn Model>) -> Self {
        self.model_client = Some(model);
        self
    }

    /// Sets the price replies are charged at.
    /// Defaults to the catalog price, else free with a model client.
    pub fn price(mut self, price: Price) -> Self {
        self.price = Some(price);
        self
    }

    /// Sends every run event to `sink`.
    /// Defaults to a sink that drops events, so memory stays bounded.
    pub fn events(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = Some(sink);
        self
    }

    /// Records usage in `ledger` for period limits and a route's daily
    /// cloud spend. Default: limits count in memory per built agent, shared
    /// with the agent's tool members that set no ledger; route spend goes
    /// to the `Storage::sqlite` file, else in memory per built agent.
    pub fn ledger(mut self, ledger: Arc<dyn UsageLedger>) -> Self {
        self.ledger = Some(ledger);
        #[cfg(feature = "knowledge")]
        {
            self.recovery = crate::IngestRecovery::default();
        }
        self
    }

    /// Sets how often a transient provider failure is retried per run.
    /// At most 32, checked at `build`; defaults to 3, and a team leader
    /// left unset keeps the team flow's 5. Returns the builder.
    pub fn retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self.retries_set = true;
        self
    }

    /// Sets this agent's lease on a run's job, in ms, on storage with a job
    /// queue, renewed every third of it while the run steps; default 30_000,
    /// at least `MIN_LEASE_MS` (1_000) or `build` refuses it. A process
    /// killed mid-run holds the run until the lease ends and `resume` is
    /// refused until then; faster takeover is not in this release.
    pub fn lease_ms(mut self, lease_ms: i64) -> Self {
        self.lease_ms = lease_ms;
        self
    }

    /// Adds a `.bend` law file, checked at [`build`](Self::build).
    /// Laws are stored and validated; no run proves them yet.
    pub fn laws(mut self, path: impl AsRef<Path>) -> Self {
        self.law_paths.push(path.as_ref().to_path_buf());
        self
    }

    /// Adds one inline law, checked at [`build`](Self::build).
    /// Laws are stored and validated; no run proves them yet.
    pub fn law(mut self, law: impl Into<String>) -> Self {
        self.inline_laws.push(law.into());
        self
    }

    /// Asks for laws derived from the code as well. Defaults to `true`.
    /// Only the choice is recorded; nothing derives laws yet.
    pub fn auto_laws(mut self, on: bool) -> Self {
        self.auto_laws = on;
        self
    }

    /// Checks every setting and returns a ready, shareable agent.
    ///
    /// Makes no model call.
    ///
    /// # Errors
    ///
    /// Returns the first problem found, including:
    ///
    /// - [`KitError::Config`] for a bad setting: no instructions or no
    ///   model, more than 32 retries, a model alias without
    ///   [`model_client`](Self::model_client), a network tool on a private
    ///   agent, or an invalid law.
    /// - [`KitError::Persona`] when the persona built from the settings or
    ///   the TOML is invalid, such as a bad name or a cap out of range.
    /// - [`KitError::Tool`] when two tools share a name.
    /// - [`KitError::Catalog`] when the model selector is not in the
    ///   catalog, and [`KitError::MissingKey`] when its vendor needs an API
    ///   key that is not set.
    /// - [`KitError::Store`] when the checkpoint store cannot be opened.
    /// - [`KitError::Route`] for a route policy that does not fit the
    ///   agent; `KitError::Local` when an on-device model cannot be loaded
    ///   (feature `local`); `KitError::Context` when memory or knowledge
    ///   cannot be set up (feature `knowledge`).
    pub async fn build(self) -> Result<BuiltAgent, KitError> {
        let floor = troupekit_core::store::check_lease_ms(self.lease_ms);
        floor.map_err(|m| KitError::config(&self.name, m))?;
        let keys = crate::trace::model_keys(crate::trace::Brought::Agent(&self));
        let traced = self.trace.open(&self.name, &self.name, &keys)?;
        let bare = self.trace.bare(&self.name, &keys)?;
        let built = match traced {
            Some(t) => {
                let tracer = t.tracer.clone();
                tracer.in_scope(self.build_in(Some(t))).await
            }
            None => self.build_in(None).await,
        };
        Ok(built?.with_bare(bare))
    }

    pub(crate) fn trace_secret(&self) -> Option<Secret> {
        crate::model::trace_secret(
            &self.selector().unwrap_or_default(),
            self.api_key.clone(),
            self.api_key_env.as_deref(),
        )
    }

    pub(crate) async fn build_in(
        self,
        traced: Option<crate::trace::Traced>,
    ) -> Result<BuiltAgent, KitError> {
        if self.retries > MAX_RETRIES {
            return Err(KitError::config(
                &self.name,
                format!(
                    "retries must be at most {MAX_RETRIES}, got {}",
                    self.retries
                ),
            ));
        }
        if let (true, Some(member)) = (self.route.private, self.members.first_not_private()) {
            let m = format!(
                "member `{member}` is not private: a private agent takes only private members"
            );
            return Err(KitError::config(&self.name, m));
        }
        if self.members.has_tools() {
            let flat = self.attach_members().await?;
            return Box::pin(flat.build_in(traced)).await;
        }
        if self.members.is_team() {
            return self.build_team(traced).await;
        }
        #[cfg(feature = "local")]
        let this = self.load_local(&mut crate::local::Loads::new()).await?;
        #[cfg(not(feature = "local"))]
        let this = self;
        let (store, durable, opened_record, opened_cache, queue) = this.storage.open().await?;
        let store = store.or_else(|| this.leader_store.clone());
        let ledger = this
            .ledger
            .clone()
            .or_else(|| this.leader_ledger.clone())
            .unwrap_or_else(|| Arc::new(InMemoryLedger::default()));
        let route_ledger = this
            .ledger
            .clone()
            .or(durable)
            .unwrap_or_else(|| ledger.clone());
        #[cfg(feature = "knowledge")]
        let (this, preamble) = {
            this.prepare(None, &route_ledger)?;
            if let Some(err) = this.recovery.take() {
                return Err(err);
            }
            let limits = this.limits.clone();
            let retries = this.retries;
            let hold = if this.knowledge.is_some() {
                troupekit_agent::budget::hold_period_room(&limits, ledger.as_ref()).await?
            } else {
                None
            };
            let cap = hold
                .as_ref()
                .map(troupekit_agent::budget::PeriodHold::amount);
            let spent = std::sync::Mutex::new(troupekit_core::event::Usage::default());
            let recorder = crate::memory::Recorder::new(
                &limits,
                &ledger,
                retries,
                this.ingest_recovery(),
                hold.as_ref()
                    .and_then(troupekit_agent::budget::PeriodHold::stored),
            );
            let attached = crate::memory::attach(this, &spent, cap, &recorder).await;
            recorder.finish(hold).await?;
            attached?
        };
        let prepared = this.prepare(None, &route_ledger)?;
        let mut io = SimpleIo::new(prepared.registry);
        io.models
            .insert(prepared.persona.model.clone(), prepared.handle);
        for (eval, f) in &this.eval_fns {
            io.evals.register(eval, f.clone())?;
        }
        io.events = this.events.clone().unwrap_or_else(|| Arc::new(Discard));
        io.ledger = ledger;
        io.interactions = this.interactions.clone().or(opened_record).or_else(|| {
            let in_memory = this.storage.is_memory() && prepared.persona.record.is_some();
            in_memory.then(|| Arc::new(InMemInteractions::default()) as Arc<dyn InteractionStore>)
        });
        io.response_cache = this.response_cache.clone().or(opened_cache).or_else(|| {
            let in_memory = this.storage.is_memory() && prepared.persona.cache.mode.uses_local();
            in_memory.then(|| Arc::new(InMemResponseCache::default()) as Arc<dyn ResponseCache>)
        });
        io.cache_embedder = this.cache_embedder.as_ref().map(|(e, _)| e.clone());
        io.cache_vectors =
            match (this.cache_vectors.clone(), io.cache_embedder.as_ref()) {
                (Some(vectors), _) => Some(vectors),
                (None, Some(embedder)) if embedder.dims() > 0 => {
                    let dims = embedder.dims();
                    let similar = matches!(prepared.persona.cache.matching, CacheMatch::Similar(_));
                    let durable = if similar {
                        this.storage
                            .cache_vectors(dims, embedder.id().as_deref())
                            .await?
                    } else {
                        None
                    };
                    Some(durable.unwrap_or_else(|| {
                        Arc::new(InMemVectors::new(dims)) as Arc<dyn VectorStore>
                    }))
                }
                (None, _) => None,
            };
        let probe = vec![Message::text(Role::User, "build check")];
        AgentRun::new(&prepared.persona, probe, this.limits.clone(), &io).await?;
        let member_tools = this.members.tool_names().to_vec();
        let private = this.route.private;
        let built = BuiltAgent::new(
            prepared.persona,
            io,
            this.limits,
            store,
            route_ledger.clone(),
            this.retries,
            prepared.laws,
        )
        .with_trace(traced)
        .with_queue(queue, this.lease_ms)
        .with_member_tools(member_tools)
        .with_private(private);
        #[cfg(feature = "knowledge")]
        let built = built.with_preamble(preamble);
        Ok(built)
    }

    pub(crate) fn graph_conflict(&self) -> Option<&'static str> {
        if !self.members.is_empty() {
            Some("agent tools, delegates, members or handoffs; graphs do not take them yet")
        } else if self.limits != Limits::default() {
            Some("limits; set them on the graph")
        } else if !self.law_paths.is_empty() || !self.inline_laws.is_empty() {
            Some("laws; set them on the graph")
        } else if self.ledger.is_some() {
            Some("ledger; set it on the graph")
        } else if self.trace.is_on() {
            Some("tracing; set it on the graph")
        } else if self.trace.sets_log() {
            Some("logging; set it on the graph")
        } else if self.has_context() {
            Some("memory or knowledge; graphs do not take them in 0.2")
        } else {
            None
        }
    }

    #[cfg(feature = "knowledge")]
    fn check_private_knowledge(&self) -> Result<(), KitError> {
        match &self.knowledge {
            Some(k)
                if self.route.private
                    && !k.on_device
                    && !(k.embedder.is_none() && self.route.local_only) =>
            {
                Err(KitError::config(
                    &self.name,
                    "a private agent cannot send documents to a cloud embedder: \
                 use Knowledge::dir(..).on_device_embedder(..)",
                ))
            }
            _ => Ok(()),
        }
    }

    #[cfg(not(feature = "knowledge"))]
    fn check_private_knowledge(&self) -> Result<(), KitError> {
        Ok(())
    }

    /// Refuses a private agent any tool whose calls go over the network,
    /// one that reports `uses_network` or names a hosted tool, with a
    /// `Config` error naming the first such tool.
    fn check_private_tools(&self) -> Result<(), KitError> {
        if !self.route.private {
            return Ok(());
        }
        let networked = self
            .tools
            .iter()
            .find(|t| t.uses_network() || t.spec().hosted.is_some());
        match networked {
            Some(tool) => Err(KitError::config(
                &self.name,
                format!(
                    "a private agent cannot use network tool `{}`: drop it or turn private off",
                    tool.spec().name
                ),
            )),
            None => Ok(()),
        }
    }

    #[cfg(feature = "knowledge")]
    fn has_context(&self) -> bool {
        self.memory.is_some() || self.knowledge.is_some()
    }

    #[cfg(not(feature = "knowledge"))]
    fn has_context(&self) -> bool {
        false
    }

    pub(crate) fn same_model(&self, other: &Agent) -> bool {
        self.model == other.model
            && same_arc(&self.model_client, &other.model_client)
            && self.price == other.price
            && same_arc(&self.transport, &other.transport)
            && self.api_key == other.api_key
            && self.api_key_env == other.api_key_env
            && self.catalog == other.catalog
            && self.persona_source == other.persona_source
            && self.route.same(&other.route)
            && self.same_local_settings(other)
    }

    /// Reports whether `other` samples its on-device model as this agent
    /// does, so two graph nodes sharing one loaded model never drop either
    /// node's settings.
    #[cfg(feature = "local")]
    fn same_local_settings(&self, other: &Agent) -> bool {
        self.local_settings == other.local_settings
    }

    /// Reports a match always: without the `local` feature no agent has
    /// on-device settings.
    #[cfg(not(feature = "local"))]
    fn same_local_settings(&self, _other: &Agent) -> bool {
        true
    }

    #[cfg(all(feature = "knowledge", feature = "local"))]
    pub(crate) async fn knowledge_embedder(
        &self,
        k: &crate::knowledge::Knowledge,
    ) -> Result<Arc<dyn troupekit_context::embed::Embedder>, KitError> {
        match &k.local {
            Some(choice) => self.local_embedder(choice).await,
            None => self.default_embedder(),
        }
    }

    #[cfg(all(feature = "knowledge", not(feature = "local")))]
    pub(crate) async fn knowledge_embedder(
        &self,
        _k: &crate::knowledge::Knowledge,
    ) -> Result<Arc<dyn troupekit_context::embed::Embedder>, KitError> {
        self.default_embedder()
    }

    #[cfg(feature = "knowledge")]
    pub(crate) fn default_embedder(
        &self,
    ) -> Result<Arc<dyn troupekit_context::embed::Embedder>, KitError> {
        #[cfg(feature = "local")]
        if let (true, Some(model)) = (self.route.local_only, &self.route.local_model) {
            let id = match &self.local {
                Some(choice) => choice.embedder_id(),
                None => self.selector(),
            };
            return crate::local::embedder_of(&self.name, model, id);
        }
        crate::model::default_embedder(ModelChoice {
            agent: &self.name,
            selector: &self
                .model
                .clone()
                .or_else(|| self.toml_selector())
                .unwrap_or_default(),
            catalog: self.catalog.as_ref().unwrap_or_else(|| builtin_catalog()),
            client: None,
            price: None,
            api_key: self.api_key.clone(),
            api_key_env: self.api_key_env.as_deref(),
            transport: self.transport.clone(),
        })
    }

    /// Returns the model selector: `.model(..)`, else a TOML persona's
    /// `model`, else `None`.
    pub(crate) fn selector(&self) -> Option<String> {
        self.model.clone().or_else(|| self.toml_selector())
    }

    /// Returns the catalog vendor the model selector names, from the
    /// builder's catalog or the built-in one, reading a TOML persona's
    /// model when no `.model(..)` is set; `None` for an alias or a vendor
    /// the catalog does not list.
    pub(crate) fn vendor_spec(&self) -> Option<VendorSpec> {
        let selector = self.selector()?;
        let (vendor, _) = selector.split_once('/')?;
        let catalog = self.catalog.as_ref().unwrap_or_else(|| builtin_catalog());
        let spec = catalog.vendor(vendor)?.clone();
        assert_eq!(spec.id, vendor);
        Some(spec)
    }

    /// Returns the agent name given to `Agent::new`. Read only.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    #[cfg(feature = "local")]
    pub(crate) fn set_selector(&mut self, selector: String) {
        assert!(self.model.is_none(), "an explicit .model(..) is kept");
        self.model = Some(selector);
    }

    #[cfg(feature = "local")]
    pub(crate) fn has_client(&self) -> bool {
        self.model_client.is_some()
    }

    #[cfg(feature = "local")]
    pub(crate) fn transport_handle(&self) -> Option<Arc<dyn Transport>> {
        self.transport.clone()
    }

    pub(crate) fn prepare(
        &self,
        model_key: Option<&str>,
        ledger: &Arc<dyn UsageLedger>,
    ) -> Result<Prepared, KitError> {
        let name = self.name.as_str();
        let toml = self.toml_source()?;
        if toml.is_none() && self.instructions.is_none() {
            return Err(KitError::config(
                name,
                "needs instructions: call .instructions(..) or add a /// doc comment",
            ));
        }
        if toml.is_none() && self.model.is_none() {
            return Err(KitError::config(
                name,
                "needs a model: call .model(\"vendor/model\")",
            ));
        }
        self.check_private_knowledge()?;
        self.check_private_tools()?;
        if let (true, Some((_, false))) = (self.route.private, &self.cache_embedder) {
            return Err(KitError::config(
                name,
                "a private agent cannot send prompts to a cloud cache embedder: \
                 use .on_device_cache_embedder(..)",
            ));
        }
        let mut registry = ToolRegistry::new();
        for tool in &self.tools {
            registry.register(tool.clone())?;
        }
        let tool_names: Vec<String> = registry.specs().into_iter().map(|s| s.name).collect();
        let (persona, persona_text, selector) = match toml {
            Some((source, table)) => self.toml_persona(&source, table, model_key, &tool_names)?,
            None => {
                let instructions = self.instructions.as_deref().expect("checked above");
                let selector = self.model.clone().expect("checked above");
                let (persona, text) =
                    self.persona(instructions, model_key.unwrap_or(&selector), &tool_names)?;
                (persona, text, selector)
            }
        };
        #[cfg(not(feature = "local"))]
        if selector.starts_with("local/") && self.model_client.is_none() {
            return Err(KitError::config(
                name,
                format!("model `{selector}` needs the `local` feature"),
            ));
        }
        self.route.check_judges(name, &persona)?;
        let laws = Laws::check(name, &self.law_paths, &self.inline_laws, self.auto_laws)?;
        let catalog = self.catalog.as_ref().unwrap_or_else(|| builtin_catalog());
        let handle = self.route.handle(name, ledger, || {
            resolve(ModelChoice {
                agent: name,
                selector: &selector,
                catalog,
                client: self.model_client.clone(),
                price: self.price,
                api_key: self.api_key.clone(),
                api_key_env: self.api_key_env.as_deref(),
                transport: self.transport.clone(),
            })
        })?;
        Ok(Prepared {
            persona,
            persona_text,
            tools: self.tools.clone(),
            registry,
            handle,
            eval_fns: self.eval_fns.clone(),
            laws,
        })
    }

    /// Builds the agent and runs it once on `input`, returning the final
    /// answer as text.
    ///
    /// # Errors
    ///
    /// Fails as [`build`](Self::build) does, then as [`BuiltAgent::run`].
    pub async fn run(self, input: impl Into<Input>) -> Result<String, KitError> {
        self.build().await?.run(input).await
    }

    /// Builds the agent and runs it once on `input`, returning the full
    /// outcome: text, output, usage, calls and messages.
    ///
    /// # Errors
    ///
    /// Fails as [`build`](Self::build) does, then as
    /// [`BuiltAgent::run_with`].
    pub async fn run_with(self, input: impl Into<Input>) -> Result<RunOutcome, KitError> {
        self.build().await?.run_with(input).await
    }

    fn persona(
        &self,
        instructions: &str,
        selector: &str,
        tools: &[String],
    ) -> Result<(Persona, String), KitError> {
        let text_or = |v: &Option<String>, default: &str| {
            Toml::String(v.clone().unwrap_or_else(|| default.to_string()))
        };
        let mut table = toml::Table::new();
        table.insert("name".into(), Toml::String(self.name.clone()));
        table.insert(
            "display_name".into(),
            text_or(&self.display_name, &self.name),
        );
        table.insert("role".into(), text_or(&self.role, DEFAULT_ROLE));
        table.insert("goal".into(), text_or(&self.goal, DEFAULT_GOAL));
        table.insert(
            "instructions".into(),
            Toml::String(instructions.to_string()),
        );
        table.insert("model".into(), Toml::String(selector.to_string()));
        let strings =
            |items: &[String]| Toml::Array(items.iter().cloned().map(Toml::String).collect());
        table.insert("tools".into(), strings(tools));
        table.insert("evals".into(), strings(&self.evals));
        if let Some(turns) = self.max_turns {
            table.insert("max_turns".into(), Toml::Integer(i64::from(turns)));
        }
        if let Some(tokens) = self.max_tokens {
            table.insert("max_tokens".into(), Toml::Integer(i64::from(tokens)));
        }
        self.merge_record_cache(&self.name, &mut table)?;
        let text = toml::to_string(&table).map_err(|e| {
            KitError::config(&self.name, format!("persona does not serialize: {e}"))
        })?;
        let persona = Persona::parse(&format!("agent:{}", self.name), &text)?;
        Ok((persona, text))
    }
    /// Writes the builder's record and cache settings into a persona
    /// `table`: a builder record replaces the table's `[record]`, and each
    /// builder cache key replaces that key of `[cache]`. A record file is
    /// read here. Input: the error source and the table. Output: `Ok`, or
    /// the error naming an unreadable file or a bad TTL.
    pub(crate) fn merge_record_cache(
        &self,
        source: &str,
        table: &mut toml::Table,
    ) -> Result<(), KitError> {
        if self.cache_mode.is_some() || self.cache_ttl.is_some() || self.cache_similar.is_some() {
            let mut cache = match table.remove("cache") {
                Some(Toml::Table(kept)) => kept,
                _ => toml::Table::new(),
            };
            if let Some(mode) = self.cache_mode {
                let mode = Toml::try_from(mode).expect("a cache mode serializes");
                cache.insert("mode".into(), mode);
            }
            if let Some(ttl) = self.cache_ttl {
                let secs = ttl.as_secs();
                if secs == 0 || ttl.subsec_nanos() != 0 {
                    return Err(KitError::config(
                        source,
                        format!("cache_ttl must be whole seconds, at least 1, got {ttl:?}"),
                    ));
                }
                cache.insert("ttl".into(), Toml::String(format!("{secs}s")));
            }
            if let Some(threshold) = self.cache_similar {
                let mut similar = toml::Table::new();
                similar.insert("similar".into(), Toml::Float(f64::from(threshold)));
                cache.insert("match".into(), Toml::Table(similar));
            }
            table.insert("cache".into(), Toml::Table(cache));
        }
        let from_file = match &self.record_file {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|e| {
                    KitError::config(source, format!("record file {}: {e}", path.display()))
                })?;
                let rules: RedactConfig = toml::from_str(&text).map_err(|e| {
                    KitError::config(source, format!("record file {}: {e}", path.display()))
                })?;
                Some(rules)
            }
            None => None,
        };
        if let Some(redact) = from_file.as_ref().or(self.record.as_ref()) {
            let redact = Toml::try_from(redact).map_err(|e| {
                KitError::config(source, format!("record.redact does not serialize: {e}"))
            })?;
            let mut record = toml::Table::new();
            record.insert("enabled".into(), Toml::Boolean(true));
            record.insert("redact".into(), redact);
            table.insert("record".into(), Toml::Table(record));
        }
        Ok(())
    }
}

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tools: Vec<&str> = self.tools.iter().map(|t| t.spec().name.as_str()).collect();
        f.debug_struct("Agent")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("tools", &tools)
            .field("evals", &self.evals)
            .field("storage", &self.storage)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("api_key_env", &self.api_key_env)
            .field("model_client", &self.model_client.is_some())
            .field("retries", &self.retries)
            .field("private", &self.route.private)
            .field("tier", &self.route.tier)
            .field("route", &self.route.has_route())
            .field("local_only", &self.route.local_only)
            .finish_non_exhaustive()
    }
}
