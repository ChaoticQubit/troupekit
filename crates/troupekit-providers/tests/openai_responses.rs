use crate::common;

use common::*;
use serde_json::{Value, json};
use troupekit_core::error::ProviderErrorKind;
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};
use troupekit_providers::model::{Endpoint, Model};
use troupekit_providers::request::{CompletionRequest, CompletionResponse, Delta, StopReason};
use troupekit_providers::transport::Scripted;
use troupekit_providers::wire::{
    AuthStyle, Decoder, Protocol, Quirks, ReasoningEffort, SchemaMode, decode_body, encode,
};
use troupekit_providers::{Catalog, CatalogError};

const MODEL: &str = "gpt-6.2-sol";

fn enc(req: &CompletionRequest, quirks: &Quirks, stream: bool) -> Value {
    encode(Protocol::OpenAiResponses, quirks, MODEL, req, stream).unwrap()
}

fn plain(req: &CompletionRequest) -> Value {
    enc(req, &Quirks::default(), false)
}

fn user_text(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "input_text", "text": text}]})
}

fn reasoning_block() -> Value {
    json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "enc=="})
}

#[test]
fn text_request_golden() {
    let body = plain(&CompletionRequest::user("hi", 64));
    assert_eq!(
        body,
        json!({
            "model": MODEL,
            "input": [user_text("hi")],
            "max_output_tokens": 64,
            "store": false,
            "include": ["reasoning.encrypted_content"],
        })
    );
}

#[test]
fn system_text_leads_the_input_as_a_developer_message() {
    let mut req = CompletionRequest::user("hi", 64);
    req.system = Some("Be terse.".into());
    req.messages
        .insert(0, Message::text(Role::System, "Answer in French."));
    let body = plain(&req);
    assert_eq!(
        body["input"],
        json!([
            {"role": "developer", "content": "Be terse.\n\nAnswer in French."},
            user_text("hi"),
        ])
    );
    assert!(body.get("instructions").is_none());
}

#[test]
fn a_vendor_without_the_developer_role_gets_system_text_as_a_system_message() {
    let mut req = CompletionRequest::user("hi", 64);
    req.system = Some("Be terse.".into());
    let local = Quirks {
        developer_role: false,
        ..Quirks::default()
    };
    assert_eq!(
        enc(&req, &local, false)["input"][0],
        json!({"role": "system", "content": "Be terse."})
    );
    assert_eq!(plain(&req)["input"][0]["role"], json!("developer"));
}

#[test]
fn the_catalog_sends_developer_to_openai_and_system_to_compatible_servers() {
    let catalog = Catalog::load(CATALOG).unwrap();
    let local = catalog.vendor("local").unwrap().endpoint_for("m");
    assert_eq!(local.protocol, Protocol::OpenAiResponses);
    assert!(!local.quirks.developer_role);
    let acme = catalog.vendor("acme").unwrap();
    assert!(acme.endpoint_for("resp").quirks.developer_role);
    let builtin = Catalog::load(troupekit_providers::BUILTIN_CATALOG).unwrap();
    let openai = builtin.vendor("openai").unwrap();
    assert!(openai.endpoint_for("gpt-6.2-sol").quirks.developer_role);
}

#[test]
fn sol_and_terra_use_the_responses_api_and_luna_stays_on_chat() {
    let catalog = Catalog::load(troupekit_providers::BUILTIN_CATALOG).unwrap();
    let openai = catalog.vendor("openai").unwrap();
    for model in ["gpt-6.2-sol", "gpt-6.1-terra"] {
        let endpoint = openai.endpoint_for(model);
        assert_eq!(endpoint.protocol, Protocol::OpenAiResponses, "{model}");
        assert_eq!(endpoint.quirks.tools_reasoning_effort, None, "{model}");
    }
    let luna = openai.endpoint_for("gpt-6-luna");
    assert_eq!(luna.protocol, Protocol::OpenAi);
    assert_eq!(
        luna.quirks.tools_reasoning_effort,
        Some(ReasoningEffort::None)
    );
}

#[test]
fn images_become_input_image_parts() {
    let mut req = CompletionRequest::user("look", 64);
    req.messages = vec![
        Message::new(
            Role::User,
            vec![
                ContentPart::Text {
                    text: "look".into(),
                },
                ContentPart::Image {
                    media_type: "image/png".into(),
                    source: MediaSource::Base64 {
                        data: "aGk=".into(),
                    },
                },
                ContentPart::Image {
                    media_type: "image/jpeg".into(),
                    source: MediaSource::Url {
                        url: "https://x.test/a.jpg".into(),
                    },
                },
            ],
        )
        .unwrap(),
    ];
    assert_eq!(
        plain(&req)["input"],
        json!([{"role": "user", "content": [
            {"type": "input_text", "text": "look"},
            {"type": "input_image", "image_url": "data:image/png;base64,aGk="},
            {"type": "input_image", "image_url": "https://x.test/a.jpg"},
        ]}])
    );
}

#[test]
fn tools_are_flat_function_definitions() {
    let body = plain(&rich_request());
    assert_eq!(
        body["tools"],
        json!([{
            "type": "function",
            "name": "calendar",
            "description": "Reads free slots",
            "parameters": {"type":"object","properties":{"days":{"type":"integer"}},"required":["days"]},
        }])
    );
    assert!(body.get("tool_choice").is_none());
    assert!(
        plain(&CompletionRequest::user("hi", 8))
            .get("tools")
            .is_none()
    );
}

#[test]
fn tool_round_trip_replays_reasoning_call_and_output() {
    let mut req = CompletionRequest::user("Plan my week", 512);
    req.messages.push(
        Message::new(
            Role::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: String::new(),
                    block: reasoning_block(),
                },
                ContentPart::Reasoning {
                    text: "x".into(),
                    block: json!({"type": "thinking", "thinking": "x", "signature": "s"}),
                },
                ContentPart::Text {
                    text: "Checking.".into(),
                },
                call("call_1", "calendar"),
                call("call_2", "weather"),
            ],
        )
        .unwrap(),
    );
    req.messages
        .push(Message::new(Role::Tool, vec![result("call_1"), result("call_2")]).unwrap());
    let body = plain(&req);
    assert_eq!(
        body["input"],
        json!([
            user_text("Plan my week"),
            reasoning_block(),
            {"role": "assistant", "content": [{"type": "output_text", "text": "Checking."}]},
            {"type": "function_call", "call_id": "call_1", "name": "calendar", "arguments": "{\"days\":7}"},
            {"type": "function_call", "call_id": "call_2", "name": "weather", "arguments": "{\"days\":7}"},
            {"type": "function_call_output", "call_id": "call_1", "output": "free: mon, wed"},
            {"type": "function_call_output", "call_id": "call_2", "output": "free: mon, wed"},
        ])
    );
}

