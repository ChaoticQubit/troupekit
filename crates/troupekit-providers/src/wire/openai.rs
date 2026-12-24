use super::{
    MaxTokensField, Quirks, SchemaMode, error_object, index_at, position, str_at, text_delta,
    u64_at,
};
use crate::request::{CompletionRequest, Delta, StopReason};
use crate::status::{bad_request, decode_error};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use troupekit_core::error::ProviderError;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};

/// Encodes `req` as an OpenAI Chat Completions body for `model`, shaped
/// by the vendor `quirks`.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `BadRequest` for parts this wire
/// cannot carry, such as text in a tool turn or images from the assistant.
pub fn encode(
    quirks: &Quirks,
    model: &str,
    req: &CompletionRequest,
    stream: bool,
) -> Result<Value, ProviderError> {
    let mut messages = Vec::new();
    if let Some(system) = req.system_text() {
        messages.push(json!({"role": "system", "content": system}));
    }
    for m in &req.messages {
        match m.role {
            Role::System => {}
            Role::User => messages.push(json!({"role": "user", "content": user_content(m)?})),
            Role::Assistant => messages.push(assistant(m)?),
            Role::Tool => {
                for part in &m.parts {
                    match part {
                        ContentPart::ToolResult {
                            call_id, content, ..
                        } => messages.push(
                            json!({"role": "tool", "tool_call_id": call_id, "content": content}),
                        ),
                        _ => {
                            return Err(bad_request(
                                "a tool turn may only hold tool results on this wire",
                            ));
                        }
                    }
                }
            }
        }
    }
    let mut body = json!({"model": model, "messages": messages});
    let cap = match quirks.max_tokens_field {
        MaxTokensField::MaxTokens => "max_tokens",
        MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
    };
    body[cap] = json!(req.max_tokens);
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.schema}}))
            .collect();
    }
    if let (true, Some(t)) = (quirks.temperature, req.temperature) {
        body["temperature"] = json!(t);
    }
    if let Some(schema) = &req.output_schema {
        match quirks.output_schema {
            SchemaMode::JsonSchema => {
                body["response_format"] = json!({"type": "json_schema", "json_schema": {"name": "output", "schema": schema}})
            }
            SchemaMode::JsonObject => body["response_format"] = json!({"type": "json_object"}),
            SchemaMode::Unsupported => {}
        }
    }
    set_prompt_cache_key(&mut body, quirks, model, req);
    if stream {
        body["stream"] = json!(true);
        if quirks.stream_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
    }
    Ok(body)
}

/// Turns a whole Chat Completions reply into the deltas its stream would
/// yield, reading the first choice only.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `Decode` for a body without
/// choices, or the error an error body carries.
pub fn decode_body(body: &Value) -> Result<Vec<Delta>, ProviderError> {
    if let Some(err) = body.get("error").filter(|e| !e.is_null()) {
        return Err(error_object(err));
    }
    let choice = body
        .pointer("/choices/0")
        .ok_or_else(|| decode_error("reply has no choices"))?;
    let message = &choice["message"];
    let mut out: Vec<Delta> = text_delta(str_at(message, "/content"))
        .into_iter()
        .collect();
    if let Some(calls) = message["tool_calls"].as_array() {
        for (i, c) in calls.iter().enumerate() {
            let index = position(i)?;
            out.push(Delta::ToolCallStarted {
                index,
                id: str_at(c, "/id").unwrap_or_default().to_owned(),
                name: str_at(c, "/function/name").unwrap_or_default().to_owned(),
            });
            out.push(Delta::ToolCallArgs {
                index,
                json: arguments(&c["function"]["arguments"]),
            });
        }
    }
    out.push(usage(&body["usage"]));
    out.push(Delta::Stop {
        reason: finish_reason(str_at(choice, "/finish_reason").unwrap_or("stop")),
    });
    Ok(out)
}

/// Decodes one Chat Completions stream.
///
/// Tool calls are keyed by their wire index and start once, even when a
/// server repeats the id in every fragment. Make one per streamed reply.
#[derive(Debug, Default)]
pub struct StreamDecoder {
    started: BTreeSet<u32>,
    error_usage: Option<Delta>,
    output_started: bool,
}

impl StreamDecoder {
    /// Reports whether a chunk of this stream may have generated tokens.
    pub(crate) fn output_started(&self) -> bool {
        self.output_started
    }

    /// Takes the usage an error chunk reported, once.
    pub(crate) fn take_error_usage(&mut self) -> Option<Delta> {
        self.error_usage.take()
    }

    /// Decodes one chunk's parsed `data`, reading the first choice only,
    /// and returns its deltas.
    ///
    /// Usage arrives in a final chunk when the vendor sends it.
    ///
    /// # Errors
    ///
    /// Returns the error an error chunk carries, or a [`ProviderError`] of
    /// kind `Decode` for a malformed chunk.
    pub fn event(&mut self, data: &Value) -> Result<Vec<Delta>, ProviderError> {
        self.output_started |= !tokenless(data);
        if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
            let reported = usage(&data["usage"]);
            self.output_started |= !data["usage"].is_null() && !super::usage_complete(&reported);
            self.error_usage = Some(reported);
            return Err(error_object(err));
        }
        let mut out = Vec::new();
        if let Some(choice) = data.pointer("/choices/0") {
            let delta = &choice["delta"];
            out.extend(text_delta(str_at(delta, "/content")));
            if let Some(calls) = delta["tool_calls"].as_array() {
                for (i, c) in calls.iter().enumerate() {
                    let index = if c.get("index").is_some() {
                        index_at(c, "/index")?
                    } else {
                        position(i)?
                    };
                    if let Some(id) = str_at(c, "/id").filter(|id| !id.is_empty())
                        && self.started.insert(index)
                    {
                        out.push(Delta::ToolCallStarted {
                            index,
                            id: id.to_owned(),
                            name: str_at(c, "/function/name").unwrap_or_default().to_owned(),
                        });
                    }
                    let json = arguments(&c["function"]["arguments"]);
                    if !json.is_empty() {
                        out.push(Delta::ToolCallArgs { index, json });
                    }
                }
            }
            if let Some(reason) = str_at(choice, "/finish_reason") {
                out.push(Delta::Stop {
                    reason: finish_reason(reason),
                });
            }
        }
        if data.get("usage").is_some_and(Value::is_object) {
            out.push(usage(&data["usage"]));
        }
        Ok(out)
    }
}

