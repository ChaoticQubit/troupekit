use crate::common;

use common::*;
use serde_json::Value;
use std::sync::Arc;
use troupekit_core::error::ProviderErrorKind;
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, MediaSource};
use troupekit_providers::model::{Endpoint, HttpModel, MAX_REPLY_BYTES, Model, valid_model_id};
use troupekit_providers::request::{CacheMode, CompletionRequest, Delta};
use troupekit_providers::transport::{
    HttpError, HttpErrorKind, Scripted, ScriptedTransport, Transport,
};
use troupekit_providers::wire::{AuthStyle, Protocol, Quirks, anthropic};

fn endpoint(protocol: Protocol, auth: AuthStyle) -> Endpoint {
    Endpoint {
        protocol,
        base_url: "https://h.test/".into(),
        auth,
        quirks: Quirks::default(),
    }
}

#[test]
fn builds_urls_and_auth_headers_per_protocol() {
    let req = CompletionRequest::user("hi", 10);
    let cases = [
        (
            Protocol::Anthropic,
            AuthStyle::XApiKey,
            false,
            "https://h.test/v1/messages",
            "x-api-key",
            "test-key-123",
        ),
        (
            Protocol::OpenAi,
            AuthStyle::Bearer,
            true,
            "https://h.test/chat/completions",
            "authorization",
            "Bearer test-key-123",
        ),
        (
            Protocol::OpenAiCompatible,
            AuthStyle::Bearer,
            false,
            "https://h.test/chat/completions",
            "authorization",
            "Bearer test-key-123",
        ),
        (
            Protocol::Gemini,
            AuthStyle::XGoogApiKey,
            false,
            "https://h.test/models/m-1:generateContent",
            "x-goog-api-key",
            "test-key-123",
        ),
        (
            Protocol::Gemini,
            AuthStyle::XGoogApiKey,
            true,
            "https://h.test/models/m-1:streamGenerateContent?alt=sse",
            "x-goog-api-key",
            "test-key-123",
        ),
    ];
    for (protocol, auth, stream, url, header, value) in cases {
        let r = endpoint(protocol, auth)
            .request("m-1", test_key().as_ref(), &req, stream)
            .unwrap();
        assert_eq!(r.url, url);
        assert_eq!(r.header(header), Some(value));
        assert_eq!(r.header("content-type"), Some("application/json"));
        assert_eq!(r.header("accept").is_some(), stream);
        assert!(!r.url.contains("test-key-123"));
        assert!(!format!("{r:?}").contains("test-key-123"));
    }
    let r = endpoint(Protocol::Anthropic, AuthStyle::XApiKey)
        .request("m", test_key().as_ref(), &req, false)
        .unwrap();
    assert_eq!(r.header("anthropic-version"), Some(anthropic::API_VERSION));
}

#[test]
fn keyless_endpoints_send_no_auth_and_keyed_ones_need_a_key() {
    let req = CompletionRequest::user("hi", 10);
    let r = endpoint(Protocol::OpenAiCompatible, AuthStyle::NoKey)
        .request("m", test_key().as_ref(), &req, false)
        .unwrap();
    assert!(r.header("authorization").is_none());
    let err = endpoint(Protocol::OpenAi, AuthStyle::Bearer)
        .request("m", None, &req, false)
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Auth);
}

#[test]
fn rejects_unsafe_model_ids() {
    for bad in ["", "a b", "x?key=1", "../admin", "m#frag", "caf\u{e9}"] {
        assert!(!valid_model_id(bad), "{bad}");
    }
    for good in [
        "claude-opus-5-5",
        "anthropic/claude-opus-5.5",
        "qwen3:8b",
        "gpt-6.2-sol",
    ] {
        assert!(valid_model_id(good), "{good}");
    }
    let transport = Arc::new(ScriptedTransport::default());
    assert!(
        HttpModel::new(
            "v/x",
            "a b",
            endpoint(Protocol::OpenAi, AuthStyle::Bearer),
            None,
            transport
        )
        .is_err()
    );
}

#[tokio::test]
async fn complete_sends_one_unary_request_and_folds_the_body() {
    let (model, transport) = scripted_model(
        Protocol::OpenAi,
        vec![Scripted::body(200, golden_text("openai_reply.json"))],
    );
    assert_eq!(model.id(), "vendor/m-1");
    assert_eq!(
        model.complete(&rich_request()).await.unwrap(),
        expected_reply(Protocol::OpenAi, "toolu_1")
    );
    let sent = transport.sent();
    assert_eq!(sent.len(), 1);
    let body: Value = serde_json::from_slice(sent[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(body["model"], "m-1");
    assert!(body.get("stream").is_none());
}

#[tokio::test]
async fn stream_hands_out_deltas_and_returns_the_unary_reply() {
    let cases = [
        (Protocol::Anthropic, "anthropic_stream.sse", "toolu_1"),
        (Protocol::OpenAi, "openai_stream.sse", "toolu_1"),
        (Protocol::Gemini, "gemini_stream.sse", "call_0"),
    ];
    for (protocol, fixture, call_id) in cases {
        let (model, transport) =
            scripted_model(protocol, vec![Scripted::chunked(&golden_text(fixture), 5)]);
        let mut seen = Vec::new();
        let reply = model
            .stream(&rich_request(), &mut |d: &Delta| seen.push(d.clone()))
            .await
            .unwrap();
        assert_eq!(reply, expected_reply(protocol, call_id), "{fixture}");
        assert_eq!(fold_all(&seen), reply, "{fixture}");
        assert_eq!(
            transport.sent()[0].header("accept"),
            Some("text/event-stream")
        );
    }
}

#[tokio::test]
async fn maps_error_statuses_bodies_and_transport_failures() {
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![
            Scripted::body(429, r#"{"error":{"message":"slow down"}}"#)
                .with_header("Retry-After", "2"),
            Scripted::body(503, "upstream down"),
            Scripted::body(200, "not json"),
            Scripted::Fail(HttpError::new(HttpErrorKind::Timeout, "read timed out")),
        ],
    );
    let req = CompletionRequest::user("hi", 10);
    let err = model.complete(&req).await.unwrap_err();
    assert_eq!(
        (err.kind, err.retry_after_ms, err.message.as_str()),
        (
            ProviderErrorKind::RateLimited,
            Some(2000),
            "HTTP 429: slow down"
        )
    );
    assert_eq!(
        model.complete(&req).await.unwrap_err().kind,
        ProviderErrorKind::Server
    );
    assert_eq!(
        model.complete(&req).await.unwrap_err().kind,
        ProviderErrorKind::Decode
    );
    assert_eq!(
        model.complete(&req).await.unwrap_err().kind,
        ProviderErrorKind::Stalled
    );
}

#[tokio::test]
async fn stream_maps_statuses_and_truncation() {
    let (model, _) = scripted_model(
        Protocol::Anthropic,
        vec![
            Scripted::body(
                401,
                r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
            ),
            Scripted::chunked(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
                4,
            ),
        ],
    );
    let req = CompletionRequest::user("hi", 10);
    let mut sink = |_: &Delta| {};
    let err = model.stream(&req, &mut sink).await.unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (ProviderErrorKind::Auth, "HTTP 401: invalid x-api-key")
    );
    assert_eq!(
        model.stream(&req, &mut sink).await.unwrap_err().kind,
        ProviderErrorKind::Network
    );
}

#[tokio::test]
async fn a_cut_off_stream_keeps_the_cache_write_it_reported() {
    let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3,\"cache_creation_input_tokens\":4000,\"cache_creation\":{\"ephemeral_5m_input_tokens\":3000,\"ephemeral_1h_input_tokens\":1000}}}}\n\n";
    let (model, _) = scripted_model(Protocol::Anthropic, vec![Scripted::chunked(start, 4)]);
    let req = CompletionRequest::user("hi", 10);
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert_eq!(
        failed.usage.input_tokens,
        4003u64.max(req.max_input_tokens())
    );
    assert_eq!(failed.usage.output_tokens, 10);
    assert_eq!(
        (
            failed.usage.cache_write_tokens,
            failed.usage.cache_write_1h_tokens
        ),
        (4000, 1000),
        "a cut-off stream bills the cold write it reported at the write rate"
    );
}

#[tokio::test]
async fn a_cut_off_stream_that_reported_no_cache_write_bills_none() {
    let start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}\n\n";
    let (model, _) = scripted_model(Protocol::Anthropic, vec![Scripted::chunked(start, 4)]);
    let req = CompletionRequest::user("hi", 10);
    assert!(req.cache.unwrap_or_default().uses_provider());
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: 10,
            cost_usd_micros: 0,
            ..Default::default()
        },
        "a prompt the vendor reported it did not cache was billed a cold write"
    );
}