#[test]
fn reasoning_after_text_keeps_part_order() {
    let mut req = CompletionRequest::user("go", 64);
    req.messages.push(
        Message::new(
            Role::Assistant,
            vec![
                ContentPart::Text { text: "a".into() },
                call("c", "t"),
                ContentPart::Text { text: "b".into() },
            ],
        )
        .unwrap(),
    );
    let items = plain(&req)["input"].as_array().unwrap().clone();
    assert_eq!(items.len(), 4);
    assert_eq!(items[1]["content"][0]["text"], "a");
    assert_eq!(items[2]["type"], "function_call");
    assert_eq!(items[3]["content"][0]["text"], "b");
}

#[test]
fn output_schema_goes_to_text_format() {
    let mut req = CompletionRequest::user("hi", 64);
    let schema = json!({"type": "object", "properties": {"plan": {"type": "string"}}});
    req.output_schema = Some(schema.clone());
    assert_eq!(
        plain(&req)["text"],
        json!({"format": {"type": "json_schema", "name": "output", "schema": schema}})
    );
    let object = Quirks {
        output_schema: SchemaMode::JsonObject,
        ..Quirks::default()
    };
    assert_eq!(
        enc(&req, &object, false)["text"],
        json!({"format": {"type": "json_object"}})
    );
    let none = Quirks {
        output_schema: SchemaMode::Unsupported,
        ..Quirks::default()
    };
    assert!(enc(&req, &none, false).get("text").is_none());
    assert!(
        plain(&CompletionRequest::user("hi", 8))
            .get("text")
            .is_none()
    );
}

#[test]
fn store_follows_the_quirk() {
    let req = CompletionRequest::user("hi", 64);
    assert!(!Quirks::default().store);
    assert_eq!(plain(&req)["store"], json!(false));
    let on = Quirks {
        store: true,
        ..Quirks::default()
    };
    assert_eq!(enc(&req, &on, false)["store"], json!(true));
}

#[test]
fn cache_key_follows_the_quirk_and_the_request() {
    let mut req = CompletionRequest::user("hi", 64);
    req.cache_scope = Some("agent-1".into());
    let on = Quirks {
        prompt_cache_key: true,
        ..Quirks::default()
    };
    let key = enc(&req, &on, false)["prompt_cache_key"].clone();
    let chat = encode(Protocol::OpenAi, &on, MODEL, &req, false).unwrap();
    assert_eq!(key, chat["prompt_cache_key"]);
    assert_eq!(key.as_str().unwrap().len(), 16);
    assert!(plain(&req).get("prompt_cache_key").is_none());
    req.cache = Some(troupekit_providers::CacheMode::Off);
    assert!(enc(&req, &on, false).get("prompt_cache_key").is_none());
}

#[test]
fn temperature_stream_and_effort_follow_the_quirks() {
    let mut req = CompletionRequest::user("hi", 64);
    req.temperature = Some(0.5);
    assert_eq!(plain(&req)["temperature"], json!(0.5));
    let off = Quirks {
        temperature: false,
        ..Quirks::default()
    };
    assert!(enc(&req, &off, false).get("temperature").is_none());
    let streamed = enc(&req, &off, true);
    assert_eq!(streamed["stream"], json!(true));
    assert!(streamed.get("stream_options").is_none());
    assert!(enc(&req, &off, false).get("stream").is_none());
    let effort = Quirks {
        tools_reasoning_effort: Some(ReasoningEffort::None),
        ..Quirks::default()
    };
    let body = enc(&rich_request(), &effort, false);
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("reasoning").is_none());
}

#[test]
fn parts_the_wire_cannot_carry_are_refused() {
    let image = || ContentPart::Image {
        media_type: "image/png".into(),
        source: MediaSource::Base64 {
            data: "aGk=".into(),
        },
    };
    let raw = |role, parts| Message { role, parts };
    let cases: Vec<Message> = vec![
        raw(Role::Assistant, vec![image()]),
        raw(Role::User, vec![call("c", "t")]),
        raw(Role::User, vec![result("c")]),
        raw(
            Role::Tool,
            vec![ContentPart::Text {
                text: "loose".into(),
            }],
        ),
        raw(Role::Assistant, vec![result("c")]),
        raw(Role::Tool, vec![image()]),
    ];
    for m in cases {
        let mut req = CompletionRequest::user("hi", 64);
        req.messages.push(m.clone());
        let err = encode(
            Protocol::OpenAiResponses,
            &Quirks::default(),
            MODEL,
            &req,
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::BadRequest, "{m:?}");
    }
}

#[test]
fn requests_go_to_the_responses_url_with_bearer_auth() {
    let endpoint = Endpoint {
        protocol: Protocol::OpenAiResponses,
        base_url: "https://h.test/v1/".into(),
        auth: AuthStyle::Bearer,
        quirks: Quirks::default(),
    };
    let req = CompletionRequest::user("hi", 10);
    for stream in [false, true] {
        let r = endpoint
            .request(MODEL, test_key().as_ref(), &req, stream)
            .unwrap();
        assert_eq!(r.url, "https://h.test/v1/responses");
        assert_eq!(r.header("authorization"), Some("Bearer test-key-123"));
        assert_eq!(r.header("accept").is_some(), stream);
        let sent: Value = serde_json::from_slice(r.body.as_deref().unwrap()).unwrap();
        assert_eq!(sent["input"], json!([user_text("hi")]));
    }
}

const CATALOG: &str = r#"
[[vendor]]
id = "acme"
name = "Acme"
protocol = "openai"
base_url = "https://api.acme.test/v1"
auth = "bearer"
price_source = "https://acme.test/pricing"

[[vendor.model]]
id = "resp"
context_window = 1000
input_usd_micros_per_mtok = 1
output_usd_micros_per_mtok = 1
price_verified = true
api = "responses"
store = true

[[vendor.model]]
id = "chat"
context_window = 1000
input_usd_micros_per_mtok = 1
output_usd_micros_per_mtok = 1
price_verified = true
api = "chat_completions"

[[vendor.model]]
id = "plain"
context_window = 1000
input_usd_micros_per_mtok = 1
output_usd_micros_per_mtok = 1
price_verified = true

