use crate::common;

use common::*;
use serde_json::json;
use troupekit_core::error::ProviderErrorKind;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};
use troupekit_providers::request::{CompletionRequest, Delta, StopReason};
use troupekit_providers::wire::{
    Decoder, MaxTokensField, Protocol, Quirks, ReasoningEffort, SchemaMode, decode_body, encode,
};
use troupekit_providers::{BUILTIN_CATALOG, Catalog, CatalogError};

fn openai_quirks() -> Quirks {
    Quirks {
        max_tokens_field: MaxTokensField::MaxCompletionTokens,
        temperature: false,
        ..Quirks::default()
    }
}

#[test]
fn encodes_the_golden_request() {
    let body = encode(
        Protocol::OpenAi,
        &openai_quirks(),
        "gpt-6.2-sol",
        &rich_request(),
        false,
    )
    .unwrap();
    assert_eq!(body, golden("openai_request.json"));
}

const CUSTOM_CATALOG: &str = r#"
[[vendor]]
id = "acme"
name = "Acme"
protocol = "openai"
base_url = "https://api.acme.test/v1"
auth = "bearer"
price_source = "https://acme.test/pricing"

[[vendor.model]]
id = "thinker"
context_window = 1000
input_usd_micros_per_mtok = 1
output_usd_micros_per_mtok = 1
price_verified = true
tools_reasoning_effort = "low"

[[vendor.model]]
id = "plain"
context_window = 1000
input_usd_micros_per_mtok = 1
output_usd_micros_per_mtok = 1
price_verified = true
"#;

fn tool_free() -> CompletionRequest {
    let mut plain = rich_request();
    plain.tools.clear();
    plain
}

fn body_for(
    catalog: &Catalog,
    vendor: &str,
    model: &str,
    req: &CompletionRequest,
) -> serde_json::Value {
    let endpoint = catalog.vendor(vendor).unwrap().endpoint_for(model);
    encode(endpoint.protocol, &endpoint.quirks, model, req, false).unwrap()
}

#[test]
fn builtin_luna_tool_requests_turn_reasoning_off() {
    let catalog = Catalog::load(BUILTIN_CATALOG).unwrap();
    let with_tools = body_for(&catalog, "openai", "gpt-6-luna", &rich_request());
    assert_eq!(with_tools["reasoning_effort"], json!("none"));
    let without = body_for(&catalog, "openai", "gpt-6-luna", &tool_free());
    assert!(without.get("reasoning_effort").is_none());
    for model in ["gpt-6.1-terra", "gpt-6.2-sol"] {
        let body = body_for(&catalog, "openai", model, &rich_request());
        assert!(body.get("reasoning_effort").is_none(), "{model}");
    }
}

#[test]
fn a_catalog_row_sets_the_tools_reasoning_effort() {
    let catalog = Catalog::load(CUSTOM_CATALOG).unwrap();
    let thinker = body_for(&catalog, "acme", "thinker", &rich_request());
    assert_eq!(thinker["reasoning_effort"], json!("low"));
    let plain = body_for(&catalog, "acme", "plain", &rich_request());
    assert!(plain.get("reasoning_effort").is_none());
    let unlisted = catalog.vendor("acme").unwrap().endpoint_for("unlisted");
    assert_eq!(
        unlisted.quirks,
        catalog.vendor("acme").unwrap().endpoint().quirks
    );
}

#[test]
fn an_unknown_reasoning_effort_is_refused_at_load() {
    let bad = CUSTOM_CATALOG.replace("\"low\"", "\"extreme\"");
    assert!(matches!(Catalog::load(&bad), Err(CatalogError::Parse(_))));
}

#[test]
fn compatible_vendors_honour_the_tools_reasoning_effort() {
    let quirks = Quirks {
        tools_reasoning_effort: Some(ReasoningEffort::Minimal),
        ..Quirks::default()
    };
    let body = encode(
        Protocol::OpenAiCompatible,
        &quirks,
        "m",
        &rich_request(),
        false,
    )
    .unwrap();
    assert_eq!(body["reasoning_effort"], json!("minimal"));
    let none = encode(
        Protocol::OpenAiCompatible,
        &Quirks::default(),
        "m",
        &rich_request(),
        false,
    )
    .unwrap();
    assert!(none.get("reasoning_effort").is_none());
}

