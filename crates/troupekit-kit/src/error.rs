use troupekit_agent::{AgentError, PersonaError};
use troupekit_core::error::CoreError;
use troupekit_core::event::{PauseReason, Usage};
use troupekit_core::ids::RunId;
use troupekit_graph::{GraphError, WorkflowError};
use troupekit_providers::CatalogError;
use troupekit_tools::ToolError;

/// Every failure of the kit: builder settings, catalog and key problems,
/// and the wrapped engine errors, plus run outcomes that are not an answer.
///
/// Messages name the agent and the fix; they never hold an API key.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KitError {
    /// A builder setting is wrong or missing; `agent` names the agent,
    /// graph or run it belongs to.
    #[error("agent `{agent}`: {message}")]
    Config { agent: String, message: String },
    /// A catalog model's vendor needs an API key and none was set.
    #[error("vendor `{vendor}` needs an API key: set {env} or call .api_key(..)")]
    MissingKey { vendor: String, env: String },
    /// The model selector is not in the catalog; `hint` lists what is.
    #[error("agent `{agent}`: {source}; {hint}")]
    Catalog {
        agent: String,
        source: CatalogError,
        hint: String,
    },
    /// The persona built from the settings or the TOML is invalid.
    #[error(transparent)]
    Persona(#[from] PersonaError),
    /// The agent engine refused to start or restore a run.
    #[error(transparent)]
    Agent(#[from] AgentError),
    /// A tool could not be registered, such as under a taken name.
    #[error(transparent)]
    Tool(#[from] ToolError),
    /// A graph's generated workflow is invalid.
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    /// The graph engine refused to start or restore a run.
    #[error(transparent)]
    Graph(#[from] GraphError),
    /// A store could not be opened, read or written.
    #[error(transparent)]
    Store(#[from] CoreError),
    /// Memory or knowledge failed, such as a folder ingest.
    #[cfg(feature = "knowledge")]
    #[error(transparent)]
    Context(#[from] troupekit_context::ContextError),
    /// A route policy is invalid or does not fit this agent.
    #[error(transparent)]
    Route(troupekit_providers::route::RouteError),
    /// An on-device model failed: catalog, cache, load or inference.
    #[cfg(feature = "local")]
    #[error(transparent)]
    Local(#[from] troupekit_local::LocalError),
    /// The run ended failed, for the reason given.
    #[error("run {run_id} failed: {reason}")]
    Failed { run_id: RunId, reason: String },
    /// The run ended failed because a host model failed it in its own
    /// callback. Displays as [`Failed`](Self::Failed) does.
    #[error("run {run_id} failed: {reason}")]
    HostFailed { run_id: RunId, reason: String },
    /// The run paused on a budget limit, an approval or a question, and
    /// can be resumed.
    #[error("run {run_id} paused: {reason:?}")]
    Paused { run_id: RunId, reason: PauseReason },
    /// The run was stopped after its step in flight and can be resumed
    /// from its last checkpoint.
    #[error("run {run_id} was cancelled; resume it from its last checkpoint")]
    Cancelled { run_id: RunId },
    /// Transient provider failures used up the retry budget.
    #[error("run {run_id}: gave up after {attempts} retries: {last_error}")]
    Retries {
        run_id: RunId,
        attempts: u32,
        last_error: String,
    },
    /// Run `run_id` lost its lease or save to another holder before its
    /// step was saved, so the saved run is the other holder's. What it
    /// owed was recorded in the ledger, by hold or op where it had one;
    /// `unsettled` names each entry the ledger refused.
    #[error("{}: {source}", troupekit_graph::settle::lost_text(*.run_id, .unsettled))]
    LeaseLost {
        run_id: RunId,
        unsettled: Vec<troupekit_graph::settle::Unsettled>,
        source: CoreError,
    },
    #[error("run {run_id}: {source}")]
    InRun {
        run_id: RunId,
        source: Box<KitError>,
    },
    /// A build's knowledge ingest paid for embeds the ledger would not
    /// record. `owed` names each period key and the usage it misses;
    /// `debt_holds` pairs each paid key with the debt hold that keeps it
    /// counted. Settle each with `record_held(key, usage, hold)`; release
    /// is cleanup. Never re-run a settle that succeeded. A retried one is
    /// safe while the store keeps the released hold (30 days on SQLite and
    /// Postgres); after that `record_held` records as `record` does.
    ///
    /// `unconfirmed_debts` pairs each paid key whose debt hold got no
    /// answer with the id it was tried under, so the debt may or may not be
    /// held. Settle it in two steps, in this order. First repeat
    /// `hold_debt_once(id, &[key], usage.cost_usd_micros)` only until it
    /// answers without an error. Then call `record_held(key, usage, held)`
    /// with the id `held` of its answer `Some(held)`: SQLite and Postgres
    /// answer `id` itself, a ledger of your own may answer another one. On
    /// SQLite and Postgres that call may be repeated for 30 days, as for
    /// `debt_holds`. Once you have called it, do not go back to the first
    /// step.
    ///
    /// Repeating the first step is safe on a ledger that holds at most once
    /// under one id, as SQLite and Postgres do. A ledger of your own that
    /// keeps the default `hold_debt_once` ignores `id`. If its `hold_debt`
    /// can hold and still return an error, each try may leave one more debt
    /// that nobody can name: implement `hold_debt_once` there. Keep the id
    /// it answered, since a repeat after an answer holds again.
    ///
    /// A `record_held` sent before the first step has answered can count the
    /// cost twice when it is repeated. For a debt that never landed the store
    /// keeps no row under `id`, so that call and the later one both add.
    /// The two steps do not undo such a call: for that debt the first step
    /// still holds the amount, and the second records it again.
    ///
    /// `None` from the first step means the ledger keeps no durable holds.
    /// Nothing is held there, and the cost is still to be recorded: call
    /// `record_held(key, usage, id)` once. By default it records as `record`
    /// does there, so do not repeat it after a success.
    ///
    /// With an unconfirmed debt the room the build held at its start stays
    /// held until it expires (`hold_ms`, one hour by default), so the key can
    /// refuse other work until then.
    ///
    /// When the ledger's answers were lost, a cost in `owed` may already be
    /// recorded, and settling it then counts it twice.
    ///
    /// A key is in one of the two lists, or in neither when the ledger keeps
    /// no durable holds or the key's usage cost nothing.
    #[non_exhaustive]
    #[error("the ingest spent {} that the ledger did not record ({} debt holds keep it counted{}): {source}", owed_text(.owed), .debt_holds.len(), unconfirmed_text(.unconfirmed_debts))]
    SpendNotRecorded {
        owed: Vec<(String, Usage)>,
        debt_holds: Vec<(String, u64)>,
        unconfirmed_debts: Vec<(String, u64)>,
        source: CoreError,
    },
}

/// Counts the debt holds that got no answer for `SpendNotRecorded`, empty
/// when there are none.
fn unconfirmed_text(unconfirmed: &[(String, u64)]) -> String {
    match unconfirmed.len() {
        0 => String::new(),
        n => format!(", {n} unconfirmed"),
    }
}

/// Names each owed key with its USD micros, for `SpendNotRecorded`.
fn owed_text(owed: &[(String, Usage)]) -> String {
    let each: Vec<String> = owed
        .iter()
        .map(|(key, usage)| format!("{} USD micros under `{key}`", usage.cost_usd_micros))
        .collect();
    each.join(", ")
}

impl KitError {
    pub(crate) fn config(agent: &str, message: impl Into<String>) -> Self {
        KitError::Config {
            agent: agent.to_string(),
            message: message.into(),
        }
    }

    /// Builds the error of run `run_id` that failed with `reason`:
    /// `HostFailed` when `host` is set, because a host model failed the run
    /// in its own callback, else `Failed`. Both display the same message.
    pub(crate) fn failed(run_id: RunId, reason: String, host: bool) -> Self {
        if host {
            KitError::HostFailed { run_id, reason }
        } else {
            KitError::Failed { run_id, reason }
        }
    }

    /// Ties an execution failure to run `run_id` as `InRun`, so the caller
    /// can resume or inspect it; `err` is returned as is when it already
    /// names a run.
    pub(crate) fn in_run(run_id: RunId, err: KitError) -> Self {
        if err.run_id().is_some() {
            return err;
        }
        KitError::InRun {
            run_id,
            source: Box::new(err),
        }
    }

    /// A fixed word for the kind of this error, safe for a trace record.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            KitError::Config { .. } => "config",
            KitError::MissingKey { .. } => "missing_key",
            KitError::Catalog { .. } => "catalog",
            KitError::Persona(_) => "persona",
            KitError::Agent(_) => "agent",
            KitError::Tool(e) => e.code(),
            KitError::Workflow(_) => "workflow",
            KitError::Graph(_) => "graph",
            KitError::Store(e) => e.code(),
            #[cfg(feature = "knowledge")]
            KitError::Context(e) => e.code(),
            KitError::Route(_) => "route",
            #[cfg(feature = "local")]
            KitError::Local(_) => "local",
            KitError::Failed { .. } | KitError::HostFailed { .. } => "failed",
            KitError::Paused { .. } => "paused",
            KitError::Cancelled { .. } => "cancelled",
            KitError::Retries { .. } => "retries",
            KitError::LeaseLost { .. } => "lease_lost",
            KitError::InRun { source, .. } => source.code(),
            KitError::SpendNotRecorded { .. } => "spend_not_recorded",
        }
    }

    /// Returns the run this error belongs to, for traces and callers: the
    /// run id of a failed, paused, cancelled, retried or wrapped run, and
    /// `None` for pre-run errors.
    pub(crate) fn run_id(&self) -> Option<RunId> {
        match self {
            KitError::Failed { run_id, .. }
            | KitError::HostFailed { run_id, .. }
            | KitError::Paused { run_id, .. }
            | KitError::Cancelled { run_id }
            | KitError::Retries { run_id, .. }
            | KitError::LeaseLost { run_id, .. }
            | KitError::InRun { run_id, .. } => Some(*run_id),
            _ => None,
        }
    }
}
