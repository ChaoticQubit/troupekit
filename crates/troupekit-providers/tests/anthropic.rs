use crate::common;

use common::*;
use serde_json::{Value, json};
use troupekit_core::error::ProviderErrorKind;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_providers::request::{CompletionRequest, Delta, StopReason};
use troupekit_providers::wire::{Decoder, Protocol, Quirks, SchemaMode, decode_body, encode};

fn anthropic_quirks() -> Quirks {
    Quirks {
        temperature: false,
        ..Quirks::default()
    }
}

#[test]
fn encodes_the_golden_request() {
    let body = encode(
        Protocol::Anthropic,
        &anthropic_quirks(),
        "claude-opus-5-5",
        &rich_request(),
        false,
    )
    .unwrap();
    assert_eq!(body, golden("anthropic_request.json"));
}

#[test]
fn stream_flag_temperature_and_schema_follow_mode_and_quirks() {
    let req = rich_request();
    let body = encode(Protocol::Anthropic, &Quirks::default(), "m", &req, true).unwrap();
    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["temperature"], json!(0.5));
    let plain = Quirks {
        output_schema: SchemaMode::Unsupported,
        ..Quirks::default()
    };
    assert!(
        encode(Protocol::Anthropic, &plain, "m", &req, false)
            .unwrap()
            .get("output_config")
            .is_none()
    );
}

#[test]
fn merges_consecutive_tool_results_into_one_user_turn() {
    let mut req = CompletionRequest::user("go", 10);
    req.messages
        .push(Message::new(Role::Assistant, vec![call("a", "t"), call("b", "t")]).unwrap());
    req.messages
        .push(Message::new(Role::Tool, vec![result("a")]).unwrap());
    req.messages
        .push(Message::new(Role::Tool, vec![result("b")]).unwrap());
    let body = encode(Protocol::Anthropic, &anthropic_quirks(), "m", &req, false).unwrap();
    let turns = body["messages"].as_array().unwrap();
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[2]["role"], "user");
    assert_eq!(turns[2]["content"].as_array().unwrap().len(), 2);
}

#[test]
fn unary_and_stream_fold_to_the_same_reply() {
    let unary =
        fold_all(&decode_body(Protocol::Anthropic, &golden("anthropic_reply.json")).unwrap());
    let (deltas, streamed) =
        stream_deltas(Protocol::Anthropic, &golden_text("anthropic_stream.sse"));
    assert_eq!(unary, expected_reply(Protocol::Anthropic, "toolu_1"));
    assert_eq!(streamed, unary);
    assert!(deltas.contains(&Delta::TextDelta {
        text: "Mon: run ".into()
    }));
}

#[test]
fn maps_stream_error_events() {
    let mut decoder = Decoder::new(Protocol::Anthropic);
    let err = decoder
        .event(&json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}))
        .unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (ProviderErrorKind::Server, "Overloaded")
    );
    let err = decoder
        .event(&json!({"type":"error","error":{"type":"rate_limit_error","message":"slow"}}))
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::RateLimited);
    let err = decode_body(
        Protocol::Anthropic,
        &json!({"type":"error","error":{"type":"invalid_request_error","message":"bad"}}),
    );
    assert_eq!(err.unwrap_err().kind, ProviderErrorKind::BadRequest);
}

#[test]
fn maps_stop_reasons() {
    let table = [
        ("end_turn", StopReason::EndTurn),
        ("stop_sequence", StopReason::EndTurn),
        ("max_tokens", StopReason::MaxTokens),
        ("refusal", StopReason::Refusal),
        ("pause_turn", StopReason::PauseTurn),
    ];
    for (wire, want) in table {
        let body = json!({"type":"message","content":[],"stop_reason":wire,"usage":{"input_tokens":1,"output_tokens":1}});
        assert_eq!(
            fold_all(&decode_body(Protocol::Anthropic, &body).unwrap()).stop,
            want,
            "{wire}"
        );
    }
}

fn blank_blocks(body: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    for (t, turn) in body["messages"].as_array().unwrap().iter().enumerate() {
        for block in turn["content"].as_array().unwrap() {
            let text = match block["type"].as_str() {
                Some("text") => block["text"].as_str(),
                Some("tool_result") => block["content"].as_str(),
                _ => None,
            };
            if text.is_some_and(|s| s.trim().is_empty()) {
                out.push(format!("turn {t}: {block}"));
            }
        }
    }
    out
}

#[test]
fn never_sends_a_blank_text_block() {
    use troupekit_core::message::ContentPart;
    let mut req = CompletionRequest::user("plan this", 10);
    req.messages.push(Message::text(Role::Assistant, ""));
    req.messages
        .push(Message::text(Role::User, "Your answer failed these checks"));
    req.messages.push(
        Message::new(
            Role::Assistant,
            vec![ContentPart::Text { text: "  ".into() }, call("a", "t")],
        )
        .unwrap(),
    );
    req.messages.push(
        Message::new(
            Role::Tool,
            vec![ContentPart::ToolResult {
                call_id: "a".into(),
                content: String::new(),
                is_error: false,
            }],
        )
        .unwrap(),
    );
    req.messages.push(Message::text(Role::User, "\n"));
    let body = encode(Protocol::Anthropic, &anthropic_quirks(), "m", &req, false).unwrap();
    assert_eq!(blank_blocks(&body), Vec::<String>::new());
    let turns = body["messages"].as_array().unwrap();
    assert_eq!(turns[0]["role"], "user");
    assert_eq!(turns[0]["content"].as_array().unwrap().len(), 2);
    assert!(turns.windows(2).all(|w| w[0]["role"] != w[1]["role"]));
    let only_blank = CompletionRequest::user(" ", 10);
    let err = encode(
        Protocol::Anthropic,
        &anthropic_quirks(),
        "m",
        &only_blank,
        false,
    )
    .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::BadRequest);
}