[[vendor]]
id = "local"
name = "Local"
protocol = "openai_compatible"
base_url = "http://localhost:1234/v1"
auth = "none"
open_models = true

[[vendor.model]]
id = "m"
context_window = 1000
input_usd_micros_per_mtok = 0
output_usd_micros_per_mtok = 0
price_verified = true
api = "responses"
"#;

#[test]
fn catalog_api_selects_the_protocol_and_store_merges() {
    let catalog = Catalog::load(CATALOG).unwrap();
    let acme = catalog.vendor("acme").unwrap();
    let resp = acme.endpoint_for("resp");
    assert_eq!(resp.protocol, Protocol::OpenAiResponses);
    assert!(resp.quirks.store);
    assert_eq!(acme.endpoint_for("chat").protocol, Protocol::OpenAi);
    assert!(!acme.endpoint_for("chat").quirks.store);
    let plain = acme.endpoint_for("plain");
    assert_eq!(plain.protocol, Protocol::OpenAi);
    assert_eq!(plain, acme.endpoint());
    assert_eq!(acme.endpoint_for("unlisted"), acme.endpoint());
    let local = catalog.vendor("local").unwrap();
    assert_eq!(local.endpoint_for("m").protocol, Protocol::OpenAiResponses);
    assert_eq!(
        local.endpoint_for("other").protocol,
        Protocol::OpenAiCompatible
    );
}

#[test]
fn catalog_refuses_api_and_store_where_they_cannot_apply() {
    for protocol in ["anthropic", "gemini", "openai_responses"] {
        let bad = CATALOG.replacen(
            "protocol = \"openai\"",
            &format!("protocol = \"{protocol}\""),
            1,
        );
        let err = Catalog::load(&bad).unwrap_err();
        assert!(
            matches!(&err, CatalogError::Invalid(m) if m.contains("api")),
            "{protocol}: {err}"
        );
    }
    let store_on_chat = CATALOG.replace("api = \"chat_completions\"", "store = true");
    let err = Catalog::load(&store_on_chat).unwrap_err();
    assert!(
        matches!(&err, CatalogError::Invalid(m) if m.contains("store")),
        "{err}"
    );
    let unknown = CATALOG.replace("\"chat_completions\"", "\"realtime\"");
    assert!(matches!(
        Catalog::load(&unknown),
        Err(CatalogError::Parse(_))
    ));
}

#[test]
fn catalog_refuses_tools_reasoning_effort_off_the_openai_chat_protocols() {
    let row = CATALOG.replace("store = true", "tools_reasoning_effort = \"low\"");
    let err = Catalog::load(&row).unwrap_err();
    assert!(
        matches!(&err, CatalogError::Invalid(m) if m.contains("tools_reasoning_effort")),
        "{err}"
    );
    assert!(Catalog::load(&row.replace("api = \"responses\"\n", "")).is_ok());
    for protocol in ["anthropic", "gemini", "openai_responses"] {
        let bad = row
            .replace("api = \"responses\"\n", "")
            .replace("api = \"chat_completions\"\n", "")
            .replacen(
                "protocol = \"openai\"",
                &format!("protocol = \"{protocol}\""),
                1,
            );
        let err = Catalog::load(&bad).unwrap_err();
        assert!(
            matches!(&err, CatalogError::Invalid(m) if m.contains("tools_reasoning_effort")),
            "{protocol}: {err}"
        );
        let vendor = CATALOG
            .replacen(
                "protocol = \"openai\"",
                &format!("protocol = \"{protocol}\""),
                1,
            )
            .replace("api = \"responses\"\n", "")
            .replace("api = \"chat_completions\"\n", "")
            .replace("store = true\n", "")
            .replacen(
                "[[vendor.model]]",
                "[vendor.quirks]\ntools_reasoning_effort = \"low\"\n\n[[vendor.model]]",
                1,
            );
        let err = Catalog::load(&vendor).unwrap_err();
        assert!(
            matches!(&err, CatalogError::Invalid(m) if m.contains("tools_reasoning_effort")),
            "{protocol} quirks: {err}"
        );
    }
}

#[test]
fn catalog_refuses_vendor_store_unless_the_responses_api_is_in_use() {
    let with_store = |catalog: &str| {
        catalog.replacen(
            "[[vendor.model]]",
            "[vendor.quirks]\nstore = true\n\n[[vendor.model]]",
            1,
        )
    };
    let no_responses = CATALOG
        .replace("api = \"responses\"\n", "")
        .replace("store = true\n", "");
    let err = Catalog::load(&with_store(&no_responses)).unwrap_err();
    assert!(
        matches!(&err, CatalogError::Invalid(m) if m.contains("store")),
        "{err}"
    );
    let a_row_on_responses = CATALOG.replace("store = true\n", "");
    assert!(Catalog::load(&with_store(&a_row_on_responses)).is_ok());
    let vendor_on_responses = no_responses
        .replace("api = \"chat_completions\"\n", "")
        .replacen(
            "protocol = \"openai\"",
            "protocol = \"openai_responses\"",
            1,
        );
    assert!(Catalog::load(&with_store(&vendor_on_responses)).is_ok());
}

#[tokio::test]
async fn connect_with_sends_the_catalog_row_over_the_wire() {
    use std::sync::Arc;
    use troupekit_providers::transport::{Scripted, ScriptedTransport};
    let catalog = Catalog::load(troupekit_providers::BUILTIN_CATALOG).unwrap();
    let transport = Arc::new(ScriptedTransport::new(vec![Scripted::body(
        200,
        golden_text("openai_reply.json"),
    )]));
    let model = catalog
        .connect_with("openai/gpt-6-luna", test_key(), transport.clone())
        .unwrap();
    model.complete(&rich_request()).await.unwrap();
    let sent = &transport.sent()[0];
    assert!(sent.url.ends_with("/chat/completions"));
    let body: Value = serde_json::from_slice(sent.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["reasoning_effort"], json!("none"));
}

const SOL_PRICE: &str = "openai/gpt-6.2-sol";

fn usage_json() -> Value {
    json!({
        "input_tokens": 12000,
        "output_tokens": 500,
        "output_tokens_details": {"reasoning_tokens": 300},
        "total_tokens": 12500,
        "input_tokens_details": {"cached_tokens": 4000, "cache_write_tokens": 7000,
            "cache_write_tokens_details": {"ttl_30m_tokens": 3000, "ttl_12h_tokens": 4000}},
    })
}

