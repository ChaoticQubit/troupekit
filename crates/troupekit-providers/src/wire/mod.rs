//! The wire protocols: pure encode and decode functions, no I/O.
//!
//! Each protocol module turns a [`CompletionRequest`] into JSON and wire
//! JSON back into [`Delta`]s; [`Fold`](crate::fold::Fold) turns deltas into
//! the response.

pub mod anthropic;
pub mod gemini;
pub mod openai;
pub mod openai_responses;

use crate::request::{CompletionRequest, Delta};
use crate::sse::SseEvent;
use crate::status::{decode_error, kind_for_status};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use troupekit_core::error::{ProviderError, ProviderErrorKind};

/// The wire protocols Troupekit speaks.
///
/// OpenAI-compatible vendors use the OpenAI Chat Completions encoding with
/// their own [`Quirks`]. `OpenAiResponses` is the OpenAI Responses API; a
/// catalog model row selects it with `api = "responses"`. Serializes as
/// `anthropic`, `openai`, `gemini`, `openai_compatible`, `openai_responses`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Protocol {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
    #[serde(rename = "openai_responses")]
    OpenAiResponses,
}

/// How a vendor takes its API key: a bearer token, an `x-api-key` or
/// `x-goog-api-key` header, or no key at all for local servers.
///
/// Serializes as `bearer`, `x-api-key`, `x-goog-api-key`, `none`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthStyle {
    #[serde(rename = "bearer")]
    Bearer,
    #[serde(rename = "x-api-key")]
    XApiKey,
    #[serde(rename = "x-goog-api-key")]
    XGoogApiKey,
    #[serde(rename = "none")]
    NoKey,
}

/// Which JSON field carries the output token cap on the OpenAI wire.
///
/// OpenAI's own reasoning models want `max_completion_tokens`. Serializes
/// as `max_tokens` or `max_completion_tokens`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    #[default]
    MaxTokens,
    MaxCompletionTokens,
}

/// How a vendor takes a requested output JSON Schema: as a JSON Schema,
/// as plain JSON mode, or not at all (the schema is then left out and
/// the caller validates the output).
///
/// Serializes as `json_schema`, `json_object`, `none`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchemaMode {
    #[default]
    #[serde(rename = "json_schema")]
    JsonSchema,
    #[serde(rename = "json_object")]
    JsonObject,
    #[serde(rename = "none")]
    Unsupported,
}

/// The `reasoning_effort` a Chat Completions request asks for.
///
/// Serializes as `none`, `minimal`, `low`, `medium`, `high`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    /// The wire string of this effort.
    pub fn as_str(self) -> &'static str {
        match self {
            ReasoningEffort::None => "none",
            ReasoningEffort::Minimal => "minimal",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
        }
    }
}

/// Per-vendor differences inside one protocol, read from the catalog.
///
/// `developer_role` sends system text on the Responses API as a `developer`
/// message; false sends a `system` one, for servers that only know that role.
///
/// `store` asks OpenAI to keep the response server-side; it applies to the
/// Responses API only and defaults to false.
///
/// Every field has a default, so most vendors set none of them; unknown
/// fields are rejected so a typo cannot pass silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quirks {
    pub max_tokens_field: MaxTokensField,
    pub stream_usage: bool,
    pub output_schema: SchemaMode,
    pub temperature: bool,
    pub prompt_cache_key: bool,
    pub store: bool,
    pub tools_reasoning_effort: Option<ReasoningEffort>,
    pub developer_role: bool,
}

impl Default for Quirks {
    fn default() -> Self {
        Self {
            max_tokens_field: MaxTokensField::MaxTokens,
            stream_usage: true,
            output_schema: SchemaMode::JsonSchema,
            temperature: true,
            prompt_cache_key: false,
            store: false,
            tools_reasoning_effort: None,
            developer_role: true,
        }
    }
}

