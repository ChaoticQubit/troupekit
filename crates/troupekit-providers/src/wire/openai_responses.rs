use super::openai::arguments;
use super::{Quirks, SchemaMode, openai};
use super::{index_at, position, str_at, text_delta, u64_at};
use crate::request::{CompletionRequest, Delta, StopReason};
use crate::status::{bad_request, decode_error};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};

/// Encodes `req` as an OpenAI Responses API body for `model`, shaped by
/// the vendor `quirks`.
///
/// System text leads `input` as one `developer` message, or a `system` one
/// when [`Quirks::developer_role`] is false. Reasoning blocks
/// of type `reasoning` are replayed unchanged, blocks of other vendors are
/// skipped, and the body always sets `store` and asks for
/// `reasoning.encrypted_content`, so a stateless replay keeps working.
/// [`Quirks::tools_reasoning_effort`] is not applied on this wire.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `BadRequest` for parts this wire
/// cannot carry: anything but text and images in a user turn, images or
/// tool results from the assistant, and anything but tool results in a
/// tool turn.
pub fn encode(
    quirks: &Quirks,
    model: &str,
    req: &CompletionRequest,
    stream: bool,
) -> Result<Value, ProviderError> {
    let mut input = Vec::new();
    if let Some(system) = req.system_text() {
        let role = if quirks.developer_role {
            "developer"
        } else {
            "system"
        };
        input.push(json!({"role": role, "content": system}));
    }
    for m in &req.messages {
        match m.role {
            Role::System => {}
            Role::User => input.push(user_message(m)?),
            Role::Assistant => assistant_items(m, &mut input)?,
            Role::Tool => tool_items(m, &mut input)?,
        }
    }
    let mut body = json!({
        "model": model,
        "input": input,
        "max_output_tokens": req.max_tokens,
        "store": quirks.store,
        "include": ["reasoning.encrypted_content"],
    });
    if !req.tools.is_empty() {
        body["tools"] = req
            .tools
            .iter()
            .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.schema}))
            .collect();
    }
    if let (true, Some(t)) = (quirks.temperature, req.temperature) {
        body["temperature"] = json!(t);
    }
    if let Some(schema) = &req.output_schema {
        match quirks.output_schema {
            SchemaMode::JsonSchema => {
                body["text"] =
                    json!({"format": {"type": "json_schema", "name": "output", "schema": schema}})
            }
            SchemaMode::JsonObject => body["text"] = json!({"format": {"type": "json_object"}}),
            SchemaMode::Unsupported => {}
        }
    }
    if let (true, true, Some(scope)) = (
        quirks.prompt_cache_key,
        req.cache.unwrap_or_default().uses_provider(),
        req.cache_scope.as_deref(),
    ) {
        body["prompt_cache_key"] = json!(openai::prompt_cache_key(scope, model));
    }
    if stream {
        body["stream"] = json!(true);
    }
    Ok(body)
}

fn user_message(m: &Message) -> Result<Value, ProviderError> {
    let mut parts = Vec::new();
    for part in &m.parts {
        parts.push(match part {
            ContentPart::Text { text } => json!({"type": "input_text", "text": text}),
            ContentPart::Image { media_type, source } => {
                let url = match source {
                    MediaSource::Url { url } => url.clone(),
                    MediaSource::Base64 { data } => format!("data:{media_type};base64,{data}"),
                };
                json!({"type": "input_image", "image_url": url})
            }
            _ => {
                return Err(bad_request(
                    "a user turn may only hold text and images on this wire",
                ));
            }
        });
    }
    Ok(json!({"role": "user", "content": parts}))
}

fn assistant_items(m: &Message, input: &mut Vec<Value>) -> Result<(), ProviderError> {
    let mut texts: Vec<Value> = Vec::new();
    let flush = |texts: &mut Vec<Value>, input: &mut Vec<Value>| {
        if !texts.is_empty() {
            input.push(json!({"role": "assistant", "content": std::mem::take(texts)}));
        }
    };
    for part in &m.parts {
        match part {
            ContentPart::Text { text } => texts.push(json!({"type": "output_text", "text": text})),
            ContentPart::Reasoning { block, .. } => {
                if block["type"].as_str() == Some("reasoning") {
                    flush(&mut texts, input);
                    input.push(block.clone());
                }
            }
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                flush(&mut texts, input);
                input.push(json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": arguments.to_string(),
                }));
            }
            ContentPart::Hosted { .. } => {}
            _ => {
                return Err(bad_request(
                    "an assistant turn may only hold text, reasoning and tool calls on this wire",
                ));
            }
        }
    }
    flush(&mut texts, input);
    Ok(())
}

