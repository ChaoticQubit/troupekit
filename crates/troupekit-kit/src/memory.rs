use crate::agent::Agent;
use crate::error::KitError;
use crate::knowledge::{IngestSettings, Knowledge, ingest_dir};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use troupekit_agent::budget::{Limits, PeriodHold, UsageLedger, period_keys};
use troupekit_context::ContextError;
use troupekit_context::embed::{EmbedFailure, Embedded, Embedder, Meter};
use troupekit_context::tools::{
    FORGET_FACT, KnowledgeKit, READ_SESSION_SUMMARY, RECALL_FACTS, REMEMBER_FACT, SEARCH_KNOWLEDGE,
    UPDATE_SESSION_SUMMARY,
};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{check_record_op, random_hold_id};
use troupekit_store_sqlite::{SqliteStore, SqliteVectors, VectorSettings};
use troupekit_trace::{Trace, content, trace};

const DEFAULT_STORE: &str = "troupekit.db";
const MAX_LISTED_FAILURES: usize = 10;
const KNOWLEDGE_ONLY_IDENTITY: &str = "knowledge";
const MEMORY_TOOLS: [&str; 5] = [
    REMEMBER_FACT,
    FORGET_FACT,
    RECALL_FACTS,
    UPDATE_SESSION_SUMMARY,
    READ_SESSION_SUMMARY,
];

/// Long-term memory for one user and one session: facts about the user
/// and a session summary, kept in a SQLite file. The agent gets the five
/// memory tools, bound to this user and session, and by default the facts
/// and summary are prepended to every run's input.
#[derive(Debug, Clone)]
pub struct AgentMemory {
    user: String,
    session: String,
    sqlite: Option<PathBuf>,
    preamble: bool,
    fact_caps: Option<(usize, usize, usize)>,
    max_summary_bytes: Option<usize>,
    preamble_budget_tokens: Option<usize>,
}

impl AgentMemory {
    /// Starts memory bound to `user`, whose facts the tools touch, and
    /// `session`, whose summary they touch. Both are chosen by the host,
    /// never by the model; 1 to 256 bytes each, checked at `build`.
    pub fn new(user: impl Into<String>, session: impl Into<String>) -> Self {
        AgentMemory {
            user: user.into(),
            session: session.into(),
            sqlite: None,
            preamble: true,
            fact_caps: None,
            max_summary_bytes: None,
            preamble_budget_tokens: None,
        }
    }

    /// Sets the SQLite file facts and summaries live in. Required unless
    /// the agent also has [`Agent::knowledge`](crate::Agent::knowledge),
    /// whose store is used.
    pub fn sqlite(mut self, path: impl AsRef<Path>) -> Self {
        self.sqlite = Some(path.as_ref().to_path_buf());
        self
    }

    /// Turns the preamble of facts and summary before each run on or off.
    /// Default `true`.
    pub fn preamble(mut self, on: bool) -> Self {
        self.preamble = on;
        self
    }

    /// Caps one fact's bytes, the facts per user and the fact log length.
    /// Defaults 1024, 200 and 1000; zero is refused at `build`.
    pub fn fact_caps(mut self, max_fact_bytes: usize, max_facts: usize, max_log: usize) -> Self {
        self.fact_caps = Some((max_fact_bytes, max_facts, max_log));
        self
    }

    /// Caps the session summary in bytes.
    /// Default 4096; zero is refused at `build`.
    pub fn max_summary_bytes(mut self, bytes: usize) -> Self {
        self.max_summary_bytes = Some(bytes);
        self
    }

    /// Caps the preamble in estimated tokens; facts that do not fit are
    /// left out. Default 800; zero is refused at `build`.
    pub fn preamble_budget_tokens(mut self, tokens: usize) -> Self {
        self.preamble_budget_tokens = Some(tokens);
        self
    }
}

/// Retains charges when a build is cancelled after an embedding returned
/// usage. Keep the handle until the build finishes or cancellation completes.
/// Without a handle, only ledgers supporting ingest replay get a best
/// effort retry on the current Tokio runtime.
/// The handle is in memory and cannot survive a process exit.
#[derive(Clone, Default)]
pub struct IngestRecovery {
    inbox: Arc<Inbox>,
}

#[derive(Default)]
struct Inbox(Mutex<Vec<KitError>>);

