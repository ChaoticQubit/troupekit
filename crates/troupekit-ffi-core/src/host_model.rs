use crate::error::{ErrorCode, FfiError};
use crate::host::{HOST_IDLE, HostModel, MAX_STUCK, Stuck, TokenSink};
use crate::records::{HostMessage, HostModelCaps, HostReply, HostRequest};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_providers::model::MAX_REPLY_BYTES;
use troupekit_providers::request::REQUEST_OVERHEAD_TOKENS;
use troupekit_providers::{
    CompletionRequest, CompletionResponse, Delta, FailedCall, Model, RESEND_NOTE_BYTES, StopReason,
};

/// Starts the message of every host model failure, for people reading it.
/// The error code comes from the `ProviderErrorKind::Host` kind, never
/// from this text.
const HOST_CALLBACK: &str = "host model callback failed: ";

const _: () = assert!(REPAIR.len() <= RESEND_NOTE_BYTES);

const REPAIR: &str = "Your last reply was not valid. Reply again with only one JSON object: \
{\"tool\": \"<name>\", \"arguments\": {...}} to call a tool, or {\"answer\": ...} to answer.";

/// Wraps host model `host` as a kit model, reading its id once. When
/// `priced`, token counts the host leaves low are raised to a byte
/// estimate so a priced reply is never billed as free.
/// Returns the model and its id, or `InvalidArgument` for an empty or
/// over-long id. Each request reads `capabilities` again.
pub(crate) fn wrap_model(
    host: Arc<dyn HostModel>,
    priced: bool,
) -> Result<(Arc<dyn Model>, String), FfiError> {
    let id = host.id();
    if id.trim().is_empty() || id.len() > 256 {
        return Err(FfiError::new(
            ErrorCode::InvalidArgument,
            "host model id must be 1 to 256 bytes",
        ));
    }
    assert!(!id.is_empty());
    Ok((
        Arc::new(HostModelAdapter {
            host,
            id: id.clone(),
            priced,
            stuck: Stuck::default(),
        }),
        id,
    ))
}

struct HostModelAdapter {
    host: Arc<dyn HostModel>,
    id: String,
    priced: bool,
    stuck: Stuck,
}

#[async_trait]
impl Model for HostModelAdapter {
    fn id(&self) -> &str {
        &self.id
    }

    fn extra_calls(&self, req: &CompletionRequest) -> u32 {
        u32::from(!req.tools.is_empty())
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.complete_billed(req)
            .await
            .map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.stream_billed(req, on_delta)
            .await
            .map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.stream_billed(req, &mut |_| {}).await
    }

    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        req.validate()?;
        let req = req.sendable(false)?;
        let caps = self.capabilities().await?;
        let emulate = !caps.tools && !req.tools.is_empty();
        let mut request = render(&req, &caps)?;
        let first = self.generate(&request, !emulate, on_delta).await?;
        let mut usage = self.usage_of(&request, &first);
        let lost = |error: ProviderError, usage: Usage| FailedCall { error, usage };
        let parts = match parse(&req, &caps, &first) {
            Some(parts) => parts,
            None if emulate => {
                request
                    .messages
                    .push(host_message("assistant", &first.text));
                request.messages.push(host_message("user", REPAIR));
                let second = self
                    .generate(&request, false, on_delta)
                    .await
                    .map_err(|failed| lost(failed.error, usage + failed.usage))?;
                usage += self.usage_of(&request, &second);
                parse(&req, &caps, &second).ok_or_else(|| {
                    lost(
                        decode("host model reply is not the tool JSON after one repair"),
                        usage,
                    )
                })?
            }
            None => {
                return Err(lost(
                    decode("host model tool_calls_json is not a list of calls"),
                    usage,
                ));
            }
        };
        let called = parts
            .iter()
            .any(|p| matches!(p, ContentPart::ToolCall { .. }));
        if emulate {
            for part in &parts {
                if let ContentPart::Text { text } = part {
                    on_delta(&Delta::TextDelta { text: text.clone() });
                }
            }
        }
        assert!(!parts.is_empty());
        Ok(CompletionResponse {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            usage,
            stop: if called {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            },
        })
    }
}