fn function_call_item() -> Value {
    json!({"type": "function_call", "id": "fc_1234xyz", "call_id": "call_1234xyz",
           "name": "get_weather", "arguments": "{\"location\":\"Paris, France\"}",
           "status": "completed"})
}

fn text_reply(text: &str) -> Value {
    json!({
        "id": "resp_1", "status": "completed", "error": null, "incomplete_details": null,
        "output": [{"type": "message", "id": "msg_123", "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "output_text", "text": text, "annotations": []}]}],
        "usage": usage_json(),
    })
}

fn fold(deltas: &[Delta]) -> CompletionResponse {
    fold_all(deltas)
}

fn unary(body: &Value) -> CompletionResponse {
    fold(&decode_body(Protocol::OpenAiResponses, body).unwrap())
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn streamed(events: &[Value]) -> CompletionResponse {
    let mut decoder = Decoder::new(Protocol::OpenAiResponses);
    let mut deltas = Vec::new();
    for e in events {
        deltas.extend(decoder.event(e).unwrap());
    }
    fold(&deltas)
}

fn text_events(text_parts: &[&str], terminal: Value) -> Vec<Value> {
    let full: String = text_parts.concat();
    let mut events = vec![
        json!({"type": "response.created", "response": {"status": "in_progress"}}),
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"id": "msg_123", "status": "in_progress", "type": "message",
                        "role": "assistant", "content": []}}),
        json!({"type": "response.content_part.added", "item_id": "msg_123",
               "output_index": 0, "content_index": 0,
               "part": {"type": "output_text", "text": "", "annotations": []}}),
    ];
    for t in text_parts {
        events.push(
            json!({"type": "response.output_text.delta", "item_id": "msg_123",
                           "output_index": 0, "content_index": 0, "delta": t}),
        );
    }
    events.push(
        json!({"type": "response.output_text.done", "item_id": "msg_123",
                       "output_index": 0, "content_index": 0, "text": full}),
    );
    events.push(
        json!({"type": "response.output_item.done", "output_index": 0,
                       "item": {"id": "msg_123", "status": "completed", "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": full}]}}),
    );
    events.push(terminal);
    events
}

fn completed() -> Value {
    json!({"type": "response.completed",
           "response": {"status": "completed", "usage": usage_json()}})
}

fn call_events() -> Vec<Value> {
    vec![
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "function_call", "id": "fc_1234xyz",
                        "call_id": "call_1234xyz", "name": "get_weather", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1234xyz",
               "output_index": 0, "delta": "{\""}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1234xyz",
               "output_index": 0, "delta": "location\":\"Paris, France\"}"}),
        json!({"type": "response.function_call_arguments.done", "item_id": "fc_1234xyz",
               "output_index": 0, "arguments": "{\"location\":\"Paris, France\"}"}),
        json!({"type": "response.output_item.done", "output_index": 0,
               "item": function_call_item()}),
        completed(),
    ]
}

fn sol_usage() -> Usage {
    Usage {
        input_tokens: 12000,
        output_tokens: 500,
        cache_read_tokens: 4000,
        cache_write_tokens: 7000,
        cache_write_1h_tokens: 4000,
        ..Default::default()
    }
}

#[test]
fn unary_text_reply_folds_to_text_usage_and_stop() {
    let reply = unary(&text_reply("Hello there"));
    assert_eq!(reply.message.text_content(), "Hello there");
    assert_eq!(reply.stop, StopReason::EndTurn);
    assert_eq!(reply.usage, sol_usage());
}

#[test]
fn unary_function_call_becomes_a_tool_call() {
    let body = json!({"status": "completed", "error": null,
                      "output": [function_call_item()], "usage": usage_json()});
    let reply = unary(&body);
    assert_eq!(
        reply.message.parts,
        vec![ContentPart::ToolCall {
            id: "call_1234xyz".into(),
            name: "get_weather".into(),
            arguments: json!({"location": "Paris, France"}),
        }]
    );
    assert_eq!(reply.stop, StopReason::ToolUse);
}

#[test]
fn unary_statuses_map_to_stop_reasons_and_errors() {
    let incomplete = |reason: Value| {
        json!({"status": "incomplete", "incomplete_details": {"reason": reason},
               "output": [], "usage": usage_json()})
    };
    for (reason, stop) in [
        ("max_output_tokens", StopReason::MaxTokens),
        ("content_filter", StopReason::Refusal),
        ("steered", StopReason::Other("steered".into())),
    ] {
        assert_eq!(unary(&incomplete(json!(reason))).stop, stop, "{reason}");
    }
    let failed = json!({"status": "failed", "output": [],
                        "error": {"code": "server_error", "message": "boom"}});
    let err = decode_body(Protocol::OpenAiResponses, &failed).unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (ProviderErrorKind::Server, "boom")
    );
    let limited = json!({"status": "failed", "output": [],
                         "error": {"code": "rate_limit_exceeded", "message": "slow"}});
    assert_eq!(
        decode_body(Protocol::OpenAiResponses, &limited)
            .unwrap_err()
            .kind,
        ProviderErrorKind::RateLimited
    );
    for status in ["in_progress", "queued", "cancelled"] {
        let body = json!({"status": status, "output": []});
        assert_eq!(
            decode_body(Protocol::OpenAiResponses, &body)
                .unwrap_err()
                .kind,
            ProviderErrorKind::Decode,
            "{status}"
        );
    }
    let no_status = json!({"output": [], "usage": usage_json()});
    assert!(decode_body(Protocol::OpenAiResponses, &no_status).is_err());
}

#[test]
fn a_reasoning_item_round_trips_into_the_next_request() {
    let item = json!({"type": "reasoning", "id": "rs_1", "summary": [],
                      "encrypted_content": "gAAAA-enc=="});
    let body = json!({"status": "completed", "error": null,
                      "output": [item, function_call_item()], "usage": usage_json()});
    let reply = unary(&body);
    assert_eq!(
        reply.message.parts[0],
        ContentPart::Reasoning {
            text: String::new(),
            block: item.clone()
        }
    );
    let mut req = CompletionRequest::user("weather?", 64);
    req.messages.push(reply.message);
    req.messages.push(
        Message::new(
            Role::Tool,
            vec![ContentPart::ToolResult {
                call_id: "call_1234xyz".into(),
                content: "sunny".into(),
                is_error: false,
            }],
        )
        .unwrap(),
    );
    assert_eq!(
        plain(&req)["input"],
        json!([
            user_text("weather?"),
            item,
            {"type": "function_call", "call_id": "call_1234xyz", "name": "get_weather",
             "arguments": "{\"location\":\"Paris, France\"}"},
            {"type": "function_call_output", "call_id": "call_1234xyz", "output": "sunny"},
        ])
    );
}