impl IngestRecovery {
    /// Takes one cancelled build's payment. For ledgers supporting ingest
    /// replay, keep it until `KitError::settle_ingest` succeeds. Otherwise
    /// check the original payment before reconciling it manually.
    /// Repeat until this returns `None` if several clones were building.
    pub fn take(&self) -> Option<KitError> {
        self.inbox.0.lock().unwrap_or_else(|p| p.into_inner()).pop()
    }

    fn save(&self, err: KitError) {
        self.inbox
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(err);
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        let pending = self.0.get_mut().unwrap_or_else(|p| p.into_inner());
        for error in pending.drain(..) {
            let payment = Unclaimed(Some(error));
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(payment.reconcile());
            }
        }
    }
}

struct Unclaimed(Option<KitError>);

impl Unclaimed {
    async fn reconcile(mut self) {
        const RETRIES: u32 = 3;
        let error = self.0.as_mut().expect("the cancelled payment is pending");
        if !matches!(error, KitError::SpendNotRecorded { settlement, .. }
            if settlement.ledger.supports_ingest_replay())
        {
            return;
        }
        for attempt in 0..=RETRIES {
            if attempt != 0 {
                tokio::time::sleep(crate::built::retry_delay(attempt - 1, None)).await;
            }
            if error.settle_ingest().await.is_ok() {
                self.0 = None;
                return;
            }
        }
    }
}

impl Drop for Unclaimed {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                b"troupekit: cancelled ingest settlement incomplete. Retain the ingest recovery handle to reconcile the payment.\n",
            );
        }
    }
}

#[derive(Default)]
struct Pending {
    op: String,
    owed: Vec<(String, Usage)>,
    held: Vec<(String, u64)>,
    unconfirmed: Vec<(String, u64)>,
    room: Option<u64>,
    error: Option<CoreError>,
}

/// A single ingest batch and its original ledger, carried in
/// `KitError::SpendNotRecorded`. The ledger and its operation identity
/// stay together even if the caller changes the error's diagnostic lists.
pub struct IngestSettlement {
    ledger: Arc<dyn UsageLedger>,
    pending: Pending,
}

impl std::fmt::Debug for IngestSettlement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestSettlement").finish_non_exhaustive()
    }
}

impl IngestSettlement {
    /// The operation used for every key of this batch. A ledger retries
    /// writes under the same operation and key to avoid charging twice
    /// when its previous reply was lost.
    pub fn operation(&self) -> &str {
        &self.pending.op
    }

    /// The build's stored admission hold, if its release is unconfirmed.
    /// Keep this ID private. On ledgers without replay, verify every payment
    /// and debt hold before releasing this hold on the original ledger.
    /// With replay support, use `KitError::settle_ingest` instead.
    pub fn admission_hold(&self) -> Option<u64> {
        self.pending.room
    }

    pub(crate) async fn settle(&mut self) -> Result<(), CoreError> {
        if !self.ledger.supports_ingest_replay() {
            return Err(CoreError::Store(
                "ledger does not support ingest replay. Verify payments and debt holds before releasing any admission hold returned by settlement.admission_hold().".into(),
            ));
        }
        let pending = &mut self.pending;
        while let Some((key, id)) = pending.unconfirmed.last() {
            let (_, usage) = pending
                .owed
                .iter()
                .find(|(k, _)| k == key)
                .expect("an unconfirmed debt belongs to an owed key");
            if let Some(held) = self
                .ledger
                .hold_debt_once(*id, &[key], usage.cost_usd_micros)
                .await?
            {
                pending.held.push((key.clone(), held));
            }
            pending.unconfirmed.pop();
        }
        while let Some((key, usage)) = pending.owed.last() {
            self.ledger.record_once(key, *usage, &pending.op).await?;
            pending.owed.pop();
        }
        while let Some((_, id)) = pending.held.last() {
            self.ledger.release(*id).await?;
            pending.held.pop();
        }
        if let Some(id) = pending.room {
            self.ledger.release(id).await?;
            pending.room = None;
        }
        Ok(())
    }
}

/// Records batches sequentially. The first unconfirmed batch stops the
/// embedder. Every charge and attempted debt id is saved before its write
/// so cancellation can hand the same payment to the host.
pub(crate) struct Recorder<'a> {
    limits: &'a Limits,
    ledger: &'a Arc<dyn UsageLedger>,
    retries: u32,
    nonce: RunId,
    batches: AtomicU64,
    state: Mutex<Pending>,
    recovery: IngestRecovery,
}

