use super::{Quirks, SchemaMode, openai};
use crate::request::{CompletionRequest, Delta};
use crate::status::{bad_request, decode_error};
use serde_json::{Value, json};
use troupekit_core::error::ProviderError;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};

/// Encodes `req` as an OpenAI Responses API body for `model`, shaped by
/// the vendor `quirks`.
///
/// System text leads `input` as one `developer` message. Reasoning blocks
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
        input.push(json!({"role": "developer", "content": system}));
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

/// Stand-in for the Responses reply decoder, which a later change adds.
///
/// Always errors, so a Responses reply is never read as a reply with zero
/// usage.
///
/// # Errors
///
/// Returns a [`ProviderError`] of kind `Decode`.
pub fn decode_body(_body: &Value) -> Result<Vec<Delta>, ProviderError> {
    Err(unsupported())
}

/// The usage a Responses body reports: none, until the decoder lands. The
/// counts are `None`, not zero.
pub(crate) fn body_usage(_body: &Value) -> Delta {
    Delta::Usage {
        input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
    }
}

/// Stand-in for the Responses stream decoder; every event errors.
#[derive(Debug, Default)]
pub struct StreamDecoder;

impl StreamDecoder {
    /// Rejects one event.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `Decode`.
    pub fn event(&mut self, _data: &Value) -> Result<Vec<Delta>, ProviderError> {
        Err(unsupported())
    }
}

fn unsupported() -> ProviderError {
    decode_error("OpenAI Responses replies cannot be decoded yet")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stand_in_usage_is_unknown_not_zero() {
        let Delta::Usage {
            input_tokens,
            output_tokens,
            ..
        } = body_usage(&json!({"usage": {"input_tokens": 9, "output_tokens": 9}}))
        else {
            panic!("usage delta");
        };
        assert_eq!((input_tokens, output_tokens), (None, None));
    }
}
