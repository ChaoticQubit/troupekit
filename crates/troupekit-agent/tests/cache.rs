use crate::run::{
    FailingLedger, PRICE, Reply, Setup, calls, child_dir, in_child, log_only, persona, run_to_end,
    setup, text, usage,
};
use std::sync::Arc;
use troupekit_agent::persona::duration_ms;
use troupekit_agent::run::{AgentRun, StepOutcome, shared_cache_warning};
use troupekit_agent::{AgentError, Limits, PeriodLimit, UsageLedger};
use troupekit_context::ContextError;
use troupekit_context::embed::{Embedder, HashingEmbedder};
use troupekit_core::clock::FixedClock;
use troupekit_core::error::CoreError;
use troupekit_core::inmem::{InMemInteractions, InMemResponseCache, InMemVectors};
use troupekit_core::message::{Message, Role};
use troupekit_core::store::{
    CacheEntry, Filter, InteractionStore, ReplySource, ResponseCache, VectorRecord, VectorStore,
};
use troupekit_providers::{CompletionResponse, StopReason};
use troupekit_trace::{TraceSet, TraceSpec};

const LOCAL: &str = "[record]\nenabled = true\n[cache]\nmode = \"local\"\nttl = \"10m\"";

struct Cached {
    s: Setup,
    record: Arc<InMemInteractions>,
}

fn cached(replies: Vec<Reply>) -> Cached {
    let mut s = setup(replies, PRICE);
    let record = Arc::new(InMemInteractions::default());
    s.io.interactions = Some(record.clone());
    s.io.response_cache = Some(Arc::new(InMemResponseCache::default()));
    Cached { s, record }
}

async fn ask(c: &Cached, extra: &str, input: &str) -> AgentRun {
    let mut run = AgentRun::new(
        &persona(extra),
        vec![Message::text(Role::User, input)],
        Limits::default(),
        &c.s.io,
    )
    .await
    .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &c.s.io).await,
        StepOutcome::Done(_)
    ));
    run
}

#[tokio::test]
async fn identical_request_is_served_without_a_model_call() {
    let c = cached(vec![text("done"), text("fresh")]);
    let first = ask(&c, LOCAL, "Plan my week").await;
    let second = ask(&c, LOCAL, "Plan my week").await;
    assert_eq!(c.s.model.seen().len(), 1);
    assert_eq!(second.messages().last().unwrap().text_content(), "done");
    assert_eq!(second.usage().cost_usd_micros, 0);
    assert_eq!(second.usage().local_cache_hits, 1);
    assert_eq!(
        second.usage().input_tokens,
        first.usage().input_tokens,
        "token counts kept"
    );
    let rows = c.record.interactions(second.run_id()).await.unwrap();
    assert_eq!(rows[0].source, ReplySource::LocalCache);
}

#[tokio::test]
async fn a_judge_eval_never_uses_the_local_cache() {
    let verdict = || {
        Ok(CompletionResponse {
            message: Message::text(Role::Assistant, "{\"score\": 9, \"reason\": \"short\"}"),
            usage: usage(3, 2),
            stop: StopReason::EndTurn,
        })
    };
    let c = cached(vec![text("a short plan"), verdict(), verdict()]);
    let judged = format!("evals = [\"judge('Plan is short', 7)\"]\n{LOCAL}");
    ask(&c, &judged, "Plan my week").await;
    let second = ask(&c, &judged, "Plan my week").await;
    assert_eq!(
        second.usage().local_cache_hits,
        1,
        "the answer is served from the cache"
    );
    assert_eq!(
        c.s.model.seen().len(),
        3,
        "each run's judge asks the model, so a cached verdict never passes a new answer"
    );
}

#[tokio::test]
async fn no_ttl_means_no_cache() {
    let c = cached(vec![text("done"), text("again")]);
    let no_ttl = "[record]\nenabled = true\n[cache]\nmode = \"local\"";
    ask(&c, no_ttl, "Plan my week").await;
    ask(&c, no_ttl, "Plan my week").await;
    assert_eq!(c.s.model.seen().len(), 2);
}

