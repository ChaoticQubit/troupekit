use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit::knowledge::Embedder;
use troupekit::{Agent, AgentMemory, Graph, KitError, Knowledge, Storage, agent};
use troupekit_context::ContextError;
use troupekit_context::embed::HashingEmbedder;
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_graph::testing::{FnModel, text_reply};
use troupekit_providers::{CompletionResponse, Model, StopReason};

const MEMORY_TOOLS: [&str; 5] = [
    "remember_fact",
    "forget_fact",
    "recall_facts",
    "update_session_summary",
    "read_session_summary",
];

fn calling(tool: &'static str, args: Value) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |req| {
        let result = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            });
        match result {
            Some(out) => text_reply(&out, 3),
            None => Ok(CompletionResponse {
                message: Message::new(
                    Role::Assistant,
                    vec![ContentPart::ToolCall {
                        id: "c1".into(),
                        name: tool.into(),
                        arguments: args.clone(),
                    }],
                )
                .unwrap(),
                usage: Usage {
                    input_tokens: 3,
                    output_tokens: 1,
                    cost_usd_micros: 0,
                    ..Default::default()
                },
                stop: StopReason::ToolUse,
            }),
        }
    }))
}

fn echo_user_text() -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", |req| {
        let text: Vec<String> = req
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .flat_map(|m| &m.parts)
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        text_reply(&text.join("\n"), 3)
    }))
}

fn rememberer(model: Arc<dyn Model>, memory: AgentMemory) -> Agent {
    Agent::new("rememberer")
        .instructions("Remember.")
        .model("fake/m")
        .model_client(model)
        .memory(memory)
}

fn db(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("memory.db")
}

async fn build_error(agent: Agent) -> KitError {
    match agent.build().await {
        Err(e) => e,
        Ok(_) => panic!("expected a build error"),
    }
}

struct Counting {
    inner: HashingEmbedder,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Embedder for Counting {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.embed(texts).await
    }
}

fn docs(dir: &Path) -> PathBuf {
    let docs = dir.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::write(docs.join("refunds.md"), "Refunds take five days.").unwrap();
    docs
}

#[tokio::test]
async fn memory_needs_user_and_session() {
    let dir = tempfile::tempdir().unwrap();
    for (user, session, what) in [("", "s1", "subject"), ("u1", " ", "session")] {
        let memory = AgentMemory::new(user, session).sqlite(db(&dir));
        let err = build_error(rememberer(echo_user_text(), memory)).await;
        assert!(matches!(err, KitError::Context(_)), "{err}");
        assert!(err.to_string().contains(what), "{err}");
    }
    let err = build_error(rememberer(echo_user_text(), AgentMemory::new("u1", "s1"))).await;
    assert_eq!(
        err.to_string(),
        "agent `rememberer`: memory needs a SQLite file: call AgentMemory::sqlite(..)"
    );
}

#[tokio::test]
async fn memory_tools_are_registered_and_bound() {
    let dir = tempfile::tempdir().unwrap();
    let memory = AgentMemory::new("u1", "s1").sqlite(db(&dir));
    let built = rememberer(echo_user_text(), memory).build().await.unwrap();
    assert_eq!(built.persona().tools, MEMORY_TOOLS.map(String::from));
}

#[tokio::test]
async fn memory_without_knowledge_creates_no_vector_index() {
    let dir = tempfile::tempdir().unwrap();
    let memory = AgentMemory::new("u1", "s1").sqlite(db(&dir));
    rememberer(echo_user_text(), memory).build().await.unwrap();
    let store = troupekit_store_sqlite::SqliteStore::open(db(&dir))
        .await
        .unwrap();
    let settings = troupekit_store_sqlite::VectorSettings::new(16);
    assert!(store.vectors("troupekit_memory", settings).await.is_ok());
}

#[tokio::test]
async fn two_users_never_share_memory() {
    let dir = tempfile::tempdir().unwrap();
    let remember = calling("remember_fact", json!({"key": "color", "value": "blue"}));
    let ada = || AgentMemory::new("ada", "s1").sqlite(db(&dir));
    rememberer(remember, ada()).run("note it").await.unwrap();
    let recall = || calling("recall_facts", json!({}));
    let bob = AgentMemory::new("bob", "s1").sqlite(db(&dir));
    let seen = rememberer(recall(), bob).run("what?").await.unwrap();
    assert!(!seen.contains("blue"), "{seen}");
    let seen = rememberer(recall(), ada()).run("what?").await.unwrap();
    assert!(seen.contains("blue"), "{seen}");
}

#[tokio::test]
async fn preamble_is_prepended_when_on() {
    let dir = tempfile::tempdir().unwrap();
    let remember = calling("remember_fact", json!({"key": "color", "value": "blue"}));
    let ada = || AgentMemory::new("ada", "s1").sqlite(db(&dir));
    rememberer(remember, ada()).run("note it").await.unwrap();
    let seen = rememberer(echo_user_text(), ada()).run("hi").await.unwrap();
    assert!(seen.contains("blue") && seen.contains("hi"), "{seen}");
    let quiet = ada().preamble(false);
    let seen = rememberer(echo_user_text(), quiet).run("hi").await.unwrap();
    assert!(!seen.contains("blue"), "{seen}");
}

/// A hashing embedder that reports `id` as its model, so two of one size
/// can stand for two different models.
struct Named {
    inner: HashingEmbedder,
    id: &'static str,
}

#[async_trait::async_trait]
impl Embedder for Named {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.inner.embed(texts).await
    }

    fn id(&self) -> Option<String> {
        Some(self.id.to_string())
    }
}

#[tokio::test]
async fn knowledge_refuses_an_index_built_by_another_embedder() {
    let dir = tempfile::tempdir().unwrap();
    let docs = docs(dir.path());
    let reader = |id: &'static str| {
        Agent::new("reader")
            .instructions("Read.")
            .model("fake/m")
            .model_client(echo_user_text())
            .checkpoints(Storage::sqlite(dir.path().join("kb.db")))
            .knowledge(Knowledge::dir(&docs).embedder(Arc::new(Named {
                inner: HashingEmbedder::new(32),
                id,
            })))
    };
    reader("onnx/e5-small").build().await.unwrap();
    let err = reader("local/all-minilm")
        .build()
        .await
        .expect_err("an index built by another embedder of the same size was searched");
    let text = err.to_string();
    assert!(text.contains("onnx/e5-small"), "{text}");
    assert!(text.contains("re-ingest"), "{text}");
    reader("onnx/e5-small").build().await.unwrap();
}

/// A hashing embedder billed at one micro per byte embedded, with its
/// price confirmed or not.
struct PerByte {
    inner: HashingEmbedder,
    verified: bool,
}