#[test]
fn request_marks_tools_system_and_history_only_when_the_vendor_cache_is_on() {
    use troupekit_providers::CacheMode;
    let marker = json!({"type": "ephemeral"});
    for (mode, marked) in [
        (None, true),
        (Some(CacheMode::Provider), true),
        (Some(CacheMode::Both), true),
        (Some(CacheMode::Off), false),
        (Some(CacheMode::Local), false),
    ] {
        let mut req = rich_request();
        req.cache = mode;
        let body = encode(Protocol::Anthropic, &anthropic_quirks(), "m", &req, false).unwrap();
        let tools = body["tools"].as_array().unwrap();
        if marked {
            assert_eq!(body["cache_control"], marker, "{mode:?}");
            assert_eq!(tools.last().unwrap()["cache_control"], marker, "{mode:?}");
            assert_eq!(
                body["system"],
                json!([{"type": "text", "text": "You plan workouts.", "cache_control": marker}]),
                "{mode:?}"
            );
        } else {
            assert!(body.get("cache_control").is_none(), "{mode:?}");
            assert!(
                tools.iter().all(|t| t.get("cache_control").is_none()),
                "{mode:?}"
            );
            assert_eq!(body["system"], json!("You plan workouts."), "{mode:?}");
        }
    }
}

#[test]
fn the_same_request_encodes_to_the_same_bytes() {
    let req = rich_request();
    let one = encode(Protocol::Anthropic, &anthropic_quirks(), "m", &req, false).unwrap();
    let two = encode(
        Protocol::Anthropic,
        &anthropic_quirks(),
        "m",
        &req.clone(),
        false,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_vec(&one).unwrap(),
        serde_json::to_vec(&two).unwrap()
    );
}

fn hosted_request() -> CompletionRequest {
    use troupekit_core::tool::{HostedTool, ToolSpec};
    let mut req = CompletionRequest::user("research", 100);
    req.output_schema = Some(json!({"type": "object"}));
    let spec = |hosted: HostedTool| ToolSpec {
        name: hosted.name().into(),
        description: "d".into(),
        schema: json!({"type": "object"}),
        hosted: Some(hosted),
    };
    req.tools = vec![
        spec(HostedTool::WebSearch { max_uses: 5 }),
        spec(HostedTool::WebFetch {
            max_uses: 3,
            max_content_tokens: 8000,
        }),
    ];
    req
}

#[test]
fn hosted_tools_encode_as_server_tools_without_output_format() {
    let body = encode(
        Protocol::Anthropic,
        &anthropic_quirks(),
        "m",
        &hosted_request(),
        true,
    )
    .unwrap();
    assert_eq!(
        body["tools"],
        json!([
            {"type": "web_search_20250305", "name": "web_search", "max_uses": 5},
            {"type": "web_fetch_20250910", "name": "web_fetch", "max_uses": 3, "max_content_tokens": 8000,
                "cache_control": {"type": "ephemeral"}}
        ])
    );
    assert!(body.get("output_config").is_none());
    let openai = encode(
        Protocol::OpenAi,
        &Quirks::default(),
        "m",
        &hosted_request(),
        false,
    )
    .unwrap();
    assert_eq!(openai["tools"][0]["function"]["name"], "web_search");
}

#[test]
fn search_stream_keeps_hosted_blocks_and_sends_them_back() {
    use troupekit_core::message::ContentPart;
    let (_, reply) = stream_deltas(
        Protocol::Anthropic,
        &golden_text("anthropic_search_stream.sse"),
    );
    assert_eq!(reply.stop, StopReason::EndTurn);
    assert_eq!(reply.message.hosted_calls("web_search"), 1);
    assert_eq!(
        reply.message.final_text(),
        "{\"summary\":\"Run 3 times a week.\",\"sources\":[]}"
    );
    let ContentPart::Hosted { block, .. } = &reply.message.parts[1] else {
        panic!("{:?}", reply.message.parts)
    };
    assert_eq!(block["input"], json!({"query": "couch to 5k plan"}));
    let mut body = json!({"type": "message", "content": [], "stop_reason": "end_turn",
        "usage": {"input_tokens": 40, "output_tokens": 30}});
    for p in &reply.message.parts {
        body["content"].as_array_mut().unwrap().push(match p {
            ContentPart::Text { text } => json!({"type": "text", "text": text}),
            ContentPart::Hosted { block, .. } => block.clone(),
            other => panic!("{other:?}"),
        });
    }
    assert_eq!(
        fold_all(&decode_body(Protocol::Anthropic, &body).unwrap()),
        reply
    );
    let mut req = hosted_request();
    req.messages.push(reply.message.clone());
    let sent = encode(Protocol::Anthropic, &anthropic_quirks(), "m", &req, false).unwrap();
    assert_eq!(sent["messages"][1]["content"][1]["type"], "server_tool_use");
    assert_eq!(
        sent["messages"][1]["content"][2]["content"][0]["encrypted_content"],
        "EqAB"
    );
    let openai = encode(Protocol::OpenAi, &Quirks::default(), "m", &req, false).unwrap();
    assert!(!openai.to_string().contains("server_tool_use"));
}