/// The few chunks that carry no generated tokens: no choices (a usage-only
/// chunk), or choices whose delta holds only a role, an empty content or a
/// null refusal, and whose `logprobs` and `content_filter_results` hold no
/// value. Any other choice or delta field, such as `reasoning_content`, may
/// carry output.
fn tokenless(data: &Value) -> bool {
    let Some(choices) = data.get("choices") else {
        return true;
    };
    let Some(choices) = choices.as_array() else {
        return false;
    };
    choices.iter().all(|choice| {
        let known = choice.as_object().is_some_and(|o| {
            o.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "index" | "delta" | "finish_reason" | "logprobs" | "content_filter_results"
                )
            })
        });
        let metadata = ["logprobs", "content_filter_results"]
            .iter()
            .all(|k| choice.get(k).is_none_or(super::blank));
        let delta = match choice.get("delta") {
            None => true,
            Some(d) => d.as_object().is_some_and(|o| {
                o.iter().all(|(k, v)| match k.as_str() {
                    "role" => true,
                    "content" => v.is_null() || v.as_str() == Some(""),
                    "refusal" => v.is_null(),
                    _ => false,
                })
            }),
        };
        known && metadata && delta
    })
}

/// Returns the URL an image part is sent as: its own, or a data URL.
pub(super) fn image_url(media_type: &str, source: &MediaSource) -> String {
    match source {
        MediaSource::Url { url } => url.clone(),
        MediaSource::Base64 { data } => format!("data:{media_type};base64,{data}"),
    }
}

fn user_content(m: &Message) -> Result<Value, ProviderError> {
    if m.parts
        .iter()
        .all(|p| matches!(p, ContentPart::Text { .. }))
    {
        return Ok(json!(m.text_content()));
    }
    let mut items = Vec::new();
    for part in &m.parts {
        items.push(match part {
            ContentPart::Text { text } => json!({"type": "text", "text": text}),
            ContentPart::Image { media_type, source } => {
                let url = image_url(media_type, source);
                json!({"type": "image_url", "image_url": {"url": url}})
            }
            _ => {
                return Err(bad_request(
                    "a user turn may only hold text and images on this wire",
                ));
            }
        });
    }
    Ok(Value::Array(items))
}

fn assistant(m: &Message) -> Result<Value, ProviderError> {
    let mut calls = Vec::new();
    for part in &m.parts {
        match part {
            ContentPart::Text { .. } => {}
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => calls.push(json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}
            })),
            _ => {
                return Err(bad_request(
                    "an assistant turn may only hold text and tool calls on this wire",
                ));
            }
        }
    }
    let text = m.text_content();
    let mut message = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { json!(text) }});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    Ok(message)
}

pub(crate) fn arguments(raw: &Value) -> String {
    match raw {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Sets `prompt_cache_key` when the vendor takes one, the request lets the
/// provider cache and it names a scope.
pub(super) fn set_prompt_cache_key(
    body: &mut Value,
    quirks: &Quirks,
    model: &str,
    req: &CompletionRequest,
) {
    if let (true, true, Some(scope)) = (
        quirks.prompt_cache_key,
        req.cache.unwrap_or_default().uses_provider(),
        req.cache_scope.as_deref(),
    ) {
        body["prompt_cache_key"] = json!(prompt_cache_key(scope, model));
    }
}

/// The OpenAI `prompt_cache_key` for one agent and model: the 64-bit
/// FNV-1a hash of the cache scope, a zero byte and the model id, as 16 hex
/// digits. It holds no user text and no run id, so every run of the agent
/// shares one cache routing key. Input: the scope and model. Output: the key.
fn prompt_cache_key(scope: &str, model: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in scope.bytes().chain([0]).chain(model.bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The usage a whole reply `body` reports, read even when the body is an
/// error, so a declared error is billed what it reported. The usage delta
/// is empty when the body reports none.
pub(crate) fn body_usage(body: &Value) -> Delta {
    usage(&body["usage"])
}

/// Maps a Chat Completions `usage` object to a usage delta. The prompt
/// count already includes cached tokens; `prompt_tokens_details` says how
/// many were read from or written to the cache. Input: the `usage` JSON.
/// Output: the delta, with `None` for counts the object does not carry.
fn usage(u: &Value) -> Delta {
    Delta::Usage {
        input_tokens: u64_at(u, "/prompt_tokens"),
        output_tokens: u64_at(u, "/completion_tokens"),
        cache_read_tokens: u64_at(u, "/prompt_tokens_details/cached_tokens"),
        cache_write_tokens: u64_at(u, "/prompt_tokens_details/cache_write_tokens"),
        cache_write_1h_tokens: None,
    }
}

fn finish_reason(reason: &str) -> StopReason {
    match reason {
        "stop" => StopReason::EndTurn,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        other => StopReason::Other(other.to_owned()),
    }
}