#[tokio::test]
async fn a_failed_call_keeps_the_usage_it_reported() {
    let (model, _) = scripted_model(
        Protocol::Anthropic,
        vec![
            Scripted::chunked(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n",
                4,
            ),
            Scripted::body(503, "upstream down"),
        ],
    );
    let req = CompletionRequest::user("hi", 10);
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: 10,
            cost_usd_micros: 0,
            ..Default::default()
        },
        "a stream cut before its stop is billed the most it can cost"
    );
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Server);
    assert_eq!(failed.usage, Usage::default(), "no usage arrived");

    let bad_args = r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","function":{"name":"f","arguments":"{bad"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":7,"completion_tokens":3}}"#;
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![Scripted::body(200, bad_args), Scripted::body(200, bad_args)],
    );
    let failed = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Decode);
    assert_eq!(
        (failed.usage.input_tokens, failed.usage.output_tokens),
        (7, 3)
    );
    assert_eq!(
        model.complete(&req).await.unwrap_err(),
        failed.error,
        "complete returns the same error"
    );
}

#[tokio::test]
async fn an_accepted_reply_cut_off_or_unread_bills_the_most_it_can_cost() {
    let req = CompletionRequest::user("hi", 10);
    let bound = Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: 10,
        cost_usd_micros: 0,
        ..Default::default()
    };
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![
            Scripted::body(200, r#"{"choices":[{"message":{"content":"par"#),
            Scripted::body(200, vec![b' '; MAX_REPLY_BYTES + 1]),
            Scripted::body(500, "upstream down"),
        ],
    );
    let truncated = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(truncated.error.kind, ProviderErrorKind::Decode);
    assert_eq!(
        truncated.usage, bound,
        "a truncated body was billed nothing"
    );
    let oversized = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(oversized.error.kind, ProviderErrorKind::Decode);
    assert_eq!(
        oversized.usage, bound,
        "a body over the size cap was billed nothing"
    );
    let refused = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(refused.error.kind, ProviderErrorKind::Server);
    assert_eq!(
        refused.usage,
        Usage::default(),
        "a refused call is never billed"
    );

    let cut_mid_text = concat!(
        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}],\"usage\":null}\n\n",
        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}],\"usage\":null}\n\n",
    );
    let (model, _) = scripted_model(Protocol::OpenAi, vec![Scripted::chunked(cut_mid_text, 16)]);
    let cut = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(cut.error.kind, ProviderErrorKind::Network);
    assert_eq!(
        cut.usage, bound,
        "a stream cut mid-reply was billed nothing"
    );
}

#[tokio::test]
async fn an_accepted_unary_reply_with_usage_but_no_stop_bills_the_bound() {
    let req = CompletionRequest::user("hi", 10);
    let no_stop = r#"{"candidates":[{"content":{"parts":[{"text":"par"}]}}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2}}"#;
    let (model, _) = scripted_model(Protocol::Gemini, vec![Scripted::body(200, no_stop)]);
    let failed = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Network);
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: 10,
            cost_usd_micros: 0,
            ..Default::default()
        },
        "a reply with no stop was billed only its partial counts"
    );
}

#[tokio::test]
async fn an_accepted_reply_that_reports_no_usage_bills_the_bound() {
    let req = CompletionRequest::user("hi", 10);
    let bound = Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: 10,
        cost_usd_micros: 0,
        ..Default::default()
    };
    let no_usage = r#"{"choices":[{"message":{"content":"hi"},"finish_reason":"stop"}]}"#;
    let (model, _) = scripted_model(Protocol::OpenAi, vec![Scripted::body(200, no_usage)]);
    let reply = model.complete_billed(&req).await.unwrap();
    assert_eq!(
        reply.usage, bound,
        "a unary reply without usage was billed nothing"
    );
    let stream_no_usage = concat!(
        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n",
        "data: [DONE]\n\n",
    );
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![Scripted::chunked(stream_no_usage, 16)],
    );
    let reply = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap();
    assert_eq!(
        reply.usage, bound,
        "a stream without usage was billed nothing"
    );
}

#[tokio::test]
async fn a_malformed_accepted_reply_keeps_the_input_it_reported() {
    let req = CompletionRequest::user("hi", 10);
    let reported = req.max_input_tokens() + 5_000;
    let no_choices = format!(r#"{{"usage":{{"prompt_tokens":{reported},"completion_tokens":3}}}}"#);
    let (model, _) = scripted_model(Protocol::OpenAi, vec![Scripted::body(200, no_choices)]);
    let failed = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::Decode);
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: reported,
            output_tokens: 10,
            cost_usd_micros: 0,
            ..Default::default()
        },
        "a malformed reply dropped the input it reported"
    );
}

#[tokio::test]
async fn an_error_the_provider_declares_in_band_keeps_the_reported_usage() {
    let overloaded = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n",
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
    );
    let (model, _) = scripted_model(
        Protocol::Anthropic,
        vec![
            Scripted::chunked(overloaded, 16),
            Scripted::body(
                200,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            ),
        ],
    );
    let req = CompletionRequest::user("hi", 10);
    let streamed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(streamed.error.kind, ProviderErrorKind::Server);
    assert_eq!(
        streamed.usage,
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: 10,
            cost_usd_micros: 0,
            ..Default::default()
        },
        "a declared error with no output count was billed its partial usage"
    );
    let unary = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(unary.error.kind, ProviderErrorKind::Server);
    assert_eq!(unary.usage, Usage::default());
}

/// A transport whose accepted stream sends `first` and then fails its
/// next chunk with `kind`, as the bindings' host sink does at its reply
/// cap.
struct FailsMidStream {
    first: &'static str,
    kind: HttpErrorKind,
}

/// The body of `FailsMidStream`: one chunk, then the error.
struct FailingBody {
    first: Option<Vec<u8>>,
    kind: HttpErrorKind,
}

#[async_trait::async_trait]
impl troupekit_providers::transport::Body for FailingBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, HttpError> {
        match self.first.take() {
            Some(bytes) => Ok(Some(bytes)),
            None => Err(HttpError::new(self.kind, "reply is over the reply cap")),
        }
    }
}