impl Drop for Recorder<'_> {
    fn drop(&mut self) {
        if self.owes() {
            let err = self.take_error();
            self.recovery.save(err);
        }
    }
}

impl<'a> Recorder<'a> {
    pub(crate) fn new(
        limits: &'a Limits,
        ledger: &'a Arc<dyn UsageLedger>,
        retries: u32,
        recovery: IngestRecovery,
        room: Option<u64>,
    ) -> Self {
        Recorder {
            limits,
            ledger,
            retries,
            nonce: RunId::new(),
            batches: AtomicU64::new(0),
            state: Mutex::new(Pending {
                room,
                ..Pending::default()
            }),
            recovery,
        }
    }

    fn pending(&mut self) -> &mut Pending {
        self.state.get_mut().unwrap_or_else(|p| p.into_inner())
    }

    fn owes(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owed
            .is_empty()
    }

    fn take_error(&mut self) -> KitError {
        let mut pending = std::mem::take(self.pending());
        let source = pending
            .error
            .take()
            .unwrap_or_else(|| CoreError::Store("ingest cancelled".into()));
        KitError::SpendNotRecorded {
            owed: pending.owed.clone(),
            debt_holds: pending.held.clone(),
            unconfirmed_debts: pending.unconfirmed.clone(),
            settlement: Box::new(IngestSettlement {
                ledger: self.ledger.clone(),
                pending,
            }),
            source,
        }
    }

    fn write_retries(&self) -> u32 {
        if self.ledger.supports_ingest_replay() {
            self.retries
        } else {
            0
        }
    }

    async fn record(&self, usage: Usage) {
        if usage == Usage::default() {
            return;
        }
        let batch = self.batches.fetch_add(1, Ordering::Relaxed);
        let op = format!("ingest:{}#{batch}", self.nonce);
        assert!(
            check_record_op(&op).is_ok(),
            "an ingest op fits 512 characters"
        );
        let keys = period_keys(self.limits);
        let retries = self.write_retries();
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            assert!(
                state.owed.is_empty(),
                "a paid batch precedes the next embed"
            );
            state.op.clone_from(&op);
            state
                .owed
                .extend(keys.iter().map(|key| (key.clone(), usage)));
        }
        for key in keys {
            let mut attempt = 0;
            let failed = loop {
                match self.ledger.record_once(&key, usage, &op).await {
                    Ok(()) => break None,
                    Err(_) if attempt < retries => {
                        tokio::time::sleep(crate::built::retry_delay(attempt, None)).await;
                        attempt += 1;
                    }
                    Err(e) => break Some(e),
                }
            };
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(e) = failed {
                state.error = Some(e);
            } else {
                state.owed.retain(|(k, _)| k != &key);
            }
        }
    }

    async fn hold_debt(&mut self, key: &str, amount: u64) {
        let id = random_hold_id();
        self.pending().unconfirmed.push((key.to_owned(), id));
        let retries = self.write_retries();
        for attempt in 0..=retries {
            match self.ledger.hold_debt_once(id, &[key], amount).await {
                Ok(held) => {
                    self.pending().unconfirmed.pop();
                    if let Some(held) = held {
                        self.pending().held.push((key.to_owned(), held));
                    }
                    return;
                }
                Err(_) if attempt < retries => {
                    tokio::time::sleep(crate::built::retry_delay(attempt, None)).await;
                }
                Err(_) => return,
            }
        }
    }

    pub(crate) async fn finish(mut self, hold: Option<PeriodHold>) -> Result<(), KitError> {
        let paid = self.pending().owed.clone();
        let mut count = 0;
        for (key, usage) in &paid {
            if usage.cost_usd_micros > 0 {
                count += 1;
                self.hold_debt(key, usage.cost_usd_micros).await;
            }
        }
        if self.pending().held.len() == count
            && let Some(hold) = hold
            && release_room(self.ledger.as_ref(), hold, self.retries).await
        {
            self.pending().room = None;
        }
        if self.owes() {
            Err(self.take_error())
        } else {
            Ok(())
        }
    }
}

const RELEASE_RETRIES: u32 = 1;

