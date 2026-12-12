use crate::common::*;
use troupekit::{Agent, KitError};
use troupekit_core::error::ProviderErrorKind;

fn calc() -> Agent {
    Agent::new("calc").instructions("Add numbers.")
}

#[tokio::test]
async fn unknown_model_fails_at_build_with_known_list() {
    let err = calc()
        .model("openai/gpt-4.1-mini")
        .api_key(secret("k"))
        .transport(scripted())
        .build()
        .await
        .unwrap_err();
    assert!(matches!(err, KitError::Catalog { .. }), "{err}");
    let text = err.to_string();
    assert!(text.starts_with("agent `calc`: "), "{text}");
    assert!(text.contains("openai/gpt-4.1-mini"), "{text}");
    assert!(
        text.ends_with("known models for openai: gpt-6.2-sol, gpt-6.1-terra, gpt-6-luna"),
        "{text}"
    );
}

#[tokio::test]
async fn unknown_vendor_fails_at_build() {
    let err = calc()
        .model("nobody/x")
        .transport(scripted())
        .build()
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(matches!(err, KitError::Catalog { .. }), "{text}");
    assert!(text.contains("unknown vendor: nobody"), "{text}");
    assert!(text.contains("known vendors: "), "{text}");
    assert!(text.contains("openai"), "{text}");
}

#[tokio::test]
async fn missing_key_names_env_var_not_value() {
    let err = calc()
        .model("openai/gpt-6-luna")
        .api_key_env("TROUPEKIT_KIT_TEST_NEVER_SET")
        .transport(scripted())
        .build()
        .await
        .unwrap_err();
    assert!(
        matches!(err, KitError::MissingKey { ref vendor, ref env }
            if vendor == "openai" && env == "TROUPEKIT_KIT_TEST_NEVER_SET"),
        "{err}"
    );
    assert_eq!(
        err.to_string(),
        "vendor `openai` needs an API key: set TROUPEKIT_KIT_TEST_NEVER_SET or call .api_key(..)"
    );
}

#[tokio::test]
async fn api_key_override_beats_env() {
    let transport = scripted();
    let text = calc()
        .model("openai/gpt-6-luna")
        .api_key_env("TROUPEKIT_KIT_TEST_NEVER_SET")
        .api_key(secret("override-key"))
        .transport(transport.clone())
        .run("hi")
        .await
        .unwrap();
    assert_eq!(text, "Hi there");
    assert_eq!(
        transport.sent()[0].header("authorization"),
        Some("Bearer override-key")
    );
}

#[tokio::test]
async fn catalog_model_over_scripted_transport_needs_no_network() {
    let transport = scripted();
    let outcome = calc()
        .model("openai/gpt-6-luna")
        .api_key(secret("k"))
        .transport(transport.clone())
        .run_with("hi")
        .await
        .unwrap();
    assert_eq!(outcome.text(), "Hi there");
    assert!(outcome.usage().cost_usd_micros > 0);
    assert_eq!(
        transport.sent()[0].url,
        "https://api.openai.com/v1/chat/completions"
    );
}

#[tokio::test]
async fn open_models_vendor_accepts_any_id_at_free_price() {
    let transport = scripted();
    let outcome = calc()
        .model("ollama/qwen3:8b")
        .transport(transport.clone())
        .run_with("hi")
        .await
        .unwrap();
    assert_eq!(outcome.text(), "Hi there");
    assert_eq!(outcome.usage().cost_usd_micros, 0);
    assert_eq!(transport.sent()[0].header("authorization"), None);
}

#[tokio::test]
async fn alias_selector_needs_model_client() {
    let err = calc().model("fast").build().await.unwrap_err();
    assert_eq!(
        err.to_string(),
        "agent `calc`: model alias `fast` needs .model_client(..)"
    );
    let text = calc()
        .model("fast")
        .model_client(echo_model())
        .run("hi")
        .await
        .unwrap();
    assert_eq!(text, "Hello! You said: hi");
}