#[async_trait::async_trait]
impl Embedder for PerByte {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.inner.embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        let bytes: u64 = texts.iter().map(|t| t.len() as u64).sum();
        let usage = Usage {
            input_tokens: bytes,
            cost_usd_micros: bytes,
            ..Default::default()
        };
        Ok(troupekit_context::embed::Embedded {
            vectors: self.inner.embed(texts).await?,
            usage,
        })
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        1_000_000
    }

    fn price_verified(&self) -> bool {
        self.verified
    }
}

const QUERY: &str = "how many days do refunds take";

async fn search_under_a_user_cap(verified: bool, spent_before: u64) -> (String, u64) {
    use troupekit_agent::{InMemoryLedger, Limits, PeriodLimit, UsageLedger};
    let dir = tempfile::tempdir().unwrap();
    let docs = docs(dir.path());
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified,
    });
    let reader = || {
        Agent::new("reader")
            .instructions("Read.")
            .model("fake/m")
            .model_client(calling("search_knowledge", json!({ "query": QUERY })))
            .price(troupekit_providers::Price::FREE)
            .checkpoints(Storage::sqlite(dir.path().join("kb.db")))
            .knowledge(Knowledge::dir(&docs).embedder(embedder.clone()))
    };
    reader().build().await.unwrap();
    let ledger = Arc::new(InMemoryLedger::default());
    ledger
        .record(
            "user:u",
            Usage {
                cost_usd_micros: spent_before,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let built = reader()
        .ledger(ledger.clone())
        .limits(Limits {
            user: Some(PeriodLimit {
                key: "user:u".into(),
                max_usd_micros: 1_000_000,
            }),
            ..Limits::default()
        })
        .build()
        .await
        .unwrap();
    let out = built.run_with("Refunds?").await.unwrap();
    (
        out.text().to_string(),
        ledger.usage("user:u").cost_usd_micros,
    )
}

#[tokio::test]
async fn a_knowledge_search_past_the_user_room_is_refused_and_never_billed() {
    let room = 10;
    let (text, total) = search_under_a_user_cap(true, 1_000_000 - room).await;
    assert!(text.contains("spend cap"), "{text}");
    assert_eq!(
        total,
        1_000_000 - room,
        "the query embed of {} bytes never ran",
        QUERY.len()
    );
}

#[tokio::test]
async fn a_knowledge_search_at_an_unconfirmed_price_is_refused_under_a_user_cap() {
    let (text, total) = search_under_a_user_cap(false, 0).await;
    assert!(text.contains("not confirmed"), "{text}");
    assert_eq!(total, 0, "no embed was billed");
}

/// A `PerByte` embedder that, on its first metered call, says it entered
/// and waits for `go`, so a test acts while an ingest is mid-embed.
struct Parked {
    inner: PerByte,
    entered: tokio::sync::Notify,
    go: tokio::sync::Notify,
    parked: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl Embedder for Parked {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.inner.embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        if !self.parked.swap(true, Ordering::SeqCst) {
            self.entered.notify_one();
            self.go.notified().await;
        }
        self.inner.embed_metered(texts).await
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        1_000_000
    }

    fn price_verified(&self) -> bool {
        true
    }
}

/// A SQLite ledger whose first `failing` record calls fail; holds go to
/// the store.
struct FailsFirst {
    inner: troupekit_store_sqlite::SqliteStore,
    failing: std::sync::Mutex<usize>,
    failing_releases: std::sync::Mutex<usize>,
}

impl FailsFirst {
    fn fail(left: &std::sync::Mutex<usize>) -> Result<(), troupekit_core::error::CoreError> {
        let mut left = left.lock().unwrap();
        if *left > 0 {
            *left -= 1;
            return Err(troupekit_core::error::CoreError::Store("disk full".into()));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl troupekit_agent::UsageLedger for FailsFirst {
    fn supports_ingest_replay(&self) -> bool {
        self.inner.supports_ingest_replay()
    }

    async fn record_once(
        &self,
        key: &str,
        usage: Usage,
        op: &str,
    ) -> Result<(), troupekit_core::error::CoreError> {
        FailsFirst::fail(&self.failing)?;
        self.inner.record_once(key, usage, op).await
    }

    async fn hold_debt_once(
        &self,
        id: u64,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, troupekit_core::error::CoreError> {
        self.inner.hold_debt_once(id, keys, amount).await
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        FailsFirst::fail(&self.failing)?;
        self.inner.record(key, usage).await
    }

    async fn record_held(
        &self,
        key: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        FailsFirst::fail(&self.failing)?;
        self.inner.record_held(key, usage, hold).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        FailsFirst::fail(&self.failing_releases)?;
        self.inner.release(id).await
    }

    async fn hold_debt(
        &self,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, troupekit_core::error::CoreError> {
        self.inner.hold_debt(keys, amount).await
    }
}

fn user_cap(max_usd_micros: u64) -> troupekit_agent::Limits {
    troupekit_agent::Limits {
        user: Some(troupekit_agent::PeriodLimit {
            key: "user:u".into(),
            max_usd_micros,
        }),
        ..troupekit_agent::Limits::default()
    }
}

fn ingester(
    dir: &Path,
    embedder: Arc<dyn Embedder>,
    ledger: Arc<dyn troupekit_agent::UsageLedger>,
    limits: troupekit_agent::Limits,
) -> Agent {
    Agent::new("reader")
        .instructions("Read.")
        .model("fake/m")
        .model_client(echo_user_text())
        .price(troupekit_providers::Price::FREE)
        .checkpoints(Storage::sqlite(dir.join("kb.db")))
        .knowledge(Knowledge::dir(docs(dir)).embedder(embedder))
        .ledger(ledger)
        .limits(limits)
}

async fn sqlite_ledger(dir: &Path) -> Arc<troupekit_store_sqlite::SqliteStore> {
    Arc::new(
        troupekit_store_sqlite::SqliteStore::open(dir.join("ledger.db"))
            .await
            .unwrap(),
    )
}

/// What one ingest of `docs` costs at one micro per byte, measured.
async fn one_ingest() -> u64 {
    use troupekit_agent::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let ledger = sqlite_ledger(dir.path()).await;
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000))
        .build()
        .await
        .unwrap();
    let spent = ledger.period_total("user:u").await.unwrap();
    assert!(spent > 0, "the ingest is paid");
    spent
}

/// A `PerByte` embedder whose vendor reports three tokens per byte, more
/// than the one-per-byte worst case the `Meter` checks before the call.
struct ThreePerByte(PerByte);

#[async_trait::async_trait]
impl Embedder for ThreePerByte {
    fn dims(&self) -> usize {
        self.0.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.0.embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        let mut out = self.0.embed_metered(texts).await?;
        out.usage.input_tokens *= 3;
        out.usage.cost_usd_micros *= 3;
        Ok(out)
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        1_000_000
    }

    fn price_verified(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn an_ingest_billed_past_the_held_room_is_recorded_in_full() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let ledger = sqlite_ledger(dir.path()).await;
    let embedder = Arc::new(ThreePerByte(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    }));
    ingester(dir.path(), embedder, ledger.clone(), user_cap(2 * spent))
        .build()
        .await
        .unwrap();
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        3 * spent,
        "the whole vendor bill is recorded"
    );
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        0,
        "the hold ended with the build"
    );
}

/// A `PerByte` embedder that adds up what its first two calls cost and
/// never returns from its third, after saying it entered it.
struct StallsThird {
    inner: PerByte,
    calls: AtomicUsize,
    paid: std::sync::atomic::AtomicU64,
    entered: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Embedder for StallsThird {
    fn dims(&self) -> usize {
        self.inner.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.inner.embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 2 {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        let out = self.inner.embed_metered(texts).await?;
        self.paid
            .fetch_add(out.usage.cost_usd_micros, Ordering::SeqCst);
        Ok(out)
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        1_000_000
    }

    fn price_verified(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn a_build_dropped_mid_ingest_keeps_the_batches_it_paid() {
    use troupekit_agent::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let docs = docs(dir.path());
    std::fs::write(docs.join("shipping.md"), "Shipping takes two days.").unwrap();
    std::fs::write(docs.join("returns.md"), "Returns are free for a month.").unwrap();
    let ledger = sqlite_ledger(dir.path()).await;
    let embedder = Arc::new(StallsThird {
        inner: PerByte {
            inner: HashingEmbedder::new(32),
            verified: true,
        },
        calls: AtomicUsize::new(0),
        paid: std::sync::atomic::AtomicU64::new(0),
        entered: tokio::sync::Notify::new(),
    });
    let build = ingester(
        dir.path(),
        embedder.clone(),
        ledger.clone(),
        user_cap(1_000_000),
    )
    .build();
    tokio::select! {
        _ = build => panic!("the third embed never returns"),
        _ = embedder.entered.notified() => {}
    }
    let paid = embedder.paid.load(Ordering::SeqCst);
    assert!(paid > 0, "two batches were paid");
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        paid,
        "the paid batches are recorded after the drop"
    );
}

#[tokio::test]
async fn an_ingest_record_that_fails_twice_is_retried_and_counted_once() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(FailsFirst {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        failing: std::sync::Mutex::new(2),
        failing_releases: std::sync::Mutex::new(0),
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000))
        .build()
        .await
        .unwrap();
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        spent,
        "recorded once"
    );
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        0,
        "the room hold ended"
    );
}

#[tokio::test]
async fn an_unrecorded_ingest_stays_counted_after_the_hold_expires() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let store = troupekit_store_sqlite::SqliteStore::builder(dir.path().join("ledger.db"))
        .hold_ms(1)
        .open()
        .await
        .unwrap();
    let ledger = Arc::new(FailsFirst {
        inner: store,
        failing: std::sync::Mutex::new(usize::MAX),
        failing_releases: std::sync::Mutex::new(0),
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let mut err =
        build_error(ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000)).retries(1))
            .await;
    let KitError::SpendNotRecorded {
        owed, debt_holds, ..
    } = &err
    else {
        panic!("expected SpendNotRecorded, got {err}");
    };
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].0, "user:u");
    assert_eq!(
        owed[0].1.cost_usd_micros, spent,
        "the error names what the ingest paid"
    );
    assert_eq!(debt_holds.len(), 1);
    assert_eq!(
        debt_holds[0].0, "user:u",
        "the debt hold names the key it keeps counted"
    );
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let counted =
        ledger.period_total("user:u").await.unwrap() + ledger.held("user:u").await.unwrap();
    assert!(
        counted >= spent,
        "the debt outlives hold_ms: {counted} < {spent}"
    );
    *ledger.failing.lock().unwrap() = 0;
    err.settle_ingest().await.unwrap();
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        0,
        "the host settled the debt"
    );
}