#[test]
fn pause_turn_keeps_the_hosted_call() {
    let body = json!({"type": "message",
        "content": [{"type": "server_tool_use", "id": "s", "name": "web_search", "input": {"query": "q"}}],
        "stop_reason": "pause_turn", "usage": {"input_tokens": 1, "output_tokens": 1}});
    let reply = fold_all(&decode_body(Protocol::Anthropic, &body).unwrap());
    assert_eq!(reply.stop, StopReason::PauseTurn);
    assert_eq!(reply.message.hosted_calls("web_search"), 1);
}

/// Decodes a reply with no content whose `usage` is `usage`.
/// Returns the usage delta the wire reports for it.
fn usage_delta_of(usage: serde_json::Value) -> Delta {
    let body = json!({"type": "message", "content": [], "stop_reason": "end_turn", "usage": usage});
    decode_body(Protocol::Anthropic, &body)
        .unwrap()
        .into_iter()
        .find(|d| matches!(d, Delta::Usage { .. }))
        .unwrap()
}

#[test]
fn reports_cache_reads_and_writes_apart_inside_the_input_total() {
    let usage = json!({
        "input_tokens": 10,
        "cache_read_input_tokens": 7,
        "cache_creation_input_tokens": 100,
        "output_tokens": 5
    });
    assert_eq!(
        usage_delta_of(usage),
        Delta::Usage {
            input_tokens: Some(117),
            output_tokens: Some(5),
            cache_read_tokens: Some(7),
            cache_write_tokens: Some(100),
            cache_write_1h_tokens: Some(100),
        }
    );
}

#[test]
fn the_golden_reply_reports_its_cache_read() {
    let reply =
        fold_all(&decode_body(Protocol::Anthropic, &golden("anthropic_reply.json")).unwrap());
    assert_eq!(reply.usage.input_tokens, 12);
    assert_eq!(reply.usage.cache_read_tokens, 2);
    assert_eq!(reply.usage.cache_write_tokens, 0);
}

#[test]
fn streamed_cache_counts_match_the_reply() {
    let start = json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "content": [],
        "usage": {"input_tokens": 10, "cache_read_input_tokens": 7, "cache_creation_input_tokens": 100, "output_tokens": 1}}});
    let deltas = Decoder::new(Protocol::Anthropic).event(&start).unwrap();
    assert!(deltas.contains(&Delta::Usage {
        input_tokens: Some(117),
        output_tokens: Some(1),
        cache_read_tokens: Some(7),
        cache_write_tokens: Some(100),
        cache_write_1h_tokens: Some(100),
    }));
}

/// Opus 5.5 list prices: $4 in, $20 out, $5 per million 5-minute cache
/// writes (1.25x) and $0.20 per million cache reads.
fn opus_5_5() -> troupekit_providers::catalog::Price {
    troupekit_providers::catalog::Price {
        input_usd_micros_per_mtok: 4_000_000,
        output_usd_micros_per_mtok: 20_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: Some(200_000),
        cache_write_usd_micros_per_mtok: Some(5_000_000.into()),
    }
}

#[test]
fn cache_writes_and_reads_are_charged_at_their_own_prices() {
    let body = json!({"type": "message", "content": [], "stop_reason": "end_turn",
        "usage": {"input_tokens": 1_000_000, "cache_read_input_tokens": 1_000_000,
            "cache_creation_input_tokens": 1_000_000, "output_tokens": 0,
            "cache_creation": {"ephemeral_5m_input_tokens": 1_000_000, "ephemeral_1h_input_tokens": 0}}});
    let reply = fold_all(&decode_body(Protocol::Anthropic, &body).unwrap());
    assert_eq!(
        opus_5_5().reply_cost_usd_micros(&reply),
        4_000_000 + 200_000 + 5_000_000,
        "1M plain at $4, 1M read at $0.20, 1M written at $5"
    );
}

#[test]
fn an_unpriced_cache_write_is_charged_at_twice_the_input_price() {
    let price = troupekit_providers::catalog::Price {
        cache_write_usd_micros_per_mtok: None,
        cache_read_usd_micros_per_mtok: None,
        ..opus_5_5()
    };
    let body = json!({"type": "message", "content": [], "stop_reason": "end_turn",
        "usage": {"input_tokens": 0, "cache_read_input_tokens": 1_000_000,
            "cache_creation_input_tokens": 1_000_000, "output_tokens": 0}});
    let reply = fold_all(&decode_body(Protocol::Anthropic, &body).unwrap());
    assert_eq!(price.reply_cost_usd_micros(&reply), 4_000_000 + 8_000_000);
}

#[test]
fn a_stream_keeps_the_ttl_split_of_message_start() {
    let start = json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "content": [],
        "usage": {"input_tokens": 0, "cache_creation_input_tokens": 100, "output_tokens": 1,
            "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 0}}}});
    let delta = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
        "usage": {"input_tokens": 0, "cache_creation_input_tokens": 100, "output_tokens": 5}});
    let mut decoder = Decoder::new(Protocol::Anthropic);
    let mut deltas = decoder.event(&start).unwrap();
    deltas.extend(decoder.event(&delta).unwrap());
    let reply = fold_all(&deltas);
    assert_eq!(reply.usage.cache_write_tokens, 100);
    assert_eq!(
        reply.usage.cache_write_1h_tokens, 0,
        "a 5-minute write stays 5-minute"
    );
}