#[tokio::test]
async fn the_record_off_means_no_cache() {
    let c = cached(vec![text("done"), text("again")]);
    let no_record = "[cache]\nmode = \"both\"\nttl = \"10m\"";
    ask(&c, no_record, "Plan my week").await;
    ask(&c, no_record, "Plan my week").await;
    assert_eq!(c.s.model.seen().len(), 2);
}

#[tokio::test]
async fn a_changed_message_misses() {
    let c = cached(vec![text("done"), text("other")]);
    ask(&c, LOCAL, "Plan my week").await;
    let run = ask(&c, LOCAL, "Plan my month").await;
    assert_eq!(c.s.model.seen().len(), 2);
    assert_eq!(run.usage().local_cache_hits, 0);
}

#[tokio::test]
async fn two_agents_never_share_answers() {
    let c = cached(vec![text("done"), text("other")]);
    ask(&c, LOCAL, "Plan my week").await;
    ask(&c, &format!("max_turns = 9\n{LOCAL}"), "Plan my week").await;
    assert_eq!(
        c.s.model.seen().len(),
        2,
        "an edited agent starts a fresh cache"
    );
}

#[tokio::test]
async fn request_redaction_would_change_is_never_cached() {
    let c = cached(vec![text("done"), text("again")]);
    let extra = format!("{LOCAL}\n[record.redact]\nkinds = ['email']");
    ask(&c, &extra, "Mail ada@example.com").await;
    ask(&c, &extra, "Mail ada@example.com").await;
    assert_eq!(c.s.model.seen().len(), 2);
}

