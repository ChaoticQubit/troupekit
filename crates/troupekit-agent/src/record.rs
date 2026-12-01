use serde_json::Value;
use std::borrow::Cow;
use troupekit_core::message::{ContentPart, Message};
use troupekit_core::redact::Redactor;
use troupekit_providers::{CompletionRequest, CompletionResponse};

/// Redacts one tool result: field rules and findings when it is a JSON
/// object or array, findings in the text otherwise.
/// Input: the redactor and the result. Output: the text and whether it changed.
pub(crate) fn tool_result(r: &Redactor, content: &str) -> (String, bool) {
    if let Ok(json @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(content)
    {
        let (out, changed) = r.value(&json);
        return if changed {
            (out.to_string(), true)
        } else {
            (content.to_string(), false)
        };
    }
    match r.text(content) {
        Cow::Borrowed(_) => (content.to_string(), false),
        Cow::Owned(out) => (out, true),
    }
}

/// Redacts the payloads of `m` and leaves roles, ids, names and block
/// types alone: text and reasoning text by finders, tool arguments and
/// JSON tool results by field rules too, vendor blocks by finders only.
/// Input: the redactor and the message. Output: the copy and whether it changed.
pub(crate) fn message(r: &Redactor, m: &Message) -> (Message, bool) {
    let mut out = m.clone();
    let mut changed = false;
    for part in &mut out.parts {
        let hit = match part {
            ContentPart::Text { text } => replace_text(r, text),
            ContentPart::Reasoning { text, block } => {
                replace_text(r, text) | replace_value(block, r.strings(block))
            }
            ContentPart::Hosted { block, .. } => replace_value(block, r.strings(block)),
            ContentPart::ToolCall { arguments, .. } => replace_value(arguments, r.value(arguments)),
            ContentPart::ToolResult { content, .. } => {
                let (redacted, hit) = tool_result(r, content);
                *content = redacted;
                hit
            }
            ContentPart::Image { .. } => false,
        };
        changed |= hit;
    }
    (out, changed)
}

fn replace_text(r: &Redactor, text: &mut String) -> bool {
    match r.text(text) {
        Cow::Borrowed(_) => false,
        Cow::Owned(out) => {
            *text = out;
            true
        }
    }
}

fn replace_value(slot: &mut Value, (out, changed): (Value, bool)) -> bool {
    if changed {
        *slot = out;
    }
    changed
}

/// Redacts a request for the record: the system text and every message.
/// Input: the redactor and the request. Output: its JSON and whether it changed.
pub(crate) fn request(r: &Redactor, req: &CompletionRequest) -> (Value, bool) {
    let mut copy = req.clone();
    let mut changed = false;
    if let Some(system) = copy.system.as_mut() {
        changed |= replace_text(r, system);
    }
    for m in &mut copy.messages {
        let (redacted, hit) = message(r, m);
        *m = redacted;
        changed |= hit;
    }
    (
        serde_json::to_value(&copy).expect("a request serializes"),
        changed,
    )
}

/// Redacts a reply for the record: its message only.
/// Input: the redactor and the reply. Output: its JSON and whether it changed.
pub(crate) fn response(r: &Redactor, reply: &CompletionResponse) -> (Value, bool) {
    let (message, changed) = message(r, &reply.message);
    let copy = CompletionResponse {
        message,
        ..reply.clone()
    };
    (
        serde_json::to_value(&copy).expect("a reply serializes"),
        changed,
    )
}