#[test]
fn one_hour_cache_writes_are_charged_at_twice_the_input_price() {
    let body = json!({"type": "message", "content": [], "stop_reason": "end_turn",
        "usage": {"input_tokens": 0, "cache_creation_input_tokens": 3_000_000, "output_tokens": 0,
            "cache_creation": {"ephemeral_5m_input_tokens": 1_000_000, "ephemeral_1h_input_tokens": 2_000_000}}});
    let reply = fold_all(&decode_body(Protocol::Anthropic, &body).unwrap());
    assert_eq!(reply.usage.cache_write_tokens, 3_000_000);
    assert_eq!(reply.usage.cache_write_1h_tokens, 2_000_000);
    assert_eq!(
        opus_5_5().reply_cost_usd_micros(&reply),
        5_000_000 + 2 * 8_000_000,
        "1M 5-minute writes at $5, 2M 1-hour writes at $8"
    );
}

#[test]
fn huge_cache_counts_saturate_without_panicking() {
    for huge in [u64::MAX, 10_000_000_000_000_000_000] {
        let body = json!({"type": "message", "content": [], "stop_reason": "end_turn",
            "usage": {"input_tokens": huge, "cache_read_input_tokens": huge,
                "cache_creation_input_tokens": huge, "output_tokens": 1,
                "cache_creation": {"ephemeral_5m_input_tokens": huge}}});
        let reply = fold_all(&decode_body(Protocol::Anthropic, &body).unwrap());
        assert!(reply.usage.input_tokens >= huge);
        assert!(opus_5_5().reply_cost_usd_micros(&reply) > 0);
    }
}

#[test]
fn cache_writes_without_a_ttl_breakdown_are_charged_as_one_hour_writes() {
    let body = json!({"type": "message", "content": [], "stop_reason": "end_turn",
        "usage": {"input_tokens": 0, "cache_creation_input_tokens": 1_000_000, "output_tokens": 0}});
    let reply = fold_all(&decode_body(Protocol::Anthropic, &body).unwrap());
    assert_eq!(opus_5_5().reply_cost_usd_micros(&reply), 8_000_000);
}

#[test]
fn the_worst_case_estimate_covers_a_one_hour_cold_write() {
    let usage = troupekit_core::event::Usage {
        input_tokens: 1_000_000,
        ..Default::default()
    };
    assert_eq!(opus_5_5().worst_case_cost_usd_micros(&usage), 8_000_000);
}

/// A reply that thinks, hides part of its thinking and calls a tool.
fn thinking_reply() -> serde_json::Value {
    json!({"type": "message", "stop_reason": "tool_use", "usage": {"input_tokens": 5, "output_tokens": 9},
    "content": [
        {"type": "thinking", "thinking": "Check the calendar.", "signature": "sig-1"},
        {"type": "redacted_thinking", "data": "opaque"},
        {"type": "tool_use", "id": "toolu_1", "name": "calendar", "input": {"days": 3}}
    ]})
}

#[test]
fn thinking_blocks_are_kept_as_reasoning() {
    let reply = fold_all(&decode_body(Protocol::Anthropic, &thinking_reply()).unwrap());
    let blocks = thinking_reply()["content"].clone();
    assert_eq!(
        reply.message.parts[..2],
        [
            ContentPart::Reasoning {
                text: "Check the calendar.".into(),
                block: blocks[0].clone()
            },
            ContentPart::Reasoning {
                text: String::new(),
                block: blocks[1].clone()
            },
        ]
    );
    assert_eq!(reply.message.final_text(), "");
}

#[test]
fn streamed_thinking_folds_like_the_reply() {
    let events = [
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Check the "}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "calendar."}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-1"}}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "opaque"}}),
        json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "calendar", "input": {}}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"days\": 3}"}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
    ];
    let mut decoder = Decoder::new(Protocol::Anthropic);
    let mut deltas = vec![Delta::Usage {
        input_tokens: Some(5),
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
    }];
    for e in &events {
        deltas.extend(decoder.event(e).unwrap());
    }
    let unary = fold_all(&decode_body(Protocol::Anthropic, &thinking_reply()).unwrap());
    assert_eq!(fold_all(&deltas), unary);
}

#[test]
fn thinking_blocks_are_sent_back_unchanged_before_the_tool_call() {
    let reply = fold_all(&decode_body(Protocol::Anthropic, &thinking_reply()).unwrap());
    let mut req = CompletionRequest::user("plan my week", 100);
    req.messages.push(reply.message);
    req.messages.push(
        Message::new(
            Role::Tool,
            vec![ContentPart::ToolResult {
                call_id: "toolu_1".into(),
                content: "free".into(),
                is_error: false,
            }],
        )
        .unwrap(),
    );
    let body = encode(
        Protocol::Anthropic,
        &anthropic_quirks(),
        "claude-opus-5-5",
        &req,
        false,
    )
    .unwrap();
    let sent = &body["messages"][1]["content"];
    let blocks = thinking_reply()["content"].clone();
    assert_eq!(sent[0], blocks[0]);
    assert_eq!(sent[1], blocks[1]);
    assert_eq!(sent[2]["type"], "tool_use");
}