#[test]
fn a_text_stream_folds_like_the_unary_reply() {
    let events = text_events(&["Hel", "lo ", "there"], completed());
    let reply = streamed(&events);
    assert_eq!(reply.message.text_content(), "Hello there");
    assert_eq!(reply.stop, StopReason::EndTurn);
    assert_eq!(reply.usage, sol_usage());
    assert_eq!(reply, unary(&text_reply("Hello there")));
}

#[test]
fn a_function_call_stream_folds_like_the_unary_reply() {
    let reply = streamed(&call_events());
    assert_eq!(
        reply.message.parts,
        vec![ContentPart::ToolCall {
            id: "call_1234xyz".into(),
            name: "get_weather".into(),
            arguments: json!({"location": "Paris, France"}),
        }]
    );
    assert_eq!(reply.stop, StopReason::ToolUse);
    let body = json!({"status": "completed", "error": null,
                      "output": [function_call_item()], "usage": usage_json()});
    assert_eq!(reply, unary(&body));
}

#[test]
fn function_call_arguments_are_not_doubled_when_both_deltas_and_done_arrive() {
    let mut events = call_events();
    events.remove(4);
    let reply = streamed(&events);
    assert_eq!(
        reply.message.parts,
        vec![ContentPart::ToolCall {
            id: "call_1234xyz".into(),
            name: "get_weather".into(),
            arguments: json!({"location": "Paris, France"}),
        }]
    );
    let only_done = vec![events[0].clone(), events[3].clone(), events[4].clone()];
    assert_eq!(streamed(&only_done).message.parts, reply.message.parts);
}

#[test]
fn a_reasoning_item_streams_complete_on_done_and_matches_unary() {
    let item = json!({"type": "reasoning", "id": "rs_1", "summary": [],
                      "encrypted_content": "gAAAA-enc=="});
    let events = vec![
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"type": "reasoning", "id": "rs_1", "summary": []}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.output_item.added", "output_index": 1,
               "item": {"type": "function_call", "id": "fc_1234xyz",
                        "call_id": "call_1234xyz", "name": "get_weather", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.done", "output_index": 1,
               "item_id": "fc_1234xyz", "arguments": "{\"location\":\"Paris, France\"}"}),
        json!({"type": "response.output_item.done", "output_index": 1,
               "item": function_call_item()}),
        completed(),
    ];
    let reply = streamed(&events);
    assert_eq!(
        reply.message.parts[0],
        ContentPart::Reasoning {
            text: String::new(),
            block: item.clone()
        }
    );
    let body = json!({"status": "completed", "error": null,
                      "output": [item, function_call_item()], "usage": usage_json()});
    assert_eq!(reply, unary(&body));
}

#[test]
fn completed_usage_costs_exactly_the_catalog_price_without_double_counting() {
    let catalog = Catalog::load(troupekit_providers::BUILTIN_CATALOG).unwrap();
    let price = catalog.price(SOL_PRICE).unwrap();
    assert_eq!(
        (
            price.input_usd_micros_per_mtok,
            price.cache_read_usd_micros_per_mtok,
            price
                .cache_write_usd_micros_per_mtok
                .map(|w| w.usd_micros_per_mtok),
            price.output_usd_micros_per_mtok,
        ),
        (2_000_000, Some(100_000), Some(2_500_000), 10_000_000)
    );
    let reply = streamed(&text_events(&["ok"], completed()));
    assert_eq!(price.cost_usd_micros(&reply.usage), 34_900);
    assert_eq!(
        price.cost_usd_micros(&unary(&text_reply("ok")).usage),
        34_900
    );
}

#[test]
fn incomplete_streams_stop_at_length_and_keep_usage_when_present() {
    let with_usage = json!({"type": "response.incomplete",
        "response": {"status": "incomplete",
                     "incomplete_details": {"reason": "max_output_tokens"},
                     "usage": usage_json()}});
    let reply = streamed(&text_events(&["par"], with_usage));
    assert_eq!(reply.stop, StopReason::MaxTokens);
    assert_eq!(reply.usage, sol_usage());
    let filtered = json!({"type": "response.incomplete",
        "response": {"status": "incomplete",
                     "incomplete_details": {"reason": "content_filter"}, "usage": null}});
    assert_eq!(
        streamed(&text_events(&["x"], filtered)).stop,
        StopReason::Refusal
    );
}

#[tokio::test]
async fn an_incomplete_stream_without_usage_is_billed_the_bound() {
    let incomplete = json!({"type": "response.incomplete",
        "response": {"status": "incomplete",
                     "incomplete_details": {"reason": "max_output_tokens"}, "usage": null}});
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(
            &sse(&text_events(&["par"], incomplete)),
            16,
        )],
    );
    let req = CompletionRequest::user("hi", 10);
    let reply = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap();
    assert_eq!(reply.stop, StopReason::MaxTokens);
    assert_eq!(
        reply.usage,
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: 10,
            ..Default::default()
        },
        "an incomplete reply with no usage was billed nothing"
    );
}

#[tokio::test]
async fn a_failed_stream_is_a_declared_error_and_bills_only_what_was_reported() {
    let failed = json!({"type": "response.failed",
        "response": {"status": "failed", "usage": null, "output": [],
                     "error": {"code": "server_error", "message": "boom"}}});
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![
            Scripted::chunked(
                &sse(&[json!({"type": "response.created"}), failed.clone()]),
                16,
            ),
            Scripted::chunked(&sse(&text_events(&["par"], failed)), 16),
        ],
    );
    let req = CompletionRequest::user("hi", 10);
    let early = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(early.error.kind, ProviderErrorKind::Server);
    assert_eq!(early.error.message, "boom");
    assert_eq!(
        early.usage,
        Usage::default(),
        "usage null is a declared failure"
    );
    let late = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(late.error.kind, ProviderErrorKind::Server);
    assert_eq!(
        late.usage,
        bound_for(&req),
        "output streamed, usage unreadable"
    );
}