#[tokio::test]
async fn a_reply_redaction_changed_is_recorded_but_not_cached() {
    let c = cached(vec![text("write to ada@example.com"), text("again")]);
    let extra = format!("{LOCAL}\n[record.redact]\nkinds = ['email']");
    let first = ask(&c, &extra, "Who do I mail?").await;
    ask(&c, &extra, "Who do I mail?").await;
    assert_eq!(c.s.model.seen().len(), 2);
    assert_eq!(
        c.record.interactions(first.run_id()).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn max_tokens_and_refusal_stops_are_not_stored() {
    for stop in [StopReason::MaxTokens, StopReason::Refusal] {
        let cut = Ok(CompletionResponse {
            message: Message::text(Role::Assistant, "partial"),
            usage: usage(10, 5),
            stop: stop.clone(),
        });
        let c = cached(vec![cut.clone(), cut]);
        for _ in 0..2 {
            let mut run = AgentRun::new(
                &persona(LOCAL),
                crate::run::ask(),
                Limits::default(),
                &c.s.io,
            )
            .await
            .unwrap();
            run_to_end(&mut run, &c.s.io).await;
        }
        assert_eq!(c.s.model.seen().len(), 2, "{stop:?}");
    }
}

#[tokio::test]
async fn an_expired_entry_misses() {
    let mut c = cached(vec![text("done"), text("fresh")]);
    let one_second = "[record]\nenabled = true\n[cache]\nmode = \"local\"\nttl = \"1s\"";
    ask(&c, one_second, "Plan my week").await;
    c.s.io.clock = Arc::new(troupekit_core::clock::FixedClock::new(1_000 + 1_000));
    ask(&c, one_second, "Plan my week").await;
    assert_eq!(c.s.model.seen().len(), 2);
}

#[tokio::test]
async fn a_local_cache_without_a_store_fails_setup() {
    let mut c = cached(vec![text("done")]);
    c.s.io.response_cache = None;
    let err = AgentRun::new(
        &persona(LOCAL),
        crate::run::ask(),
        Limits::default(),
        &c.s.io,
    )
    .await
    .err()
    .unwrap();
    assert!(
        matches!(&err, AgentError::Setup(m) if m.contains("response cache")),
        "{err}"
    );
}

#[tokio::test]
async fn similar_without_an_embedder_fails_setup_naming_cache_match() {
    let c = cached(vec![text("done")]);
    let extra = "[record]\nenabled = true\n[cache]\nmode = \"local\"\nttl = \"10m\"\nmatch = { similar = 0.9 }";
    let err = AgentRun::new(
        &persona(extra),
        crate::run::ask(),
        Limits::default(),
        &c.s.io,
    )
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("cache.match"), "{err}");
}

const SIMILAR: &str =
    "[record]\nenabled = true\n[cache]\nmode = \"local\"\nttl = \"1s\"\nmatch = { similar = 0.8 }";

fn similar(replies: Vec<Reply>, embedder: Arc<dyn Embedder>) -> Cached {
    let mut c = cached(replies);
    c.s.io.cache_vectors = Some(Arc::new(InMemVectors::new(embedder.dims())));
    c.s.io.cache_embedder = Some(embedder);
    c
}

fn hashing() -> Arc<dyn Embedder> {
    Arc::new(HashingEmbedder::new(256))
}

struct Down;

#[async_trait::async_trait]
impl Embedder for Down {
    fn dims(&self) -> usize {
        256
    }

    async fn embed(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        Err(ContextError::Embed("embedder down".into()))
    }
}

#[tokio::test]
async fn a_reworded_request_is_served_by_meaning() {
    let c = similar(vec![text("done"), text("dinner")], hashing());
    ask(&c, SIMILAR, "Plan my week").await;
    let near = ask(&c, SIMILAR, "Plan my week please").await;
    assert_eq!(c.s.model.seen().len(), 1);
    assert_eq!(near.messages().last().unwrap().text_content(), "done");
    assert_eq!(near.usage().local_cache_hits, 1);
    assert_eq!(near.usage().cost_usd_micros, 0);
    let far = ask(&c, SIMILAR, "Cook dinner tonight").await;
    assert_eq!(c.s.model.seen().len(), 2, "an unrelated request misses");
    assert_eq!(far.messages().last().unwrap().text_content(), "dinner");
}

#[tokio::test]
async fn a_new_question_after_the_same_history_misses() {
    let c = similar(vec![text("welcome"), text("dinner")], hashing());
    let plan = "Monday gym Tuesday groceries Wednesday dentist Thursday laundry Friday cinema \
                Saturday hiking Sunday family lunch then reading early sleep and quiet evening walks";
    let p = persona(SIMILAR);
    for question in ["Thanks", "Now cook dinner"] {
        let history = vec![
            Message::text(Role::User, "Plan my week"),
            Message::text(Role::Assistant, plan),
            Message::text(Role::User, question),
        ];
        let mut run = AgentRun::new(&p, history, Limits::default(), &c.s.io)
            .await
            .unwrap();
        run_to_end(&mut run, &c.s.io).await;
    }
    assert_eq!(
        c.s.model.seen().len(),
        2,
        "only the latest user message is compared by meaning"
    );
}

#[tokio::test]
async fn similar_text_with_another_tool_result_misses() {
    let c = similar(
        vec![
            calls(&[("a", "echo")]),
            text("first"),
            calls(&[("b", "echo")]),
            text("second"),
        ],
        hashing(),
    );
    let extra = format!("tools = ['echo']\n{SIMILAR}");
    ask(&c, &extra, "Plan my week").await;
    let again = ask(&c, &extra, "Plan my week").await;
    assert_eq!(
        c.s.model.seen().len(),
        4,
        "tool calls are never replayed and tool results match exactly"
    );
    assert_eq!(again.messages().last().unwrap().text_content(), "second");
}

#[tokio::test]
async fn an_expired_best_match_does_not_hide_a_live_one() {
    let mut c = similar(
        vec![text("first"), text("second"), text("third")],
        hashing(),
    );
    ask(&c, SIMILAR, "Plan my week").await;
    c.s.io.clock = Arc::new(FixedClock::new(2_100));
    ask(&c, SIMILAR, "Plan my week please").await;
    let run = ask(&c, SIMILAR, "Plan my week").await;
    assert_eq!(c.s.model.seen().len(), 2);
    assert_eq!(run.messages().last().unwrap().text_content(), "second");
}

#[tokio::test]
async fn two_users_never_share_an_answer_by_meaning() {
    use troupekit_agent::budget::PeriodLimit;
    let c = similar(vec![text("for ada"), text("for bo")], hashing());
    let p = persona(SIMILAR);
    let mut answers = Vec::new();
    for user in ["user:ada", "user:bo"] {
        let limits = Limits {
            user: Some(PeriodLimit {
                key: user.into(),
                max_usd_micros: 1_000_000,
            }),
            ..Limits::default()
        };
        let mut run = AgentRun::new(&p, crate::run::ask(), limits, &c.s.io)
            .await
            .unwrap();
        assert!(matches!(
            run_to_end(&mut run, &c.s.io).await,
            StepOutcome::Done(_)
        ));
        assert_eq!(
            run.usage().local_cache_hits,
            0,
            "{user} is never served another user's answer"
        );
        answers.push(run.messages().last().unwrap().text_content());
    }
    assert_eq!(answers, ["for ada", "for bo"]);
    assert_eq!(c.s.model.seen().len(), 2);
}

struct Priced;

#[async_trait::async_trait]
impl Embedder for Priced {
    fn dims(&self) -> usize {
        256
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        HashingEmbedder::new(256).embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        let usage = troupekit_core::event::Usage {
            input_tokens: 4,
            cost_usd_micros: 3,
            ..Default::default()
        };
        Ok(troupekit_context::embed::Embedded {
            vectors: self.embed(texts).await?,
            usage,
        })
    }
}

#[tokio::test]
async fn every_lookup_by_meaning_bills_its_embed_to_the_run_and_ledger() {
    use troupekit_agent::budget::PeriodLimit;
    let c = similar(vec![text("done"), text("unused")], Arc::new(Priced));
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "team".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let p = persona(SIMILAR);
    let mut costs = Vec::new();
    for _ in 0..2 {
        let mut run = AgentRun::new(&p, crate::run::ask(), limits.clone(), &c.s.io)
            .await
            .unwrap();
        run_to_end(&mut run, &c.s.io).await;
        costs.push(run.usage().cost_usd_micros);
    }
    assert_eq!(c.s.model.seen().len(), 1);
    assert_eq!(costs[1], 3, "a hit costs only its embed");
    assert!(costs[0] > 3, "a miss costs the embed plus the model call");
    assert_eq!(
        c.s.ledger.usage("team").cost_usd_micros,
        costs[0] + costs[1]
    );
}

struct WholeCap;

#[async_trait::async_trait]
impl Embedder for WholeCap {
    fn dims(&self) -> usize {
        256
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        HashingEmbedder::new(256).embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        let usage = troupekit_core::event::Usage {
            input_tokens: 12,
            cost_usd_micros: 1_000_000,
            ..Default::default()
        };
        Ok(troupekit_context::embed::Embedded {
            vectors: self.embed(texts).await?,
            usage,
        })
    }
}

#[tokio::test]
async fn the_cache_embed_and_the_model_call_never_pass_the_run_cap_together() {
    let c = similar(vec![text("done")], Arc::new(WholeCap));
    let limits = Limits {
        run: Some(1_000_000),
        ..Limits::default()
    };
    let mut run = AgentRun::new(&persona(SIMILAR), crate::run::ask(), limits, &c.s.io)
        .await
        .unwrap();
    let outcome = run_to_end(&mut run, &c.s.io).await;
    assert!(
        run.usage().cost_usd_micros <= 1_000_000,
        "spent {} past the run cap, outcome {outcome:?}",
        run.usage().cost_usd_micros
    );
    assert!(matches!(outcome, StepOutcome::Paused(_)), "{outcome:?}");
    assert!(
        c.s.model.seen().is_empty(),
        "the call the embed left no room for is never made"
    );
}

struct CountedEmbeds(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl Embedder for CountedEmbeds {
    fn dims(&self) -> usize {
        256
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        HashingEmbedder::new(256).embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Priced.embed_metered(texts).await
    }
}

#[tokio::test]
async fn one_user_text_is_embedded_once_per_run() {
    use troupekit_agent::budget::PeriodLimit;
    let embedder = Arc::new(CountedEmbeds(std::sync::atomic::AtomicUsize::new(0)));
    let c = similar(
        vec![
            calls(&[("c1", "echo")]),
            text("{\"n\": \"x\", \"items\": []}"),
            text("{\"n\": 1, \"items\": [\"a\"]}"),
        ],
        embedder.clone(),
    );
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "team".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let p = persona(&format!(
        "tools = ['echo']\n[output]\nn = 'int'\nitems = 'list'\n{SIMILAR}"
    ));
    let mut run = AgentRun::new(&p, crate::run::ask(), limits, &c.s.io)
        .await
        .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &c.s.io).await,
        StepOutcome::Done(_)
    ));
    assert_eq!(
        c.s.model.seen().len(),
        3,
        "tool call, bad answer, repaired answer"
    );
    assert_eq!(
        embedder.0.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the first two calls share the user text; the repair prompt is new text"
    );
    let model_calls = 3 * PRICE.cost_usd_micros(&usage(10, 5));
    assert_eq!(
        run.usage().cost_usd_micros,
        model_calls + 2 * 3,
        "two embeds billed"
    );
    assert_eq!(
        c.s.ledger.usage("team").cost_usd_micros,
        run.usage().cost_usd_micros
    );
}

