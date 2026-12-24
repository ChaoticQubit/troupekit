use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::http::{HttpError, HttpErrorKind};
use troupekit_core::ids::RunId;
use troupekit_core::store::{LedgerId, PeriodLimit, check_record_op};
use troupekit_core::tool::{HostedTool, ToolSpec};

/// A stop request shared by a run and the tools it calls. A tool that runs
/// work of its own, such as a member agent, checks it between its steps and
/// stops once it is set. A default flag is never set, and every clone shares
/// the one flag.
#[derive(Debug, Clone, Default)]
pub struct StopFlag(Arc<AtomicBool>);

impl StopFlag {
    /// Asks every holder of this flag to stop. Setting it twice is a no-op.
    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Reports whether a stop was asked for: true once `set` was called.
    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Per-call context handed to every tool, cheap to clone across awaits.
/// `run_id` names the calling run; `idempotency_key` is the same for a
/// replayed call and new for every other; `max_usd_micros` caps the call's
/// spend; `ledger` and `ledger_keys` name the caller's ledger and keys;
/// `scope` and `user` are the caller's period caps, which a member run
/// started by the tool keeps too; `max_run_usd_micros()` is the part of
/// the cap that comes from the caller's run budget alone; `stop` is the
/// caller's stop request, never set unless the caller's host wires one.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ToolContext {
    pub run_id: Option<RunId>,
    pub idempotency_key: Option<String>,
    pub max_usd_micros: Option<u64>,
    pub ledger: Option<LedgerId>,
    pub ledger_keys: Vec<String>,
    pub scope: Option<PeriodLimit>,
    pub user: Option<PeriodLimit>,
    pub stop: StopFlag,
    run_share: Option<Option<u64>>,
}

impl ToolContext {
    /// Builds the context for call `index` of step `step` of run `run_id`.
    ///
    /// The key is `"{run_id}:{step}:{index}"`, so replaying a step from its
    /// checkpoint gives the same keys and the next step new ones.
    pub fn for_call(run_id: RunId, step: u64, index: usize) -> ToolContext {
        ToolContext {
            run_id: Some(run_id),
            idempotency_key: Some(format!("{run_id}:{step}:{index}")),
            max_usd_micros: None,
            ledger: None,
            ledger_keys: Vec::new(),
            scope: None,
            user: None,
            stop: StopFlag::default(),
            run_share: None,
        }
    }

    /// Sets the most the call may spend for its caller, in millionths of
    /// a US dollar; `None` lifts the cap.
    ///
    /// A tool that reports cost must stay within this cap. `Some(0)` means
    /// the call may spend nothing, so a paid tool refuses or returns an
    /// error instead of spending. The run adds whatever usage the tool
    /// reports and does not clamp it to the cap, so a tool that ignores
    /// the cap overspends it.
    /// Returns the context.
    pub fn with_max_usd_micros(mut self, max: Option<u64>) -> ToolContext {
        self.max_usd_micros = max;
        self
    }

    /// Sets the call's share of the caller's run budget alone, without its
    /// period room; `None` when the caller has no run cap. A member run the
    /// tool starts takes it as its run cap and checks the period caps
    /// itself, so its pause names the cap that binds. Returns the context.
    pub fn with_max_run_usd_micros(mut self, max: Option<u64>) -> ToolContext {
        self.run_share = Some(max);
        self
    }

    /// The call's share of the caller's run budget: what
    /// `with_max_run_usd_micros` set, else `max_usd_micros`, so a caller
    /// that sets only the overall cap still caps a member run by it.
    pub fn max_run_usd_micros(&self) -> Option<u64> {
        self.run_share.unwrap_or(self.max_usd_micros)
    }

    /// Sets the caller's stop flag, which a member run the tool starts
    /// checks between its steps. Returns the context.
    pub fn with_stop(mut self, stop: StopFlag) -> ToolContext {
        self.stop = stop;
        self
    }

    /// Names the caller's ledger and the period keys the caller records the
    /// call's reported spend under, so a tool writing the same ledger can
    /// say which keys it already recorded. Returns the context.
    pub fn with_ledger(mut self, ledger: LedgerId, keys: Vec<String>) -> ToolContext {
        self.ledger = Some(ledger);
        self.ledger_keys = keys;
        self
    }

