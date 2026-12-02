use crate::common::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use troupekit::{Agent, BuiltAgent, KitError};
use troupekit_agent::EvalFn;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_graph::testing::{text_reply, FnModel};
use troupekit_tools::ToolError;

#[tokio::test]
async fn hello_runs_against_fn_model() {
    assert_eq!(
        greeter().run("I am Ada").await.unwrap(),
        "Hello! You said: I am Ada"
    );
}

#[tokio::test]
async fn tool_agent_runs_lab2_flow() {
    let text = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .run("What is 2 + 40?")
        .await
        .unwrap();
    assert_eq!(text, "The sum is 42");
}

#[tokio::test]
async fn run_with_returns_usage_calls_and_messages() {
    let outcome = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .run_with("What is 2 + 40?")
        .await
        .unwrap();
    assert_eq!(outcome.text(), "The sum is 42");
    assert_eq!(outcome.output(), &serde_json::json!("The sum is 42"));
    assert_eq!(outcome.model_calls(), 2);
    assert_eq!(outcome.usage().input_tokens, 20);
    assert_eq!(outcome.messages()[0].text_content(), "What is 2 + 40?");
    assert_eq!(
        outcome.messages().last().unwrap().text_content(),
        "The sum is 42"
    );
}

#[tokio::test]
async fn build_reports_first_builder_error() {
    let err = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .tool(add_tool())
        .build()
        .await
        .unwrap_err();
    assert!(
        matches!(err, KitError::Tool(ToolError::DuplicateTool(ref n)) if n == "add"),
        "{err}"
    );
}

#[tokio::test]
async fn name_with_uppercase_fails_at_build() {
    let err = Agent::new("Calc")
        .instructions("x")
        .model("fake/m")
        .model_client(echo_model())
        .build()
        .await
        .unwrap_err();
    assert!(
        matches!(err, KitError::Persona(ref e) if e.field == "name"),
        "{err}"
    );
}

#[tokio::test]
async fn explicit_client_runs_a_local_selector() {
    let built = Agent::new("calc")
        .instructions("x")
        .model("local/custom")
        .model_client(echo_model())
        .build()
        .await
        .unwrap();
    assert_eq!(built.run("hi").await.unwrap(), "Hello! You said: hi");
}

#[tokio::test]
async fn missing_instructions_or_model_fail_at_build() {
    let no_instructions = Agent::new("calc")
        .model("fake/m")
        .model_client(echo_model())
        .build()
        .await
        .unwrap_err();
    assert_eq!(
        no_instructions.to_string(),
        "agent `calc`: needs instructions: call .instructions(..) or add a /// doc comment"
    );
    let no_model = Agent::new("calc")
        .instructions("x")
        .build()
        .await
        .unwrap_err();
    assert_eq!(
        no_model.to_string(),
        "agent `calc`: needs a model: call .model(\"vendor/model\")"
    );
}

#[tokio::test]
async fn defaults_are_the_safe_values() {
    let built = greeter().build().await.unwrap();
    let persona = built.persona();
    assert_eq!(persona.display_name, "greeter");
    assert_eq!(persona.role, "An assistant.");
    assert_eq!(persona.goal, "Answer the user's request.");
    assert_eq!(persona.max_turns, troupekit_agent::DEFAULT_MAX_TURNS);
    assert_eq!(persona.max_tokens, troupekit_agent::DEFAULT_MAX_TOKENS);
    assert!(built.laws().auto());
    let in_memory = built.resume(troupekit_core::ids::RunId::new()).await;
    assert!(matches!(in_memory, Err(KitError::Config { .. })));
    let three = AtomicUsize::new(0);
    let model = Arc::new(FnModel::new("fake/m", move |_req| {
        if three.fetch_add(1, Ordering::SeqCst) < 3 {
            Err(ProviderError::new(ProviderErrorKind::Server, "busy").with_retry_after(1))
        } else {
            text_reply("up", 1)
        }
    }));
    let text = Agent::new("greeter")
        .instructions("x")
        .model("fake/m")
        .model_client(model.clone())
        .run("hi")
        .await
        .unwrap();
    assert_eq!(text, "up");
    assert_eq!(model.calls(), 4);
}

#[tokio::test]
async fn instructions_with_toml_syntax_stay_text() {
    let hostile = "a \"\"\" b ''' c\n[table]\nkey = \"v\" \\\" end";
    let built = greeter().instructions(hostile).build().await.unwrap();
    assert_eq!(built.persona().instructions, hostile);
    assert!(built.persona().tools.is_empty());
}

#[tokio::test]
async fn retry_outcome_is_retried_then_succeeds() {
    let once = AtomicUsize::new(0);
    let model = Arc::new(FnModel::new("fake/m", move |_req| {
        if once.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(ProviderError::new(ProviderErrorKind::RateLimited, "slow down").with_retry_after(1))
        } else {
            text_reply("done", 1)
        }
    }));
    let text = greeter()
        .model_client(model.clone())
        .retries(1)
        .run("hi")
        .await
        .unwrap();
    assert_eq!(text, "done");
    assert_eq!(model.calls(), 2);
}