#[tokio::test]
async fn a_failed_stream_bills_the_usage_it_reports() {
    let failed = json!({"type": "response.failed",
        "response": {"status": "failed", "output": [],
                     "usage": {"input_tokens": 500, "output_tokens": 300},
                     "error": {"code": "server_error", "message": "boom"}}});
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(&sse(&[failed]), 16)],
    );
    let req = CompletionRequest::user("hi", 10);
    let mut seen = Vec::new();
    let failed = model
        .stream_billed(&req, &mut |d: &Delta| seen.push(d.clone()))
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Server);
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: 500,
            output_tokens: 300,
            ..Default::default()
        },
        "the usage a failed stream reported was billed as zero"
    );
    assert_eq!(
        seen.iter()
            .filter(|d| matches!(d, Delta::Usage { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn reasoning_that_started_before_a_failure_with_no_usage_is_billed_the_bound() {
    let failed = json!({"type": "response.failed",
        "response": {"status": "failed", "usage": null, "output": [],
                     "error": {"code": "server_error", "message": "boom"}}});
    let added = json!({"type": "response.output_item.added", "output_index": 0,
                       "item": {"type": "reasoning", "id": "rs_1", "summary": []}});
    let summary = json!({"type": "response.reasoning_summary_text.delta",
                         "output_index": 0, "summary_index": 0, "delta": "think"});
    let error = json!({"type": "error", "code": "server_error", "message": "boom"});
    let req = CompletionRequest::user("hi", 10);
    for events in [
        vec![added.clone(), failed.clone()],
        vec![summary.clone(), failed],
        vec![added, summary, error],
    ] {
        let (model, _) = scripted_model(
            Protocol::OpenAiResponses,
            vec![Scripted::chunked(&sse(&events), 16)],
        );
        let failed = model
            .stream_billed(&req, &mut |_: &Delta| {})
            .await
            .unwrap_err();
        assert_eq!(
            failed.usage,
            bound_for(&req),
            "reasoning that started was billed nothing"
        );
    }
}

fn bound_for(req: &CompletionRequest) -> Usage {
    Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: u64::from(req.max_tokens),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_error_event_after_output_with_no_usage_is_billed_the_bound() {
    let error = json!({"type": "error", "code": "server_error", "message": "boom"});
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(&sse(&text_events(&["par"], error)), 16)],
    );
    let req = CompletionRequest::user("hi", 10);
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.usage, bound_for(&req));
}

#[tokio::test]
async fn a_unary_failed_body_with_output_and_no_usage_is_billed_the_bound() {
    let failed = json!({"status": "failed", "usage": null,
                        "output": [{"type": "message", "content": [{"type": "output_text", "text": "par"}]}],
                        "error": {"code": "server_error", "message": "boom"}});
    let empty = json!({"status": "failed", "usage": null, "output": [],
                       "error": {"code": "server_error", "message": "boom"}});
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![
            Scripted::body(200, failed.to_string()),
            Scripted::body(200, empty.to_string()),
        ],
    );
    let req = CompletionRequest::user("hi", 10);
    let with_output = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(with_output.usage, bound_for(&req));
    let without = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(without.usage, Usage::default());
}

const PARTIAL_USAGES: [(&str, u64, u64); 4] = [
    (r#"{"input_tokens": 500}"#, 500, 0),
    (r#"{"output_tokens": 300}"#, 0, 300),
    (r#"{"input_tokens": "many", "output_tokens": 3}"#, 0, 3),
    ("{}", 0, 0),
];

fn bound_keeping(req: &CompletionRequest, input: u64, output: u64) -> Usage {
    let bound = bound_for(req);
    Usage {
        input_tokens: bound.input_tokens.max(input),
        output_tokens: bound.output_tokens.max(output),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_failed_stream_with_partial_usage_keeps_each_reported_count_and_bounds_the_rest() {
    let req = CompletionRequest::user("hi", 10);
    for (raw, input, output) in PARTIAL_USAGES {
        let usage: Value = serde_json::from_str(raw).unwrap();
        let failed = json!({"type": "response.failed",
            "response": {"status": "failed", "output": [], "usage": usage,
                         "error": {"code": "server_error", "message": "boom"}}});
        let (model, _) = scripted_model(
            Protocol::OpenAiResponses,
            vec![Scripted::chunked(&sse(&[failed]), 16)],
        );
        let failed = model
            .stream_billed(&req, &mut |_: &Delta| {})
            .await
            .unwrap_err();
        assert_eq!(failed.error.kind, ProviderErrorKind::Server);
        assert_eq!(
            failed.usage,
            bound_keeping(&req, input, output),
            "partial usage {raw} lost a reported count"
        );
    }
}

#[tokio::test]
async fn a_unary_failed_body_with_partial_usage_keeps_each_reported_count_and_bounds_the_rest() {
    let req = CompletionRequest::user("hi", 10);
    for (raw, input, output) in PARTIAL_USAGES {
        let usage: Value = serde_json::from_str(raw).unwrap();
        let failed = json!({"status": "failed", "output": [], "usage": usage,
                            "error": {"code": "server_error", "message": "boom"}});
        let (model, _) = scripted_model(
            Protocol::OpenAiResponses,
            vec![Scripted::body(200, failed.to_string())],
        );
        let failed = model.complete_billed(&req).await.unwrap_err();
        assert_eq!(failed.error.kind, ProviderErrorKind::Server);
        assert_eq!(
            failed.usage,
            bound_keeping(&req, input, output),
            "partial usage {raw} lost a reported count"
        );
    }
}

#[tokio::test]
async fn only_transient_error_codes_are_retryable() {
    let cases = [
        ("server_error", ProviderErrorKind::Server),
        ("vector_store_timeout", ProviderErrorKind::Server),
        ("rate_limit_exceeded", ProviderErrorKind::RateLimited),
        ("too_many_requests", ProviderErrorKind::RateLimited),
        (
            "image_content_policy_violation",
            ProviderErrorKind::BadRequest,
        ),
        ("data_residency_mismatch", ProviderErrorKind::BadRequest),
        ("invalid_prompt", ProviderErrorKind::BadRequest),
        ("", ProviderErrorKind::Server),
    ];
    for (code, kind) in cases {
        let event = json!({"type": "error", "code": code, "message": "m"});
        let failed = json!({"type": "response.failed",
            "response": {"status": "failed", "error": {"code": code, "message": "m"}}});
        let nested = json!({"type": "error", "sequence_number": 2,
            "error": {"code": code, "message": "m", "param": null}});
        for terminal in [event, failed, nested] {
            let (model, _) = scripted_model(
                Protocol::OpenAiResponses,
                vec![Scripted::chunked(&sse(&[terminal]), 16)],
            );
            let err = model
                .stream_billed(&CompletionRequest::user("hi", 10), &mut |_: &Delta| {})
                .await
                .unwrap_err();
            assert_eq!(err.error.kind, kind, "code {code:?}");
            assert_eq!(err.error.message, "m");
            assert_eq!(err.usage, Usage::default());
        }
    }
}

#[tokio::test]
async fn a_nested_permanent_error_is_redacted_and_never_retried() {
    use troupekit_providers::{RetryModel, RetryPolicy};

    let event = json!({"type": "error", "error": {
        "code": "invalid_prompt", "message": "refused test-key-123"
    }});
    let (model, transport) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(&sse(&[event]), 7)],
    );
    let retry = RetryModel::new(Box::new(model), RetryPolicy::default()).unwrap();
    let failure = retry
        .stream_billed(&CompletionRequest::user("hi", 10), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(transport.sent().len(), 1);
    assert_eq!(failure.error.kind, ProviderErrorKind::BadRequest);
    assert_eq!(failure.error.message, "refused [redacted]");
    assert_eq!(failure.usage, Usage::default());
}

#[test]
fn stream_errors_prefer_flat_fields_and_fill_missing_details_from_the_envelope() {
    let mut decoder = Decoder::new(Protocol::OpenAiResponses);
    let event = json!({
        "type": "error",
        "code": "invalid_prompt",
        "message": null,
        "error": {"code": "server_error", "message": "detail"}
    });
    let error = decoder.event(&event).unwrap_err();
    assert_eq!(error.kind, ProviderErrorKind::BadRequest);
    assert_eq!(error.message, "detail");
}

#[tokio::test]
async fn an_error_event_ends_the_stream_with_its_code_and_message() {
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(
            &sse(&[json!({"type": "error", "code": "rate_limit_exceeded",
                          "message": "slow down", "param": null})]),
            16,
        )],
    );
    let failed = model
        .stream_billed(&CompletionRequest::user("hi", 10), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::RateLimited);
    assert_eq!(failed.error.message, "slow down");
}

#[tokio::test]
async fn a_unary_failed_body_keeps_the_usage_it_reported() {
    let failed = json!({"status": "failed", "output": [], "usage": {"input_tokens": 7, "output_tokens": 3},
                        "error": {"code": "server_error", "message": "boom"}});
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::body(200, failed.to_string())],
    );
    let failed = model
        .complete_billed(&CompletionRequest::user("hi", 10))
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Server);
    assert_eq!(
        (failed.usage.input_tokens, failed.usage.output_tokens),
        (7, 3)
    );
}