    /// Sets the caller's period caps, its `scope` and `user` limits, so a
    /// member run the tool starts stays within them. Returns the context.
    pub fn with_periods(
        mut self,
        scope: Option<PeriodLimit>,
        user: Option<PeriodLimit>,
    ) -> ToolContext {
        self.scope = scope;
        self.user = user;
        self
    }
}

/// What a tool returns to the model. `is_error` marks content that
/// describes a failure the model may react to, such as an HTTP error status.
/// `usage` is spend made inside the call, such as a member agent run, which
/// the caller adds to its own; `recorded_keys` are caller keys the tool
/// already recorded that spend under in the caller's ledger, and `owed`
/// is what the tool still owes under some of them, per key, which the
/// caller takes over and records.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    pub usage: Usage,
    pub recorded_keys: Vec<String>,
    pub owed: Vec<OwedEntry>,
    #[doc(hidden)]
    pub room: Option<HeldRoom>,
}

/// One debt a tool hands its caller in `ToolOutput::owed`: the caller
/// ledger key, the usage the ledger has not taken, the store hold id, the
/// io clock time in Unix ms it was spent (`None` when unknown) and `op`.
/// Fields are public and read-only by convention, as on `ToolOutput`;
/// build one with `OwedEntry::new`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OwedEntry {
    pub key: String,
    pub usage: Usage,
    pub hold: Option<u64>,
    pub spent_at_ms: Option<i64>,
    /// The id a caller passes to `UsageLedger::record_once` when it records
    /// this entry without a hold: the spending call's own op, or for an
    /// entry saved without one `{run_id}@{step}#{index}` of the owing run at
    /// rest, so a retry after a lost save counts it once. `None` records it
    /// plainly. Set it with `with_op`.
    pub op: Option<String>,
}

impl OwedEntry {
    /// Builds an entry from its key, usage, hold id and spend time.
    /// Output: the entry.
    pub fn new(
        key: impl Into<String>,
        usage: Usage,
        hold: Option<u64>,
        spent_at_ms: Option<i64>,
    ) -> OwedEntry {
        OwedEntry {
            key: key.into(),
            usage,
            hold,
            spent_at_ms,
            op: None,
        }
    }

    /// Returns this entry with `op`, the id that makes a hold-less record of
    /// it count once across retries (`UsageLedger::record_once`). Input: the
    /// op, 1 to 512 characters, unique per debt. Output: the entry, or
    /// InvalidArgs for an op that is empty or over 512 characters.
    pub fn with_op(self, op: impl Into<String>) -> Result<Self, ToolError> {
        let op = op.into();
        if let Err(e) = check_record_op(&op) {
            let CoreError::InvalidMessage(message) = e else {
                unreachable!("the op check fails only with InvalidMessage");
            };
            return Err(ToolError::InvalidArgs(message));
        }
        Ok(OwedEntry {
            op: Some(op),
            ..self
        })
    }
}

/// Budget room a member run hands its caller with the debt in `owed`, so
/// the caller's in-process caps still count that debt until the caller
/// records it. Opaque here: only the agent crate fills and reads it.
/// Clones share one handle, and the room is freed when the last drops.
#[doc(hidden)]
#[derive(Clone)]
pub struct HeldRoom(pub Arc<dyn std::any::Any + Send + Sync>);

impl std::fmt::Debug for HeldRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HeldRoom")
    }
}