/// Encodes `req` as the JSON body `protocol` expects for wire `model`.
///
/// Pure, so goldens pin the exact shape. The model name never changes the
/// body beyond its `model` field. On the Chat Completions encoding (`OpenAi`
/// and `OpenAiCompatible`), a request that carries tools also carries
/// `reasoning_effort` when [`Quirks::tools_reasoning_effort`] is set; the
/// catalog sets it per model.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `BadRequest` when the request
/// cannot be expressed: no message is left to send, or the protocol's
/// encoder refuses a part.
pub fn encode(
    protocol: Protocol,
    quirks: &Quirks,
    model: &str,
    req: &CompletionRequest,
    stream: bool,
) -> Result<Value, ProviderError> {
    let req = &req.sendable_with(
        protocol == Protocol::Anthropic,
        protocol == Protocol::OpenAiResponses,
    )?;
    match protocol {
        Protocol::Anthropic => anthropic::encode(quirks, model, req, stream),
        Protocol::OpenAi | Protocol::OpenAiCompatible => {
            let mut body = openai::encode(quirks, model, req, stream)?;
            if !req.tools.is_empty()
                && let Some(effort) = quirks.tools_reasoning_effort
            {
                body["reasoning_effort"] = Value::from(effort.as_str());
            }
            Ok(body)
        }
        Protocol::OpenAiResponses => openai_responses::encode(quirks, model, req, stream),
        Protocol::Gemini => gemini::encode(quirks, model, req, stream),
    }
}

/// Turns a whole unary reply `body` into the deltas a stream of the
/// same reply would yield, so both paths share one `Fold`.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `Decode` for a malformed body, or
/// the error the body carries.
pub fn decode_body(protocol: Protocol, body: &Value) -> Result<Vec<Delta>, ProviderError> {
    match protocol {
        Protocol::Anthropic => anthropic::decode_body(body),
        Protocol::OpenAi | Protocol::OpenAiCompatible => openai::decode_body(body),
        Protocol::Gemini => gemini::decode_body(body),
        Protocol::OpenAiResponses => openai_responses::decode_body(body),
    }
}

/// The usage a whole reply `body` of `protocol` reports, read even when
/// the body declares an error, as a usage delta, empty when the body
/// reports none.
pub(crate) fn body_usage(protocol: Protocol, body: &Value) -> Delta {
    match protocol {
        Protocol::Anthropic => anthropic::body_usage(body),
        Protocol::OpenAi | Protocol::OpenAiCompatible => openai::body_usage(body),
        Protocol::Gemini => gemini::body_usage(body),
        Protocol::OpenAiResponses => openai_responses::body_usage(body),
    }
}

/// Reports whether a whole reply `body` of `protocol` may have been billed
/// though it reports no complete usage: it carries output content in its
/// protocol's shape (items, choices, content blocks or candidates), or its
/// usage object is present but misses the input or the output count
/// (partial or malformed). A declared error with no usage and no output is
/// free, one with complete usage is billed that usage, any other is billed
/// the bound.
pub(crate) fn body_may_be_billed(protocol: Protocol, body: &Value) -> bool {
    let key = match protocol {
        Protocol::Gemini => "usageMetadata",
        _ => "usage",
    };
    let present = body.get(key).is_some_and(|u| !u.is_null());
    let partial = present && !usage_complete(&body_usage(protocol, body));
    let output = match protocol {
        Protocol::OpenAiResponses => openai_responses::body_has_output(body),
        Protocol::OpenAi | Protocol::OpenAiCompatible => !blank(&body["choices"]),
        Protocol::Anthropic => !blank(&body["content"]),
        Protocol::Gemini => !blank(&body["candidates"]),
    };
    output || partial
}

/// Reports whether a usage `delta` carries both the input and the output
/// count, the one rule every protocol shares for billing a declared error
/// exactly. A delta missing either is partial and bills the bound.
pub(crate) fn usage_complete(delta: &Delta) -> bool {
    matches!(
        delta,
        Delta::Usage {
            input_tokens: Some(_),
            output_tokens: Some(_),
            ..
        }
    )
}

/// The streaming decoder for one reply, chosen by protocol.
///
/// Make a new one per reply; it keeps per-reply state such as which tool
/// calls have started.
///
/// # Examples
///
/// ```
/// use troupekit_providers::Delta;
/// use troupekit_providers::sse::SseEvent;
/// use troupekit_providers::wire::{Decoder, Protocol};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mut decoder = Decoder::new(Protocol::OpenAi);
/// let event = SseEvent {
///     event: None,
///     data: r#"{"choices":[{"index":0,"delta":{"content":"Hi"}}]}"#.into(),
/// };
/// assert_eq!(decoder.sse(&event)?, vec![Delta::TextDelta { text: "Hi".into() }]);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub enum Decoder {
    Anthropic(anthropic::StreamDecoder),
    OpenAi(openai::StreamDecoder),
    Gemini(gemini::StreamDecoder),
    OpenAiResponses(openai_responses::StreamDecoder),
}