impl HostModelAdapter {
    /// The usage of one `generate` call: the host's counts, raised for a
    /// priced model to a quarter of the request and reply bytes, rounded
    /// up. The usage is unpriced.
    fn usage_of(&self, request: &HostRequest, reply: &HostReply) -> Usage {
        let mut usage = Usage {
            input_tokens: reply.input_tokens,
            output_tokens: reply.output_tokens,
            cost_usd_micros: 0,
            ..Default::default()
        };
        if self.priced {
            usage.input_tokens = usage.input_tokens.max(tokens_of(request_bytes(request)));
            usage.output_tokens = usage.output_tokens.max(tokens_of(reply_bytes(reply)));
            assert!(usage.output_tokens > 0 || reply_bytes(reply) == 0);
        }
        usage
    }

    /// The message of a call refused because [`MAX_STUCK`] earlier
    /// callbacks of this host still run past the timeout. The host never
    /// sees the call, so it bills nothing.
    fn refused(&self) -> String {
        format!(
            "host model `{}` is refused: {MAX_STUCK} earlier calls still run past the {} s timeout",
            self.id,
            HOST_IDLE.as_secs()
        )
    }

    /// The usage of a `generate` call that failed with no reply: zero for
    /// an unpriced model, else one input token per byte of `request` plus
    /// `REQUEST_OVERHEAD_TOKENS`, and its whole `max_tokens` out, since
    /// the host may have reached a provider that billed it. The usage is
    /// unpriced.
    fn unreported(&self, request: &HostRequest) -> Usage {
        if !self.priced {
            return Usage::default();
        }
        let bytes = u64::try_from(request_bytes(request)).expect("byte count fits in u64");
        Usage {
            input_tokens: bytes.saturating_add(REQUEST_OVERHEAD_TOKENS),
            output_tokens: u64::from(request.max_tokens),
            cost_usd_micros: 0,
            ..Default::default()
        }
    }

    async fn capabilities(&self) -> Result<HostModelCaps, ProviderError> {
        let host = self.host.clone();
        let Some(mut job) = self.stuck.spawn(move || host.capabilities()) else {
            return Err(failed(self.refused()));
        };
        let read = tokio::time::timeout(HOST_IDLE, &mut job).await;
        let Ok(read) = read else {
            job.abandon();
            return Err(stalled(format!(
                "host model `{}` did not answer capabilities within {} s",
                self.id,
                crate::host::HOST_IDLE.as_secs()
            )));
        };
        match read {
            Ok(Ok(caps)) => Ok(caps),
            _ => Err(failed(format!(
                "host model `{}` panicked in capabilities",
                self.id
            ))),
        }
    }