impl PartialEq for HeldRoom {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HeldRoom {}

impl ToolOutput {
    /// Builds a successful output holding `content`, with `is_error`
    /// false.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            usage: Usage::default(),
            recorded_keys: Vec::new(),
            owed: Vec::new(),
            room: None,
        }
    }

    /// Builds an error output holding `content`, with `is_error` true.
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: true,
            usage: Usage::default(),
            recorded_keys: Vec::new(),
            owed: Vec::new(),
            room: None,
        }
    }

    /// Sets the spend made inside the call.
    /// The calling run adds it to its own usage as reported, without
    /// clamping it to [`ToolContext::max_usd_micros`], so a tool reports no
    /// more than that cap. In-tree, the embedder `Meter` in the
    /// `troupekit-context` crate refuses a call that would pass its cap.
    /// Returns the output.
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    /// Lists the caller keys the tool already recorded its spend under in
    /// the caller's own ledger; the caller records the others.
    /// Returns the output.
    pub fn with_recorded_keys(mut self, keys: Vec<String>) -> Self {
        self.recorded_keys = keys;
        self
    }

    /// Hands the caller what the tool still owes under caller keys it
    /// reports as recorded: per key, the part the ledger has not taken, and
    /// the id of the live store hold on the caller's ledger it was admitted
    /// under, if any. The caller records it with `record_held` when an id
    /// is given, so it counts once, and never releases that hold. An
    /// entry's spend time lets the caller age it; `None` ages from take-over.
    pub fn with_owed(mut self, owed: Vec<OwedEntry>) -> Self {
        self.owed = owed;
        self
    }

    /// Attaches the budget room a member hands over with `owed`, which
    /// the calling run holds until it records that debt.
    /// Returns the output.
    #[doc(hidden)]
    pub fn with_room(mut self, room: HeldRoom) -> Self {
        self.room = Some(room);
        self
    }

    /// Folds a tool result into what the model sees.
    ///
    /// `Ok` passes through; `Err` becomes an error output whose content is
    /// the error's display text, which never holds secret values.
    pub fn from_result(result: Result<ToolOutput, ToolError>) -> Self {
        result.unwrap_or_else(|e| Self::error(e.to_string()))
    }
}

/// Why a tool call or tool setup failed.
///
/// Unknown tools, schema-invalid arguments, blocked addresses, transport
/// and decode failures and bad configuration each have their own variant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error("duplicate tool: {0}")]
    DuplicateTool(String),
    #[error("invalid tool spec: {0}")]
    InvalidSpec(String),
    #[error("config: {0}")]
    Config(String),
    #[error("blocked: {0}")]
    Blocked(String),
    #[error("http: {0}")]
    Http(String),
    #[error("decode: {0}")]
    Decode(String),
    #[error("failed: {0}")]
    Failed(String),
}

impl ToolError {
    /// Returns the fixed code of this error for trace records, which holds
    /// none of its text. A tool's own failure is `tool_error`.
    #[doc(hidden)]
    pub fn code(&self) -> &'static str {
        match self {
            ToolError::InvalidArgs(_) => "invalid_args",
            ToolError::UnknownTool(_) => "unknown_tool",
            ToolError::DuplicateTool(_) => "duplicate_tool",
            ToolError::InvalidSpec(_) => "invalid_spec",
            ToolError::Config(_) => "config",
            ToolError::Blocked(_) => "blocked",
            ToolError::Http(_) => "http",
            ToolError::Decode(_) => "decode",
            ToolError::Failed(_) => "tool_error",
        }
    }
}

impl From<HttpError> for ToolError {
    fn from(e: HttpError) -> Self {
        match e.kind {
            HttpErrorKind::Invalid => ToolError::InvalidArgs(e.message),
            HttpErrorKind::Blocked => ToolError::Blocked(e.message),
            _ => ToolError::Http(e.message),
        }
    }
}

/// A capability an agent can call: a spec the model sees and an async call.
///
/// Object safe, so registries hold `Arc<dyn Tool>`. Arguments arrive as
/// JSON already checked against `spec().schema` when called through a
/// [`ToolRegistry`](crate::ToolRegistry). Most tools are built with
/// [`typed_tool`](crate::typed_tool) instead of implementing this trait.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Returns the name, description and argument schema the model sees.
    fn spec(&self) -> &ToolSpec;

    /// Runs the tool with JSON `args` and the per-call `ctx` and returns
    /// the model-facing output.
    ///
    /// A tool that reports cost with [`ToolOutput::with_usage`] must not
    /// report more than `ctx.max_usd_micros`; when that is `Some(0)` it
    /// spends nothing and returns an error instead.
    ///
    /// # Errors
    ///
    /// Returns a [`ToolError`] when the call fails; the variant names the
    /// cause, such as [`ToolError::InvalidArgs`] for arguments the tool
    /// cannot use or [`ToolError::Http`] for a failed request.
    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError>;

    /// Reports whether a call sends a request over the network, as
    /// `web_fetch`, `web_search`, HTTP and hosted tools do.
    ///
    /// A private agent refuses such a tool at build. Default false: override
    /// it when true.
    fn uses_network(&self) -> bool {
        false
    }

    /// Reports whether a call may spend money it does not admit itself, as
    /// a tool returning `with_usage` does, so the calling run holds the
    /// call's cap against its period caps while it runs. Default true.
    /// Free tools and tools that admit their own spend, such as a member
    /// agent run, return false and take no hold.
    fn needs_held_room(&self) -> bool {
        true
    }
}