#[tokio::test]
async fn key_never_appears_in_debug_or_errors() {
    let key = "sk-test-secret-value-9731";
    let agent = calc()
        .model("openai/gpt-4.1-mini")
        .api_key(secret(key))
        .transport(scripted());
    assert!(!format!("{agent:?}").contains(key));
    let err = agent.build().await.unwrap_err();
    assert!(!err.to_string().contains(key));
    assert!(!format!("{err:?}").contains(key));
    let built = calc()
        .model("openai/gpt-6-luna")
        .api_key(secret(key))
        .transport(scripted())
        .build()
        .await
        .unwrap();
    assert!(!format!("{built:?}").contains(key));
    let failed = calc()
        .model("fake/m")
        .api_key(secret(key))
        .model_client(failing_model(ProviderErrorKind::Auth))
        .run("hi")
        .await
        .unwrap_err();
    assert!(!failed.to_string().contains(key));
}

fn responses_sse(events: &[serde_json::Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn responses_usage(input: u64, output: u64) -> serde_json::Value {
    serde_json::json!({"input_tokens": input, "output_tokens": output,
        "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0}})
}

fn vault_call_item() -> serde_json::Value {
    serde_json::json!({"type": "function_call", "id": "fc_1", "call_id": "call_1",
        "name": "add", "arguments": "{\"a\":2,\"b\":40}", "status": "completed"})
}

fn sol_replies() -> Vec<troupekit_providers::transport::Scripted> {
    use serde_json::json;
    use troupekit_providers::transport::Scripted;
    let answer = json!({"type": "message", "id": "msg_1", "role": "assistant",
        "status": "completed",
        "content": [{"type": "output_text", "text": "The sum is 42", "annotations": []}]});
    let call = responses_sse(&[
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                        "name": "add", "arguments": "", "status": "in_progress"}}),
        json!({"type": "response.function_call_arguments.delta", "output_index": 0,
               "delta": "{\"a\":2,\"b\":40}"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": vault_call_item()}),
        json!({"type": "response.completed",
               "response": {"status": "completed", "usage": responses_usage(100, 20)}}),
    ]);
    let text = responses_sse(&[
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "The sum is 42"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": answer}),
        json!({"type": "response.completed",
               "response": {"status": "completed", "usage": responses_usage(150, 10)}}),
    ]);
    vec![Scripted::body(200, call), Scripted::body(200, text)]
}

#[tokio::test]
async fn sol_runs_a_streamed_tool_call_over_the_responses_api_and_bills_both_calls() {
    use std::sync::Arc;
    use troupekit_providers::transport::ScriptedTransport;
    {
        let transport = Arc::new(ScriptedTransport::new(sol_replies()));
        let outcome = calc()
            .model("openai/gpt-6.2-sol")
            .api_key(secret("k"))
            .tool(add_tool())
            .transport(transport.clone())
            .run_with("What is 2 + 40?")
            .await
            .unwrap();
        assert_eq!(outcome.text(), "The sum is 42");
        let sent = transport.sent();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].url.ends_with("/responses"), "{}", sent[0].url);
        let first: serde_json::Value =
            serde_json::from_slice(sent[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(first["tools"][0]["name"], "add");
        let second: serde_json::Value =
            serde_json::from_slice(sent[1].body.as_deref().unwrap()).unwrap();
        let kinds: Vec<&str> = second["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["type"].as_str())
            .collect();
        assert_eq!(kinds, ["function_call", "function_call_output"]);
        let usage = outcome.usage();
        assert_eq!((usage.input_tokens, usage.output_tokens), (250, 30));
        assert_eq!(usage.cost_usd_micros, 800);
    }
}

#[tokio::test]
async fn a_price_billing_cannot_bound_fails_at_build() {
    let bad = troupekit_providers::Price {
        cache_read_usd_micros_per_mtok: Some(9),
        input_usd_micros_per_mtok: 1,
        ..troupekit_providers::Price::FREE
    };
    let err = calc()
        .model("fast")
        .model_client(echo_model())
        .price(bad)
        .build()
        .await
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(err, KitError::Config { .. }), "{err}");
    assert!(err.to_string().contains("cache read"), "{err}");
}
