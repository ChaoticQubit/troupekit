use super::{Quirks, SchemaMode, index_at, position, push_turn, str_at, text_delta, u64_at};
use crate::request::{CompletionRequest, Delta, StopReason};
use crate::status::decode_error;
use serde_json::{Value, json};
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::message::{ContentPart, MediaSource, Role};
use troupekit_core::tool::{HostedTool, ToolSpec};

/// The `anthropic-version` header this encoder targets.
///
/// On it Claude rejects sampling parameters, so the catalog sets the
/// `temperature` quirk to false for Anthropic.
pub const API_VERSION: &str = "2026-10-21";

/// The hosted web search server tool type.
///
/// The basic versions of the search and fetch types run on every current
/// Claude model without a beta header. Hosted tools are sent with these and
/// their fixed names.
pub const WEB_SEARCH_TYPE: &str = "web_search_20250305";

/// The hosted web fetch server tool type; see [`WEB_SEARCH_TYPE`].
///
/// It fetches only URLs already in the conversation. Its page size is
/// capped by the tool's `max_content_tokens`.
pub const WEB_FETCH_TYPE: &str = "web_fetch_20250910";

/// The prompt-cache marker with the default 5-minute TTL.
/// Output: `{"type": "ephemeral"}`.
fn ephemeral() -> Value {
    json!({"type": "ephemeral"})
}

/// Encodes `req` as an Anthropic Messages body for `model`. When the
/// request's cache mode uses the vendor cache (the default), it marks the
/// last tool and the system block, and adds the top-level marker that
/// moves along the growing history: three of the four breakpoints.
/// Tool results ride in user turns and same-role turns are merged.
/// Hosted tools become server tools and drop `output_config`, since
/// cited search results cannot be combined with a JSON output format.
pub fn encode(
    quirks: &Quirks,
    model: &str,
    req: &CompletionRequest,
    stream: bool,
) -> Result<Value, ProviderError> {
    let mut messages = Vec::new();
    for m in &req.messages {
        let role = match m.role {
            Role::System => continue,
            Role::Assistant => "assistant",
            Role::User | Role::Tool => "user",
        };
        push_turn(
            &mut messages,
            role,
            "content",
            m.parts.iter().map(block).collect(),
        );
    }
    let mut body = json!({"model": model, "max_tokens": req.max_tokens, "messages": messages});
    let cached = req.cache.unwrap_or_default().uses_provider();
    if let Some(system) = req.system_text() {
        body["system"] = if cached {
            json!([{"type": "text", "text": system, "cache_control": ephemeral()}])
        } else {
            json!(system)
        };
    }
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req.tools.iter().map(tool).collect();
        if let (true, Some(last)) = (cached, tools.last_mut()) {
            last["cache_control"] = ephemeral();
        }
        body["tools"] = Value::Array(tools);
    }
    if cached {
        body["cache_control"] = ephemeral();
    }
    if let (true, Some(t)) = (quirks.temperature, req.temperature) {
        body["temperature"] = json!(t);
    }
    let hosted = req.tools.iter().any(|t| t.hosted.is_some());
    if let (Some(schema), false, false) = (
        &req.output_schema,
        quirks.output_schema == SchemaMode::Unsupported,
        hosted,
    ) {
        body["output_config"] = json!({"format": {"type": "json_schema", "schema": schema}});
    }
    if stream {
        body["stream"] = json!(true);
    }
    Ok(body)
}

/// Turns a whole Messages reply into the deltas its stream would yield.
///
/// Thinking and redacted thinking blocks become `ReasoningStarted`;
/// server tool blocks become `Hosted`.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `Decode` for a body without a
/// content array, or the mapped error for an error body.
pub fn decode_body(body: &Value) -> Result<Vec<Delta>, ProviderError> {
    if body["type"] == "error" {
        return Err(error_event(body));
    }
    let blocks = body["content"]
        .as_array()
        .ok_or_else(|| decode_error("reply has no content"))?;
    let mut out = vec![usage(&body["usage"])];
    for (i, b) in blocks.iter().enumerate() {
        let index = position(i)?;
        match str_at(b, "/type") {
            Some("text") => out.extend(text_delta(str_at(b, "/text"))),
            Some("tool_use") => {
                out.push(started(index, b));
                out.push(Delta::ToolCallArgs {
                    index,
                    json: b["input"].to_string(),
                });
            }
            Some("thinking") | Some("redacted_thinking") => out.push(Delta::ReasoningStarted {
                index,
                block: b.clone(),
            }),
            Some(_) => out.push(hosted(index, b)),
            None => {}
        }
    }
    out.push(Delta::Stop {
        reason: stop_reason(str_at(body, "/stop_reason").unwrap_or("end_turn")),
    });
    Ok(out)
}