#[async_trait::async_trait]
impl troupekit_providers::transport::Transport for FailsMidStream {
    async fn send(
        &self,
        request: troupekit_providers::transport::HttpRequest,
    ) -> Result<troupekit_providers::transport::HttpResponse, HttpError> {
        Ok(troupekit_providers::transport::HttpResponse {
            status: 200,
            url: request.url,
            headers: Vec::new(),
            body: Box::new(FailingBody {
                first: Some(self.first.as_bytes().to_vec()),
                kind: self.kind,
            }),
            truncated: false,
        })
    }
}

/// The usage a request that failed at `send` with `kind` is billed, on
/// the unary path and on the stream path. Input: the error kind and the
/// request. Output: the unary and the streamed usage.
async fn billed_send_failure(kind: HttpErrorKind, req: &CompletionRequest) -> (Usage, Usage) {
    let fail = || vec![Scripted::Fail(HttpError::new(kind, "send failed"))];
    let (unary, _) = scripted_model(Protocol::Anthropic, fail());
    let (stream, _) = scripted_model(Protocol::Anthropic, fail());
    let unary = unary.complete_billed(req).await.unwrap_err().usage;
    let streamed = stream
        .stream_billed(req, &mut |_: &Delta| {})
        .await
        .unwrap_err()
        .usage;
    (unary, streamed)
}

/// A request that left and then got no response head, a read timeout or
/// a reset after the send, may have been billed by the provider, so it
/// bills the request bound on both paths, as a body cut off does: with the
/// whole input as a cold cache write when the request is cache-marked, as
/// one is by default, and the plain bound when its cache is off.
#[tokio::test]
async fn a_request_sent_that_gets_no_head_bills_the_request_bound() {
    let marked = CompletionRequest::user("hi", 10);
    assert!(marked.cache.unwrap_or_default().uses_provider());
    let mut off = marked.clone();
    off.cache = Some(CacheMode::Off);
    let bound = Usage {
        input_tokens: marked.max_input_tokens(),
        output_tokens: 10,
        ..Usage::default()
    };
    let cold = Usage {
        cache_write_tokens: bound.input_tokens,
        cache_write_1h_tokens: bound.input_tokens,
        ..bound
    };
    for kind in [HttpErrorKind::Timeout, HttpErrorKind::Network] {
        assert_eq!(
            billed_send_failure(kind, &marked).await,
            (cold, cold),
            "{kind:?} after the send of a cache-marked request"
        );
        assert_eq!(
            billed_send_failure(kind, &off).await,
            (bound, bound),
            "{kind:?} after the send of a request with its cache off"
        );
    }
}

/// A request refused before any byte left, or answered with a head that
/// is no model reply, bills nothing on either path.
#[tokio::test]
async fn a_request_that_never_left_bills_nothing() {
    let req = CompletionRequest::user("hi", 10);
    for kind in [
        HttpErrorKind::Invalid,
        HttpErrorKind::Blocked,
        HttpErrorKind::Rejected,
    ] {
        assert_eq!(
            billed_send_failure(kind, &req).await,
            (Usage::default(), Usage::default()),
            "{kind:?} was billed"
        );
    }
}

/// A connection that was refused never carried a byte, so it bills nothing
/// on either path.
#[tokio::test]
async fn a_refused_connection_bills_nothing_on_either_path() {
    let req = CompletionRequest::user("hi", 10);
    assert_eq!(
        billed_send_failure(HttpErrorKind::Connect, &req).await,
        (Usage::default(), Usage::default())
    );
}

#[tokio::test]
async fn a_transport_error_on_an_accepted_stream_bills_the_cut_off_bound() {
    let started = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n";
    let req = CompletionRequest::user("hi", 10);
    let bound = Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: 10,
        cost_usd_micros: 0,
        ..Default::default()
    };
    for kind in [
        HttpErrorKind::Rejected,
        HttpErrorKind::Invalid,
        HttpErrorKind::Blocked,
        HttpErrorKind::Network,
        HttpErrorKind::Timeout,
    ] {
        let endpoint = Endpoint {
            protocol: Protocol::Anthropic,
            base_url: "https://h.test".into(),
            auth: AuthStyle::Bearer,
            quirks: Quirks::default(),
        };
        let model = HttpModel::new(
            "vendor/m-1",
            "m-1",
            endpoint,
            test_key(),
            Arc::new(FailsMidStream {
                first: started,
                kind,
            }),
        )
        .unwrap();
        let failed = model
            .stream_billed(&req, &mut |_: &Delta| {})
            .await
            .unwrap_err();
        assert_eq!(
            failed.usage, bound,
            "{kind:?} on an accepted stream was billed as an error the provider declared"
        );
    }
}

#[tokio::test]
async fn a_unary_error_the_provider_declares_bills_the_usage_it_reported() {
    let req = CompletionRequest::user("hi", 10);
    let cases = [
        (
            Protocol::Anthropic,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"},"usage":{"input_tokens":7,"output_tokens":2}}"#,
            ProviderErrorKind::Server,
        ),
        (
            Protocol::OpenAi,
            r#"{"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":7,"completion_tokens":2}}"#,
            ProviderErrorKind::RateLimited,
        ),
        (
            Protocol::Gemini,
            r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"},"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}}"#,
            ProviderErrorKind::RateLimited,
        ),
    ];
    for (protocol, body, kind) in cases {
        let (model, _) = scripted_model(protocol, vec![Scripted::body(200, body)]);
        let failed = model.complete_billed(&req).await.unwrap_err();
        assert_eq!(failed.error.kind, kind, "{protocol:?}");
        assert_eq!(
            failed.usage,
            Usage {
                input_tokens: 7,
                output_tokens: 2,
                cost_usd_micros: 0,
                ..Default::default()
            },
            "{protocol:?}: a declared error dropped the usage it reported"
        );
    }
}

#[tokio::test]
async fn rejects_invalid_or_mismatched_requests_before_sending() {
    let (model, transport) = scripted_model(Protocol::OpenAi, vec![]);
    let mut req = CompletionRequest::user("hi", 0);
    assert_eq!(
        model.complete(&req).await.unwrap_err().kind,
        ProviderErrorKind::BadRequest
    );
    req.max_tokens = 10;
    req.model = Some("other".into());
    assert_eq!(
        model.complete(&req).await.unwrap_err().kind,
        ProviderErrorKind::BadRequest
    );
    assert!(transport.sent().is_empty());
    req.model = Some("m-1".into());
    assert_eq!(
        model.complete(&req).await.unwrap_err().kind,
        ProviderErrorKind::Network
    );
    assert_eq!(transport.sent().len(), 1);
}

#[tokio::test]
async fn a_gemini_request_with_a_video_url_is_refused_before_sending() {
    let (model, transport) = scripted_model(Protocol::Gemini, vec![]);
    let mut req = CompletionRequest::user("describe it", 10);
    req.messages[0].parts.push(ContentPart::Image {
        media_type: "video/mp4".into(),
        source: MediaSource::Url {
            url: "gs://bucket/clip.mp4".into(),
        },
    });
    let failed = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(failed.error.kind, ProviderErrorKind::BadRequest);
    assert_eq!(failed.usage, Usage::default());
    assert!(
        transport.sent().is_empty(),
        "a video billed past its 4096-token allowance was sent"
    );
}