#[tokio::test]
async fn a_stream_cut_before_its_final_event_is_billed_the_bound() {
    let req = CompletionRequest::user("hi", 10);
    let bound = Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: 10,
        ..Default::default()
    };
    let cut = sse(&text_events(&["Hel", "lo"], completed()));
    let cut = &cut[..cut.find("event: response.output_text.done").unwrap()];
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(cut, 16), Scripted::chunked(cut, 16)],
    );
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert_eq!(
        failed.usage, bound,
        "a stream cut mid-reply was billed nothing"
    );
    let done_without_terminal = sse(&text_events(
        &["Hel", "lo"],
        json!({"type": "response.in_progress"}),
    ));
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(&done_without_terminal, 16)],
    );
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert_eq!(
        failed.usage, bound,
        "no terminal event is never a finished reply"
    );
}

#[tokio::test]
async fn missing_or_malformed_usage_is_billed_the_bound_not_zero() {
    let req = CompletionRequest::user("hi", 10);
    let bound = Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: 10,
        ..Default::default()
    };
    for usage in [
        Value::Null,
        json!({}),
        json!({"input_tokens": "12", "output_tokens": "5"}),
        json!({"input_tokens": 12}),
        json!({"output_tokens": 5}),
    ] {
        let mut body = text_reply("hi");
        body["usage"] = usage.clone();
        let (model, _) = scripted_model(
            Protocol::OpenAiResponses,
            vec![Scripted::body(200, body.to_string())],
        );
        let reply = model.complete_billed(&req).await.unwrap();
        assert_eq!(reply.usage, bound, "{usage}");
    }
}

#[test]
fn unknown_events_are_ignored_and_a_typeless_event_is_refused() {
    let mut decoder = Decoder::new(Protocol::OpenAiResponses);
    for kind in [
        "response.created",
        "response.in_progress",
        "response.content_part.done",
        "response.reasoning_summary_text.delta",
        "response.something_new",
    ] {
        assert!(
            decoder
                .event(&json!({"type": kind, "x": 1}))
                .unwrap()
                .is_empty()
        );
    }
    let err = decoder.event(&json!({"delta": "x"})).unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Decode);
}

#[tokio::test]
async fn a_responses_body_read_by_the_chat_decoder_errors_and_is_billed_the_bound() {
    let body = text_reply("hello");
    let err = decode_body(Protocol::OpenAi, &body).unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Decode);
    let req = CompletionRequest::user("hi", 10);
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![Scripted::body(200, body.to_string())],
    );
    let failed = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Decode);
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: 10,
            ..Default::default()
        },
        "a reply the chat decoder cannot read was billed nothing"
    );
}

fn refusal_reply(text: &str) -> Value {
    json!({
        "id": "resp_1", "status": "completed", "error": null, "incomplete_details": null,
        "output": [{"type": "message", "id": "msg_123", "role": "assistant",
                    "status": "completed",
                    "content": [{"type": "refusal", "refusal": text}]}],
        "usage": usage_json(),
    })
}

fn refusal_events(deltas: &[&str]) -> Vec<Value> {
    let full: String = deltas.concat();
    let mut events = vec![
        json!({"type": "response.output_item.added", "output_index": 0,
               "item": {"id": "msg_123", "status": "in_progress", "type": "message",
                        "role": "assistant", "content": []}}),
        json!({"type": "response.content_part.added", "item_id": "msg_123",
               "output_index": 0, "content_index": 0,
               "part": {"type": "refusal", "refusal": ""}}),
    ];
    for d in deltas {
        events.push(
            json!({"type": "response.refusal.delta", "item_id": "msg_123",
                           "output_index": 0, "content_index": 0, "delta": d}),
        );
    }
    events.push(
        json!({"type": "response.refusal.done", "item_id": "msg_123",
                       "output_index": 0, "content_index": 0, "refusal": full}),
    );
    events.push(
        json!({"type": "response.output_item.done", "output_index": 0,
                       "item": {"id": "msg_123", "status": "completed", "type": "message",
                                "role": "assistant",
                                "content": [{"type": "refusal", "refusal": full}]}}),
    );
    events.push(completed());
    events
}

