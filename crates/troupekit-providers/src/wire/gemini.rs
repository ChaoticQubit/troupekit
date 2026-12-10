use super::{Quirks, SchemaMode, error_object, push_turn, str_at, text_delta, u64_at};
use crate::request::{CompletionRequest, Delta, StopReason};
use crate::status::{bad_request, decode_error};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use troupekit_core::error::ProviderError;
use troupekit_core::message::{ContentPart, MediaSource, Role};

/// Encodes `req` as a Gemini generateContent body; the model id goes in
/// the URL.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `BadRequest` for a tool result
/// whose call id matches no earlier tool call, since Gemini needs the
/// function name.
pub fn encode(
    quirks: &Quirks,
    _model: &str,
    req: &CompletionRequest,
    _stream: bool,
) -> Result<Value, ProviderError> {
    let mut names: HashMap<&str, &str> = HashMap::new();
    let mut contents = Vec::new();
    for m in &req.messages {
        let role = match m.role {
            Role::System => continue,
            Role::Assistant => "model",
            Role::User | Role::Tool => "user",
        };
        let mut parts = Vec::new();
        for part in &m.parts {
            parts.push(match part {
                ContentPart::Hosted { .. } | ContentPart::Reasoning { .. } => continue,
                ContentPart::Text { text } => json!({"text": text}),
                ContentPart::Image {
                    media_type,
                    source: MediaSource::Url { url },
                } => {
                    json!({"fileData": {"mimeType": media_type, "fileUri": url}})
                }
                ContentPart::Image {
                    media_type,
                    source: MediaSource::Base64 { data },
                } => {
                    json!({"inlineData": {"mimeType": media_type, "data": data}})
                }
                ContentPart::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    names.insert(id.as_str(), name.as_str());
                    json!({"functionCall": {"name": name, "args": arguments}})
                }
                ContentPart::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => {
                    let name = names.get(call_id.as_str()).ok_or_else(|| {
                        bad_request(format!(
                            "tool result {call_id} matches no earlier tool call"
                        ))
                    })?;
                    let mut response = Map::new();
                    response.insert(
                        if *is_error { "error" } else { "output" }.into(),
                        json!(content),
                    );
                    json!({"functionResponse": {"name": name, "response": response}})
                }
            });
        }
        push_turn(&mut contents, role, "parts", parts);
    }
    let mut config = json!({"maxOutputTokens": req.max_tokens});
    if req.keep_reasoning {
        config["thinkingConfig"] = json!({"includeThoughts": true});
    }
    if let (true, Some(t)) = (quirks.temperature, req.temperature) {
        config["temperature"] = json!(t);
    }
    if let Some(schema) = &req.output_schema {
        match quirks.output_schema {
            SchemaMode::JsonSchema => {
                config["responseMimeType"] = json!("application/json");
                config["responseJsonSchema"] = schema.clone();
            }
            SchemaMode::JsonObject => config["responseMimeType"] = json!("application/json"),
            SchemaMode::Unsupported => {}
        }
    }
    let mut body = json!({"contents": contents, "generationConfig": config});
    if let Some(system) = req.system_text() {
        body["systemInstruction"] = json!({"parts": [{"text": system}]});
    }
    if !req.tools.is_empty() {
        let declarations: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "parametersJsonSchema": t.schema}))
            .collect();
        body["tools"] = json!([{"functionDeclarations": declarations}]);
    }
    Ok(body)
}

/// Turns a whole generateContent reply into deltas.
///
/// Streamed chunks have the same shape, so this is one event of a fresh
/// [`StreamDecoder`].
///
/// # Errors
///
/// Returns the errors of [`StreamDecoder::event`].
pub fn decode_body(body: &Value) -> Result<Vec<Delta>, ProviderError> {
    StreamDecoder::default().event(body)
}

/// The reasoning block index of a reply's thought parts. Gemini gives
/// thoughts no index; reasoning indexes are their own space in the fold.
const THOUGHT_INDEX: u32 = 0;

/// Decodes one Gemini stream. Thought parts join one reasoning block per
/// reply, each function call arrives whole, and calls without a wire id
/// get `call_<n>`, numbered per reply. Make one per streamed reply.
#[derive(Debug, Default)]
pub struct StreamDecoder {
    next_call: u32,
    thinking: bool,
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