/// A payment can succeed before its debt hold is released.
/// Retrying the same settlement receipt finishes that release
/// without recording an additional charge.
#[tokio::test]
async fn a_debt_settle_retried_after_its_release_failed_counts_once() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(FailsFirst {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        failing: std::sync::Mutex::new(usize::MAX),
        failing_releases: std::sync::Mutex::new(0),
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let mut err =
        build_error(ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000)).retries(1))
            .await;
    *ledger.failing_releases.lock().unwrap() = 1;
    *ledger.failing.lock().unwrap() = 0;
    assert!(
        err.settle_ingest().await.is_err(),
        "the first release fails"
    );
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(ledger.held("user:u").await.unwrap(), spent);
    err.settle_ingest().await.unwrap();
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        spent,
        "the retried settle counted the debt twice"
    );
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        0,
        "a debt hold outlived its settle"
    );
}

/// A ledger that writes every record and fails the first `releases`
/// store releases, on a fresh SQLite file in `dir`.
/// Output: the ledger.
async fn release_failing(dir: &Path, releases: usize) -> Arc<FailsFirst> {
    Arc::new(FailsFirst {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.join("ledger.db"))
            .await
            .unwrap(),
        failing: std::sync::Mutex::new(0),
        failing_releases: std::sync::Mutex::new(releases),
    })
}

/// R5-9: a build whose release of its admission hold fails once retries
/// it, so the user's room is free once the build returns and only the
/// ingest's spend is recorded.
#[tokio::test]
async fn a_build_whose_room_release_fails_once_frees_the_room() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let ledger = release_failing(dir.path(), 1).await;
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000))
        .retries(1)
        .build()
        .await
        .unwrap();
    assert_eq!(
        *ledger.failing_releases.lock().unwrap(),
        0,
        "the build's release met the injected failure"
    );
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        0,
        "the build's room hold outlived the build"
    );
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
}