#[test]
fn encode_does_not_depend_on_the_model_name() {
    let quirks = Quirks {
        tools_reasoning_effort: Some(ReasoningEffort::None),
        ..openai_quirks()
    };
    let mut a = encode(
        Protocol::OpenAi,
        &quirks,
        "gpt-6-luna",
        &rich_request(),
        false,
    )
    .unwrap();
    let mut b = encode(
        Protocol::OpenAi,
        &quirks,
        "other-model",
        &rich_request(),
        false,
    )
    .unwrap();
    assert_eq!(a["model"], json!("gpt-6-luna"));
    a["model"] = json!("m");
    b["model"] = json!("m");
    assert_eq!(a, b);
    let sans = encode(
        Protocol::OpenAi,
        &openai_quirks(),
        "gpt-6-luna",
        &rich_request(),
        false,
    )
    .unwrap();
    assert!(sans.get("reasoning_effort").is_none());
}

#[test]
fn compatible_vendors_follow_their_quirks() {
    let req = rich_request();
    let plain = Quirks {
        output_schema: SchemaMode::Unsupported,
        stream_usage: false,
        ..Quirks::default()
    };
    let body = encode(Protocol::OpenAiCompatible, &plain, "m", &req, true).unwrap();
    assert_eq!(body["max_tokens"], json!(1024));
    assert!(body.get("max_completion_tokens").is_none());
    assert!(body.get("response_format").is_none());
    assert_eq!(body["temperature"], json!(0.5));
    assert_eq!(body["stream"], json!(true));
    assert!(body.get("stream_options").is_none());
    let json_mode = Quirks {
        output_schema: SchemaMode::JsonObject,
        ..Quirks::default()
    };
    let body = encode(Protocol::OpenAiCompatible, &json_mode, "m", &req, true).unwrap();
    assert_eq!(body["response_format"], json!({"type": "json_object"}));
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
}

#[test]
fn text_only_user_turns_are_plain_strings() {
    let body = encode(
        Protocol::OpenAiCompatible,
        &Quirks::default(),
        "m",
        &CompletionRequest::user("hi", 5),
        false,
    )
    .unwrap();
    assert_eq!(body["messages"], json!([{"role": "user", "content": "hi"}]));
}

#[test]
fn rejects_parts_the_wire_cannot_carry() {
    let mut req = CompletionRequest::user("go", 10);
    req.messages.push(
        Message::new(
            Role::Tool,
            vec![
                result("a"),
                ContentPart::Text {
                    text: "note".into(),
                },
            ],
        )
        .unwrap(),
    );
    let err = encode(Protocol::OpenAi, &Quirks::default(), "m", &req, false).unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::BadRequest);
}

#[test]
fn unary_and_stream_fold_to_the_same_reply() {
    let unary = fold_all(&decode_body(Protocol::OpenAi, &golden("openai_reply.json")).unwrap());
    let (deltas, streamed) = stream_deltas(Protocol::OpenAi, &golden_text("openai_stream.sse"));
    assert_eq!(unary, expected_reply(Protocol::OpenAi, "toolu_1"));
    assert_eq!(streamed, unary);
    assert!(deltas.contains(&Delta::TextDelta { text: "5k.".into() }));
}

#[test]
fn a_tool_call_id_repeated_in_every_fragment_starts_once() {
    let mut decoder = Decoder::new(Protocol::OpenAiCompatible);
    let chunk = |args: &str| json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"calendar","arguments":args}}]}}]});
    let mut deltas = decoder.event(&chunk("{\"days\":")).unwrap();
    deltas.extend(decoder.event(&chunk("3}")).unwrap());
    deltas.extend(
        decoder
            .event(&json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}))
            .unwrap(),
    );
    let reply = fold_all(&deltas);
    assert_eq!(reply.message.tool_calls().count(), 1);
    assert_eq!(reply.stop, StopReason::ToolUse);
}

#[test]
fn maps_errors_and_finish_reasons() {
    let mut decoder = Decoder::new(Protocol::OpenAi);
    let err = decoder
        .event(&json!({"error":{"message":"quota","code":429}}))
        .unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (ProviderErrorKind::RateLimited, "quota")
    );
    assert_eq!(
        decode_body(Protocol::OpenAi, &json!({"choices":[]}))
            .unwrap_err()
            .kind,
        ProviderErrorKind::Decode
    );
    let table = [
        ("stop", StopReason::EndTurn),
        ("length", StopReason::MaxTokens),
        ("content_filter", StopReason::Refusal),
        ("weird", StopReason::Other("weird".into())),
    ];
    for (wire, want) in table {
        let body = json!({"choices":[{"message":{"content":"x"},"finish_reason":wire}]});
        assert_eq!(
            fold_all(&decode_body(Protocol::OpenAi, &body).unwrap()).stop,
            want,
            "{wire}"
        );
    }
}

/// GPT-6.2 Sol list prices: $2 in, $10 out, cached reads at 0.05x and
/// cache writes at 1.25x of the input price.
fn sol() -> troupekit_providers::catalog::Price {
    troupekit_providers::catalog::Price {
        input_usd_micros_per_mtok: 2_000_000,
        output_usd_micros_per_mtok: 10_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: Some(100_000),
        cache_write_usd_micros_per_mtok: Some(2_500_000.into()),
    }
}

