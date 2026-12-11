use crate::common;

use common::*;
use serde_json::{Value, json};
use troupekit_core::error::ProviderErrorKind;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};
use troupekit_providers::model::Endpoint;
use troupekit_providers::request::CompletionRequest;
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
fn responses_decoding_is_not_built_and_errors_instead_of_reading_zero() {
    let body = json!({"status": "completed", "output": [], "usage": {"input_tokens": 5, "output_tokens": 7}});
    let err = decode_body(Protocol::OpenAiResponses, &body).unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Decode);
    let mut decoder = Decoder::new(Protocol::OpenAiResponses);
    let err = decoder
        .event(&json!({"type": "response.completed", "response": body}))
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Decode);
}

#[test]
fn catalog_refuses_tools_reasoning_effort_off_the_openai_chat_protocols() {
    let row = CATALOG.replace("store = true", "tools_reasoning_effort = \"low\"");
    assert!(Catalog::load(&row).is_ok());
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