/// Ends the build's admission `hold`, retrying a failed store release
/// at most `RELEASE_RETRIES` times on the kit backoff, however many
/// `retries` the build has; SQLite and Postgres release idempotently, so
/// a retry ends the hold once. A release still failing is traced as
/// `budget.release` ok false and the store expires the hold.
/// Returns whether the release was confirmed.
async fn release_room(ledger: &dyn UsageLedger, hold: PeriodHold, retries: u32) -> bool {
    let retries = retries.min(RELEASE_RETRIES);
    let stored = hold.stored();
    let mut released = hold.release(ledger).await;
    let mut attempt = 0;
    while let (Err(_), Some(id)) = (&released, stored) {
        if attempt == retries {
            break;
        }
        tokio::time::sleep(crate::built::retry_delay(attempt, None)).await;
        attempt += 1;
        released = ledger.release(id).await;
    }
    assert!(
        attempt <= retries,
        "a release is tried at most retries + 1 times"
    );
    if let Err(e) = &released {
        trace!(
            Trace::Budget,
            "budget.release",
            ok = false,
            reason = e.code(),
            error = content(e.to_string()),
        );
    }
    released.is_ok()
}

/// The ingest embedder as the build sees it: each call's usage, paid or
/// failed, goes through the `Recorder` before the next call is sent, and
/// a call after an unrecorded one is refused before it is paid.
struct Recording<'a> {
    inner: &'a dyn Embedder,
    recorder: &'a Recorder<'a>,
}

#[async_trait::async_trait]
impl Embedder for Recording<'_> {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    fn id(&self) -> Option<String> {
        self.inner.id()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.embed_metered(texts)
            .await
            .map(|out| out.vectors)
            .map_err(|failure| failure.error)
    }

    async fn embed_metered(&self, texts: &[String]) -> Result<Embedded, EmbedFailure> {
        if self.recorder.owes() {
            return Err(ContextError::Embed(
                "the ingest spend so far could not be recorded".into(),
            )
            .into());
        }
        let out = self.inner.embed_metered(texts).await;
        let usage = match &out {
            Ok(done) => done.usage,
            Err(failure) => failure.usage,
        };
        self.recorder.record(usage).await;
        out
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        self.inner.price_usd_micros_per_mtok()
    }

    fn price_verified(&self) -> bool {
        self.inner.price_verified()
    }

    fn max_batch(&self) -> Option<usize> {
        self.inner.max_batch()
    }
}

/// Opens the agent's memory and knowledge and adds their tools. The
/// knowledge ingest's embed spend is added to `spent` and written to the
/// ledger by `recorder` call by call; an embed that could take it past
/// `cap` USD micros is refused. Output: the agent and the preamble kit,
/// or the error.
pub(crate) async fn attach(
    mut agent: Agent,
    spent: &Mutex<Usage>,
    cap: Option<u64>,
    recorder: &Recorder<'_>,
) -> Result<(Agent, Option<KnowledgeKit>), KitError> {
    let memory = agent.memory.take();
    let knowledge = agent.knowledge.take();
    if memory.is_none() && knowledge.is_none() {
        return Ok((agent, None));
    }
    let name = agent.name().to_string();
    let mut tools: Vec<&str> = Vec::with_capacity(MEMORY_TOOLS.len() + 1);
    let found = match &knowledge {
        Some(k) => {
            let store_path = k
                .store
                .clone()
                .or_else(|| agent.storage.sqlite_path().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from(DEFAULT_STORE));
            tools.push(SEARCH_KNOWLEDGE);
            let embedder = match k.embedder.clone() {
                Some(embedder) => embedder,
                None => agent.knowledge_embedder(k).await?,
            };
            Some((
                open_knowledge(
                    &name,
                    k,
                    embedder,
                    agent.storage.open_sqlite(&store_path).await?,
                    spent,
                    cap,
                    recorder,
                )
                .await?,
                store_path,
            ))
        }
        None => None,
    };
    let memory_store = match (&memory, &found) {
        (Some(m), _) if m.sqlite.is_some() => {
            let path = m.sqlite.as_ref().expect("checked by the guard");
            match &found {
                Some((opened, store_path)) if store_path == path => opened.store.clone(),
                _ => agent.storage.open_sqlite(path).await?,
            }
        }
        (Some(_), Some((opened, _))) | (None, Some((opened, _))) => opened.store.clone(),
        (Some(_), None) => {
            return Err(KitError::config(
                &name,
                "memory needs a SQLite file: call AgentMemory::sqlite(..)",
            ));
        }
        (None, None) => unreachable!("returned early without memory or knowledge"),
    };
    let (subject, session) = match &memory {
        Some(m) => {
            tools.extend(MEMORY_TOOLS);
            (m.user.clone(), m.session.clone())
        }
        None => (
            KNOWLEDGE_ONLY_IDENTITY.to_string(),
            KNOWLEDGE_ONLY_IDENTITY.to_string(),
        ),
    };
    let store = Arc::new(memory_store);
    let mut builder = KnowledgeKit::builder(subject, session)
        .log(store.clone())
        .blobs(store)
        .tools(tools);
    if let Some((opened, _)) = found {
        builder = builder
            .vectors(opened.vectors.clone())
            .keywords(opened.vectors)
            .embedder(opened.embedder)
            .scopes([opened.scope]);
    }
    if let Some(m) = &memory {
        if let Some((bytes, facts, log)) = m.fact_caps {
            builder = builder.fact_caps(bytes, facts, log);
        }
        if let Some(bytes) = m.max_summary_bytes {
            builder = builder.max_summary_bytes(bytes);
        }
        if let Some(tokens) = m.preamble_budget_tokens {
            builder = builder.preamble_budget_tokens(tokens);
        }
    }
    let kit = builder.build()?;
    let preamble = memory.filter(|m| m.preamble).map(|_| kit.clone());
    Ok((agent.toolkit(kit.toolkit()), preamble))
}

