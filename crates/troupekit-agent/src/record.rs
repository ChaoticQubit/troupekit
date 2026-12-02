use serde_json::Value;
use std::borrow::Cow;
use troupekit_core::message::{ContentPart, Message};
use troupekit_core::redact::Redactor;
use troupekit_core::store::{InteractionRow, ToolRow};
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

/// How far a record row is cut down to fit the store's size cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shrink {
    Keep,
    Images,
    Bodies,
}

/// Marker text that replaces an image dropped from the record.
pub(crate) const IMAGE_DROPPED: &str =
    "[image dropped from the record: row above the store size cap]";

/// Marker that replaces a body omitted from the record.
pub(crate) const BODY_OMITTED: &str = "[omitted from the record: row above the store size cap]";

/// Replaces every image part in `value` with a text part holding the
/// marker. Output: whether any image was replaced.
fn drop_images(value: &mut Value) -> bool {
    match value {
        Value::Object(map) if map.get("type").and_then(Value::as_str) == Some("image") => {
            *value = serde_json::json!({"type": "text", "text": IMAGE_DROPPED});
            true
        }
        Value::Object(map) => map.values_mut().fold(false, |hit, v| drop_images(v) | hit),
        Value::Array(items) => items.iter_mut().fold(false, |hit, v| drop_images(v) | hit),
        _ => false,
    }
}

/// Cuts a model call row down by `shrink`. Output: the row, or `None`
/// when `Images` finds no image, so there is nothing new to try.
pub(crate) fn shrink_call(row: &InteractionRow, shrink: Shrink) -> Option<InteractionRow> {
    let mut out = row.clone();
    match shrink {
        Shrink::Keep => {}
        Shrink::Images => {
            let hit = drop_images(&mut out.request) | drop_images(&mut out.response);
            if !hit {
                return None;
            }
        }
        Shrink::Bodies => {
            out.request = serde_json::json!({"omitted": BODY_OMITTED});
            out.response = serde_json::json!({"omitted": BODY_OMITTED});
        }
    }
    Some(out)
}

/// Cuts a tool call row down by `shrink`; tool rows hold no images.
/// Output: the row, or `None` for `Images`.
pub(crate) fn shrink_tool(row: &ToolRow, shrink: Shrink) -> Option<ToolRow> {
    let mut out = row.clone();
    match shrink {
        Shrink::Keep => {}
        Shrink::Images => return None,
        Shrink::Bodies => {
            out.arguments = serde_json::json!({"omitted": BODY_OMITTED});
            out.result = BODY_OMITTED.to_string();
        }
    }
    Some(out)
}