    /// Decodes one chunk's parsed `data`, reading the first candidate, and
    /// returns its deltas.
    ///
    /// Usage values are running totals; output counts thought tokens.
    ///
    /// # Errors
    ///
    /// Returns the error an error chunk carries, or a [`ProviderError`] of
    /// kind `Decode` for a reply with too many function calls.
    pub fn event(&mut self, data: &Value) -> Result<Vec<Delta>, ProviderError> {
        self.output_started |= !tokenless(data);
        if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
            let reported = usage(&data["usageMetadata"]);
            self.output_started |=
                !data["usageMetadata"].is_null() && !super::usage_complete(&reported);
            self.error_usage = Some(reported);
            return Err(error_object(err));
        }
        let mut out = Vec::new();
        if let Some(candidate) = data.pointer("/candidates/0") {
            for part in candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    if !self.thinking {
                        self.thinking = true;
                        out.push(Delta::ReasoningStarted {
                            index: THOUGHT_INDEX,
                            block: json!({"thought": true}),
                        });
                    }
                    out.push(Delta::ReasoningDelta {
                        index: THOUGHT_INDEX,
                        text: str_at(part, "/text").unwrap_or_default().to_owned(),
                    });
                    continue;
                }
                out.extend(text_delta(str_at(part, "/text")));
                if let Some(call) = part.get("functionCall") {
                    let index = self.next_call;
                    self.next_call = index
                        .checked_add(1)
                        .ok_or_else(|| decode_error("too many function calls"))?;
                    let id = str_at(call, "/id")
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("call_{index}"));
                    out.push(Delta::ToolCallStarted {
                        index,
                        id,
                        name: str_at(call, "/name").unwrap_or_default().to_owned(),
                    });
                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                    out.push(Delta::ToolCallArgs {
                        index,
                        json: args.to_string(),
                    });
                }
            }
            if let Some(reason) = str_at(candidate, "/finishReason") {
                out.push(Delta::Stop {
                    reason: finish_reason(reason),
                });
            }
        }
        if str_at(data, "/promptFeedback/blockReason").is_some() {
            out.push(Delta::Stop {
                reason: StopReason::Refusal,
            });
        }
        if let Some(u) = data.get("usageMetadata") {
            out.push(usage(u));
        }
        Ok(out)
    }
}

/// The few chunks that carry no generated tokens: every candidate holds
/// only a finish reason, safety ratings and parts that are an empty text.
/// Any other candidate field or part may carry output.
fn tokenless(data: &Value) -> bool {
    let Some(candidates) = data.get("candidates") else {
        return true;
    };
    let Some(candidates) = candidates.as_array() else {
        return false;
    };
    candidates.iter().all(|candidate| {
        let Some(fields) = candidate.as_object() else {
            return false;
        };
        let known = fields.keys().all(|k| {
            matches!(
                k.as_str(),
                "content" | "finishReason" | "finishMessage" | "index" | "safetyRatings"
            )
        });
        let parts = candidate.pointer("/content/parts");
        let empty_parts = parts.is_none_or(|p| {
            p.as_array().is_some_and(|parts| {
                parts.iter().all(|part| {
                    part.as_object().is_some_and(|o| {
                        o.keys().all(|k| k == "text")
                            && str_at(part, "/text").is_none_or(str::is_empty)
                    })
                })
            })
        });
        let content_known = candidate.get("content").is_none_or(|c| {
            c.as_object()
                .is_some_and(|o| o.keys().all(|k| matches!(k.as_str(), "role" | "parts")))
        });
        known && empty_parts && content_known
    })
}

/// The usage a whole reply `body` reports, read even when the body is an
/// error, so a declared error is billed what it reported. The usage delta
/// is empty when the body reports none.
pub(crate) fn body_usage(body: &Value) -> Delta {
    usage(&body["usageMetadata"])
}

fn usage(u: &Value) -> Delta {
    let output = [
        u64_at(u, "/candidatesTokenCount"),
        u64_at(u, "/thoughtsTokenCount"),
    ]
    .into_iter()
    .flatten()
    .reduce(u64::saturating_add);
    Delta::Usage {
        input_tokens: u64_at(u, "/promptTokenCount"),
        output_tokens: output,
        cache_read_tokens: u64_at(u, "/cachedContentTokenCount"),
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
    }
}

fn finish_reason(reason: &str) -> StopReason {
    match reason {
        "STOP" => StopReason::EndTurn,
        "MAX_TOKENS" => StopReason::MaxTokens,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY" => {
            StopReason::Refusal
        }
        other => StopReason::Other(other.to_owned()),
    }
}
