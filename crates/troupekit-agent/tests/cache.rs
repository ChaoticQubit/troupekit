use crate::run::{persona, run_to_end, setup, text, usage, Reply, Setup, PRICE};
use std::sync::Arc;
use troupekit_agent::persona::duration_ms;
use troupekit_agent::run::{AgentRun, StepOutcome};
use troupekit_agent::{AgentError, Limits};
use troupekit_core::inmem::{InMemInteractions, InMemResponseCache};
use troupekit_core::message::{Message, Role};
use troupekit_core::store::{InteractionStore, ReplySource};
use troupekit_providers::{CompletionResponse, StopReason};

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
            &format!("name = 'coach'\ndisplay_name = 'C'\nrole = 'r'\ngoal = 'g'\ninstructions = 'i'\nmodel = 'fake/m'\n{extra}"),
        )
    };
    assert!(parse("[cache]\nttl = \"0s\"")
        .unwrap_err()
        .to_string()
        .contains("cache.ttl"));
    assert!(parse("[cache]\nmatch = { similar = 1.5 }")
        .unwrap_err()
        .to_string()
        .contains("cache.match"));
    assert!(parse("[cache]\nmode = \"sometimes\"").is_err());
    let p = parse("[cache]\nmode = \"both\"\nttl = \"5m\"\nmatch = { similar = 0.95 }").unwrap();
    assert_eq!(p.cache.ttl_ms, Some(300_000));
    assert_eq!(p.cache.matching, troupekit_agent::CacheMatch::Similar(0.95));
}
