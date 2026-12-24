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

/// What a build's ingest could not write to the ledger: each period key
/// with the usage it misses, and the last ledger error.
#[derive(Debug, Default)]
pub(crate) struct Owed {
    pub(crate) owed: Vec<(String, Usage)>,
    pub(crate) error: Option<CoreError>,
}

/// Writes a build's ingest spend to the ledger batch by batch, under the
/// period keys of `limits`, each batch once under its own op (the build's
/// `nonce` and the batch number), each key tried `retries` more times on
/// the kit backoff. A key it could not write is kept as owed, and from
/// then on every embed is refused, so no more unrecorded spend is paid.
pub(crate) struct Recorder<'a> {
    limits: &'a Limits,
    ledger: &'a dyn UsageLedger,
    retries: u32,
    nonce: RunId,
    batches: AtomicU64,
    state: Mutex<Owed>,
}

impl<'a> Recorder<'a> {
    /// A recorder for one build. Input: the limits, ledger and retry count.
    pub(crate) fn new(limits: &'a Limits, ledger: &'a dyn UsageLedger, retries: u32) -> Self {
        Recorder {
            limits,
            ledger,
            retries,
            nonce: RunId::new(),
            batches: AtomicU64::new(0),
            state: Mutex::new(Owed::default()),
        }
    }

    fn owes(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owed
            .is_empty()
    }

    /// Writes `usage` under each period key with `record_once` under one
    /// op for this call, reused by its retries, so a write that landed
    /// before its reply was lost counts once; a key that fails every try
    /// is kept as owed with the error. A zero usage writes nothing.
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
        for key in period_keys(self.limits) {
            let mut attempt = 0;
            let failed = loop {
                match self.ledger.record_once(&key, usage, &op).await {
                    Ok(()) => break None,
                    Err(_) if attempt < self.retries => {
                        tokio::time::sleep(crate::built::retry_delay(attempt, None)).await;
                        attempt += 1;
                    }
                    Err(e) => break Some(e),
                }
            };
            if let Some(e) = failed {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.owed.push((key, usage));
                state.error = Some(e);
            }
        }
    }

    /// Output: what could not be written, empty when every batch was.
    pub(crate) fn into_owed(self) -> Owed {
        self.state.into_inner().unwrap_or_else(|p| p.into_inner())
    }
}

/// The debt holds of a build: each paid key with its debt hold id, split by
/// whether the ledger answered the hold.
#[derive(Debug, Default)]
pub(crate) struct Debts {
    pub(crate) held: Vec<(String, u64)>,
    pub(crate) unconfirmed: Vec<(String, u64)>,
}

/// Holds each owed key's cost as a debt in `ledger`, each tried `retries`
/// more times on the kit backoff under one id, so a hold whose answer was
/// lost is not taken again. A key whose every try ended in an error is
/// unconfirmed, with that id. Output: the debts; a key is in neither list
/// when it has no cost or the ledger keeps no durable holds.
pub(crate) async fn hold_debts(
    ledger: &dyn UsageLedger,
    owed: &[(String, Usage)],
    retries: u32,
) -> Debts {
    let mut debts = Debts::default();
    let paid = || owed.iter().filter(|(_, u)| u.cost_usd_micros > 0);
    for (key, usage) in paid() {
        let id = random_hold_id();
        let mut attempt = 0;
        loop {
            match ledger
                .hold_debt_once(id, &[key.as_str()], usage.cost_usd_micros)
                .await
            {
                Ok(Some(held)) => {
                    debts.held.push((key.clone(), held));
                    break;
                }
                Ok(None) => return debts,
                Err(_) if attempt < retries => {
                    tokio::time::sleep(crate::built::retry_delay(attempt, None)).await;
                    attempt += 1;
                }
                Err(_) => {
                    debts.unconfirmed.push((key.clone(), id));
                    break;
                }
            }
        }
    }
    assert!(
        debts.held.len() + debts.unconfirmed.len() <= paid().count(),
        "a paid key is listed at most once"
    );
    debts
}

const RELEASE_RETRIES: u32 = 1;

/// Ends the build's admission `hold`, retrying a failed store release
/// at most `RELEASE_RETRIES` times on the kit backoff, however many
/// `retries` the build has; SQLite and Postgres release idempotently, so
/// a retry ends the hold once. A release still failing is traced as
/// `budget.release` ok false and the store expires the hold.
/// Never records and never fails the build. Output: none.
pub(crate) async fn release_room(ledger: &dyn UsageLedger, hold: PeriodHold, retries: u32) {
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
    if let Err(e) = released {
        trace!(
            Trace::Budget,
            "budget.release",
            ok = false,
            reason = e.code(),
            error = content(e.to_string()),
        );
    }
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