/// R5-9: a build that ends SpendNotRecorded with every paid debt held
/// retries a failed release of its admission hold, so only the debt holds
/// stay held once it returns.
#[tokio::test]
async fn a_spend_not_recorded_build_whose_room_release_fails_once_frees_the_room() {
    use troupekit_agent::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let ledger = release_failing(dir.path(), 1).await;
    *ledger.failing.lock().unwrap() = usize::MAX;
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let err =
        build_error(ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000)).retries(1))
            .await;
    let KitError::SpendNotRecorded {
        owed, debt_holds, ..
    } = err
    else {
        panic!("expected SpendNotRecorded, got {err}");
    };
    let paid: Vec<&(String, Usage)> = owed.iter().filter(|(_, u)| u.cost_usd_micros > 0).collect();
    assert!(!paid.is_empty(), "the ingest paid before its record failed");
    assert_eq!(debt_holds.len(), paid.len(), "every paid debt is held");
    let debts: u64 = paid
        .iter()
        .filter(|(k, _)| k == "user:u")
        .map(|(_, u)| u.cost_usd_micros)
        .sum();
    assert_eq!(
        *ledger.failing_releases.lock().unwrap(),
        0,
        "the build's release met the injected failure"
    );
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        debts,
        "the build's room hold outlived the build"
    );
    assert_eq!(ledger.period_total("user:u").await.unwrap(), 0);
}

/// R5-9 guard: a release that fails more times than the build retries
/// leaves the build's result as it was, records nothing, traces
/// `budget.release` with ok false and leaves the room held for the store
/// to expire.
#[tokio::test]
async fn a_build_whose_room_release_keeps_failing_returns_and_traces_it() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let ledger = release_failing(dir.path(), usize::MAX).await;
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000))
        .retries(1)
        .tracing(true)
        .trace_to(sink.clone())
        .build()
        .await
        .unwrap();
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        1_000_000,
        "the room stays held for the store to expire"
    );
    let released: Vec<Value> = sink
        .lines()
        .iter()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|r| r["t"] == "event" && r["name"] == "budget.release")
        .collect();
    assert_eq!(
        released.len(),
        1,
        "one trace after the last retry: {released:?}"
    );
    assert_eq!(released[0]["fields"]["ok"], json!(false));
}

/// R5-9-WAIT: a build with a high retry budget whose room release keeps
/// failing waits one short retry, not the whole retry budget, before it
/// returns and lets the hold expire.
#[tokio::test(start_paused = true)]
async fn a_build_whose_room_release_keeps_failing_waits_one_short_retry() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = release_failing(dir.path(), usize::MAX).await;
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let start = tokio::time::Instant::now();
    ingester(dir.path(), embedder, ledger, user_cap(1_000_000))
        .retries(32)
        .build()
        .await
        .unwrap();
    let waited = start.elapsed();
    assert!(
        waited <= std::time::Duration::from_secs(1),
        "the release wait is bounded, waited {waited:?}"
    );
}

#[tokio::test]
async fn two_builds_never_both_spend_one_users_room() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let room = 2 * spent - 1;
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let ledger = sqlite_ledger(first_dir.path()).await;
    let parked = Arc::new(Parked {
        inner: PerByte {
            inner: HashingEmbedder::new(32),
            verified: true,
        },
        entered: tokio::sync::Notify::new(),
        go: tokio::sync::Notify::new(),
        parked: std::sync::atomic::AtomicBool::new(false),
    });
    let first = ingester(
        first_dir.path(),
        parked.clone(),
        ledger.clone(),
        user_cap(room),
    )
    .build();
    let second = async {
        parked.entered.notified().await;
        let seen = troupekit_agent::budget::period_room(&user_cap(room), ledger.as_ref())
            .await
            .unwrap();
        let embedder = Arc::new(PerByte {
            inner: HashingEmbedder::new(32),
            verified: true,
        });
        let built = ingester(second_dir.path(), embedder, ledger.clone(), user_cap(room))
            .build()
            .await;
        parked.go.notify_one();
        (seen, built.is_ok())
    };
    let (first, (seen, second_built)) = tokio::join!(first, second);
    assert!(first.is_ok(), "the first build holds the room and ingests");
    assert_eq!(
        seen,
        Some(0),
        "a run under the same user sees no room while the ingest hold is live"
    );
    assert!(!second_built, "the second ingest is refused");
    let total = ledger.period_total("user:u").await.unwrap();
    assert_eq!(total, spent, "only one ingest spent");
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        0,
        "the hold ended with the build"
    );
}

#[tokio::test]
async fn knowledge_dir_ingests_once_then_skips() {
    let dir = tempfile::tempdir().unwrap();
    let docs = docs(dir.path());
    let embedder = Arc::new(Counting {
        inner: HashingEmbedder::new(32),
        calls: AtomicUsize::new(0),
    });
    let reader = || {
        Agent::new("reader")
            .instructions("Read.")
            .model("fake/m")
            .model_client(echo_user_text())
            .checkpoints(Storage::sqlite(dir.path().join("kb.db")))
            .knowledge(Knowledge::dir(&docs).embedder(embedder.clone()))
    };
    let built = reader().build().await.unwrap();
    assert_eq!(built.persona().tools, ["search_knowledge".to_string()]);
    let after_first = embedder.calls.load(Ordering::SeqCst);
    assert!(after_first > 0);
    reader().build().await.unwrap();
    assert_eq!(embedder.calls.load(Ordering::SeqCst), after_first);
}

#[tokio::test]
async fn knowledge_without_a_catalog_embedder_fails_at_build() {
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::new("reader")
        .instructions("Read.")
        .model("fake/m")
        .model_client(echo_user_text())
        .knowledge(Knowledge::dir(docs(dir.path())).store(dir.path().join("kb.db")));
    assert_eq!(
        build_error(agent).await.to_string(),
        "agent `reader`: knowledge needs an embedder: vendor `fake` has no embedding model in the catalog; call Knowledge::embedder(..)"
    );
}

#[tokio::test]
async fn knowledge_defaults_to_the_catalog_embedder_for_the_agent_vendor() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let built = Agent::new("reader")
        .instructions("Read.")
        .model("openai/gpt-6-luna")
        .api_key(crate::common::secret("test-key"))
        .transport(crate::common::scripted())
        .knowledge(Knowledge::dir(&empty).store(dir.path().join("kb.db")))
        .build()
        .await
        .unwrap();
    assert_eq!(built.persona().tools, ["search_knowledge".to_string()]);
}

struct Poisoned(HashingEmbedder);

#[async_trait::async_trait]
impl Embedder for Poisoned {
    fn dims(&self) -> usize {
        self.0.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        if texts.iter().any(|t| t.contains("poison")) {
            return Err(ContextError::Embed("model refused the batch".into()));
        }
        self.0.embed(texts).await
    }
}