#[test]
fn cached_and_written_prompt_tokens_are_reported_and_charged_apart() {
    let body = json!({"id": "c", "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 3_000_000, "completion_tokens": 0,
            "prompt_tokens_details": {"cached_tokens": 1_000_000, "cache_write_tokens": 1_000_000}}});
    let reply = fold_all(&decode_body(Protocol::OpenAi, &body).unwrap());
    assert_eq!(reply.usage.input_tokens, 3_000_000);
    assert_eq!(reply.usage.cache_read_tokens, 1_000_000);
    assert_eq!(reply.usage.cache_write_tokens, 1_000_000);
    assert_eq!(
        sol().reply_cost_usd_micros(&reply),
        2_000_000 + 100_000 + 2_500_000
    );
}

#[test]
fn streamed_usage_carries_the_cached_count() {
    let last = json!({"id": "c", "choices": [], "usage": {"prompt_tokens": 12, "completion_tokens": 30,
        "prompt_tokens_details": {"cached_tokens": 8}}});
    let deltas = Decoder::new(Protocol::OpenAi).event(&last).unwrap();
    assert!(deltas.contains(&Delta::Usage {
        input_tokens: Some(12),
        output_tokens: Some(30),
        cache_read_tokens: Some(8),
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
    }));
}

#[test]
fn reasoning_parts_are_never_sent_to_openai() {
    let mut req = CompletionRequest::user("go", 10);
    req.messages.push(
        Message::new(
            Role::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: "t".into(),
                    block: json!({"type": "thinking", "thinking": "t", "signature": "s"}),
                },
                ContentPart::Text { text: "ok".into() },
            ],
        )
        .unwrap(),
    );
    req.messages.push(Message::text(Role::User, "and?"));
    let body = encode(
        Protocol::OpenAi,
        &openai_quirks(),
        "gpt-6.2-sol",
        &req,
        false,
    )
    .unwrap();
    assert_eq!(body["messages"][1]["content"], "ok");
}

#[test]
fn request_sends_a_stable_prompt_cache_key_without_user_text() {
    use troupekit_providers::CacheMode;
    let quirks = Quirks {
        prompt_cache_key: true,
        ..openai_quirks()
    };
    let key_of = |scope: Option<&str>, model: &str, mode: Option<CacheMode>, quirks: &Quirks| {
        let mut req = rich_request();
        req.cache_scope = scope.map(str::to_string);
        req.cache = mode;
        encode(Protocol::OpenAi, quirks, model, &req, false).unwrap()["prompt_cache_key"].clone()
    };
    let key = key_of(Some("coach"), "gpt-6.2-sol", None, &quirks);
    let text = key.as_str().unwrap();
    assert_eq!(text.len(), 16);
    assert!(text.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(!text.contains("coach") && !text.contains("Plan"));
    assert_eq!(
        key,
        key_of(Some("coach"), "gpt-6.2-sol", Some(CacheMode::Both), &quirks)
    );
    assert_ne!(key, key_of(Some("writer"), "gpt-6.2-sol", None, &quirks));
    assert_ne!(key, key_of(Some("coach"), "gpt-6.1-terra", None, &quirks));
    assert!(key_of(Some("coach"), "m", Some(CacheMode::Off), &quirks).is_null());
    assert!(key_of(Some("coach"), "m", Some(CacheMode::Local), &quirks).is_null());
    assert!(key_of(None, "m", None, &quirks).is_null());
    assert!(
        key_of(Some("coach"), "m", None, &openai_quirks()).is_null(),
        "quirk off"
    );
}

#[test]
fn the_prompt_cache_key_is_fnv_1a_of_scope_and_model() {
    let mut req = rich_request();
    req.cache_scope = Some("a".into());
    let quirks = Quirks {
        prompt_cache_key: true,
        ..openai_quirks()
    };
    let body = encode(Protocol::OpenAi, &quirks, "b", &req, false).unwrap();
    assert_eq!(body["prompt_cache_key"], "e5d29919042666b2");
}

#[test]
fn a_url_image_becomes_an_image_url_part() {
    let mut req = CompletionRequest::user("describe it", 10);
    req.messages[0].parts.push(ContentPart::Image {
        media_type: "image/jpeg".into(),
        source: MediaSource::Url {
            url: "https://x.test/a.jpg".into(),
        },
    });
    let body = encode(
        Protocol::OpenAi,
        &openai_quirks(),
        "gpt-6.2-sol",
        &req,
        false,
    )
    .unwrap();
    assert_eq!(
        body["messages"][0]["content"][1],
        json!({"type": "image_url", "image_url": {"url": "https://x.test/a.jpg"}})
    );
}