fn tool_items(m: &Message, input: &mut Vec<Value>) -> Result<(), ProviderError> {
    for part in &m.parts {
        match part {
            ContentPart::ToolResult {
                call_id, content, ..
            } => input.push(
                json!({"type": "function_call_output", "call_id": call_id, "output": content}),
            ),
            _ => {
                return Err(bad_request(
                    "a tool turn may only hold tool results on this wire",
                ));
            }
        }
    }
    Ok(())
}

/// Turns a whole Responses reply into the deltas its stream would yield.
///
/// `message` items give their `output_text` and `refusal` parts as text, and
/// a completed reply holding a refusal stops with `Refusal`; `function_call`
/// items become tool calls, and a `reasoning` item becomes a reasoning
/// block holding the whole item verbatim, so the encoder can replay it
/// with its `encrypted_content`. `incomplete_details.reason` of
/// `max_output_tokens` stops with `MaxTokens` and `content_filter` with
/// `Refusal`.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `Decode` for a body without a
/// terminal `status` (`completed`, `incomplete` or `failed`), and the
/// error a failed body or a non-null `error` carries.
pub fn decode_body(body: &Value) -> Result<Vec<Delta>, ProviderError> {
    if let Some(err) = body.get("error").filter(|e| !e.is_null()) {
        return Err(provider_error(err));
    }
    let status = str_at(body, "/status").unwrap_or_default();
    let stop = match status {
        "completed" => StopReason::EndTurn,
        "incomplete" => incomplete_stop(body),
        "failed" => return Err(provider_error(&Value::Null)),
        other => {
            return Err(decode_error(format!(
                "reply status {other:?} is not a finished reply"
            )));
        }
    };
    let items = body["output"]
        .as_array()
        .ok_or_else(|| decode_error("reply has no output"))?;
    let mut out = Vec::new();
    let mut refused = false;
    for (i, item) in items.iter().enumerate() {
        let index = position(i)?;
        match str_at(item, "/type") {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    match str_at(part, "/type") {
                        Some("output_text") => out.extend(text_delta(str_at(part, "/text"))),
                        Some("refusal") => {
                            refused = true;
                            out.extend(text_delta(str_at(part, "/refusal")));
                        }
                        _ => {}
                    }
                }
            }
            Some("function_call") => {
                out.push(Delta::ToolCallStarted {
                    index,
                    id: str_at(item, "/call_id").unwrap_or_default().to_owned(),
                    name: str_at(item, "/name").unwrap_or_default().to_owned(),
                });
                out.push(Delta::ToolCallArgs {
                    index,
                    json: arguments(&item["arguments"]),
                });
            }
            Some("reasoning") => out.push(Delta::ReasoningStarted {
                index,
                block: item.clone(),
            }),
            _ => {}
        }
    }
    out.push(usage(&body["usage"]));
    let stop = if refused && stop == StopReason::EndTurn {
        StopReason::Refusal
    } else {
        stop
    };
    out.push(Delta::Stop { reason: stop });
    Ok(out)
}

/// The usage a whole Responses `body` reports, read even when the body
/// declares an error. All counts are `None` when it reports none.
pub(crate) fn body_usage(body: &Value) -> Delta {
    reported_usage(&body["usage"])
}

/// Reports whether a whole Responses `body` carries any output item.
pub(crate) fn body_has_output(body: &Value) -> bool {
    body["output"].as_array().is_some_and(|o| !o.is_empty())
}

/// Decodes one Responses stream.
///
/// A function call starts on `response.output_item.added` and its
/// arguments arrive as fragments; a reasoning item is complete only on
/// `response.output_item.done`. Usage and the stop reason arrive on the
/// terminal event, so a stream that ends without
/// `response.completed` or `response.incomplete` never reads as finished.
/// Events of unknown types are ignored. Make one per streamed reply.
#[derive(Debug, Default)]
pub struct StreamDecoder {
    started: BTreeSet<u32>,
    args_seen: BTreeSet<u32>,
    text_seen: BTreeSet<u32>,
    refusal_seen: BTreeSet<u32>,
    refused: bool,
    error_usage: Option<Delta>,
    output_started: bool,
}