/// Decodes one Anthropic Messages stream. Wire block indexes key tool
/// calls and thinking blocks; ping and stop events yield nothing.
///
/// Usage arrives in `message_start` and again in `message_delta`, and the
/// counts are cumulative. The decoder keeps the per-field maximum of the
/// input, output, cache read, cache write total, 5-minute and 1-hour
/// counts, so a later event never lowers a count and a field it omits keeps
/// its earlier value. The emitted write split follows the billing rule of
/// [`write_split`] applied to those maxima, so once a split is known an
/// earlier all-1-hour guess no longer applies and the 5-minute and 1-hour
/// parts may move between each other while the write total never drops.
/// Make one per reply.
#[derive(Debug, Default)]
pub struct StreamDecoder {
    output_started: bool,
    split_seen: bool,
    plain: Option<u64>,
    output: Option<u64>,
    read: Option<u64>,
    write: Option<u64>,
    write_5m: Option<u64>,
    write_1h: Option<u64>,
}

fn raise(slot: &mut Option<u64>, value: Option<u64>) {
    if let Some(v) = value {
        *slot = Some(slot.map_or(v, |old| old.max(v)));
    }
}

/// Splits the cache writes of a reply into the billed total and its 1-hour
/// part from the aggregate `write`, the 5-minute count `w5` and the 1-hour
/// count `w1`.
///
/// With a split seen, the total is the larger of the aggregate and
/// `w5 + w1`, the 1-hour part is `max(w1, total - min(w5, total))`, so every
/// write token not labelled 5-minute is billed at the 1-hour rate, and the
/// rest is billed as 5-minute. With no split ever seen the whole aggregate
/// is a 1-hour write. The 1-hour part never exceeds the total.
fn write_split(
    write: Option<u64>,
    w5: Option<u64>,
    w1: Option<u64>,
    split_seen: bool,
) -> (Option<u64>, Option<u64>) {
    if !split_seen {
        return (write, write);
    }
    if write.is_none() && w5.is_none() && w1.is_none() {
        return (None, None);
    }
    let (five, hour) = (w5.unwrap_or(0), w1.unwrap_or(0));
    let total = write.unwrap_or(0).max(five.saturating_add(hour));
    let billed_1h = hour.max(total - five.min(total));
    assert!(billed_1h <= total, "1-hour writes are a part of all writes");
    (Some(total), Some(billed_1h))
}

impl StreamDecoder {
    /// Decodes one event's parsed `data` and returns its deltas.
    ///
    /// Usage arrives in `message_start` and `message_delta`.
    ///
    /// # Errors
    ///
    /// Returns the mapped error for an `error` event, or a
    /// [`ProviderError`] of kind `Decode` for a block event without a valid
    /// index.
    pub fn event(&mut self, data: &Value) -> Result<Vec<Delta>, ProviderError> {
        self.decode(data)
    }