    /// Sends `request` to the host model, passing streamed text to
    /// `on_delta` when `forward`. Returns the reply, or the failure with
    /// the usage of a reply that arrived but is over the reply cap, or
    /// with `unreported` usage when the host stalled, failed or panicked.
    async fn generate(
        &self,
        request: &HostRequest,
        forward: bool,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<HostReply, FailedCall> {
        let sent = request.clone();
        let queue = crate::runtime::settings().event_buffer.saturating_add(1);
        let (sink, mut deltas) = TokenSink::channel(forward, MAX_REPLY_BYTES, queue);
        let rest = sink.clone();
        let host = self.host.clone();
        let Some(mut job) = self.stuck.spawn(move || host.generate(sent, sink)) else {
            return Err(FailedCall {
                error: failed(self.refused()),
                usage: Usage::default(),
            });
        };
        let joined = loop {
            tokio::select! {
                Some(text) = deltas.recv() => on_delta(&Delta::TextDelta { text }),
                () = rest.active() => {}
                joined = &mut job => break joined,
                () = tokio::time::sleep(crate::host::HOST_IDLE) => {
                    job.abandon();
                    return Err(FailedCall {
                        error: stalled(format!(
                            "host model `{}` sent nothing for {} s",
                            self.id,
                            crate::host::HOST_IDLE.as_secs()
                        )),
                        usage: self.unreported(request),
                    });
                }
            }
        };
        while let Ok(text) = deltas.try_recv() {
            on_delta(&Delta::TextDelta { text });
        }
        let text = rest.take_pending();
        if !text.is_empty() {
            on_delta(&Delta::TextDelta { text });
        }
        let reply = match joined {
            Ok(Ok(Ok(reply))) => reply,
            Ok(Ok(Err(error))) => {
                return Err(FailedCall {
                    error: failed(error.message),
                    usage: self.unreported(request),
                });
            }
            Ok(Err(_)) | Err(_) => {
                return Err(FailedCall {
                    error: failed(format!("`{}` panicked", self.id)),
                    usage: self.unreported(request),
                });
            }
        };
        if reply_bytes(&reply) > MAX_REPLY_BYTES {
            return Err(FailedCall {
                error: decode("host model reply is over the reply cap"),
                usage: self.usage_of(request, &reply),
            });
        }
        Ok(reply)
    }
}

fn failed(message: String) -> ProviderError {
    ProviderError::new(ProviderErrorKind::Host, format!("{HOST_CALLBACK}{message}"))
}

fn stalled(message: String) -> ProviderError {
    ProviderError::new(ProviderErrorKind::Stalled, message)
}

fn decode(message: &str) -> ProviderError {
    ProviderError::new(ProviderErrorKind::Decode, message)
}

fn tokens_of(bytes: usize) -> u64 {
    u64::try_from(bytes.div_ceil(4)).expect("byte count fits in u64")
}

fn request_bytes(request: &HostRequest) -> usize {
    let optional = |text: &Option<String>| text.as_ref().map_or(0, String::len);
    let messages: usize = request
        .messages
        .iter()
        .map(|m| {
            m.role.len() + m.text.len() + optional(&m.tool_calls_json) + optional(&m.tool_call_id)
        })
        .fold(0, usize::saturating_add);
    messages
        .saturating_add(optional(&request.system))
        .saturating_add(optional(&request.tools_json))
        .saturating_add(optional(&request.schema_json))
}

fn reply_bytes(reply: &HostReply) -> usize {
    reply
        .text
        .len()
        .saturating_add(reply.tool_calls_json.as_ref().map_or(0, String::len))
}

fn host_message(role: &str, text: &str) -> HostMessage {
    HostMessage {
        role: role.into(),
        text: text.into(),
        ..HostMessage::default()
    }
}

/// Renders kit request `req` for a host model with `caps`: native tools
/// as `tools_json`, else the tool list and the JSON reply shape in the
/// system text, with that shape as `schema_json` when supported.
/// Fails with `BadRequest` for a non-text part.
pub(crate) fn render(
    req: &CompletionRequest,
    caps: &HostModelCaps,
) -> Result<HostRequest, ProviderError> {
    let emulate = !caps.tools && !req.tools.is_empty();
    let typed = emulate && typed_answer(req.output_schema.as_ref());
    let mut messages = Vec::with_capacity(req.messages.len());
    for message in req.messages.iter().filter(|m| m.role != Role::System) {
        render_message(message, caps.tools, emulate, typed, &mut messages)?;
    }
    let mut system: Vec<String> = req.system_text().into_iter().collect();
    let mut request = HostRequest::default();
    let shape = if emulate {
        system.push(tool_prompt(req));
        Some(envelope(req))
    } else {
        req.output_schema.clone()
    };
    if caps.tools && !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "schema": t.schema}))
            .collect();
        request.tools_json = Some(Value::Array(tools).to_string());
    }
    match shape {
        Some(shape) if caps.json_schema => request.schema_json = Some(shape.to_string()),
        Some(shape) => system.push(format!(
            "Reply with only JSON that matches this schema: {shape}"
        )),
        None => {}
    }
    request.system = (!system.is_empty()).then(|| system.join("\n\n"));
    request.messages = messages;
    request.max_tokens = req.max_tokens;
    assert!(request.tools_json.is_none() || !emulate);
    Ok(request)
}

/// Reports whether an emulated answer under output schema `schema` is
/// stored as JSON text. With any schema set, `parse_envelope` keeps every
/// answer, strings with their quotes, as its JSON, so the agent's output
/// check and the replay read back the exact value.
fn typed_answer(schema: Option<&Value>) -> bool {
    schema.is_some()
}