struct Opened {
    store: SqliteStore,
    vectors: Arc<SqliteVectors>,
    embedder: Arc<dyn Embedder>,
    scope: String,
}

async fn open_knowledge(
    name: &str,
    k: &Knowledge,
    embedder: Arc<dyn Embedder>,
    store: SqliteStore,
    spent: &Mutex<Usage>,
    cap: Option<u64>,
    recorder: &Recorder<'_>,
) -> Result<Opened, KitError> {
    let mut settings = VectorSettings::new(embedder.dims());
    if let Some(id) = embedder.id() {
        settings = settings.with_embedder(id);
    }
    let vectors = store.vectors(&k.index, settings).await?;
    let settings = IngestSettings::default()
        .with_scope(k.index.clone())
        .with_chunk(k.chunk)
        .with_load(k.load.clone())
        .with_allow_remove_all(k.allow_remove_all);
    let recording = Recording {
        inner: embedder.as_ref(),
        recorder,
    };
    let meter = Meter::new(&recording, spent).with_cap(cap);
    let report = ingest_dir(&vectors, &meter, &k.dir, &settings).await?;
    if !report.failed.is_empty() && !k.allow_failed {
        return Err(KitError::config(name, failed_message(&report.failed)));
    }
    Ok(Opened {
        store,
        vectors: Arc::new(vectors),
        embedder,
        scope: k.index.clone(),
    })
}

fn failed_message(failed: &[(String, String)]) -> String {
    assert!(!failed.is_empty(), "called only when files failed");
    let listed: Vec<String> = failed
        .iter()
        .take(MAX_LISTED_FAILURES)
        .map(|(source, error)| format!("{source} ({error})"))
        .collect();
    let more = failed.len().saturating_sub(MAX_LISTED_FAILURES);
    let more = if more > 0 {
        format!("; and {more} more")
    } else {
        String::new()
    };
    let noun = if failed.len() == 1 { "file" } else { "files" };
    format!(
        "knowledge ingest failed for {} {noun}: {}{more}; fix the files or call Knowledge::allow_failed(true)",
        failed.len(),
        listed.join("; ")
    )
}

pub(crate) async fn prepend(
    kit: &KnowledgeKit,
    mut messages: Vec<Message>,
) -> Result<Vec<Message>, KitError> {
    let block = kit.preamble().await?;
    if block.is_empty() {
        return Ok(messages);
    }
    match messages.first_mut() {
        Some(first) if first.role == Role::User => first.parts.insert(
            0,
            ContentPart::Text {
                text: format!("{block}\n\n"),
            },
        ),
        _ => messages.insert(0, Message::text(Role::User, block)),
    }
    Ok(messages)
}