struct Unconfirmed;

#[async_trait::async_trait]
impl Embedder for Unconfirmed {
    fn dims(&self) -> usize {
        256
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        Priced.embed(texts).await
    }

    async fn embed_metered(
        &self,
        texts: &[String],
    ) -> Result<troupekit_context::embed::Embedded, troupekit_context::embed::EmbedFailure> {
        Priced.embed_metered(texts).await
    }

    fn price_verified(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn under_limits_an_unconfirmed_embed_price_is_a_miss_and_never_billed() {
    use troupekit_agent::budget::PeriodLimit;
    let c = similar(vec![text("done"), text("again")], Arc::new(Unconfirmed));
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "team".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let p = persona(SIMILAR);
    let mut total = 0;
    for _ in 0..2 {
        let mut run = AgentRun::new(&p, crate::run::ask(), limits.clone(), &c.s.io)
            .await
            .unwrap();
        run_to_end(&mut run, &c.s.io).await;
        assert_eq!(run.usage().local_cache_hits, 0);
        total += run.usage().cost_usd_micros;
    }
    assert_eq!(c.s.model.seen().len(), 2);
    assert_eq!(c.s.ledger.usage("team").cost_usd_micros, total);
    assert_eq!(total % 20, 0, "only the two model calls, no embed of 3");
}

#[tokio::test]
async fn an_embed_refused_for_an_unconfirmed_price_says_so() {
    let c = similar(vec![text("done")], Arc::new(Unconfirmed));
    let limits = Limits {
        scope: Some(PeriodLimit {
            key: "team".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = troupekit_trace::Tracer::builder()
        .categories(TraceSet::all())
        .sink(sink.clone())
        .build()
        .unwrap();
    let mut run = AgentRun::new(&persona(SIMILAR), crate::run::ask(), limits, &c.s.io)
        .await
        .unwrap();
    tracer.in_scope(run_to_end(&mut run, &c.s.io)).await;
    let refused = sink
        .lines()
        .into_iter()
        .find(|l| l.contains("\"cache.embed_refused\""))
        .expect("the refused embed is recorded");
    assert!(
        refused.contains("\"reason\":\"unverified_price\""),
        "{refused}"
    );
}

#[tokio::test]
async fn a_failed_embed_is_a_miss_not_a_failure() {
    let c = similar(vec![text("done"), text("again")], Arc::new(Down));
    ask(&c, SIMILAR, "Plan my week").await;
    let run = ask(&c, SIMILAR, "Plan my week").await;
    assert_eq!(c.s.model.seen().len(), 2);
    assert_eq!(run.usage().local_cache_hits, 0);
}

#[tokio::test]
async fn similar_setup_needs_a_vector_store_of_the_embedder_size() {
    let mut c = similar(vec![text("done")], hashing());
    c.s.io.cache_vectors = None;
    let p = persona(SIMILAR);
    let err = AgentRun::new(&p, crate::run::ask(), Limits::default(), &c.s.io)
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("vector store"), "{err}");
    c.s.io.cache_vectors = Some(Arc::new(InMemVectors::new(8)));
    let err = AgentRun::new(&p, crate::run::ask(), Limits::default(), &c.s.io)
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("dimensions"), "{err}");
}

#[test]
fn cache_settings_parse_and_name_bad_values() {
    assert_eq!(duration_ms("90s"), Ok(90_000));
    assert_eq!(duration_ms("30m"), Ok(1_800_000));
    assert_eq!(duration_ms("2h"), Ok(7_200_000));
    assert_eq!(duration_ms("1d"), Ok(86_400_000));
    for bad in ["0m", "", "m", "10", "1.5h", "-1s", "10w", "5µ", "µ"] {
        assert!(duration_ms(bad).is_err(), "{bad}");
    }
    let parse = |extra: &str| {
        troupekit_agent::Persona::parse(
            "t.toml",
            &format!(
                "name = 'coach'\ndisplay_name = 'C'\nrole = 'r'\ngoal = 'g'\ninstructions = 'i'\nmodel = 'fake/m'\n{extra}"
            ),
        )
    };
    assert!(
        parse("[cache]\nttl = \"0s\"")
            .unwrap_err()
            .to_string()
            .contains("cache.ttl")
    );
    assert!(
        parse("[cache]\nmatch = { similar = 1.5 }")
            .unwrap_err()
            .to_string()
            .contains("cache.match")
    );
    assert!(parse("[cache]\nmode = \"sometimes\"").is_err());
    let p = parse("[cache]\nmode = \"both\"\nttl = \"5m\"\nmatch = { similar = 0.95 }").unwrap();
    assert_eq!(p.cache.ttl_ms, Some(300_000));
    assert_eq!(p.cache.matching, troupekit_agent::CacheMatch::Similar(0.95));
}

struct Counted(HashingEmbedder, std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl Embedder for Counted {
    fn dims(&self) -> usize {
        self.0.dims()
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.embed(texts).await
    }
}

struct NoListing(InMemResponseCache);

#[async_trait::async_trait]
impl ResponseCache for NoListing {
    async fn cached(
        &self,
        scope: &str,
        hash: u64,
        key: &[u8],
        now_ms: i64,
    ) -> Result<Option<serde_json::Value>, CoreError> {
        self.0.cached(scope, hash, key, now_ms).await
    }

    async fn cache(&self, entry: CacheEntry) -> Result<(), CoreError> {
        self.0.cache(entry).await
    }

    async fn prune_cache(&self, now_ms: i64) -> Result<u64, CoreError> {
        self.0.prune_cache(now_ms).await
    }
}

async fn all_vectors(vectors: &InMemVectors) -> Vec<String> {
    let probe = vec![1.0; vectors.dims()];
    let hits = vectors
        .search(&probe, 1_000, &Filter::default())
        .await
        .unwrap();
    hits.into_iter().map(|h| h.id).collect()
}

#[tokio::test]
async fn an_expired_entry_s_vector_is_deleted_when_a_later_reply_is_stored() {
    let mut c = cached(vec![text("done"), text("dinner")]);
    let vectors = Arc::new(InMemVectors::new(256));
    c.s.io.cache_vectors = Some(vectors.clone());
    c.s.io.cache_embedder = Some(hashing());
    ask(&c, SIMILAR, "Plan my week").await;
    let old = all_vectors(&vectors).await;
    assert_eq!(old.len(), 1);
    c.s.io.clock = Arc::new(FixedClock::new(1_000 + 1_000));
    ask(&c, SIMILAR, "Cook dinner tonight").await;
    assert_eq!(c.s.model.seen().len(), 2);
    let left = all_vectors(&vectors).await;
    assert_eq!(left.len(), 1, "only the fresh reply's vector stays");
    assert!(
        !left.contains(&old[0]),
        "the expired entry's vector is deleted"
    );
}

#[tokio::test]
async fn expired_near_matches_beyond_one_search_do_not_hide_a_live_entry() {
    let mut c = cached(vec![text("done"), text("fresh")]);
    c.s.io.response_cache = Some(Arc::new(NoListing(InMemResponseCache::default())));
    let embedder = Arc::new(Counted(HashingEmbedder::new(256), Default::default()));
    let vectors = Arc::new(InMemVectors::new(256));
    c.s.io.cache_vectors = Some(vectors.clone());
    c.s.io.cache_embedder = Some(embedder.clone());
    ask(&c, SIMILAR, "Plan my week").await;
    let live = vectors
        .search(&[1.0; 256], 1, &Filter::default())
        .await
        .unwrap();
    let meta = live[0].meta.clone();
    let query = HashingEmbedder::new(256)
        .embed(&["Plan my week please".to_string()])
        .await
        .unwrap()
        .remove(0);
    let dead: Vec<VectorRecord> = (0..9)
        .map(|i| VectorRecord {
            id: format!("similar:dead:{i}"),
            vector: query.clone(),
            text: String::new(),
            meta: meta.clone(),
        })
        .collect();
    vectors.upsert(dead).await.unwrap();
    let calls_before = embedder.1.load(std::sync::atomic::Ordering::SeqCst);
    let near = ask(&c, SIMILAR, "Plan my week please").await;
    assert_eq!(c.s.model.seen().len(), 1, "the live entry answers");
    assert_eq!(near.messages().last().unwrap().text_content(), "done");
    assert_eq!(
        embedder.1.load(std::sync::atomic::Ordering::SeqCst),
        calls_before + 1,
        "one embed for every search"
    );
    assert_eq!(all_vectors(&vectors).await, vec![live[0].id.clone()]);
}

#[tokio::test]
async fn more_expired_entries_than_one_batch_lose_every_vector() {
    let mut c = cached(vec![text("dinner")]);
    let store = Arc::new(InMemResponseCache::default());
    c.s.io.response_cache = Some(store.clone());
    let vectors = Arc::new(InMemVectors::new(256));
    c.s.io.cache_vectors = Some(vectors.clone());
    c.s.io.cache_embedder = Some(hashing());
    let mut old = Vec::new();
    for i in 0..70 {
        let key = format!("similar:old:{i}");
        store
            .cache(CacheEntry {
                scope: "old".into(),
                hash: i,
                key: key.clone().into_bytes(),
                reply: serde_json::json!({}),
                expires_ms: 1_500,
            })
            .await
            .unwrap();
        old.push(VectorRecord {
            id: key,
            vector: vec![1.0; 256],
            text: String::new(),
            meta: Default::default(),
        });
    }
    vectors.upsert(old).await.unwrap();
    c.s.io.clock = Arc::new(FixedClock::new(2_000));
    ask(&c, SIMILAR, "Cook dinner tonight").await;
    let left = all_vectors(&vectors).await;
    assert_eq!(
        left.len(),
        1,
        "only the fresh reply's vector stays: {left:?}"
    );
    assert!(!left[0].starts_with("similar:old:"));
}

struct Quoting;

#[async_trait::async_trait]
impl Embedder for Quoting {
    fn dims(&self) -> usize {
        256
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ContextError> {
        Err(ContextError::Embed(format!("refused input: {}", texts[0])))
    }
}

#[tokio::test]
async fn the_log_withholds_the_text_of_a_failed_or_refused_embed() {
    const PROMPT: &str = "planted prompt about the merger";
    const REFUSED: &str = "planted-user@example.com";
    let Some(dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let (log, stderr) = in_child(
            "cache::the_log_withholds_the_text_of_a_failed_or_refused_embed",
            dir.path(),
        );
        let file = std::fs::read_to_string(dir.path().join("trace.jsonl")).unwrap();
        for (name, planted) in [
            ("cache.embed_failed", PROMPT),
            ("cache.embed_refused", REFUSED),
        ] {
            assert!(log.contains(name), "{log}");
            let kept = file.lines().find(|l| l.contains(name)).unwrap();
            assert!(kept.contains(planted), "{kept}");
            assert!(!log.contains(planted), "{log}");
            assert!(!stderr.contains(planted), "{stderr}");
        }
        return;
    };
    let file = dir.join("trace.jsonl");
    let spec = TraceSpec::new(TraceSet::all())
        .with_content(true)
        .with_file(file.to_str().unwrap());
    let failed = similar(vec![text("done")], Arc::new(Quoting));
    let mut refused = similar(vec![text("done")], hashing());
    refused.s.io.ledger = Arc::new(FailingLedger);
    let capped = Limits {
        user: Some(PeriodLimit {
            key: REFUSED.into(),
            max_usd_micros: 1_000,
        }),
        ..Limits::default()
    };
    for (c, limits) in [(failed, Limits::default()), (refused, capped)] {
        let ask = vec![Message::text(Role::User, PROMPT)];
        let mut run = AgentRun::new(&persona(SIMILAR), ask, limits, &c.s.io)
            .await
            .unwrap();
        run.set_trace(spec.clone());
        log_only().in_scope(run.step(&c.s.io)).await;
    }
}

#[tokio::test]
async fn a_checkpoint_holds_only_a_jsonl_trace_file() {
    let c = cached(vec![text("done")]);
    let p = persona("");
    let mut run = AgentRun::new(&p, crate::run::ask(), Limits::default(), &c.s.io)
        .await
        .unwrap();
    let spec = TraceSpec::default().with_file("notes.txt");
    run.set_trace(spec.clone());
    assert_eq!(run.trace(), Some(spec));
    let mut cp = run.checkpoint();
    assert!(cp.state["trace"]["file"].is_null(), "{}", cp.state["trace"]);
    cp.state["trace"]["file"] = "notes.txt".into();
    let restored = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(restored.trace(), Some(TraceSpec::default()));
}

const TTL_PAST_THE_CLOCK: u64 = i64::MAX as u64 + 1;

#[tokio::test]
async fn a_cache_ttl_past_the_clock_is_refused_before_any_model_call() {
    let c = cached(vec![text("done")]);
    let limits = Limits {
        user: Some(PeriodLimit {
            key: "user:ada".into(),
            max_usd_micros: 1_000_000,
        }),
        ..Limits::default()
    };
    let p = persona(LOCAL);
    let new = AgentRun::new(&p, crate::run::ask(), limits.clone(), &c.s.io).await;
    let mut cp = new.unwrap().checkpoint();
    cp.state["spec"]["cache"]["ttl_ms"] = TTL_PAST_THE_CLOCK.into();
    let restored = match AgentRun::from_checkpoint(&cp) {
        Ok(mut run) => {
            run.step(&c.s.io).await;
            None
        }
        Err(e) => Some(e),
    };
    assert!(
        matches!(restored, Some(AgentError::Checkpoint(_))),
        "{restored:?}"
    );
    let mut built = persona(LOCAL);
    built.cache.ttl_ms = Some(TTL_PAST_THE_CLOCK);
    let started = AgentRun::new(&built, crate::run::ask(), limits, &c.s.io).await;
    assert!(matches!(started, Err(AgentError::Setup(_))), "{started:?}");
    assert!(c.s.model.seen().is_empty());
    assert_eq!(c.s.ledger.period_total("user:ada").await.unwrap(), 0);

    cp.state["spec"]["cache"]["ttl_ms"] = i64::MAX.into();
    let mut run = AgentRun::from_checkpoint(&cp).unwrap();
    assert!(matches!(
        run_to_end(&mut run, &c.s.io).await,
        StepOutcome::Done(_)
    ));
    assert_eq!(c.s.model.seen().len(), 1);
    assert!(c.s.ledger.period_total("user:ada").await.unwrap() > 0);
}

#[tokio::test]
async fn the_shared_cache_warning_is_a_warning_that_names_no_source() {
    const SOURCE: &str = "/planted/PLANTED\u{202e}\n.toml";
    let Some(_dir) = child_dir() else {
        let dir = tempfile::tempdir().unwrap();
        let (log, stderr) = in_child(
            "cache::the_shared_cache_warning_is_a_warning_that_names_no_source",
            dir.path(),
        );
        let record = log
            .lines()
            .find(|l| l.contains("cache.shared_across_users"))
            .unwrap();
        assert!(record.contains("\"level\":\"warn\""), "{record}");
        assert!(!record.contains("\"level\":\"info\""), "{record}");
        assert!(record.contains("may be shared across users"), "{record}");
        assert!(stderr.contains("cache.shared_across_users"), "{stderr}");
        assert!(!log.contains("PLANTED"), "{log}");
        assert!(!stderr.contains("PLANTED"), "{stderr}");
        return;
    };
    let c = similar(vec![], hashing());
    let mut p = persona(SIMILAR);
    p.source = SOURCE.into();
    let warning = shared_cache_warning(&p, &Limits::default()).unwrap();
    assert!(warning.starts_with(SOURCE), "{warning}");
    let tracer = troupekit_trace::Tracer::builder()
        .log(troupekit_trace::LogLevel::Warn)
        .build()
        .unwrap();
    let new = AgentRun::new(&p, crate::run::ask(), Limits::default(), &c.s.io);
    tracer.in_scope(new).await.unwrap();
}