fn render_message(
    message: &Message,
    native: bool,
    emulate: bool,
    typed: bool,
    out: &mut Vec<HostMessage>,
) -> Result<(), ProviderError> {
    let mut text = Vec::new();
    let mut calls = Vec::new();
    for part in &message.parts {
        match part {
            ContentPart::Text { text: t } => text.push(t.clone()),
            ContentPart::Image { .. } => {
                return Err(ProviderError::new(
                    ProviderErrorKind::BadRequest,
                    "host models take text only",
                ));
            }
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => calls.push(json!({"id": id, "name": name, "arguments": arguments})),
            ContentPart::ToolResult {
                call_id,
                content,
                is_error,
            } => {
                let content = if *is_error {
                    format!("Error: {content}")
                } else {
                    content.clone()
                };
                let mut result = if native {
                    host_message("tool", &content)
                } else {
                    host_message(
                        "user",
                        &format!("Result of tool call {call_id}:\n{content}"),
                    )
                };
                if native {
                    result.tool_call_id = Some(call_id.clone());
                }
                out.push(result);
            }
            ContentPart::Hosted { .. } | ContentPart::Reasoning { .. } => {}
        }
    }
    let role = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool | Role::System => return Ok(()),
    };
    let mut rendered = host_message(role, &text.join("\n"));
    if native && !calls.is_empty() {
        rendered.tool_calls_json = Some(Value::Array(calls).to_string());
    } else if !calls.is_empty() {
        let mut lines: Vec<String> = Vec::with_capacity(calls.len() + 1);
        if !rendered.text.is_empty() {
            lines.push(rendered.text.clone());
        }
        lines.extend(
            calls
                .iter()
                .map(|c| json!({"tool": c["name"], "arguments": c["arguments"]}).to_string()),
        );
        rendered.text = lines.join("\n");
    } else if role == "assistant" && emulate {
        let answer = if typed {
            serde_json::from_str::<Value>(&rendered.text)
                .unwrap_or_else(|_| Value::String(rendered.text.clone()))
        } else {
            Value::String(rendered.text.clone())
        };
        rendered.text = json!({ "answer": answer }).to_string();
    }
    assert!(rendered.tool_calls_json.is_none() || native);
    out.push(rendered);
    Ok(())
}

fn tool_prompt(req: &CompletionRequest) -> String {
    let mut prompt = String::from(
        "You can call tools. To call one, reply with only the JSON \
{\"tool\": \"<name>\", \"arguments\": {...}}. To answer, reply with only the JSON \
{\"answer\": <answer>}. Tools:",
    );
    for tool in &req.tools {
        prompt.push_str(&format!(
            "\n- {}: {}\n  arguments schema: {}",
            tool.name, tool.description, tool.schema
        ));
    }
    prompt
}

const ANSWER_POINTER: &str = "#/oneOf/0/properties/answer";
const DATA_KEYWORDS: [&str; 5] = ["$ref", "enum", "const", "default", "examples"];
const NAMED_SCHEMAS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];

fn envelope(req: &CompletionRequest) -> Value {
    let mut answer = req
        .output_schema
        .clone()
        .unwrap_or_else(|| json!({"type": "string"}));
    rebase_refs(&mut answer);
    let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
    json!({"oneOf": [
        {"type": "object", "properties": {"answer": answer}, "required": ["answer"], "additionalProperties": false},
        {"type": "object", "properties": {"tool": {"type": "string", "enum": names}, "arguments": {"type": "object"}},
         "required": ["tool", "arguments"], "additionalProperties": false}
    ]})
}

/// Rewrites every local pointer `$ref` (`#` or `#/...`) in `schema` to
/// resolve from the envelope root, where the answer schema now sits at
/// `ANSWER_POINTER`. A subschema with its own `$id` is its own resource,
/// so it and everything under it are left as they are. Anchors and
/// instance data (`enum`, `const`, `default`, `examples`) stay; maps
/// of named subschemas such as `properties` are walked by value.
fn rebase_refs(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            if map.contains_key("$id") {
                return;
            }
            if let Some(Value::String(target)) = map.get_mut("$ref")
                && (target == "#" || target.starts_with("#/"))
            {
                let rest = &target[1..];
                *target = format!("{ANSWER_POINTER}{rest}");
                assert!(target.starts_with(ANSWER_POINTER));
            }
            for (key, value) in map.iter_mut() {
                let key = key.as_str();
                if DATA_KEYWORDS.contains(&key) {
                    continue;
                }
                match value {
                    Value::Object(named) if NAMED_SCHEMAS.contains(&key) => {
                        named.values_mut().for_each(rebase_refs);
                    }
                    _ => rebase_refs(value),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                rebase_refs(item);
            }
        }
        _ => {}
    }
}