#[tokio::test]
async fn retries_exhausted_is_an_error_with_run_id() {
    let model = failing_model(ProviderErrorKind::Server);
    let err = greeter()
        .model_client(model.clone())
        .retries(2)
        .run("hi")
        .await
        .unwrap_err();
    match err {
        KitError::Retries {
            attempts,
            ref last_error,
            run_id,
        } => {
            assert_eq!(attempts, 2);
            assert!(last_error.contains("busy"), "{last_error}");
            assert!(err.to_string().contains(&run_id.to_string()));
        }
        other => panic!("expected Retries, got {other}"),
    }
    assert_eq!(model.calls(), 3);
}

#[tokio::test]
async fn retries_over_the_cap_fail_at_build() {
    let err = greeter().retries(33).build().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "agent `greeter`: retries must be at most 32, got 33"
    );
}

#[tokio::test]
async fn failed_run_is_kit_error_failed() {
    let err = greeter()
        .model_client(failing_model(ProviderErrorKind::Auth))
        .run("hi")
        .await
        .unwrap_err();
    assert!(
        matches!(err, KitError::Failed { ref reason, .. } if reason.contains("busy")),
        "{err}"
    );
}

#[test]
fn built_agent_is_clone_send_sync() {
    fn assert_shared<T: Clone + Send + Sync + 'static>() {}
    assert_shared::<BuiltAgent>();
}

#[tokio::test]
async fn eval_strings_and_eval_fn_reach_the_run() {
    let unregistered = greeter().eval("never_ok()").build().await.unwrap_err();
    assert!(
        unregistered
            .to_string()
            .contains("eval `never_ok` is not registered"),
        "{unregistered}"
    );
    let never_ok: EvalFn = Arc::new(|_output, _args| Err("never ok".into()));
    let built = greeter()
        .eval_fn("never_ok", never_ok)
        .evals(["never_ok()"])
        .build()
        .await
        .unwrap();
    assert_eq!(built.persona().evals[0].name, "never_ok");
    let err = built.run("hi").await.unwrap_err();
    assert!(matches!(err, KitError::Failed { .. }), "{err}");
}

#[tokio::test]
async fn debug_shows_no_dyn_internals() {
    let built = greeter().build().await.unwrap();
    let text = format!("{:?} {:?}", greeter(), built);
    assert!(text.contains("greeter"), "{text}");
}

#[tokio::test]
async fn record_builder_writes_every_call_redacted() {
    use troupekit_core::inmem::InMemInteractions;
    use troupekit_core::redact::{Kind, RedactConfig};
    use troupekit_core::store::InteractionStore;
    let store = Arc::new(InMemInteractions::default());
    let outcome = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .record(RedactConfig {
            kinds: vec![Kind::Email],
            ..RedactConfig::default()
        })
        .interactions(store.clone())
        .run_with("What is 2 + 40? Mail ada@example.com")
        .await
        .unwrap();
    let calls = store.interactions(outcome.run_id()).await.unwrap();
    let tools = store.tool_calls(outcome.run_id()).await.unwrap();
    assert_eq!((calls.len(), tools.len()), (2, 1));
    let stored = serde_json::to_string(&(calls, tools)).unwrap();
    assert!(
        !stored.contains("ada@example.com") && stored.contains("[email]"),
        "{stored}"
    );
}

#[tokio::test]
async fn record_without_a_store_for_custom_storage_fails_build() {
    use troupekit_core::inmem::InMemCheckpoints;
    use troupekit_core::redact::RedactConfig;
    let err = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .checkpoints(troupekit::Storage::custom(Arc::new(
            InMemCheckpoints::default(),
        )))
        .record(RedactConfig::default())
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("interaction store"), "{err}");
}

#[tokio::test]
async fn record_is_off_by_default() {
    let built = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .build()
        .await
        .unwrap();
    assert_eq!(built.persona().record, None);
}

#[tokio::test]
async fn record_file_reads_the_redaction_rules_at_build() {
    use troupekit_core::redact::Kind;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("redact.toml");
    std::fs::write(&path, "kinds = [\"email\"]\n").unwrap();
    let agent = || {
        Agent::new("calc")
            .instructions("Use the add tool.")
            .model("fake/m")
            .model_client(calc_model())
            .tool(add_tool())
    };
    let built = agent().record_file(&path).build().await.unwrap();
    assert_eq!(
        built.persona().record.as_ref().unwrap().kinds,
        [Kind::Email]
    );
    std::fs::write(&path, "kindz = [\"email\"]\n").unwrap();
    let err = agent().record_file(&path).build().await.unwrap_err();
    assert!(err.to_string().contains("record file"), "{err}");
    let on = agent().record_enabled(true).build().await.unwrap();
    assert!(on.persona().record.as_ref().unwrap().kinds.is_empty());
}