#[tokio::test]
async fn http_model_span_has_no_headers_or_query() {
    let query_canary = "sk-QUERY-CANARY-0123456789";
    let header_canary = "sk-HEADER-CANARY-0123456789";
    for stream in [false, true] {
        let fixture = if stream {
            "openai_stream.sse"
        } else {
            "openai_reply.json"
        };
        let transport = Arc::new(ScriptedTransport::new(vec![Scripted::body(
            200,
            golden_text(fixture),
        )]));
        let endpoint = Endpoint {
            protocol: Protocol::OpenAi,
            base_url: format!("https://h.test/v1?key={query_canary}"),
            auth: AuthStyle::Bearer,
            quirks: Quirks::default(),
        };
        let key = troupekit_core::secret::Secret::new(header_canary.into()).unwrap();
        let model = HttpModel::new("vendor/m-1", "m-1", endpoint, Some(key), transport).unwrap();
        let sink = Arc::new(troupekit_trace::MemorySink::default());
        let tracer = troupekit_trace::Tracer::builder()
            .content(true)
            .sink(sink.clone())
            .build()
            .unwrap();
        let req = CompletionRequest::user("hi", 10);
        let reply = if stream {
            tracer
                .in_scope(model.stream(&req, &mut |_: &Delta| {}))
                .await
        } else {
            tracer.in_scope(model.complete(&req)).await
        };
        reply.unwrap();
        drop(tracer);
        let lines = sink.lines();
        let records: Vec<Value> = lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let start = records
            .iter()
            .find(|r| r["t"] == "start" && r["name"] == "model.http")
            .expect("a model.http span");
        assert_eq!(start["cat"], "models");
        assert_eq!(start["fields"]["model"], "vendor/m-1");
        assert_eq!(start["fields"]["stream"], stream);
        assert_eq!(start["fields"]["url"], "https://h.test");
        assert_eq!(start["fields"]["path"], "/v1");
        let span = start["span"].clone();
        let end = records
            .iter()
            .find(|r| r["t"] == "end" && r["span"] == span)
            .expect("the span ends");
        assert_eq!(end["ok"], true);
        assert_eq!(end["fields"]["status"], 200);
        assert!(end["fields"]["reply_bytes"].as_u64().unwrap() > 0);
        for line in &lines {
            assert!(!line.contains(query_canary), "query key leaked: {line}");
            assert!(!line.contains(header_canary), "header key leaked: {line}");
            assert!(
                !line.to_ascii_lowercase().contains("authorization"),
                "header leaked: {line}"
            );
        }
    }
}

#[tokio::test]
async fn status_errors_never_echo_the_api_key() {
    let echo = r#"{"error":{"message":"bad header Authorization: Bearer test-key-123"}}"#;
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![Scripted::body(401, echo), Scripted::body(400, echo)],
    );
    let req = CompletionRequest::user("hi", 10);
    let unary = model.complete(&req).await.unwrap_err();
    let mut sink = |_: &Delta| {};
    let streamed = model.stream(&req, &mut sink).await.unwrap_err();
    for err in [unary, streamed] {
        assert!(!err.message.contains("test-key-123"), "{}", err.message);
        assert!(err.message.contains("[redacted]"), "{}", err.message);
    }
}

#[tokio::test]
async fn status_errors_redact_a_key_crossing_the_detail_cut() {
    let pad = "x".repeat(290);
    let json = format!(r#"{{"error":{{"message":"{pad}test-key-123 tail"}}}}"#);
    let text = format!("{pad}test-key-123 tail");
    for echo in [json, text] {
        let (model, _) = scripted_model(
            Protocol::OpenAi,
            vec![
                Scripted::body(401, echo.clone()),
                Scripted::body(400, echo.clone()),
            ],
        );
        let req = CompletionRequest::user("hi", 10);
        let unary = model.complete(&req).await.unwrap_err();
        let mut sink = |_: &Delta| {};
        let streamed = model.stream(&req, &mut sink).await.unwrap_err();
        for err in [unary, streamed] {
            assert!(!err.message.contains("test-key"), "{}", err.message);
            assert!(err.message.contains("[redacted]"), "{}", err.message);
        }
    }
}

#[tokio::test]
async fn status_errors_redact_a_key_inside_the_status_prefix() {
    let transport = Arc::new(ScriptedTransport::new(vec![Scripted::body(401, "")]));
    let key = troupekit_core::secret::Secret::new("40".into()).unwrap();
    let model = HttpModel::new(
        "vendor/m-1",
        "m-1",
        endpoint(Protocol::OpenAi, AuthStyle::Bearer),
        Some(key),
        transport,
    )
    .unwrap();
    let err = model
        .complete(&CompletionRequest::user("hi", 10))
        .await
        .unwrap_err();
    assert!(!err.message.contains("40"), "{}", err.message);
}

#[tokio::test]
async fn in_band_errors_never_echo_the_api_key() {
    let error = r#"{"error":{"message":"bad header Authorization: Bearer test-key-123"}}"#;
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![
            Scripted::body(200, error),
            Scripted::body(200, format!("data: {error}\n\n")),
        ],
    );
    let req = CompletionRequest::user("hi", 10);
    let unary = model.complete(&req).await.unwrap_err();
    let mut sink = |_: &Delta| {};
    let streamed = model.stream(&req, &mut sink).await.unwrap_err();
    for err in [unary, streamed] {
        assert!(!err.message.contains("test-key-123"), "{}", err.message);
        assert!(err.message.contains("[redacted]"), "{}", err.message);
    }
}

#[tokio::test]
async fn a_key_that_re_forms_across_the_marker_is_redacted_without_panic() {
    let in_band = r#"{"error":{"message":"]aa"}}"#;
    let transport = Arc::new(ScriptedTransport::new(vec![
        Scripted::body(401, "]aaa"),
        Scripted::body(200, in_band),
    ]));
    let key = troupekit_core::secret::Secret::new("]a".into()).unwrap();
    let model = HttpModel::new(
        "vendor/m-1",
        "m-1",
        endpoint(Protocol::OpenAi, AuthStyle::Bearer),
        Some(key),
        transport,
    )
    .unwrap();
    let req = CompletionRequest::user("hi", 10);
    for _ in 0..2 {
        let err = model.complete(&req).await.unwrap_err();
        assert!(!err.message.contains("]a"), "{}", err.message);
        assert!(err.message.contains("[redacted]"), "{}", err.message);
    }
}

#[tokio::test]
async fn a_declared_error_body_with_unreadable_usage_is_billed_the_bound() {
    let req = CompletionRequest::user("hi", 10);
    let cases = [
        (
            Protocol::OpenAi,
            r#"{"error":{"message":"boom","type":"server_error"},"usage":{}}"#,
        ),
        (
            Protocol::Anthropic,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"boom"},"usage":{}}"#,
        ),
        (
            Protocol::Gemini,
            r#"{"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{}}"#,
        ),
    ];
    for (protocol, body) in cases {
        let (model, _) = scripted_model(protocol, vec![Scripted::body(200, body)]);
        let failed = model.complete_billed(&req).await.unwrap_err();
        assert_eq!(
            (failed.usage.input_tokens, failed.usage.output_tokens),
            (req.max_input_tokens(), 10),
            "{protocol:?}: unreadable usage was billed zero"
        );
    }
}

#[tokio::test]
async fn a_declared_error_body_with_partial_usage_is_billed_the_bound() {
    let req = CompletionRequest::user("hi", 10);
    let cases = [
        (
            Protocol::OpenAi,
            r#"{"error":{"message":"boom","type":"server_error"},"usage":{"prompt_tokens":500}}"#,
        ),
        (
            Protocol::OpenAiCompatible,
            r#"{"error":{"message":"boom","type":"server_error"},"usage":{"prompt_tokens":500}}"#,
        ),
        (
            Protocol::Anthropic,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"boom"},"usage":{"input_tokens":500}}"#,
        ),
        (
            Protocol::Gemini,
            r#"{"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":500}}"#,
        ),
    ];
    for (protocol, body) in cases {
        let (model, _) = scripted_model(protocol, vec![Scripted::body(200, body)]);
        let failed = model.complete_billed(&req).await.unwrap_err();
        assert_eq!(
            (failed.usage.input_tokens, failed.usage.output_tokens),
            (req.max_input_tokens().max(500), 10),
            "{protocol:?}: partial usage was billed as reported"
        );
    }
}