struct Networked(Arc<dyn Tool>);

#[async_trait]
impl Tool for Networked {
    fn spec(&self) -> &ToolSpec {
        self.0.spec()
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.0.call(args, ctx).await
    }

    fn uses_network(&self) -> bool {
        true
    }

    fn needs_held_room(&self) -> bool {
        self.0.needs_held_room()
    }
}

/// Marks `inner` as a tool whose calls go over the network, so a private
/// agent refuses it. Spec and calls pass through unchanged.
pub(crate) fn networked(inner: Arc<dyn Tool>) -> Arc<dyn Tool> {
    let tool: Arc<dyn Tool> = Arc::new(Networked(inner));
    assert!(tool.uses_network(), "a networked tool reports the network");
    tool
}

struct Hosted {
    inner: Arc<dyn Tool>,
    spec: ToolSpec,
}

#[async_trait]
impl Tool for Hosted {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.inner.call(args, ctx).await
    }

    fn uses_network(&self) -> bool {
        true
    }

    fn needs_held_room(&self) -> bool {
        self.inner.needs_held_room()
    }
}

/// Marks local tool `inner` as standing in for server-side tool `kind`.
///
/// Vendors that host it run theirs, every other vendor calls `inner`. The
/// returned tool reports [`uses_network`](Tool::uses_network) as true.
///
/// # Panics
///
/// Panics when `inner` is not named as `kind` requires, `web_search` or
/// `web_fetch`.
pub fn hosted(inner: Arc<dyn Tool>, kind: HostedTool) -> Arc<dyn Tool> {
    assert_eq!(
        inner.spec().name,
        kind.name(),
        "a hosted stand-in carries the hosted tool's name"
    );
    let spec = ToolSpec {
        hosted: Some(kind),
        ..inner.spec().clone()
    };
    Arc::new(Hosted { inner, spec })
}

#[cfg(test)]
mod tests {
    #[test]
    fn with_op_takes_1_to_512_characters_and_refuses_the_rest() {
        let entry = || super::OwedEntry::new("user:1", Usage::default(), None, None);
        for op in [String::new(), "x".repeat(513), "é".repeat(513)] {
            let err = entry().with_op(op.clone()).unwrap_err();
            let got = op.chars().count();
            assert_eq!(
                err,
                super::ToolError::InvalidArgs(format!(
                    "a record-once op is 1 to 512 characters, got {got}"
                ))
            );
        }
        for op in ["x".repeat(512), "é".repeat(512)] {
            let e = entry().with_op(op.clone()).unwrap();
            assert_eq!(e.op, Some(op));
        }
        assert!(
            "é".repeat(512).len() > 512,
            "the multi-byte op is over 512 bytes"
        );
    }

    use super::*;

    #[test]
    fn hosted_stand_in_reports_the_network() {
        /// Arguments of the stand-in search tool.
        #[derive(serde::Deserialize, crate::JsonSchema)]
        #[schema(crate = "crate")]
        struct Query {
            /// The search words.
            q: String,
        }
        let inner = crate::typed::typed_tool(
            "web_search",
            "Search.",
            |a: Query, _c: ToolContext| async move { Ok(ToolOutput::text(a.q)) },
        );
        let inner: Arc<dyn Tool> = Arc::new(inner);
        assert!(!inner.uses_network(), "a plain tool stays local by default");
        assert!(hosted(inner, HostedTool::WebSearch { max_uses: 1 }).uses_network());
    }

    #[test]
    fn for_call_builds_stable_keys() {
        let run = RunId::new();
        let a = ToolContext::for_call(run, 3, 1);
        assert_eq!(a.run_id, Some(run));
        assert_eq!(a.idempotency_key, Some(format!("{run}:3:1")));
        assert_eq!(
            ToolContext::for_call(run, 3, 1).idempotency_key,
            a.idempotency_key
        );
        assert_ne!(
            ToolContext::for_call(run, 4, 1).idempotency_key,
            a.idempotency_key
        );
        assert_eq!(ToolContext::default().idempotency_key, None);
    }
}