#[tokio::test]
async fn local_cache_from_the_builder_answers_a_repeat_run() {
    use std::time::Duration;
    use troupekit_core::redact::RedactConfig;
    use troupekit_providers::CacheMode;
    let built = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .record(RedactConfig::default())
        .cache_mode(CacheMode::Local)
        .cache_ttl(Duration::from_secs(600))
        .build()
        .await
        .unwrap();
    let first = built.run_with("What is 2 + 40?").await.unwrap();
    let second = built.run_with("What is 2 + 40?").await.unwrap();
    assert_eq!(first.usage().local_cache_hits, 0);
    assert_eq!(
        second.usage().local_cache_hits,
        2,
        "both model calls answered locally"
    );
    assert_eq!(second.usage().cost_usd_micros, 0);
    assert_eq!(second.text(), "The sum is 42");
}

#[tokio::test]
async fn a_streamed_run_records_and_answers_from_the_local_cache() {
    use std::time::Duration;
    use troupekit_core::redact::RedactConfig;
    use troupekit_providers::CacheMode;
    let built = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .record(RedactConfig::default())
        .cache_mode(CacheMode::Local)
        .cache_ttl(Duration::from_secs(600))
        .build()
        .await
        .unwrap();
    let first = built
        .stream("What is 2 + 40?")
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    let second = built
        .stream("What is 2 + 40?")
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(first.usage().local_cache_hits, 0);
    assert_eq!(
        second.usage().local_cache_hits,
        2,
        "both model calls answered locally"
    );
    assert_eq!(second.text(), "The sum is 42");
}

fn similar_calc() -> Agent {
    use std::time::Duration;
    use troupekit_core::redact::RedactConfig;
    use troupekit_providers::CacheMode;
    Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .tool(add_tool())
        .record(RedactConfig::default())
        .cache_mode(CacheMode::Local)
        .cache_ttl(Duration::from_secs(600))
        .cache_similar(0.8)
}

#[tokio::test]
async fn similar_cache_from_the_builder_answers_a_reworded_run() {
    use troupekit_context::embed::HashingEmbedder;
    let built = similar_calc()
        .cache_embedder(Arc::new(HashingEmbedder::new(256)))
        .build()
        .await
        .unwrap();
    let first = built.run_with("What is 2 + 40?").await.unwrap();
    let second = built.run_with("What is 2 + 40 please?").await.unwrap();
    assert_eq!(first.usage().local_cache_hits, 0);
    assert_eq!(
        second.usage().local_cache_hits,
        1,
        "the tool call goes to the model, the answer comes from the cache"
    );
    assert_eq!(second.text(), "The sum is 42");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn similar_cache_on_sqlite_storage_answers_after_a_rebuild() {
    use troupekit::Storage;
    use troupekit_context::embed::HashingEmbedder;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.db");
    let first = similar_calc()
        .checkpoints(Storage::sqlite(&path))
        .cache_embedder(Arc::new(HashingEmbedder::new(256)))
        .build()
        .await
        .unwrap();
    let fresh = first.run_with("What is 2 + 40?").await.unwrap();
    assert_eq!(fresh.usage().local_cache_hits, 0);
    drop(first);
    let second = similar_calc()
        .checkpoints(Storage::sqlite(&path))
        .cache_embedder(Arc::new(HashingEmbedder::new(256)))
        .build()
        .await
        .unwrap();
    let near = second.run_with("What is 2 + 40 please?").await.unwrap();
    assert_eq!(
        near.usage().local_cache_hits,
        1,
        "the vectors outlive the first build"
    );
    assert_eq!(near.text(), "The sum is 42");
}

#[tokio::test]
async fn similar_cache_with_no_user_or_scope_key_builds_with_a_warning() {
    use troupekit_context::embed::HashingEmbedder;
    let built = similar_calc()
        .cache_embedder(Arc::new(HashingEmbedder::new(256)))
        .build()
        .await
        .unwrap();
    let warnings = built.warnings();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("cache.match") && warnings[0].contains("shared across users"),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn a_user_key_removes_the_shared_cache_warning() {
    use troupekit_agent::{Limits, PeriodLimit};
    use troupekit_context::embed::HashingEmbedder;
    let built = similar_calc()
        .cache_embedder(Arc::new(HashingEmbedder::new(256)))
        .limits(Limits {
            user: Some(PeriodLimit {
                key: "user:ada".into(),
                max_usd_micros: 1_000_000,
            }),
            ..Limits::default()
        })
        .build()
        .await
        .unwrap();
    assert!(built.warnings().is_empty(), "{:?}", built.warnings());
}

#[tokio::test]
async fn similar_cache_without_an_embedder_fails_build() {
    let err = similar_calc().build().await.unwrap_err();
    assert!(err.to_string().contains("cache.match"), "{err}");
}

#[tokio::test]
async fn a_sub_second_cache_ttl_fails_build() {
    use std::time::Duration;
    let err = Agent::new("calc")
        .instructions("Use the add tool.")
        .model("fake/m")
        .model_client(calc_model())
        .cache_ttl(Duration::from_millis(1500))
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("cache_ttl"), "{err}");
}