#[test]
fn reasoning_for_an_unknown_block_is_a_decode_error() {
    let mut fold = troupekit_providers::fold::Fold::new();
    let err = fold
        .push(&Delta::ReasoningDelta {
            index: 4,
            text: "x".into(),
        })
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Decode);
}

/// A `message_start` event whose usage is `usage`.
fn start_with(usage: serde_json::Value) -> serde_json::Value {
    json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
        "content": [], "usage": usage}})
}

/// A `message_delta` event whose usage is `usage`.
fn delta_with(usage: serde_json::Value) -> serde_json::Value {
    json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": usage})
}

/// Folds the usage of a whole stream made of `events`, in order.
fn stream_usage(events: &[serde_json::Value]) -> troupekit_core::event::Usage {
    let mut decoder = Decoder::new(Protocol::Anthropic);
    let mut deltas = Vec::new();
    for e in events {
        deltas.extend(decoder.event(e).unwrap());
    }
    fold_all(&deltas).usage
}

#[test]
fn a_message_delta_without_cache_fields_keeps_the_write_charge() {
    let start = start_with(json!({"input_tokens": 10, "cache_read_input_tokens": 7,
        "cache_creation_input_tokens": 100, "output_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 0}}));
    let delta = delta_with(json!({"input_tokens": 10, "output_tokens": 5}));
    let usage = stream_usage(&[start, delta]);
    assert_eq!(usage.input_tokens, 117, "the prompt total is not lowered");
    assert_eq!(usage.cache_read_tokens, 7);
    assert_eq!(usage.cache_write_tokens, 100);
    assert_eq!(usage.cache_write_1h_tokens, 0);
    assert_eq!(usage.output_tokens, 5);
}

#[test]
fn a_message_delta_with_an_aggregate_write_count_keeps_the_ttl_split() {
    let start = start_with(
        json!({"input_tokens": 0, "cache_creation_input_tokens": 100,
        "output_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 60, "ephemeral_1h_input_tokens": 40}}),
    );
    let same = delta_with(json!({"cache_creation_input_tokens": 100, "output_tokens": 2}));
    let usage = stream_usage(&[start.clone(), same]);
    assert_eq!(usage.cache_write_tokens, 100);
    assert_eq!(usage.cache_write_1h_tokens, 40);

    let larger = delta_with(json!({"cache_creation_input_tokens": 150, "output_tokens": 2}));
    let usage = stream_usage(&[start, larger]);
    assert_eq!(usage.cache_write_tokens, 150);
    assert_eq!(
        usage.cache_write_1h_tokens, 90,
        "the 50 extra tokens are charged at the 1-hour rate"
    );
}

#[test]
fn an_aggregate_write_count_with_no_split_ever_seen_is_all_one_hour() {
    let start = start_with(json!({"input_tokens": 0, "output_tokens": 1}));
    let delta = delta_with(json!({"cache_creation_input_tokens": 100, "output_tokens": 2}));
    let usage = stream_usage(&[start, delta]);
    assert_eq!(usage.cache_write_tokens, 100);
    assert_eq!(usage.cache_write_1h_tokens, 100);
}

#[test]
fn a_message_delta_never_lowers_a_count() {
    let start = start_with(json!({"input_tokens": 10, "cache_read_input_tokens": 7,
        "cache_creation_input_tokens": 100, "output_tokens": 20,
        "cache_creation": {"ephemeral_5m_input_tokens": 60, "ephemeral_1h_input_tokens": 40}}));
    let lower = delta_with(json!({"input_tokens": 3, "cache_read_input_tokens": 2,
        "cache_creation_input_tokens": 50, "output_tokens": 5,
        "cache_creation": {"ephemeral_5m_input_tokens": 50, "ephemeral_1h_input_tokens": 0}}));
    let usage = stream_usage(&[start, lower]);
    assert_eq!(usage.input_tokens, 117);
    assert_eq!(usage.cache_read_tokens, 7);
    assert_eq!(usage.cache_write_tokens, 100);
    assert_eq!(usage.cache_write_1h_tokens, 40);
    assert_eq!(usage.output_tokens, 20);
}

#[test]
fn a_stream_with_cache_writes_keeps_them_across_every_message_delta_shape() {
    let (_, reply) = stream_deltas(
        Protocol::Anthropic,
        &golden_text("anthropic_cache_stream.sse"),
    );
    assert_eq!(reply.usage.input_tokens, 147);
    assert_eq!(reply.usage.cache_read_tokens, 7);
    assert_eq!(reply.usage.cache_write_tokens, 130);
    assert_eq!(reply.usage.cache_write_1h_tokens, 70);
    assert_eq!(reply.usage.output_tokens, 5);
    assert_eq!(
        opus_5_5().reply_cost_usd_micros(&reply),
        1002,
        "10 plain, 7 read, 60 five-minute and 70 one-hour writes, 5 out, rounded up"
    );
}

/// Folds `events` and returns the usage and its cost under the Opus 5.5 price.
fn billed(events: &[serde_json::Value]) -> (troupekit_core::event::Usage, u64) {
    let mut decoder = Decoder::new(Protocol::Anthropic);
    let mut deltas = Vec::new();
    for e in events {
        deltas.extend(decoder.event(e).unwrap());
    }
    let reply = fold_all(&deltas);
    let cost = opus_5_5().reply_cost_usd_micros(&reply);
    (reply.usage, cost)
}

#[test]
fn billed_usage_never_falls_below_message_start_for_any_message_delta_shape() {
    let start_usage = json!({"input_tokens": 10, "cache_read_input_tokens": 7,
        "cache_creation_input_tokens": 100, "output_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 60, "ephemeral_1h_input_tokens": 40}});
    let shapes = [
        (
            "output only",
            json!({"output_tokens": 5}),
            (117, 7, 100, 40, 5),
        ),
        (
            "input and output",
            json!({"input_tokens": 10, "output_tokens": 5}),
            (117, 7, 100, 40, 5),
        ),
        ("same values", start_usage.clone(), (117, 7, 100, 40, 1)),
        (
            "cache fields zero",
            json!({"input_tokens": 0, "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0, "output_tokens": 5,
                "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0}}),
            (117, 7, 100, 40, 5),
        ),
        (
            "larger cumulative",
            json!({"input_tokens": 12, "cache_read_input_tokens": 9,
                "cache_creation_input_tokens": 120, "output_tokens": 30,
                "cache_creation": {"ephemeral_5m_input_tokens": 70, "ephemeral_1h_input_tokens": 50}}),
            (141, 9, 120, 50, 30),
        ),
    ];
    let (start_only, start_cost) =
        billed(&[start_with(start_usage.clone()), delta_with(json!({}))]);
    for (name, delta, (input, read, write, write_1h, output)) in shapes {
        let (usage, cost) = billed(&[start_with(start_usage.clone()), delta_with(delta)]);
        assert_eq!(
            (
                usage.input_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.cache_write_1h_tokens,
                usage.output_tokens
            ),
            (input, read, write, write_1h, output),
            "{name}"
        );
        assert!(usage.input_tokens >= start_only.input_tokens, "{name}");
        assert!(
            usage.cache_read_tokens >= start_only.cache_read_tokens,
            "{name}"
        );
        assert!(
            usage.cache_write_tokens >= start_only.cache_write_tokens,
            "{name}"
        );
        assert!(
            usage.cache_write_1h_tokens >= start_only.cache_write_1h_tokens,
            "{name}"
        );
        assert!(usage.output_tokens >= start_only.output_tokens, "{name}");
        assert!(cost >= start_cost, "{name}: {cost} fell below {start_cost}");
    }
}

#[test]
fn a_write_split_without_the_one_hour_key_bills_the_rest_at_one_hour() {
    let usage = json!({"input_tokens": 0, "cache_creation_input_tokens": 1000, "output_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 0}});
    let Delta::Usage {
        cache_write_tokens,
        cache_write_1h_tokens,
        ..
    } = usage_delta_of(usage.clone())
    else {
        unreachable!()
    };
    assert_eq!(cache_write_tokens, Some(1000));
    assert_eq!(cache_write_1h_tokens, Some(1000), "JSON path");
    let streamed = stream_usage(&[start_with(usage), delta_with(json!({}))]);
    assert_eq!(streamed.cache_write_tokens, 1000);
    assert_eq!(streamed.cache_write_1h_tokens, 1000, "stream path");
}

#[test]
fn an_aggregate_above_its_split_bills_the_extra_at_one_hour() {
    let usage = json!({"input_tokens": 0, "cache_creation_input_tokens": 150, "output_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 60, "ephemeral_1h_input_tokens": 40}});
    let Delta::Usage {
        cache_write_tokens,
        cache_write_1h_tokens,
        ..
    } = usage_delta_of(usage.clone())
    else {
        unreachable!()
    };
    assert_eq!(cache_write_tokens, Some(150));
    assert_eq!(cache_write_1h_tokens, Some(90), "JSON path");
    let streamed = stream_usage(&[start_with(usage), delta_with(json!({}))]);
    assert_eq!(streamed.cache_write_tokens, 150);
    assert_eq!(streamed.cache_write_1h_tokens, 90, "stream path");
}

#[test]
fn a_later_split_replaces_the_all_one_hour_guess() {
    let aggregate =
        json!({"input_tokens": 0, "cache_creation_input_tokens": 100, "output_tokens": 1});
    let split = json!({"cache_creation_input_tokens": 100, "output_tokens": 2,
        "cache_creation": {"ephemeral_5m_input_tokens": 60, "ephemeral_1h_input_tokens": 40}});
    let usage = stream_usage(&[start_with(aggregate.clone()), delta_with(split.clone())]);
    assert_eq!(usage.cache_write_tokens, 100);
    assert_eq!(usage.cache_write_1h_tokens, 40);
    let usage = stream_usage(&[start_with(split.clone()), delta_with(aggregate)]);
    assert_eq!(usage.cache_write_tokens, 100);
    assert_eq!(usage.cache_write_1h_tokens, 40);
}

#[test]
fn a_stream_never_emits_a_lower_input_read_write_or_output_count() {
    let events = [
        start_with(
            json!({"input_tokens": 10, "cache_read_input_tokens": 7, "output_tokens": 1,
            "cache_creation_input_tokens": 100}),
        ),
        delta_with(json!({"output_tokens": 3,
            "cache_creation": {"ephemeral_5m_input_tokens": 60, "ephemeral_1h_input_tokens": 40}})),
        delta_with(
            json!({"input_tokens": 2, "cache_creation_input_tokens": 90, "output_tokens": 2}),
        ),
    ];
    let mut decoder = Decoder::new(Protocol::Anthropic);
    let mut last = (0, 0, 0, 0);
    for e in &events {
        for d in decoder.event(e).unwrap() {
            if let Delta::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                ..
            } = d
            {
                let now = (
                    input_tokens.unwrap_or(0),
                    output_tokens.unwrap_or(0),
                    cache_read_tokens.unwrap_or(0),
                    cache_write_tokens.unwrap_or(0),
                );
                assert!(
                    now.0 >= last.0 && now.1 >= last.1 && now.2 >= last.2 && now.3 >= last.3,
                    "{now:?} fell below {last:?}"
                );
                last = now;
            }
        }
    }
    assert_eq!(last, (117, 3, 7, 100));
}

#[test]
fn streamed_huge_cache_write_saturates_without_panicking() {
    for huge in [u64::MAX, 10_000_000_000_000_000_000] {
        let usage = stream_usage(&[
            start_with(json!({"input_tokens": 0,
            "cache_creation_input_tokens": huge, "output_tokens": 1,
            "cache_creation": {"ephemeral_5m_input_tokens": huge}})),
            delta_with(json!({})),
        ]);
        assert!(usage.input_tokens >= huge);
        assert_eq!(usage.cache_write_tokens, huge);
    }
}

#[test]
fn a_write_only_reply_with_a_huge_five_minute_write_costs_u64_max() {
    let body = json!({"type": "message", "content": [], "stop_reason": "end_turn",
        "usage": {"input_tokens": 0, "cache_creation_input_tokens": u64::MAX, "output_tokens": 0,
            "cache_creation": {"ephemeral_5m_input_tokens": u64::MAX}}});
    let reply = fold_all(&decode_body(Protocol::Anthropic, &body).unwrap());
    assert_eq!(opus_5_5().reply_cost_usd_micros(&reply), u64::MAX);
}

const MAX: u64 = u64::MAX;

type Counts = [Option<u64>; 5];

/// Asserts the usage delta of `usage` (`None` leaves the key out) on both
/// the whole-body path and a fresh stream decoder. The counts are input,
/// output, cache read, cache write and 1-hour cache write.
fn assert_usage(label: &str, usage: Option<Value>, counts: Counts) {
    let mut body = json!({"content": []});
    let mut message = json!({});
    if let Some(usage) = usage {
        body["usage"] = usage.clone();
        message["usage"] = usage;
    }
    let [input, output, read, write, write_1h] = counts;
    let expected = Delta::Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: read,
        cache_write_tokens: write,
        cache_write_1h_tokens: write_1h,
    };
    let whole = decode_body(Protocol::Anthropic, &body).unwrap();
    let event = json!({"type": "message_start", "message": message});
    let streamed = Decoder::new(Protocol::Anthropic).event(&event).unwrap();
    assert_eq!(whole[0], streamed[0], "paths differ: {label}");
    assert_eq!(whole[0], expected, "{label}");
}

/// A usage object with all four counts and no cache-write split.
fn full_usage() -> Value {
    json!({"input_tokens": 10, "output_tokens": 20,
        "cache_read_input_tokens": 30, "cache_creation_input_tokens": 40})
}

/// `object` with `key` set to `value`, or removed for `None`.
fn with(mut object: Value, key: &str, value: Option<Value>) -> Value {
    let map = object.as_object_mut().unwrap();
    match value {
        Some(value) => map.insert(key.to_owned(), value),
        None => map.remove(key),
    };
    object
}

/// Every way a count can be absent or not a `u64`.
fn not_counts() -> Vec<Option<Value>> {
    let too_big = serde_json::from_str("18446744073709551616").unwrap();
    let values = [
        json!(null),
        json!("7"),
        json!(-1),
        json!(1.0),
        json!(1.5),
        json!(true),
        json!({}),
        json!([7]),
        too_big,
    ];
    std::iter::once(None)
        .chain(values.into_iter().map(Some))
        .collect()
}

#[test]
fn usage_drops_a_count_that_is_missing_or_not_a_u64() {
    let cases: [(&str, Counts); 4] = [
        (
            "input_tokens",
            [Some(70), Some(20), Some(30), Some(40), Some(40)],
        ),
        (
            "output_tokens",
            [Some(80), None, Some(30), Some(40), Some(40)],
        ),
        (
            "cache_read_input_tokens",
            [Some(50), Some(20), None, Some(40), Some(40)],
        ),
        (
            "cache_creation_input_tokens",
            [Some(40), Some(20), Some(30), None, None],
        ),
    ];
    for (key, counts) in cases {
        for value in not_counts() {
            let label = format!("{key} = {value:?}");
            assert_usage(&label, Some(with(full_usage(), key, value)), counts);
        }
    }
}

#[test]
fn usage_keeps_zero_and_saturates_huge_counts() {
    let cases: [(&str, u64, Counts); 8] = [
        (
            "input_tokens",
            0,
            [Some(70), Some(20), Some(30), Some(40), Some(40)],
        ),
        (
            "output_tokens",
            0,
            [Some(80), Some(0), Some(30), Some(40), Some(40)],
        ),
        (
            "cache_read_input_tokens",
            0,
            [Some(50), Some(20), Some(0), Some(40), Some(40)],
        ),
        (
            "cache_creation_input_tokens",
            0,
            [Some(40), Some(20), Some(30), Some(0), Some(0)],
        ),
        (
            "input_tokens",
            MAX,
            [Some(MAX), Some(20), Some(30), Some(40), Some(40)],
        ),
        (
            "output_tokens",
            MAX,
            [Some(80), Some(MAX), Some(30), Some(40), Some(40)],
        ),
        (
            "cache_read_input_tokens",
            MAX,
            [Some(MAX), Some(20), Some(MAX), Some(40), Some(40)],
        ),
        (
            "cache_creation_input_tokens",
            MAX,
            [Some(MAX), Some(20), Some(30), Some(MAX), Some(MAX)],
        ),
    ];
    for (key, value, counts) in cases {
        let usage = with(full_usage(), key, Some(json!(value)));
        assert_usage(&format!("{key} = {value}"), Some(usage), counts);
    }
    let usage = json!({"input_tokens": MAX, "output_tokens": MAX,
        "cache_read_input_tokens": MAX, "cache_creation_input_tokens": MAX,
        "cache_creation": {"ephemeral_5m_input_tokens": MAX, "ephemeral_1h_input_tokens": MAX}});
    assert_usage("everything huge", Some(usage), [Some(MAX); 5]);
}

#[test]
fn usage_splits_cache_writes_with_and_without_the_aggregate() {
    let plain = [Some(80), Some(20), Some(30), Some(40), Some(40)];
    let none = [Some(40), Some(20), Some(30), None, None];
    for split in [
        json!(null),
        json!(0),
        json!(-1),
        json!(MAX),
        json!("x"),
        json!([]),
        json!([1]),
        json!(true),
    ] {
        let usage = with(full_usage(), "cache_creation", Some(split.clone()));
        assert_usage(&format!("split {split}"), Some(usage.clone()), plain);
        let bare = with(usage, "cache_creation_input_tokens", None);
        assert_usage(&format!("split {split}, no aggregate"), Some(bare), none);
    }
    let usage = with(full_usage(), "cache_creation", Some(json!({})));
    assert_usage("empty split", Some(usage.clone()), plain);
    let bare = with(usage, "cache_creation_input_tokens", None);
    assert_usage("empty split, no aggregate", Some(bare), none);
}

#[test]
fn usage_bills_unlabelled_cache_writes_as_one_hour() {
    let five = "ephemeral_5m_input_tokens";
    let hour = "ephemeral_1h_input_tokens";
    let cases: [(Value, [u64; 3], [u64; 3]); 11] = [
        (json!({five: 0, hour: 15}), [80, 40, 40], [55, 15, 15]),
        (json!({five: 15, hour: 0}), [80, 40, 25], [55, 15, 0]),
        (json!({five: 15}), [80, 40, 25], [55, 15, 0]),
        (json!({hour: 15}), [80, 40, 40], [55, 15, 15]),
        (json!({five: 10, hour: 5}), [80, 40, 30], [55, 15, 5]),
        (json!({five: 25, hour: 15}), [80, 40, 15], [80, 40, 15]),
        (json!({five: 35, hour: 15}), [90, 50, 15], [90, 50, 15]),
        (json!({five: 0, hour: 0}), [80, 40, 40], [40, 0, 0]),
        (json!({five: MAX}), [MAX, MAX, 0], [MAX, MAX, 0]),
        (json!({hour: MAX}), [MAX, MAX, MAX], [MAX, MAX, MAX]),
        (json!({five: MAX, hour: 15}), [MAX, MAX, 15], [MAX, MAX, 15]),
    ];
    for (split, with_aggregate, without) in cases {
        let usage = with(full_usage(), "cache_creation", Some(split.clone()));
        let bare = with(usage.clone(), "cache_creation_input_tokens", None);
        for (usage, [input, write, write_1h]) in [(usage, with_aggregate), (bare, without)] {
            let counts = [Some(input), Some(20), Some(30), Some(write), Some(write_1h)];
            assert_usage(&format!("split {split}: {usage}"), Some(usage), counts);
        }
    }
}

#[test]
fn usage_ignores_a_split_count_that_is_missing_or_not_a_u64() {
    let cases = [
        ("ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens", 40),
        ("ephemeral_1h_input_tokens", "ephemeral_5m_input_tokens", 25),
    ];
    for (bad, good, write_1h) in cases {
        for value in not_counts() {
            let split = with(json!({good: 15}), bad, value.clone());
            let usage = with(full_usage(), "cache_creation", Some(split));
            let counts = [Some(80), Some(20), Some(30), Some(40), Some(write_1h)];
            assert_usage(&format!("{bad} = {value:?}"), Some(usage), counts);
        }
    }
}

#[test]
fn usage_ignores_unknown_fields_and_a_usage_that_is_not_an_object() {
    let mut usage = full_usage();
    usage["service_tier"] = json!("standard");
    usage["server_tool_use"] = json!({"web_search_requests": 3});
    usage["cache_creation"] = json!({"ephemeral_5m_input_tokens": 25,
        "ephemeral_1h_input_tokens": 15, "ephemeral_2h_input_tokens": 99});
    let counts = [Some(80), Some(20), Some(30), Some(40), Some(15)];
    assert_usage("unknown fields", Some(usage), counts);
    assert_usage("usage absent", None, [None; 5]);
    for usage in [
        json!(null),
        json!("x"),
        json!(7),
        json!(true),
        json!([]),
        json!({}),
    ] {
        assert_usage(&format!("usage {usage}"), Some(usage), [None; 5]);
    }
}