impl StreamDecoder {
    /// Decodes one event's parsed `data` and returns its deltas.
    ///
    /// # Errors
    ///
    /// Returns the error an `error` or `response.failed` event carries,
    /// or a [`ProviderError`] of kind `Decode` for an event without a
    /// `type` or with a bad `output_index`.
    pub fn event(&mut self, data: &Value) -> Result<Vec<Delta>, ProviderError> {
        let Some(kind) = str_at(data, "/type") else {
            return Err(decode_error("stream event has no type"));
        };
        self.output_started |= !tokenless(data, kind);
        let mut out = Vec::new();
        match kind {
            "response.output_text.delta" => {
                let index = index_at(data, "/output_index")?;
                if let Some(d) = text_delta(str_at(data, "/delta")) {
                    self.text_seen.insert(index);
                    out.push(d);
                }
            }
            "response.refusal.delta" => {
                let index = index_at(data, "/output_index")?;
                self.refused = true;
                if let Some(d) = text_delta(str_at(data, "/delta")) {
                    self.refusal_seen.insert(index);
                    out.push(d);
                }
            }
            "response.output_item.added" => {
                let item = &data["item"];
                if str_at(item, "/type") == Some("function_call") {
                    let index = index_at(data, "/output_index")?;
                    self.start_call(index, item, &mut out);
                }
            }
            "response.function_call_arguments.delta" => {
                let index = index_at(data, "/output_index")?;
                let json = arguments(&data["delta"]);
                if !json.is_empty() {
                    self.args_seen.insert(index);
                    out.push(Delta::ToolCallArgs { index, json });
                }
            }
            "response.function_call_arguments.done" => {
                let index = index_at(data, "/output_index")?;
                self.finish_args(index, &data["arguments"], &mut out);
            }
            "response.output_item.done" => {
                let index = index_at(data, "/output_index")?;
                let item = &data["item"];
                match str_at(item, "/type") {
                    Some("function_call") => {
                        self.start_call(index, item, &mut out);
                        self.finish_args(index, &item["arguments"], &mut out);
                    }
                    Some("reasoning") => out.push(Delta::ReasoningStarted {
                        index,
                        block: item.clone(),
                    }),
                    Some("message") => {
                        for part in item["content"].as_array().into_iter().flatten() {
                            match str_at(part, "/type") {
                                Some("output_text") if !self.text_seen.contains(&index) => {
                                    out.extend(text_delta(str_at(part, "/text")));
                                }
                                Some("refusal") => {
                                    self.refused = true;
                                    if !self.refusal_seen.contains(&index) {
                                        out.extend(text_delta(str_at(part, "/refusal")));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" => {
                out.push(usage(&data["response"]["usage"]));
                out.push(Delta::Stop {
                    reason: if self.refused {
                        StopReason::Refusal
                    } else {
                        StopReason::EndTurn
                    },
                });
            }
            "response.incomplete" => {
                out.push(usage(&data["response"]["usage"]));
                out.push(Delta::Stop {
                    reason: incomplete_stop(&data["response"]),
                });
            }
            "response.failed" => {
                let reported = reported_usage(&data["response"]["usage"]);
                self.output_started |=
                    !data["response"]["usage"].is_null() && !super::usage_complete(&reported);
                self.error_usage = Some(reported);
                return Err(provider_error(&data["response"]["error"]));
            }
            "error" => return Err(provider_error(data)),
            _ => {}
        }
        Ok(out)
    }

    /// Reports whether an event of this stream may have generated tokens,
    /// or a `response.failed` carried a usage object that is present but
    /// partial or malformed.
    pub(crate) fn output_started(&self) -> bool {
        self.output_started
    }

    /// Takes the usage a `response.failed` event reported, once. The event
    /// ends the stream with an error, so its usage cannot ride in the
    /// returned deltas.
    pub(crate) fn take_error_usage(&mut self) -> Option<Delta> {
        self.error_usage.take()
    }

    fn start_call(&mut self, index: u32, item: &Value, out: &mut Vec<Delta>) {
        if self.started.insert(index) {
            out.push(Delta::ToolCallStarted {
                index,
                id: str_at(item, "/call_id").unwrap_or_default().to_owned(),
                name: str_at(item, "/name").unwrap_or_default().to_owned(),
            });
        }
    }

    fn finish_args(&mut self, index: u32, full: &Value, out: &mut Vec<Delta>) {
        let json = arguments(full);
        if !json.is_empty() && self.args_seen.insert(index) {
            out.push(Delta::ToolCallArgs { index, json });
        }
    }
}

/// The few events that carry no generated tokens: the response lifecycle
/// (created, queued, in progress, completed, incomplete, failed, error), a
/// message item start and an empty content part start. A lifecycle event that
/// carries output items in its `response` is not tokenless. Any other event,
/// known or not, may carry output.
fn tokenless(data: &Value, kind: &str) -> bool {
    match kind {
        "response.created"
        | "response.queued"
        | "response.in_progress"
        | "response.completed"
        | "response.incomplete"
        | "response.failed"
        | "error" => !body_has_output(&data["response"]),
        "response.output_item.added" => {
            str_at(&data["item"], "/type") == Some("message")
                && data["item"].get("content").is_none_or(super::blank)
        }
        "response.content_part.added" => {
            str_at(&data["part"], "/type") == Some("output_text")
                && str_at(&data["part"], "/text").is_none_or(str::is_empty)
        }
        _ => false,
    }
}

/// The stop reason of an incomplete `response`: `max_output_tokens` is
/// `MaxTokens`, `content_filter` is `Refusal`, and any other or missing
/// reason is kept as `Other`.
fn incomplete_stop(response: &Value) -> StopReason {
    match str_at(response, "/incomplete_details/reason") {
        Some("max_output_tokens") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::Refusal,
        Some(other) => StopReason::Other(other.to_owned()),
        None => StopReason::Other("incomplete".to_owned()),
    }
}

/// Maps a Responses `error` object, or a stream `error` event, to a
/// provider error. `rate_limit_exceeded` is `RateLimited`, `server_error`
/// and `vector_store_timeout` are `Server`, and a missing code is `Server`
/// as the Chat decoder maps an unknown error. Every other code, such as
/// `invalid_*` or a policy or size refusal, is `BadRequest`, never retried.
fn provider_error(error: &Value) -> ProviderError {
    let code = str_at(error, "/code").unwrap_or_default();
    let kind = match code {
        "rate_limit_exceeded" => ProviderErrorKind::RateLimited,
        "" | "server_error" | "vector_store_timeout" => ProviderErrorKind::Server,
        _ => ProviderErrorKind::BadRequest,
    };
    ProviderError::new(
        kind,
        str_at(error, "/message")
            .unwrap_or("provider error")
            .to_owned(),
    )
}

/// Maps a Responses `usage` object to a usage delta. `input_tokens` is the
/// whole input; `input_tokens_details.cached_tokens` and `cache_write_tokens`
/// are parts of it, as `Price::cost_usd_micros` expects. `output_tokens`
/// already counts the reasoning tokens, which bill as output. When either
/// total is missing or not a number, no count is taken, so a finished reply
/// with partial or malformed usage is billed the bound and never zero.
fn usage(u: &Value) -> Delta {
    match reported_usage(u) {
        delta @ Delta::Usage {
            input_tokens: Some(_),
            output_tokens: Some(_),
            ..
        } => delta,
        _ => Delta::Usage {
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
        },
    }
}

/// Maps a Responses `usage` object of a failed reply to a usage delta, each
/// count read on its own: a count that is missing or not a number is `None`
/// and the rest are kept, so a failed reply is billed every reported count
/// and the bound only for what it left out. Only tokens reported as
/// `ttl_30m_tokens` bill at the short write rate; every other written token
/// bills at the long rate.
fn reported_usage(u: &Value) -> Delta {
    let write = u64_at(u, "/input_tokens_details/cache_write_tokens");
    let breakdown = u
        .pointer("/input_tokens_details/cache_write_tokens_details")
        .and_then(Value::as_object);
    let mut short_write = None::<u64>;
    let mut long_write = None::<u64>;
    for (key, value) in breakdown.into_iter().flatten() {
        let Some(tokens) = value.as_u64() else {
            continue;
        };
        if !(key.starts_with("ttl_") && key.ends_with("_tokens")) {
            continue;
        }
        let slot = if key == "ttl_30m_tokens" {
            &mut short_write
        } else {
            &mut long_write
        };
        *slot = Some(slot.unwrap_or(0).saturating_add(tokens));
    }
    let write = if long_write.is_some() || short_write.is_some() {
        Some(
            write.unwrap_or(0).max(
                long_write
                    .unwrap_or(0)
                    .saturating_add(short_write.unwrap_or(0)),
            ),
        )
    } else {
        write
    };
    let long_write = write.map(|total| total.saturating_sub(short_write.unwrap_or(0)));
    Delta::Usage {
        input_tokens: u64_at(u, "/input_tokens"),
        output_tokens: u64_at(u, "/output_tokens"),
        cache_read_tokens: u64_at(u, "/input_tokens_details/cached_tokens"),
        cache_write_tokens: write,
        cache_write_1h_tokens: long_write,
    }
}