#[tokio::test]
async fn a_declared_error_body_with_complete_usage_is_billed_exactly() {
    let req = CompletionRequest::user("hi", 10);
    let cases = [
        (
            Protocol::OpenAi,
            r#"{"error":{"message":"boom","type":"server_error"},"usage":{"prompt_tokens":5,"completion_tokens":2}}"#,
        ),
        (
            Protocol::Anthropic,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"boom"},"usage":{"input_tokens":5,"output_tokens":2}}"#,
        ),
        (
            Protocol::Gemini,
            r#"{"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}"#,
        ),
    ];
    for (protocol, body) in cases {
        let (model, _) = scripted_model(protocol, vec![Scripted::body(200, body)]);
        let failed = model.complete_billed(&req).await.unwrap_err();
        assert_eq!(
            (failed.usage.input_tokens, failed.usage.output_tokens),
            (5, 2),
            "{protocol:?}: complete usage was not billed exactly"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Seen {
    Absent,
    Empty,
    InputOnly,
    OutputOnly,
    Complete,
}

#[derive(Clone, Copy, Debug)]
enum Out {
    Nothing,
    Text,
    Reasoning,
    ToolCall,
}

fn usage_json(keys: (&str, &str), seen: Seen) -> Option<Value> {
    let (input, output) = match seen {
        Seen::Absent => return None,
        Seen::Empty => (None, None),
        Seen::InputOnly => (Some(500), None),
        Seen::OutputOnly => (None, Some(70)),
        Seen::Complete => (Some(5), Some(2)),
    };
    let mut object = serde_json::Map::new();
    if let Some(n) = input {
        object.insert(keys.0.into(), n.into());
    }
    if let Some(n) = output {
        object.insert(keys.1.into(), n.into());
    }
    Some(Value::Object(object))
}

fn failure_stream(protocol: Protocol, seen: Seen, out: Out, error_usage: bool) -> String {
    use serde_json::json;
    let mut events: Vec<Value> = Vec::new();
    match protocol {
        Protocol::OpenAi | Protocol::OpenAiCompatible => {
            events.push(json!({"choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}));
            let delta = match out {
                Out::Nothing => None,
                Out::Text => Some(json!({"content":"par"})),
                Out::Reasoning => Some(json!({"reasoning_content":"hm"})),
                Out::ToolCall => Some(json!({"tool_calls":[
                    {"index":0,"id":"c1","type":"function","function":{"name":"f","arguments":""}}
                ]})),
            };
            events.extend(delta.map(|d| json!({"choices":[{"index":0,"delta":d}]})));
            events.extend(
                usage_json(("prompt_tokens", "completion_tokens"), seen)
                    .map(|u| json!({"choices":[],"usage":u})),
            );
            events.push(json!({"error":{"code":429,"message":"slow down"}}));
        }
        Protocol::Anthropic => {
            events.push(json!({"type":"message_start","message":{}}));
            events.push(json!({"type":"ping"}));
            let blocks = match out {
                Out::Nothing => vec![],
                Out::Text => vec![
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"par"}}),
                ],
                Out::Reasoning => vec![
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}),
                ],
                Out::ToolCall => vec![json!({"type":"content_block_start","index":0,
                    "content_block":{"type":"tool_use","id":"c1","name":"f","input":{}}})],
            };
            events.extend(blocks);
            events.extend(
                usage_json(("input_tokens", "output_tokens"), seen)
                    .map(|u| json!({"type":"message_delta","delta":{},"usage":u})),
            );
            events.push(
                json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            );
        }
        Protocol::Gemini => {
            events.push(json!({"candidates":[{"content":{"role":"model","parts":[{"text":""}]}}]}));
            let part = match out {
                Out::Nothing => None,
                Out::Text => Some(json!({"text":"par"})),
                Out::Reasoning => Some(json!({"thought":true,"text":"hm"})),
                Out::ToolCall => Some(json!({"functionCall":{"name":"f","args":{}}})),
            };
            events.extend(part.map(|p| json!({"candidates":[{"content":{"parts":[p]}}]})));
            events.extend(
                usage_json(("promptTokenCount", "candidatesTokenCount"), seen)
                    .map(|u| json!({"usageMetadata":u})),
            );
            events.push(json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"}}));
        }
        Protocol::OpenAiResponses => {
            events.push(json!({"type":"response.created","response":{}}));
            events.push(json!({"type":"response.in_progress","response":{}}));
            events.extend(match out {
                Out::Nothing => Some(json!({"type":"response.output_item.added","output_index":0,
                    "item":{"type":"message","content":[]}})),
                Out::Text => Some(
                    json!({"type":"response.output_text.delta","output_index":0,"delta":"par"}),
                ),
                Out::Reasoning => {
                    Some(json!({"type":"response.output_item.added","output_index":0,
                    "item":{"type":"reasoning","id":"r1"}}))
                }
                Out::ToolCall => Some(json!({"type":"response.output_item.added","output_index":0,
                    "item":{"type":"function_call","call_id":"c1","name":"f","arguments":""}})),
            });
            let mut response = json!({"error":{"code":"server_error","message":"boom"}});
            if error_usage {
                response["usage"] = json!({"input_tokens":5,"output_tokens":2});
            }
            events.push(json!({"type":"response.failed","response":response}));
        }
    }
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

/// A stream that fails with an error the provider declares is billed:
/// the usage the error itself carries when complete, else the bound
/// (usage seen earlier only as a per-count floor) once any output started,
/// else what it reported before any output (complete exactly, partial the
/// bound, none zero). Every row is protocol x usage seen x output.
#[tokio::test]
async fn a_stream_that_fails_is_billed_by_the_deny_by_default_rule() {
    let req = CompletionRequest::user("hi", 10);
    let max_in = req.max_input_tokens();
    let seens = [
        Seen::Absent,
        Seen::Empty,
        Seen::InputOnly,
        Seen::OutputOnly,
        Seen::Complete,
    ];
    let outs = [Out::Nothing, Out::Text, Out::Reasoning, Out::ToolCall];
    let mut rows = Vec::new();
    for protocol in [
        Protocol::OpenAi,
        Protocol::OpenAiCompatible,
        Protocol::Anthropic,
        Protocol::Gemini,
    ] {
        for seen in seens {
            for out in outs {
                rows.push((protocol, seen, out, false));
            }
        }
    }
    for out in outs {
        rows.push((Protocol::OpenAiResponses, Seen::Absent, out, false));
        rows.push((Protocol::OpenAiResponses, Seen::Absent, out, true));
    }
    assert_eq!(rows.len(), 88);
    let mut wrong = Vec::new();
    for (protocol, seen, out, error_usage) in rows {
        let started = !matches!(out, Out::Nothing);
        let want = match (error_usage, seen, started) {
            (true, _, _) => (5, 2),
            (_, Seen::Absent | Seen::Empty, false) => (0, 0),
            (_, Seen::Complete, false) => (5, 2),
            (_, Seen::Absent | Seen::Empty | Seen::Complete, true) => (max_in, 10),
            (_, Seen::InputOnly, _) => (max_in.max(500), 10),
            (_, Seen::OutputOnly, _) => (max_in, 70),
        };
        let body = failure_stream(protocol, seen, out, error_usage);
        let (model, _) = scripted_model(protocol, vec![Scripted::chunked(&body, 16)]);
        let failed = model
            .stream_billed(&req, &mut |_: &Delta| {})
            .await
            .unwrap_err();
        let got = (failed.usage.input_tokens, failed.usage.output_tokens);
        if got != want {
            wrong.push(format!(
                "{protocol:?} usage {seen:?} output {out:?} error usage {error_usage}: billed {got:?}, want {want:?}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Streams a failed reply must bill by the rule even when the error chunk
/// carries output itself, the output sits in metadata, or an earlier usage
/// was only partial. Input: protocol, SSE events, billed usage. Output: none.
#[tokio::test]
async fn a_stream_that_fails_after_awkward_output_shapes_is_billed_the_bound() {
    use serde_json::json;
    let req = CompletionRequest::user("hi", 10);
    let bound = (req.max_input_tokens(), 10);
    let floored = (req.max_input_tokens().max(500), 10);
    let chat_error = json!({"error":{"code":429,"message":"slow down"}});
    let gemini_error = json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"}});
    let responses_failed = json!({"type":"response.failed","response":{"error":{"code":"server_error","message":"boom"}}});
    type Case = (&'static str, Protocol, Vec<Value>, (u64, u64));
    let cases: Vec<Case> = vec![
        (
            "anthropic usage, content, empty delta usage, error",
            Protocol::Anthropic,
            vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"par"}}),
                json!({"type":"message_delta","delta":{},"usage":{}}),
                json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            ],
            bound,
        ),
        (
            "gemini usage on a finish chunk, more content, error",
            Protocol::Gemini,
            vec![
                json!({"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}),
                json!({"candidates":[{"content":{"parts":[{"text":"more"}]}}]}),
                gemini_error.clone(),
            ],
            bound,
        ),
        (
            "chat prompt-only usage after a finish chunk, error",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{"content":"par"}}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":500}}),
                chat_error.clone(),
            ],
            floored,
        ),
        (
            "chat prompt-only usage after an empty finish chunk, error",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":500}}),
                chat_error.clone(),
            ],
            floored,
        ),
        (
            "chat first chunk carries content and an error",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{"content":"par"}}],"error":{"code":429,"message":"slow down"}}),
            ],
            bound,
        ),
        (
            "gemini first chunk carries content and an error",
            Protocol::Gemini,
            vec![
                json!({"candidates":[{"content":{"parts":[{"text":"par"}]}}],"error":{"code":503,"message":"boom","status":"UNAVAILABLE"}}),
            ],
            bound,
        ),
        (
            "chat logprobs with tokens",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{},"logprobs":{"content":[{"token":"a","logprob":-0.1}]}}]}),
                chat_error.clone(),
            ],
            bound,
        ),
        (
            "chat non-empty content filter results",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{},"content_filter_results":{"hate":{"filtered":false}}}]}),
                chat_error.clone(),
            ],
            bound,
        ),
        (
            "chat null logprobs and empty filter results",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{"role":"assistant","content":""},"logprobs":null,"content_filter_results":{}}]}),
                chat_error.clone(),
            ],
            (0, 0),
        ),
        (
            "responses message item added with content",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.output_item.added","output_index":0,
                    "item":{"type":"message","content":[{"type":"output_text","text":"par"}]}}),
                responses_failed.clone(),
            ],
            bound,
        ),
        (
            "responses response.created with output items",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.created","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"par"}]}]}}),
                responses_failed.clone(),
            ],
            bound,
        ),
        (
            "responses response.queued with output items",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.queued","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"par"}]}]}}),
                responses_failed.clone(),
            ],
            bound,
        ),
        (
            "responses response.in_progress with output items",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.in_progress","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"par"}]}]}}),
                responses_failed.clone(),
            ],
            bound,
        ),
        (
            "responses response.incomplete with output items",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.incomplete","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"par"}]}]}}),
                responses_failed.clone(),
            ],
            bound,
        ),
        (
            "responses failed with output items and no usage",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.failed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"par"}]}],"error":{"code":"server_error","message":"boom"}}}),
            ],
            bound,
        ),
        (
            "responses lifecycle with empty output",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.created","response":{"output":[]}}),
                responses_failed.clone(),
            ],
            (0, 0),
        ),
        (
            "chat error chunk with complete usage, no output",
            Protocol::OpenAi,
            vec![
                json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":5,"completion_tokens":7}}),
            ],
            (5, 7),
        ),
        (
            "chat error chunk with complete usage after output",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{"content":"par"}}]}),
                json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":5,"completion_tokens":7}}),
            ],
            (5, 7),
        ),
        (
            "chat error chunk with partial usage, no output",
            Protocol::OpenAi,
            vec![json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":500}})],
            floored,
        ),
        (
            "chat error chunk with partial usage after output",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{"content":"par"}}]}),
                json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":500}}),
            ],
            floored,
        ),
        (
            "gemini error chunk with complete usage, no output",
            Protocol::Gemini,
            vec![
                json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":7}}),
            ],
            (5, 7),
        ),
        (
            "gemini error chunk with complete usage after output",
            Protocol::Gemini,
            vec![
                json!({"candidates":[{"content":{"parts":[{"text":"par"}]}}]}),
                json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":7}}),
            ],
            (5, 7),
        ),
        (
            "gemini error chunk with partial usage, no output",
            Protocol::Gemini,
            vec![
                json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":500}}),
            ],
            floored,
        ),
        (
            "gemini error chunk with partial usage after output",
            Protocol::Gemini,
            vec![
                json!({"candidates":[{"content":{"parts":[{"text":"par"}]}}]}),
                json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":500}}),
            ],
            floored,
        ),
        (
            "chat error usage lower than the usage seen after output",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{"content":"par"}}]}),
                json!({"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":9}}),
                json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":5,"completion_tokens":1}}),
            ],
            (50, 9),
        ),
        (
            "chat error usage lower than the usage seen, no output",
            Protocol::OpenAi,
            vec![
                json!({"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":9}}),
                json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":5,"completion_tokens":1}}),
            ],
            (50, 9),
        ),
        (
            "chat error usage lower in one count than the usage seen",
            Protocol::OpenAi,
            vec![
                json!({"choices":[{"index":0,"delta":{"content":"par"}}]}),
                json!({"choices":[],"usage":{"prompt_tokens":50,"completion_tokens":1}}),
                json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":5,"completion_tokens":9}}),
            ],
            (50, 9),
        ),
        (
            "gemini error usage lower than the usage seen after output",
            Protocol::Gemini,
            vec![
                json!({"candidates":[{"content":{"parts":[{"text":"par"}]}}],"usageMetadata":{"promptTokenCount":50,"candidatesTokenCount":9}}),
                json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1}}),
            ],
            (50, 9),
        ),
        (
            "gemini error usage lower than the usage seen, no output",
            Protocol::Gemini,
            vec![
                json!({"usageMetadata":{"promptTokenCount":50,"candidatesTokenCount":9}}),
                json!({"error":{"code":503,"message":"boom","status":"UNAVAILABLE"},"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1}}),
            ],
            (50, 9),
        ),
        (
            "responses failed usage lower than the usage seen",
            Protocol::OpenAiResponses,
            vec![
                json!({"type":"response.incomplete","response":{"output":[],"usage":{"input_tokens":50,"output_tokens":9}}}),
                json!({"type":"response.failed","response":{"error":{"code":"server_error","message":"boom"},"usage":{"input_tokens":5,"output_tokens":1}}}),
            ],
            (50, 9),
        ),
        (
            "anthropic error event carries no usage",
            Protocol::Anthropic,
            vec![
                json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
            ],
            (0, 0),
        ),
    ];
    let mut wrong = Vec::new();
    for (name, protocol, events, want) in cases {
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        let (model, _) = scripted_model(protocol, vec![Scripted::chunked(&body, 16)]);
        let failed = model
            .stream_billed(&req, &mut |_: &Delta| {})
            .await
            .unwrap_err();
        let got = (failed.usage.input_tokens, failed.usage.output_tokens);
        if got != want {
            wrong.push(format!("{name}: billed {got:?}, want {want:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An error chunk that repeats the folded counts and adds cache reads must
/// not lower the bill: reads are billed below input, so the merge keeps the
/// smaller read count. Input: none. Output: none.
#[tokio::test]
async fn a_stream_error_that_reports_cache_reads_never_lowers_the_bill() {
    use serde_json::json;
    use troupekit_providers::catalog::Price;
    let price = Price {
        input_usd_micros_per_mtok: 3_000_000,
        output_usd_micros_per_mtok: 15_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: Some(300_000),
        cache_write_usd_micros_per_mtok: None,
    };
    let req = CompletionRequest::user("hi", 10);
    let events = [
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":9}}),
        json!({"error":{"code":429,"message":"slow down"},"usage":{"prompt_tokens":1000,"completion_tokens":9,"prompt_tokens_details":{"cached_tokens":1000}}}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let (model, _) = scripted_model(Protocol::OpenAi, vec![Scripted::chunked(&body, 16)]);
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(price.cost_usd_micros(&failed.usage), 3135);
}

/// A usage chunk that reports a zero count and omits the other is a partial
/// report, not an absent one: a declared error after it with no usage bills
/// the bound. Input: none. Output: none.
#[tokio::test]
async fn a_partial_zero_usage_report_is_not_absent_usage() {
    use serde_json::json;
    let req = CompletionRequest::user("hi", 10);
    let events = [
        json!({"choices":[],"usage":{"prompt_tokens":0}}),
        json!({"error":{"code":429,"message":"slow down"}}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let (model, _) = scripted_model(Protocol::OpenAi, vec![Scripted::chunked(&body, 16)]);
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: req.max_input_tokens(),
            output_tokens: u64::from(req.max_tokens),
            ..Default::default()
        }
    );
}

fn priced_catalog(write: &str, read: &str) -> troupekit_providers::Catalog {
    let text = format!(
        "[[vendor]]\nid = \"v\"\nname = \"V\"\nprotocol = \"openai_compatible\"\nbase_url = \"https://v.test/v1\"\nauth = \"bearer\"\nprice_source = \"https://v.test/prices\"\n[[vendor.model]]\nid = \"m\"\ncontext_window = 100000\ninput_usd_micros_per_mtok = 3000000\noutput_usd_micros_per_mtok = 15000000\nprice_verified = true\ncache_read_usd_micros_per_mtok = {read}\ncache_write_usd_micros_per_mtok = {write}\n"
    );
    troupekit_providers::Catalog::load(&text).unwrap()
}

/// An error chunk after a folded usage report never bills below the cost of
/// either report under the model's own price, even when a cache write is
/// priced at plain input or a cache read at plain input. Input: none.
/// Output: none.
#[tokio::test]
async fn a_stream_error_never_bills_below_the_cost_of_any_report() {
    use serde_json::json;
    let rows = [
        (
            "6000000",
            "300000",
            json!({"prompt_tokens":100000,"completion_tokens":5}),
            json!({"prompt_tokens":100000,"completion_tokens":5,
                   "prompt_tokens_details":{"cache_write_tokens":100000}}),
        ),
        (
            "6000000",
            "300000",
            json!({"prompt_tokens":1000,"completion_tokens":5}),
            json!({"prompt_tokens":1000,"completion_tokens":5,
                   "prompt_tokens_details":{"cached_tokens":1000}}),
        ),
    ];
    for (write, read, folded, carried) in rows {
        let catalog = priced_catalog(write, read);
        let price = catalog.price("v/m").unwrap();
        let events = [
            json!({"choices":[],"usage":folded}),
            json!({"error":{"code":429,"message":"slow down"},"usage":carried}),
        ];
        let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        let transport = Arc::new(ScriptedTransport::new(vec![Scripted::chunked(&body, 16)]));
        let model = catalog.connect_with("v/m", test_key(), transport).unwrap();
        let req = CompletionRequest::user("hi", 10);
        let failed = model
            .stream_billed(&req, &mut |_: &Delta| {})
            .await
            .unwrap_err();
        let cost = |u: &Value| {
            let n = |k: &str| u[k].as_u64().unwrap_or(0);
            price.cost_usd_micros(&Usage {
                input_tokens: n("prompt_tokens"),
                output_tokens: n("completion_tokens"),
                cache_read_tokens: u["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0),
                cache_write_tokens: u["prompt_tokens_details"]["cache_write_tokens"]
                    .as_u64()
                    .unwrap_or(0),
                ..Default::default()
            })
        };
        let floor = cost(&events[0]["usage"]).max(cost(&events[1]["usage"]));
        assert!(
            price.cost_usd_micros(&failed.usage) >= floor,
            "{:?} bills below {floor}",
            failed.usage
        );
    }
}

/// A declared error that carries complete usage with cached tokens and no
/// earlier usage was folded bills that report unchanged, so the cached
/// input is priced at the cache-read rate. Input: none. Output: none.
#[tokio::test]
async fn a_stream_error_with_no_earlier_usage_bills_its_cache_reads_unchanged() {
    use serde_json::json;
    let failed_event = json!({"type":"response.failed","response":{
        "status":"failed",
        "usage":{"input_tokens":2000,"output_tokens":100,
                 "input_tokens_details":{"cached_tokens":1500}},
        "error":{"code":"server_error","message":"boom"}}});
    let body = format!("data: {failed_event}\n\n");
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(&body, 16)],
    );
    let failed = model
        .stream_billed(&CompletionRequest::user("hi", 10), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: 2000,
            output_tokens: 100,
            cache_read_tokens: 1500,
            ..Default::default()
        }
    );
}

/// A declared error that carries no usage counts after a folded report with
/// cached input leaves that report billed exactly, at the cache-read rate.
/// Input: none. Output: none.
#[tokio::test]
async fn an_error_without_usage_after_a_chat_report_bills_the_report_exactly() {
    use serde_json::json;
    let catalog = priced_catalog("3750000", "300000");
    let price = catalog.price("v/m").unwrap();
    let events = [
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":9,
               "prompt_tokens_details":{"cached_tokens":1000}}}),
        json!({"error":{"code":429,"message":"slow down"}}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let transport = Arc::new(ScriptedTransport::new(vec![Scripted::chunked(&body, 16)]));
    let model = catalog.connect_with("v/m", test_key(), transport).unwrap();
    let failed = model
        .stream_billed(&CompletionRequest::user("hi", 10), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    let folded = Usage {
        input_tokens: 1000,
        output_tokens: 9,
        cache_read_tokens: 1000,
        ..Default::default()
    };
    assert_eq!(
        failed.usage,
        Usage {
            cost_usd_micros: price.cost_usd_micros(&folded),
            ..folded
        }
    );
}

/// A `response.failed` with no usage after a usage-carrying event bills the
/// folded report exactly, keeping its cache reads. Input: none. Output: none.
#[tokio::test]
async fn a_failed_response_without_usage_after_a_report_bills_the_report_exactly() {
    use serde_json::json;
    let events = [
        json!({"type":"response.completed","response":{
            "usage":{"input_tokens":1000,"output_tokens":9,
                     "input_tokens_details":{"cached_tokens":1000}}}}),
        json!({"type":"response.failed","response":{
            "status":"failed","error":{"code":"server_error","message":"boom"}}}),
    ];
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(&body, 16)],
    );
    let failed = model
        .stream_billed(&CompletionRequest::user("hi", 10), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: 1000,
            output_tokens: 9,
            cache_read_tokens: 1000,
            ..Default::default()
        }
    );
}

/// A `response.failed` with partial usage and a cache write breakdown keeps
/// every reported count, bills the 30 minute writes short and the rest long,
/// and raises only the missing output count to the bound. Input: none.
/// Output: none.
#[tokio::test]
async fn a_failed_response_with_partial_usage_bills_its_cache_writes_by_their_split() {
    use serde_json::json;
    let failed_event = json!({"type":"response.failed","response":{
        "status":"failed",
        "usage":{"input_tokens":2000,
                 "input_tokens_details":{"cached_tokens":200,"cache_write_tokens":1500,
                     "cache_write_tokens_details":{"ttl_30m_tokens":500,"ttl_12h_tokens":1000}}},
        "error":{"code":"server_error","message":"boom"}}});
    let body = format!("data: {failed_event}\n\n");
    let (model, _) = scripted_model(
        Protocol::OpenAiResponses,
        vec![Scripted::chunked(&body, 16)],
    );
    let req = CompletionRequest::user("hi", 10);
    let failed = model
        .stream_billed(&req, &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(
        failed.usage,
        Usage {
            input_tokens: 2000,
            output_tokens: u64::from(req.max_tokens),
            cache_read_tokens: 200,
            cache_write_tokens: 1500,
            cache_write_1h_tokens: 1000,
            ..Default::default()
        }
    );
}

/// A declared error body that carries generated output in the shape of its
/// own protocol may have been billed, so with no usage it bills the bound.
/// Input: none. Output: none.
#[tokio::test]
async fn a_declared_error_body_with_output_of_any_protocol_is_billed_the_bound() {
    use serde_json::json;
    let req = CompletionRequest::user("hi", 10);
    let bound = Usage {
        input_tokens: req.max_input_tokens(),
        output_tokens: u64::from(req.max_tokens),
        ..Default::default()
    };
    let cases = [
        (
            Protocol::OpenAi,
            json!({"error":{"code":500,"message":"x"},
                   "choices":[{"message":{"role":"assistant","content":"par"}}]}),
        ),
        (
            Protocol::OpenAi,
            json!({"error":{"code":500,"message":"x"},
                   "choices":[{"message":{"tool_calls":[{"id":"c1"}]}}]}),
        ),
        (
            Protocol::Gemini,
            json!({"error":{"code":503,"message":"x","status":"UNAVAILABLE"},
                   "candidates":[{"content":{"parts":[{"text":"par"}]}}]}),
        ),
        (
            Protocol::Anthropic,
            json!({"type":"error","error":{"type":"overloaded_error","message":"x"},
                   "content":[{"type":"text","text":"par"}]}),
        ),
    ];
    for (protocol, body) in cases {
        let (model, _) = scripted_model(protocol, vec![Scripted::body(200, body.to_string())]);
        let failed = model.complete_billed(&req).await.unwrap_err();
        assert_eq!(
            (failed.usage.input_tokens, failed.usage.output_tokens),
            (bound.input_tokens, bound.output_tokens),
            "{protocol:?} {body}"
        );
    }
    let empty = json!({"error":{"code":500,"message":"x"},"choices":[]});
    let (model, _) = scripted_model(
        Protocol::OpenAi,
        vec![Scripted::body(200, empty.to_string())],
    );
    let failed = model.complete_billed(&req).await.unwrap_err();
    assert_eq!(failed.usage, Usage::default());
}

#[test]
fn a_keyless_endpoint_sends_no_auth_header_even_with_a_key() {
    let req = CompletionRequest::user("hi", 10);
    let r = endpoint(Protocol::OpenAiCompatible, AuthStyle::NoKey)
        .request("m", test_key().as_ref(), &req, false)
        .unwrap();
    for name in ["authorization", "x-api-key", "x-goog-api-key"] {
        assert!(r.header(name).is_none(), "{name}");
    }
}

#[test]
fn an_encode_error_wins_over_a_missing_key() {
    let mut req = CompletionRequest::user("hi", 10);
    let keyed = endpoint(Protocol::OpenAi, AuthStyle::Bearer);
    let missing = keyed.request("m", None, &req, false).unwrap_err();
    assert_eq!(missing.kind, ProviderErrorKind::Auth);
    assert_eq!(missing.message, "this endpoint needs an API key");
    req.messages.clear();
    let unencodable = keyed.request("m", None, &req, false).unwrap_err();
    assert_eq!(unencodable.kind, ProviderErrorKind::BadRequest);
}

fn planted_model(base_url: String, transport: Arc<dyn Transport>) -> HttpModel {
    let endpoint = Endpoint {
        protocol: Protocol::OpenAi,
        base_url,
        auth: AuthStyle::Bearer,
        quirks: Quirks::default(),
    };
    let key = troupekit_core::secret::Secret::new(PLANTED_KEY.into()).unwrap();
    HttpModel::new("vendor/m-1", "m-1", endpoint, Some(key), transport).unwrap()
}

/// A 127.0.0.1 server that starts one stream and then goes silent.
#[cfg(feature = "reqwest")]
fn stalling_server() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = socket.read(&mut [0u8; 8192]).unwrap();
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                    content-length: 1000\r\n\r\n: planted prompt\n\n";
        socket.write_all(head.as_bytes()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
    });
    url
}

#[cfg(feature = "reqwest")]
#[tokio::test]
async fn a_failed_model_call_says_why_without_its_text() {
    use std::time::Duration;
    use troupekit_providers::reqwest_transport::ReqwestTransport;
    let test = "http_model::a_failed_model_call_says_why_without_its_text";
    if let Some(seen) = traced_and_logged(test) {
        let want = ["server", "decode", "network", "stalled"].map(|why| ("error", why));
        assert_failures(&seen, "model.http", &want);
        return;
    }
    let tracer = child_tracer();
    let req = CompletionRequest::user(PLANTED_PROMPT, 10);
    let replies = [(500, PLANTED_PROMPT), (200, "not json, planted prompt")];
    for (status, body) in replies {
        let transport = ScriptedTransport::new(vec![Scripted::body(status, body)]);
        let model = planted_model("https://gw.test/v1".into(), Arc::new(transport));
        tracer.in_scope(model.complete(&req)).await.unwrap_err();
    }
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let transport = Arc::new(ReqwestTransport::new().unwrap());
    let model = planted_model(format!("http://{closed}/{PLANTED_KEY}/v1"), transport);
    tracer.in_scope(model.complete(&req)).await.unwrap_err();
    let transport =
        ReqwestTransport::with_timeouts(Duration::from_secs(5), Duration::from_millis(200));
    let model = planted_model(stalling_server(), Arc::new(transport.unwrap()));
    let mut ignore = |_: &Delta| {};
    let stream = model.stream(&req, &mut ignore);
    tracer.in_scope(stream).await.unwrap_err();
}