    /// Merges one usage object into the stream's running maxima and returns
    /// the usage delta of the merged counts, with the write split decided
    /// by [`write_split`].
    fn usage(&mut self, u: &Value) -> Delta {
        let split = u.get("cache_creation").filter(|c| c.is_object());
        self.split_seen |= split.is_some();
        raise(&mut self.plain, u64_at(u, "/input_tokens"));
        raise(&mut self.output, u64_at(u, "/output_tokens"));
        raise(&mut self.read, u64_at(u, "/cache_read_input_tokens"));
        raise(&mut self.write, u64_at(u, "/cache_creation_input_tokens"));
        if let Some(c) = split {
            raise(&mut self.write_5m, u64_at(c, "/ephemeral_5m_input_tokens"));
            raise(&mut self.write_1h, u64_at(c, "/ephemeral_1h_input_tokens"));
        }
        let (write, write_1h) =
            write_split(self.write, self.write_5m, self.write_1h, self.split_seen);
        Delta::Usage {
            input_tokens: [self.plain, self.read, write]
                .into_iter()
                .flatten()
                .reduce(u64::saturating_add),
            output_tokens: self.output,
            cache_read_tokens: self.read,
            cache_write_tokens: write,
            cache_write_1h_tokens: write_1h,
        }
    }

    /// Reports whether an event of this stream may have generated tokens.
    pub(crate) fn output_started(&self) -> bool {
        self.output_started
    }

    fn decode(&mut self, data: &Value) -> Result<Vec<Delta>, ProviderError> {
        self.output_started |= !tokenless(data);
        Ok(match str_at(data, "/type").unwrap_or("") {
            "message_start" => vec![self.usage(&data["message"]["usage"])],
            "content_block_start" => {
                let b = &data["content_block"];
                match str_at(b, "/type") {
                    Some("tool_use") => vec![started(index_at(data, "/index")?, b)],
                    Some("text") => text_delta(str_at(b, "/text")).into_iter().collect(),
                    Some("thinking") | Some("redacted_thinking") => {
                        vec![Delta::ReasoningStarted {
                            index: index_at(data, "/index")?,
                            block: b.clone(),
                        }]
                    }
                    None => Vec::new(),
                    Some(_) => vec![hosted(index_at(data, "/index")?, b)],
                }
            }
            "content_block_delta" => match str_at(data, "/delta/type") {
                Some("text_delta") => text_delta(str_at(data, "/delta/text"))
                    .into_iter()
                    .collect(),
                Some("thinking_delta") => vec![Delta::ReasoningDelta {
                    index: index_at(data, "/index")?,
                    text: str_at(data, "/delta/thinking")
                        .unwrap_or_default()
                        .to_owned(),
                }],
                Some("signature_delta") => vec![Delta::ReasoningSignature {
                    index: index_at(data, "/index")?,
                    signature: str_at(data, "/delta/signature")
                        .unwrap_or_default()
                        .to_owned(),
                }],
                Some("input_json_delta") => vec![Delta::ToolCallArgs {
                    index: index_at(data, "/index")?,
                    json: str_at(data, "/delta/partial_json")
                        .unwrap_or_default()
                        .to_owned(),
                }],
                _ => Vec::new(),
            },
            "message_delta" => {
                let mut out = vec![self.usage(&data["usage"])];
                if let Some(reason) = str_at(data, "/delta/stop_reason") {
                    out.push(Delta::Stop {
                        reason: stop_reason(reason),
                    });
                }
                out
            }
            "error" => return Err(error_event(data)),
            _ => Vec::new(),
        })
    }
}

/// The few events that carry no generated tokens: the message envelope,
/// ping, an error, a block stop, an empty text block start and an empty
/// text delta. Any other event, known or not, may carry output.
fn tokenless(data: &Value) -> bool {
    match str_at(data, "/type").unwrap_or("") {
        "message_start" | "message_delta" | "message_stop" | "ping" | "error"
        | "content_block_stop" => true,
        "content_block_start" => {
            str_at(&data["content_block"], "/type") == Some("text")
                && str_at(&data["content_block"], "/text").is_none_or(str::is_empty)
        }
        "content_block_delta" => {
            str_at(data, "/delta/type") == Some("text_delta")
                && str_at(data, "/delta/text").is_none_or(str::is_empty)
        }
        _ => false,
    }
}

fn tool(t: &ToolSpec) -> Value {
    match t.hosted {
        None => json!({"name": t.name, "description": t.description, "input_schema": t.schema}),
        Some(HostedTool::WebSearch { max_uses }) => {
            json!({"type": WEB_SEARCH_TYPE, "name": "web_search", "max_uses": max_uses})
        }
        Some(HostedTool::WebFetch {
            max_uses,
            max_content_tokens,
        }) => json!({"type": WEB_FETCH_TYPE, "name": "web_fetch", "max_uses": max_uses,
            "max_content_tokens": max_content_tokens}),
    }
}