#[tokio::test]
async fn failed_documents_fail_build_unless_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let docs = docs(dir.path());
    std::fs::write(docs.join("bad.md"), "poison pill").unwrap();
    let reader = |allow: bool| {
        Agent::new("reader")
            .instructions("Read.")
            .model("fake/m")
            .model_client(echo_user_text())
            .knowledge(
                Knowledge::dir(&docs)
                    .store(dir.path().join("kb.db"))
                    .embedder(Arc::new(Poisoned(HashingEmbedder::new(32))))
                    .allow_failed(allow),
            )
    };
    let text = build_error(reader(false)).await.to_string();
    assert!(
        text.starts_with("agent `reader`: knowledge ingest failed for 1 file: bad.md ("),
        "{text}"
    );
    assert!(
        text.ends_with("; fix the files or call Knowledge::allow_failed(true)"),
        "{text}"
    );
    let built = reader(true).build().await.unwrap();
    assert_eq!(built.persona().tools, ["search_knowledge".to_string()]);
}

#[tokio::test]
async fn emptied_folder_fails_build_unless_remove_all_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let docs = docs(dir.path());
    let reader = |allow: bool| {
        Agent::new("reader")
            .instructions("Read.")
            .model("fake/m")
            .model_client(echo_user_text())
            .knowledge(
                Knowledge::dir(&docs)
                    .store(dir.path().join("kb.db"))
                    .embedder(Arc::new(HashingEmbedder::new(32)))
                    .allow_remove_all(allow),
            )
    };
    reader(false).build().await.unwrap();
    std::fs::remove_file(docs.join("refunds.md")).unwrap();
    let text = build_error(reader(false)).await.to_string();
    assert!(text.contains("with_allow_remove_all(true)"), "{text}");
    let built = reader(true).build().await.unwrap();
    assert_eq!(built.persona().tools, ["search_knowledge".to_string()]);
}

#[tokio::test]
async fn knowledge_text_is_fenced_external() {
    let dir = tempfile::tempdir().unwrap();
    let knowledge = Knowledge::from(docs(dir.path()))
        .store(dir.path().join("kb.db"))
        .embedder(Arc::new(HashingEmbedder::new(32)));
    let answer = Agent::new("reader")
        .instructions("Read.")
        .model("fake/m")
        .model_client(calling("search_knowledge", json!({"query": "refunds"})))
        .knowledge(knowledge)
        .run("refunds?")
        .await
        .unwrap();
    assert!(answer.contains("<untrusted-content>"), "{answer}");
    assert!(answer.contains("five days"), "{answer}");
}

#[tokio::test]
async fn memory_and_knowledge_share_one_kit() {
    let dir = tempfile::tempdir().unwrap();
    let knowledge = Knowledge::dir(docs(dir.path()))
        .store(db(&dir))
        .embedder(Arc::new(HashingEmbedder::new(32)));
    let built = rememberer(echo_user_text(), AgentMemory::new("ada", "s1"))
        .knowledge(knowledge)
        .build()
        .await
        .unwrap();
    let mut expected = vec!["search_knowledge".to_string()];
    expected.extend(MEMORY_TOOLS.map(String::from));
    assert_eq!(built.persona().tools, expected);
}

#[tokio::test]
async fn graphs_refuse_agents_with_memory_or_knowledge() {
    let dir = tempfile::tempdir().unwrap();
    let memory = AgentMemory::new("u1", "s1").sqlite(db(&dir));
    let err = Graph::new("g")
        .agent("note", rememberer(echo_user_text(), memory))
        .build()
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "agent `graph:g`: agent node `note` sets its own memory or knowledge; graphs do not take them in 0.2"
    );
}

fn macro_memory() -> AgentMemory {
    let path = std::env::temp_dir().join(format!("kit-macro-{}.db", std::process::id()));
    AgentMemory::new("u1", "s1").sqlite(path)
}

fn macro_knowledge() -> Knowledge {
    let dir = std::env::temp_dir().join(format!("kit-macro-kb-{}", std::process::id()));
    Knowledge::dir(docs(&dir))
        .store(dir.join("kb.db"))
        .embedder(Arc::new(HashingEmbedder::new(32)))
}

/// Remembers things.
#[agent(model = "fake/m", memory = macro_memory(), knowledge = macro_knowledge())]
fn noted() {}

#[tokio::test]
async fn macro_memory_and_knowledge_keys() {
    let built = noted()
        .model_client(echo_user_text())
        .build()
        .await
        .unwrap();
    let mut expected = vec!["search_knowledge".to_string()];
    expected.extend(MEMORY_TOOLS.map(String::from));
    assert_eq!(built.persona().tools, expected);
}

struct Priced(HashingEmbedder);

#[async_trait::async_trait]
impl Embedder for Priced {
    fn dims(&self) -> usize {
        self.0.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.0.embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        let usage = Usage {
            input_tokens: 10,
            cost_usd_micros: 9,
            ..Usage::default()
        };
        Ok(troupekit_context::embed::Embedded {
            vectors: self.0.embed(texts).await?,
            usage,
        })
    }

    fn price_usd_micros_per_mtok(&self) -> u64 {
        1_000_000
    }
}

fn priced_reader(dir: &Path, ledger: Arc<troupekit_agent::InMemoryLedger>, cap: u64) -> Agent {
    Agent::new("reader")
        .instructions("Read.")
        .model("fake/m")
        .model_client(echo_user_text())
        .checkpoints(Storage::sqlite(dir.join("kb.db")))
        .ledger(ledger)
        .limits(troupekit_agent::Limits {
            scope: Some(troupekit_agent::PeriodLimit {
                key: "team".into(),
                max_usd_micros: cap,
            }),
            ..troupekit_agent::Limits::default()
        })
        .knowledge(Knowledge::dir(docs(dir)).embedder(Arc::new(Priced(HashingEmbedder::new(32)))))
}

#[tokio::test]
async fn knowledge_ingest_bills_its_embeds_to_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(troupekit_agent::InMemoryLedger::default());
    priced_reader(dir.path(), ledger.clone(), 1_000_000)
        .build()
        .await
        .unwrap();
    assert_eq!(ledger.usage("team").cost_usd_micros, 9);
}

#[tokio::test]
async fn knowledge_ingest_stops_at_the_period_cap() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(troupekit_agent::InMemoryLedger::default());
    let Err(err) = priced_reader(dir.path(), ledger.clone(), 5).build().await else {
        panic!("a 23-byte file at one micro per byte passes a cap of 5");
    };
    assert!(err.to_string().contains("spend cap"), "{err}");
    assert_eq!(
        ledger.usage("team").cost_usd_micros,
        0,
        "the refused embed was never sent"
    );
}

/// A sqlite ledger whose first write of either kind lands and then
/// returns a store error, as a commit whose reply was lost does. With
/// `refuses_records`, writes fail until the first lost debt reply.
struct LandsThenFails {
    inner: troupekit_store_sqlite::SqliteStore,
    lost: std::sync::atomic::AtomicBool,
    refuses_records: bool,
    landed: Option<tokio::sync::Notify>,
}