#[test]
fn a_refusal_reply_keeps_its_explanation_and_stops_with_refusal() {
    let unary_reply = unary(&refusal_reply("I cannot help with that."));
    assert_eq!(
        unary_reply.message.text_content(),
        "I cannot help with that."
    );
    assert_eq!(unary_reply.stop, StopReason::Refusal);
    let streamed_reply = streamed(&refusal_events(&["I cannot ", "help with that."]));
    assert_eq!(streamed_reply, unary_reply);
    let mut events = refusal_events(&["I cannot help with that."]);
    events.retain(|e| e["type"] != "response.refusal.delta");
    assert_eq!(
        streamed(&events),
        unary_reply,
        "a refusal that only arrives on done"
    );
    assert_eq!(unary(&text_reply("ok")).stop, StopReason::EndTurn);
}

#[tokio::test]
async fn http_model_runs_one_unary_and_one_streamed_responses_call() {
    let events = text_events(&["Hel", "lo ", "there"], completed());
    let (model, transport) = scripted_model(
        Protocol::OpenAiResponses,
        vec![
            Scripted::body(200, text_reply("Hello there").to_string()),
            Scripted::chunked(&sse(&events), 11),
        ],
    );
    let req = CompletionRequest::user("hi", 64);
    let unary_reply = model.complete(&req).await.unwrap();
    let mut seen = Vec::new();
    let stream_reply = model
        .stream(&req, &mut |d: &Delta| seen.push(d.clone()))
        .await
        .unwrap();
    assert_eq!(unary_reply.message.text_content(), "Hello there");
    assert_eq!(unary_reply, stream_reply);
    assert_eq!(unary_reply.usage, sol_usage());
    assert_eq!(fold(&seen), stream_reply);
    let sent = transport.sent();
    assert_eq!(sent.len(), 2);
    for (request, stream) in sent.iter().zip([false, true]) {
        assert!(request.url.ends_with("/responses"), "{}", request.url);
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["model"], "m-1");
        assert_eq!(body["input"], json!([user_text("hi")]));
        if stream {
            assert_eq!(body["stream"], json!(true));
        } else {
            assert!(body.get("stream").is_none());
        }
    }
    assert_eq!(sent[1].header("accept"), Some("text/event-stream"));
}

#[test]
fn every_cache_write_breakdown_bills_at_least_the_documented_rate() {
    type Row = (
        Option<u64>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
        Option<u64>,
        u64,
        u64,
        u64,
    );
    let rows: [Row; 19] = [
        (Some(7000), None, None, None, None, None, 7000, 7000, 42_400),
        (None, Some(5000), None, None, None, None, 5000, 0, 23_900),
        (None, None, Some(4000), None, None, None, 4000, 4000, 33_400),
        (
            None,
            Some(1000),
            Some(4000),
            None,
            None,
            None,
            5000,
            4000,
            33_900,
        ),
        (
            Some(7000),
            Some(0),
            Some(0),
            None,
            None,
            None,
            7000,
            7000,
            42_400,
        ),
        (
            Some(7000),
            Some(0),
            None,
            None,
            None,
            None,
            7000,
            7000,
            42_400,
        ),
        (
            Some(7000),
            Some(3000),
            None,
            None,
            None,
            None,
            7000,
            4000,
            34_900,
        ),
        (
            Some(7000),
            None,
            None,
            None,
            None,
            Some(5000),
            7000,
            7000,
            42_400,
        ),
        (
            Some(7000),
            Some(3000),
            Some(4000),
            None,
            None,
            None,
            7000,
            4000,
            34_900,
        ),
        (
            Some(2000),
            Some(1000),
            Some(4000),
            None,
            None,
            None,
            5000,
            4000,
            33_900,
        ),
        (
            Some(1000),
            None,
            Some(8000),
            None,
            None,
            None,
            8000,
            8000,
            45_400,
        ),
        (None, None, None, Some(3000), None, None, 3000, 3000, 30_400),
        (
            Some(7000),
            Some(3000),
            None,
            Some(4000),
            None,
            None,
            7000,
            4000,
            34_900,
        ),
        (
            None,
            Some(1000),
            Some(2000),
            Some(2000),
            None,
            None,
            5000,
            4000,
            33_900,
        ),
        (
            Some(1000),
            None,
            None,
            Some(4000),
            None,
            None,
            4000,
            4000,
            33_400,
        ),
        (None, Some(0), Some(0), None, None, None, 0, 0, 21_400),
        (None, None, None, None, None, None, 0, 0, 21_400),
        (
            Some(7000),
            Some(3000),
            Some(4000),
            None,
            Some(7000),
            None,
            7000,
            4000,
            34_900,
        ),
        (None, None, None, None, None, Some(5000), 0, 0, 21_400),
    ];
    let sol = Catalog::load(troupekit_providers::BUILTIN_CATALOG)
        .unwrap()
        .price(SOL_PRICE)
        .unwrap();
    for (write, short, long, unknown, total, other, billed, billed_long, micros) in rows {
        let mut body = text_reply("ok");
        let details = &mut body["usage"]["input_tokens_details"];
        let object = details.as_object_mut().unwrap();
        object.remove("cache_write_tokens");
        object.remove("cache_write_tokens_details");
        if let Some(write) = write {
            object.insert("cache_write_tokens".into(), json!(write));
        }
        let mut breakdown = serde_json::Map::new();
        for (key, tokens) in [
            ("ttl_30m_tokens", short),
            ("ttl_12h_tokens", long),
            ("ttl_24h_tokens", unknown),
            ("total_tokens", total),
            ("note_tokens", other),
        ] {
            if let Some(tokens) = tokens {
                breakdown.insert(key.into(), json!(tokens));
            }
        }
        if !breakdown.is_empty()
            || (write, short, long, unknown, total, other) == (None, None, None, None, None, None)
        {
            details["cache_write_tokens_details"] = Value::Object(breakdown);
        }
        let usage = unary(&body).usage;
        let row = format!("{write:?} {short:?} {long:?} {unknown:?} {total:?} {other:?}");
        assert_eq!(usage.cache_write_tokens, billed, "{row}");
        assert_eq!(usage.cache_write_1h_tokens, billed_long, "{row}");
        assert_eq!(sol.cost_usd_micros(&usage), micros, "{row}");
    }
}