impl Decoder {
    /// Starts a decoder for one streamed reply of `protocol`.
    ///
    /// Use one per reply; it holds per-reply state.
    pub fn new(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Anthropic => Decoder::Anthropic(Default::default()),
            Protocol::OpenAi | Protocol::OpenAiCompatible => Decoder::OpenAi(Default::default()),
            Protocol::Gemini => Decoder::Gemini(Default::default()),
            Protocol::OpenAiResponses => Decoder::OpenAiResponses(Default::default()),
        }
    }

    /// Decodes the parsed `data` of one stream event and returns its
    /// deltas.
    ///
    /// Callers that hold raw server-sent events use
    /// [`sse`](Decoder::sse) instead.
    ///
    /// # Errors
    ///
    /// Returns the error an error event carries, or a [`ProviderError`] of
    /// kind `Decode` for an event the protocol does not shape that way.
    pub fn event(&mut self, data: &Value) -> Result<Vec<Delta>, ProviderError> {
        match self {
            Decoder::Anthropic(d) => d.event(data),
            Decoder::OpenAi(d) => d.event(data),
            Decoder::Gemini(d) => d.event(data),
            Decoder::OpenAiResponses(d) => d.event(data),
        }
    }

    /// Reports whether any event so far may have generated tokens, so a
    /// stream that fails now may have been billed for output. Each decoder
    /// lists the few events that carry none; every other event counts.
    pub(crate) fn output_started(&self) -> bool {
        match self {
            Decoder::Anthropic(d) => d.output_started(),
            Decoder::OpenAi(d) => d.output_started(),
            Decoder::Gemini(d) => d.output_started(),
            Decoder::OpenAiResponses(d) => d.output_started(),
        }
    }

    /// Takes the usage the error that ended the stream reported, when the
    /// protocol sends usage on its error event and no delta carried it.
    /// Anthropic `error` events carry none.
    pub(crate) fn take_error_usage(&mut self) -> Option<Delta> {
        match self {
            Decoder::OpenAi(d) => d.take_error_usage(),
            Decoder::Gemini(d) => d.take_error_usage(),
            Decoder::OpenAiResponses(d) => d.take_error_usage(),
            Decoder::Anthropic(_) => None,
        }
    }

    /// Decodes one server-sent `event`: skips empty data and the OpenAI
    /// `[DONE]` marker, parses the JSON and hands it to
    /// [`event`](Decoder::event).
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `Decode` when the data is not
    /// JSON, else the errors of `event`.
    pub fn sse(&mut self, event: &SseEvent) -> Result<Vec<Delta>, ProviderError> {
        let data = event.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(Vec::new());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|e| decode_error(format!("event data is not JSON: {e}")))?;
        self.event(&value)
    }
}

pub(crate) fn push_turn(turns: &mut Vec<Value>, role: &str, key: &str, items: Vec<Value>) {
    if items.is_empty() {
        return;
    }
    if let Some(last) = turns.last_mut()
        && last["role"] == role
        && let Some(existing) = last[key].as_array_mut()
    {
        existing.extend(items);
        return;
    }
    let mut turn = Map::new();
    turn.insert("role".into(), Value::from(role));
    turn.insert(key.into(), Value::Array(items));
    turns.push(Value::Object(turn));
}

/// Whether `value` holds nothing: null, an empty string, or an array or
/// object whose every element is itself blank. Any other value may carry
/// generated tokens.
pub(crate) fn blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Array(items) => items.iter().all(blank),
        Value::Object(fields) => fields.values().all(blank),
        _ => false,
    }
}

pub(crate) fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

pub(crate) fn u64_at(value: &Value, pointer: &str) -> Option<u64> {
    value.pointer(pointer).and_then(Value::as_u64)
}

pub(crate) fn index_at(value: &Value, pointer: &str) -> Result<u32, ProviderError> {
    u64_at(value, pointer)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| decode_error(format!("missing or bad index at {pointer}")))
}

pub(crate) fn position(i: usize) -> Result<u32, ProviderError> {
    u32::try_from(i).map_err(|_| decode_error("too many parts in one reply"))
}

pub(crate) fn text_delta(text: Option<&str>) -> Option<Delta> {
    text.filter(|t| !t.is_empty())
        .map(|t| Delta::TextDelta { text: t.to_owned() })
}

pub(crate) fn error_object(error: &Value) -> ProviderError {
    let kind = u64_at(error, "/code")
        .and_then(|c| u16::try_from(c).ok())
        .map(kind_for_status)
        .unwrap_or(ProviderErrorKind::Server);
    ProviderError::new(
        kind,
        str_at(error, "/message")
            .unwrap_or("provider error")
            .to_owned(),
    )
}