fn block(part: &ContentPart) -> Value {
    match part {
        ContentPart::Hosted { block, .. } | ContentPart::Reasoning { block, .. } => block.clone(),
        ContentPart::Text { text } => json!({"type": "text", "text": text}),
        ContentPart::Image {
            source: MediaSource::Url { url },
            ..
        } => {
            json!({"type": "image", "source": {"type": "url", "url": url}})
        }
        ContentPart::Image {
            media_type,
            source: MediaSource::Base64 { data },
        } => {
            json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
        }
        ContentPart::ToolCall {
            id,
            name,
            arguments,
        } => json!({"type": "tool_use", "id": id, "name": name, "input": arguments}),
        ContentPart::ToolResult {
            call_id,
            content,
            is_error,
        } => {
            json!({"type": "tool_result", "tool_use_id": call_id, "content": content, "is_error": is_error})
        }
    }
}

fn hosted(index: u32, block: &Value) -> Delta {
    let tool = (str_at(block, "/type") == Some("server_tool_use"))
        .then(|| str_at(block, "/name").map(str::to_owned))
        .flatten();
    Delta::Hosted {
        index,
        tool,
        block: block.clone(),
    }
}

fn started(index: u32, block: &Value) -> Delta {
    Delta::ToolCallStarted {
        index,
        id: str_at(block, "/id").unwrap_or_default().to_owned(),
        name: str_at(block, "/name").unwrap_or_default().to_owned(),
    }
}

/// The usage a whole reply `body` reports, read even when the body is an
/// error, so a declared error is billed what it reported. The usage delta
/// is empty when the body reports none.
pub(crate) fn body_usage(body: &Value) -> Delta {
    usage(&body["usage"])
}

/// Maps an Anthropic `usage` object to a usage delta. Anthropic reports
/// the uncached prompt, cache reads and cache writes apart; the delta's
/// input is their sum and the two cache counts say how much of it each
/// cache part was. The write split follows [`write_split`]: with a
/// `cache_creation` object, every write token not labelled 5-minute is a
/// 1-hour write; without one, all writes are 1-hour. Counts the object does
/// not carry are `None`.
fn usage(u: &Value) -> Delta {
    let read = u64_at(u, "/cache_read_input_tokens");
    let split = u.get("cache_creation").filter(|c| c.is_object());
    let (write, write_1h) = write_split(
        u64_at(u, "/cache_creation_input_tokens"),
        split.and_then(|c| u64_at(c, "/ephemeral_5m_input_tokens")),
        split.and_then(|c| u64_at(c, "/ephemeral_1h_input_tokens")),
        split.is_some(),
    );
    let input = [u64_at(u, "/input_tokens"), read, write]
        .into_iter()
        .flatten()
        .reduce(u64::saturating_add);
    Delta::Usage {
        input_tokens: input,
        output_tokens: u64_at(u, "/output_tokens"),
        cache_read_tokens: read,
        cache_write_tokens: write,
        cache_write_1h_tokens: write_1h,
    }
}

fn stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" | "stop_sequence" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        "pause_turn" => StopReason::PauseTurn,
        other => StopReason::Other(other.to_owned()),
    }
}

fn error_event(data: &Value) -> ProviderError {
    let kind = match str_at(data, "/error/type").unwrap_or("") {
        "rate_limit_error" => ProviderErrorKind::RateLimited,
        "authentication_error" | "permission_error" => ProviderErrorKind::Auth,
        "invalid_request_error" | "not_found_error" | "request_too_large" => {
            ProviderErrorKind::BadRequest
        }
        "timeout_error" => ProviderErrorKind::Stalled,
        _ => ProviderErrorKind::Server,
    };
    ProviderError::new(
        kind,
        str_at(data, "/error/message")
            .unwrap_or("stream error")
            .to_owned(),
    )
}