impl LandsThenFails {
    fn reply(&self) -> Result<(), troupekit_core::error::CoreError> {
        if self.lost.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(troupekit_core::error::CoreError::Store(
                "connection reset".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl troupekit_agent::UsageLedger for LandsThenFails {
    fn supports_ingest_replay(&self) -> bool {
        self.inner.supports_ingest_replay()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record(key, usage).await?;
        self.reply()
    }

    async fn record_once(
        &self,
        key: &str,
        usage: Usage,
        op: &str,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if self.refuses_records && self.lost.load(Ordering::SeqCst) {
            return Err(troupekit_core::error::CoreError::Store("down".into()));
        }
        self.inner.record_once(key, usage, op).await?;
        if let Some(notify) = &self.landed {
            notify.notify_one();
        }
        self.reply()
    }

    async fn record_held(
        &self,
        key: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record_held(key, usage, hold).await?;
        self.reply()
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.release(id).await
    }

    async fn hold_debt(
        &self,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, troupekit_core::error::CoreError> {
        let id = self.inner.hold_debt(keys, amount).await?;
        self.reply()?;
        Ok(id)
    }

    async fn hold_debt_once(
        &self,
        id: u64,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, troupekit_core::error::CoreError> {
        let held = self.inner.hold_debt_once(id, keys, amount).await?;
        if let Some(notify) = &self.landed {
            notify.notify_one();
        }
        self.reply()?;
        Ok(held)
    }
}

/// An ingest batch whose record lands but whose reply is lost is retried
/// under the same op, so the ledger counts the ingest once, never twice.
#[tokio::test]
async fn an_ingest_record_that_lands_then_errors_is_counted_once() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(LandsThenFails {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        lost: std::sync::atomic::AtomicBool::new(true),
        refuses_records: false,
        landed: None,
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000))
        .build()
        .await
        .unwrap();
    assert!(
        !ledger.lost.load(std::sync::atomic::Ordering::SeqCst),
        "the lost reply happened"
    );
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        spent,
        "the landed batch was recorded again"
    );
}

/// An ingest debt whose first hold lands but whose reply is lost is tried
/// again under the same id, so the caps count it once and recording it
/// frees all of the room.
#[tokio::test]
async fn a_debt_whose_first_reply_was_lost_is_held_once() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(LandsThenFails {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        lost: std::sync::atomic::AtomicBool::new(true),
        refuses_records: true,
        landed: None,
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let mut err =
        build_error(ingester(dir.path(), embedder, ledger.clone(), user_cap(1_000_000)).retries(1))
            .await;
    let KitError::SpendNotRecorded {
        owed, debt_holds, ..
    } = &err
    else {
        panic!("expected SpendNotRecorded, got {err}");
    };
    assert!(
        !ledger.lost.load(std::sync::atomic::Ordering::SeqCst),
        "the lost reply happened"
    );
    assert_eq!(debt_holds.len(), 1);
    assert_eq!(owed[0].1.cost_usd_micros, spent);
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        spent,
        "the debt is held once"
    );
    err.settle_ingest().await.unwrap();
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(ledger.held("user:u").await.unwrap(), 0, "all room is free");
}

/// How a [`DeafToDebts`] ledger answers the debt hold of an unheard key.
#[derive(Clone, Copy, PartialEq)]
enum Unheard {
    Lands,
    NeverLands,
}

/// A SQLite ledger that records no ingest batch and answers every debt hold
/// of a key in `unheard` with an error, after writing it or without writing
/// it, as `how` says. With no `how` it keeps no durable holds.
struct DeafToDebts {
    inner: troupekit_store_sqlite::SqliteStore,
    unheard: &'static [&'static str],
    how: Option<Unheard>,
    online: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl troupekit_agent::UsageLedger for DeafToDebts {
    fn supports_ingest_replay(&self) -> bool {
        self.inner.supports_ingest_replay()
    }

    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record(key, usage).await
    }

    async fn record_once(
        &self,
        key: &str,
        usage: Usage,
        op: &str,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if self.online.load(Ordering::SeqCst) {
            return self.inner.record_once(key, usage, op).await;
        }
        Err(troupekit_core::error::CoreError::Store("down".into()))
    }

    async fn record_held(
        &self,
        key: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record_held(key, usage, hold).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.release(id).await
    }

    async fn hold_debt_once(
        &self,
        id: u64,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, troupekit_core::error::CoreError> {
        let Some(how) = self.how else {
            return Ok(None);
        };
        if self.online.load(Ordering::SeqCst) || !keys.iter().any(|key| self.unheard.contains(key))
        {
            return self.inner.hold_debt_once(id, keys, amount).await;
        }
        if how == Unheard::Lands {
            self.inner.hold_debt_once(id, keys, amount).await?;
        }
        Err(troupekit_core::error::CoreError::Store(
            "connection reset".into(),
        ))
    }
}

const ROOM: u64 = 1_000_000;
const HOLD_MS: u64 = 60_000;

/// A build whose batches cannot be recorded, on a [`DeafToDebts`] ledger
/// with a clock the test moves. Output: the ledger, its clock and the error.
async fn deaf_build(
    dir: &Path,
    unheard: &'static [&'static str],
    how: Option<Unheard>,
    limits: troupekit_agent::Limits,
) -> (
    Arc<DeafToDebts>,
    Arc<troupekit_core::clock::FixedClock>,
    KitError,
) {
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_000));
    let inner = troupekit_store_sqlite::SqliteStore::builder(dir.join("ledger.db"))
        .clock(clock.clone())
        .hold_ms(HOLD_MS)
        .open()
        .await
        .unwrap();
    let ledger = Arc::new(DeafToDebts {
        inner,
        unheard,
        how,
        online: std::sync::atomic::AtomicBool::new(false),
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let err = build_error(ingester(dir, embedder, ledger.clone(), limits).retries(1)).await;
    (ledger, clock, err)
}

/// A receipt survives a failed reconciliation, confirms the hold
/// when the ledger recovers and releases both holds after recording.
/// Retrying the same receipt does no additional work.
async fn settle_one_unconfirmed(how: Unheard) {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (ledger, clock, mut err) =
        deaf_build(dir.path(), &["user:u"], Some(how), user_cap(ROOM)).await;
    let message = err.to_string();
    assert!(
        message.contains("(0 debt holds keep it counted, 1 unconfirmed)"),
        "{message}"
    );
    let KitError::SpendNotRecorded {
        owed,
        debt_holds,
        unconfirmed_debts,
        ..
    } = &err
    else {
        panic!("expected SpendNotRecorded, got {message}");
    };
    assert!(debt_holds.is_empty(), "no hold was confirmed");
    assert_eq!(unconfirmed_debts.len(), 1, "the lost debt is named");
    let (key, id) = &unconfirmed_debts[0];
    assert_eq!(key, "user:u");
    let landed = if how == Unheard::Lands { spent } else { 0 };
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        ROOM + landed,
        "the admission hold is kept beside the debt that landed"
    );
    let usage = owed[0].1;
    let cost = usage.cost_usd_micros;
    let id = *id;
    let key = key.clone();
    assert!(err.settle_ingest().await.is_err());
    assert_eq!(ledger.period_total(&key).await.unwrap(), 0);
    assert_eq!(ledger.held(&key).await.unwrap(), ROOM + landed);
    ledger.online.store(true, Ordering::SeqCst);
    err.settle_ingest().await.unwrap();
    err.settle_ingest().await.unwrap();
    assert_eq!(ledger.period_total(&key).await.unwrap(), spent);
    assert_eq!(ledger.held(&key).await.unwrap(), 0);
    let again = ledger.inner.hold_debt_once(id, &[&key], cost).await;
    assert!(again.is_err(), "the ended debt cannot be held again");
    clock.advance(HOLD_MS as i64 + 1);
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        0,
        "nothing stays held"
    );
}

#[tokio::test]
async fn a_debt_that_landed_without_an_answer_is_named_and_settles_once() {
    settle_one_unconfirmed(Unheard::Lands).await;
}

#[tokio::test]
async fn a_debt_that_never_landed_is_named_and_settles_once() {
    settle_one_unconfirmed(Unheard::NeverLands).await;
}

/// Of two keys, the one whose hold was answered is listed as held and the
/// other as unconfirmed, and the admission hold is kept.
#[tokio::test]
async fn each_debt_is_listed_as_confirmed_or_unconfirmed() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let limits = troupekit_agent::Limits {
        scope: Some(troupekit_agent::PeriodLimit {
            key: "goal:g".into(),
            max_usd_micros: ROOM,
        }),
        ..user_cap(ROOM)
    };
    let (ledger, _clock, mut err) =
        deaf_build(dir.path(), &["goal:g"], Some(Unheard::Lands), limits).await;
    let message = err.to_string();
    assert!(
        message.contains("(1 debt holds keep it counted, 1 unconfirmed)"),
        "{message}"
    );
    let KitError::SpendNotRecorded {
        debt_holds,
        unconfirmed_debts,
        ..
    } = &err
    else {
        panic!("expected SpendNotRecorded, got {message}");
    };
    let keys = |of: &[(String, u64)]| of.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
    assert_eq!(keys(debt_holds), ["user:u"]);
    assert_eq!(keys(unconfirmed_debts), ["goal:g"]);
    assert_eq!(
        ledger.held("user:u").await.unwrap(),
        ROOM + spent,
        "an unconfirmed debt released the admission hold"
    );
    ledger.online.store(true, Ordering::SeqCst);
    err.settle_ingest().await.unwrap();
    for key in ["goal:g", "user:u"] {
        assert_eq!(ledger.period_total(key).await.unwrap(), spent);
        assert_eq!(ledger.held(key).await.unwrap(), 0);
    }
}