/// Hands out tool-call ids `call_{n}` that match no id already used in
/// the history or the reply, so every call result names one call.
struct CallIds {
    used: std::collections::HashSet<String>,
    next: usize,
}

impl CallIds {
    /// Returns the first free id at or after `call_{from}` and reserves
    /// it. The search is bounded: of `used.len() + 1` candidates at
    /// least one is free.
    fn fresh(&mut self, from: usize) -> String {
        self.next = self.next.max(from);
        let bound = self.used.len() + 1;
        for _ in 0..bound {
            let candidate = format!("call_{}", self.next);
            self.next += 1;
            if self.used.insert(candidate.clone()) {
                return candidate;
            }
        }
        unreachable!("one of {bound} call ids must be free");
    }
}

/// Turns host `reply` into message parts: the emulated JSON envelope
/// when tools are emulated, else the text and any native tool calls.
/// Generated call ids start at the count of prior calls in `req` and skip
/// every id in the history or the reply, so a replayed step gets the same
/// ids. Returns `None` when the reply does not parse.
pub(crate) fn parse(
    req: &CompletionRequest,
    caps: &HostModelCaps,
    reply: &HostReply,
) -> Option<Vec<ContentPart>> {
    let history: Vec<&str> = req
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match p {
            ContentPart::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let prior = history.len();
    let mut ids = CallIds {
        used: history.into_iter().map(str::to_string).collect(),
        next: prior,
    };
    if !caps.tools && !req.tools.is_empty() {
        return parse_envelope(req, &reply.text, &mut ids).map(|part| vec![part]);
    }
    let mut parts = Vec::new();
    if !reply.text.is_empty() {
        parts.push(ContentPart::Text {
            text: reply.text.clone(),
        });
    }
    if let Some(calls) = &reply.tool_calls_json {
        let Ok(Value::Array(calls)) = serde_json::from_str::<Value>(calls) else {
            return None;
        };
        let explicit = |call: &Value| {
            call.get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        };
        ids.used.extend(calls.iter().filter_map(explicit));
        for (index, call) in calls.iter().enumerate() {
            let name = call.get("name")?.as_str()?.to_string();
            let arguments = call.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let id = match explicit(call) {
                Some(id) => id,
                None => ids.fresh(prior + index),
            };
            parts.push(ContentPart::ToolCall {
                id,
                name,
                arguments,
            });
        }
    }
    if parts.is_empty() {
        parts.push(ContentPart::Text {
            text: String::new(),
        });
    }
    Some(parts)
}

fn parse_envelope(req: &CompletionRequest, text: &str, ids: &mut CallIds) -> Option<ContentPart> {
    let body = text.trim();
    let body = body
        .strip_prefix("```json")
        .or_else(|| body.strip_prefix("```"))
        .and_then(|b| b.strip_suffix("```"))
        .unwrap_or(body)
        .trim();
    let Value::Object(object) = serde_json::from_str::<Value>(body).ok()? else {
        return None;
    };
    if let Some(name) = object.get("tool").and_then(Value::as_str) {
        if !req.tools.iter().any(|t| t.name == name) {
            return None;
        }
        let arguments = object.get("arguments")?.clone();
        if !arguments.is_object() {
            return None;
        }
        let from = ids.next;
        return Some(ContentPart::ToolCall {
            id: ids.fresh(from),
            name: name.to_string(),
            arguments,
        });
    }
    let text = match object.get("answer")? {
        Value::String(answer) if !typed_answer(req.output_schema.as_ref()) => answer.clone(),
        other => other.to_string(),
    };
    Some(ContentPart::Text { text })
}