/// A ledger with no durable holds names no debt in either list and keeps the
/// message as it was.
#[tokio::test]
async fn a_ledger_without_durable_holds_names_no_debt() {
    use troupekit_agent::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let (ledger, _clock, mut err) = deaf_build(dir.path(), &["user:u"], None, user_cap(ROOM)).await;
    let message = err.to_string();
    assert!(
        message.contains("(0 debt holds keep it counted)"),
        "{message}"
    );
    let KitError::SpendNotRecorded {
        debt_holds,
        unconfirmed_debts,
        ..
    } = &err
    else {
        panic!("expected SpendNotRecorded, got {message}");
    };
    assert!(debt_holds.is_empty() && unconfirmed_debts.is_empty());
    assert_eq!(ledger.held("user:u").await.unwrap(), ROOM);
    ledger.online.store(true, Ordering::SeqCst);
    err.settle_ingest().await.unwrap();
    assert_eq!(ledger.held("user:u").await.unwrap(), 0);
    assert_eq!(
        ledger.period_total("user:u").await.unwrap(),
        one_ingest().await
    );
}

#[tokio::test]
async fn an_ingest_with_no_record_acknowledgement_settles_once() {
    use troupekit_agent::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(LandsThenFails {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        lost: std::sync::atomic::AtomicBool::new(true),
        refuses_records: false,
        landed: None,
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let mut err =
        build_error(ingester(dir.path(), embedder, ledger.clone(), user_cap(ROOM)).retries(0))
            .await;
    let KitError::SpendNotRecorded {
        owed, debt_holds, ..
    } = &err
    else {
        panic!("expected SpendNotRecorded, got {err}");
    };
    let spent = owed[0].1.cost_usd_micros;
    assert!(spent > 0);
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(debt_holds.len(), 1);
    err.settle_ingest().await.unwrap();
    err.settle_ingest().await.unwrap();
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(ledger.held("user:u").await.unwrap(), 0);
}

async fn losing_debt_reply(dir: &Path) -> (Agent, Arc<LandsThenFails>) {
    let ledger = Arc::new(LandsThenFails {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.join("ledger.db"))
            .await
            .unwrap(),
        lost: std::sync::atomic::AtomicBool::new(true),
        refuses_records: true,
        landed: Some(tokio::sync::Notify::new()),
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let agent = ingester(dir, embedder, ledger.clone(), user_cap(ROOM)).retries(1);
    (agent, ledger)
}

async fn cancel_during_backoff(agent: Agent, ledger: &LandsThenFails) {
    tokio::select! {
        biased;
        _ = agent.build() => panic!("backoff finished before cancellation"),
        _ = ledger.landed.as_ref().unwrap().notified() => {}
    }
}

#[tokio::test]
async fn cancelled_ingest_settles_a_debt_after_the_first_lost_hold_reply() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = losing_debt_reply(dir.path()).await;
    let handle = agent.ingest_recovery();
    let other = agent.clone().limits(user_cap(ROOM / 2));
    cancel_during_backoff(agent.clone(), &ledger).await;
    assert!(other.ingest_recovery().take().is_none());
    assert_eq!(ledger.held("user:u").await.unwrap(), ROOM + spent);
    let mut err = handle.take().unwrap();
    assert!(agent.ingest_recovery().take().is_none());
    err.settle_ingest().await.unwrap();
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(ledger.held("user:u").await.unwrap(), 0);
}

#[tokio::test]
async fn cancelled_ingest_without_a_retained_builder_reconciles_in_the_runtime() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = losing_debt_reply(dir.path()).await;
    cancel_during_backoff(agent, &ledger).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while ledger.held("user:u").await.unwrap() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled ingest left orphaned holds");
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
}

#[tokio::test]
async fn a_builder_clone_returns_cancelled_spend_before_another_ingest() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = losing_debt_reply(dir.path()).await;
    cancel_during_backoff(agent.clone(), &ledger).await;
    let mut err = build_error(agent).await;
    let KitError::SpendNotRecorded {
        owed,
        unconfirmed_debts,
        ..
    } = &err
    else {
        panic!("expected retained payment, got {err}");
    };
    assert_eq!(owed[0].1.cost_usd_micros, spent);
    assert_eq!(unconfirmed_debts.len(), 1);
    err.settle_ingest().await.unwrap();
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    assert_eq!(ledger.held("user:u").await.unwrap(), 0);
}

#[tokio::test]
async fn cancellation_after_one_ambiguous_record_keeps_both_period_keys() {
    use troupekit_agent::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(LandsThenFails {
        inner: troupekit_store_sqlite::SqliteStore::open(dir.path().join("ledger.db"))
            .await
            .unwrap(),
        lost: std::sync::atomic::AtomicBool::new(true),
        refuses_records: false,
        landed: Some(tokio::sync::Notify::new()),
    });
    let limits = troupekit_agent::Limits {
        scope: Some(troupekit_agent::PeriodLimit {
            key: "goal:g".into(),
            max_usd_micros: ROOM,
        }),
        ..user_cap(ROOM)
    };
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let agent = ingester(dir.path(), embedder, ledger.clone(), limits).retries(1);
    let handle = agent.ingest_recovery();
    cancel_during_backoff(agent, &ledger).await;
    let spent = ledger.period_total("goal:g").await.unwrap();
    assert!(spent > 0);
    assert_eq!(ledger.period_total("user:u").await.unwrap(), 0);
    let mut err = handle.take().unwrap();
    let KitError::SpendNotRecorded {
        owed, settlement, ..
    } = &mut err
    else {
        panic!("expected cancelled payment");
    };
    assert_eq!(owed.len(), 2);
    assert!(settlement.operation().starts_with("ingest:"));
    assert!(settlement.admission_hold().is_some());
    owed.clear();
    err.settle_ingest().await.unwrap();
    let KitError::SpendNotRecorded { settlement, .. } = &err else {
        panic!("expected settled payment");
    };
    assert_eq!(settlement.admission_hold(), None);
    for key in ["goal:g", "user:u"] {
        assert_eq!(ledger.held(key).await.unwrap(), 0);
        assert_eq!(ledger.period_total(key).await.unwrap(), spent);
    }
}

struct LostRecord {
    inner: Arc<troupekit_store_sqlite::SqliteStore>,
    landed: Option<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl troupekit_agent::UsageLedger for LostRecord {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.record(key, usage).await?;
        if let Some(landed) = &self.landed {
            landed.notify_one();
            std::future::pending::<()>().await;
        }
        Err(troupekit_core::error::CoreError::Store("lost reply".into()))
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        self.inner.hold(caps, amount).await
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.release(id).await
    }
}

async fn unprotected_ingest(dir: &Path, suspend: bool) -> (Agent, Arc<LostRecord>) {
    let ledger = Arc::new(LostRecord {
        inner: sqlite_ledger(dir).await,
        landed: suspend.then(tokio::sync::Notify::new),
    });
    let embedder = Arc::new(PerByte {
        inner: HashingEmbedder::new(32),
        verified: true,
    });
    let agent = ingester(dir, embedder, ledger.clone(), user_cap(ROOM));
    (agent, ledger)
}

#[tokio::test]
async fn default_record_once_does_not_replay_a_cancelled_ingest() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = unprotected_ingest(dir.path(), true).await;
    tokio::select! {
        biased;
        _ = agent.build() => panic!("record should still be awaiting its reply"),
        _ = ledger.landed.as_ref().unwrap().notified() => {}
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while Arc::strong_count(&ledger) > 1
            && ledger.period_total("user:u").await.unwrap() == spent
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancelled payment was not released");
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
}

#[tokio::test]
async fn default_record_once_does_not_retry_an_ambiguous_record() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = unprotected_ingest(dir.path(), false).await;
    let error = build_error(agent.retries(1)).await;
    assert!(matches!(error, KitError::SpendNotRecorded { .. }));
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
}

#[tokio::test]
async fn default_record_once_refuses_an_unsafe_settlement() {
    use troupekit_agent::UsageLedger;
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = unprotected_ingest(dir.path(), false).await;
    let mut error = build_error(agent.retries(0)).await;
    let refusal = error.settle_ingest().await.unwrap_err();
    assert!(
        refusal
            .to_string()
            .contains("does not support ingest replay")
    );
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
}

async fn reconcile_manually(mut error: KitError, ledger: &LostRecord, spent: u64) {
    use troupekit_agent::UsageLedger;
    let refusal = error.settle_ingest().await.unwrap_err();
    assert!(refusal.to_string().contains("admission hold"));
    assert_eq!(ledger.inner.held("user:u").await.unwrap(), ROOM);
    let KitError::SpendNotRecorded { settlement, .. } = &error else {
        panic!("expected a payment receipt");
    };
    let id = settlement.admission_hold().expect("admission hold missing");
    assert_eq!(format!("{settlement:?}"), "IngestSettlement { .. }");
    assert!(!refusal.to_string().contains(&id.to_string()));
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
    ledger.release(id).await.unwrap();
    assert_eq!(ledger.inner.held("user:u").await.unwrap(), 0);
    assert_eq!(ledger.period_total("user:u").await.unwrap(), spent);
}

#[tokio::test]
async fn a_host_can_end_the_admission_hold_after_checking_a_lost_payment() {
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = unprotected_ingest(dir.path(), false).await;
    let error = build_error(agent.retries(0)).await;
    reconcile_manually(error, &ledger, spent).await;
}

#[tokio::test]
async fn a_cancelled_build_retains_its_admission_hold_for_manual_reconciliation() {
    let spent = one_ingest().await;
    let dir = tempfile::tempdir().unwrap();
    let (agent, ledger) = unprotected_ingest(dir.path(), true).await;
    let recovery = agent.ingest_recovery();
    tokio::select! {
        biased;
        _ = agent.build() => panic!("record should still be awaiting its reply"),
        _ = ledger.landed.as_ref().unwrap().notified() => {}
    }
    let error = recovery.take().expect("cancelled payment missing");
    reconcile_manually(error, &ledger, spent).await;
    assert!(recovery.take().is_none());
}
