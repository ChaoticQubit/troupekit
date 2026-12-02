use crate::error::CoreError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Who authored a message in a conversation.
///
/// Serializes in snake case: `system`, `user`, `assistant`, `tool`. The
/// role decides which content parts a message may hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// Where image or media bytes come from.
///
/// Either a URL the provider fetches or inline base64 data. Serializes with
/// a `kind` tag of `url` or `base64`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    Url { url: String },
    Base64 { data: String },
}

/// One piece of a message. A message holds several, so text, images,
/// tool calls and tool results are never squeezed into one string.
/// `Hosted` is a vendor block of a server-side tool (call or result),
/// kept unchanged so it can be sent back; `tool` names the tool of a call.
/// `Reasoning` is model reasoning the vendor returned: `text` is its
/// readable form (empty when redacted) and `block` the vendor block, kept
/// unchanged so it can be sent back.
/// Serializes with a `type` tag in snake case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        source: MediaSource,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    ToolResult {
        call_id: String,
        content: String,
        is_error: bool,
    },
    Hosted {
        tool: Option<String>,
        block: Value,
    },
    Reasoning {
        text: String,
        block: Value,
    },
}

/// A provider-neutral chat message: a role and one or more content parts.
///
/// Build it with [`new`](Message::new) to validate part placement, or
/// [`text`](Message::text) for plain text. Providers translate it to and
/// from their own wire format.
///
/// # Examples
///
/// ```
/// use troupekit_core::message::{ContentPart, Message, Role};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let call = ContentPart::ToolCall {
///     id: "call-1".into(),
///     name: "search".into(),
///     arguments: serde_json::json!({ "query": "rust" }),
/// };
/// let reply = Message::new(Role::Assistant, vec![call])?;
/// let names: Vec<&str> = reply.tool_calls().map(|(_, name, _)| name).collect();
/// assert_eq!(names, ["search"]);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<ContentPart>,
}

impl Message {
    /// Builds a message from a `role` and its `parts`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidMessage`] for empty parts, a tool call or
    /// a hosted block outside the assistant role, or a tool result outside
    /// the tool role.
    pub fn new(role: Role, parts: Vec<ContentPart>) -> Result<Self, CoreError> {
        if parts.is_empty() {
            return Err(CoreError::InvalidMessage("message has no parts".into()));
        }
        for part in &parts {
            match part {
                ContentPart::ToolCall { .. } if role != Role::Assistant => {
                    return Err(CoreError::InvalidMessage(
                        "tool call outside assistant message".into(),
                    ));
                }
                ContentPart::ToolResult { .. } if role != Role::Tool => {
                    return Err(CoreError::InvalidMessage(
                        "tool result outside tool message".into(),
                    ));
                }
                ContentPart::Hosted { .. } if role != Role::Assistant => {
                    return Err(CoreError::InvalidMessage(
                        "hosted tool block outside assistant message".into(),
                    ));
                }
                ContentPart::Reasoning { .. } if role != Role::Assistant => {
                    return Err(CoreError::InvalidMessage(
                        "reasoning outside assistant message".into(),
                    ));
                }
                _ => {}
            }
        }
        Ok(Self { role, parts })
    }

    /// Builds a message of `role` holding one text part with `text`.
    ///
    /// Text is valid for every role, so this cannot fail.
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            parts: vec![ContentPart::Text { text: text.into() }],
        }
    }

    /// Joins the message's text parts with newlines.
    ///
    /// Every other part is skipped. Returns an empty string when there is no
    /// text part.
    pub fn text_content(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Joins the text parts after the last hosted part with no separator:
    /// the answer a model wrote once its server-side tools were done.
    ///
    /// For a message without hosted parts this joins every text part.
    /// Returns an empty string when no text follows.
    pub fn final_text(&self) -> String {
        let from = self
            .parts
            .iter()
            .rposition(|p| matches!(p, ContentPart::Hosted { .. }))
            .map_or(0, |i| i + 1);
        self.parts[from..]
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Counts the hosted parts of server-side tool `name` in the message,
    /// such as the web searches one reply ran.
    ///
    /// Returns 0 for a message without hosted parts.
    pub fn hosted_calls(&self, name: &str) -> u64 {
        let n = self
            .parts
            .iter()
            .filter(|p| matches!(p, ContentPart::Hosted { tool: Some(t), .. } if t == name))
            .count();
        u64::try_from(n).expect("part count fits in u64")
    }

    /// Iterates over the message's tool calls in part order.
    ///
    /// Yields `(id, name, arguments)` borrowed from each call; other parts
    /// are skipped.
    pub fn tool_calls(&self) -> impl Iterator<Item = (&str, &str, &Value)> {
        self.parts.iter().filter_map(|p| match p {
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => Some((id.as_str(), name.as_str(), arguments)),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hosted_parts_are_assistant_only_and_counted() {
        let call = |name: &str| ContentPart::Hosted {
            tool: Some(name.into()),
            block: json!({"type": "server_tool_use"}),
        };
        let result = ContentPart::Hosted {
            tool: None,
            block: json!({"type": "web_search_tool_result"}),
        };
        assert!(Message::new(Role::User, vec![call("web_search")]).is_err());
        let m = Message::new(
            Role::Assistant,
            vec![
                ContentPart::Text {
                    text: "Let me search.".into(),
                },
                call("web_search"),
                result.clone(),
                ContentPart::Text {
                    text: "Found it.".into(),
                },
                call("web_search"),
                call("web_fetch"),
                result,
                ContentPart::Text {
                    text: "{\"a\":".into(),
                },
                ContentPart::Text { text: "1}".into() },
            ],
        )
        .unwrap();
        assert_eq!(m.hosted_calls("web_search"), 2);
        assert_eq!(m.hosted_calls("web_fetch"), 1);
        assert_eq!(m.final_text(), "{\"a\":1}");
        assert_eq!(
            Message::text(Role::Assistant, "plain").final_text(),
            "plain"
        );
        let back: Message = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn json_shape_is_tagged() {
        let m = Message::text(Role::User, "hi");
        assert_eq!(
            serde_json::to_value(&m).unwrap(),
            json!({"role":"user","parts":[{"type":"text","text":"hi"}]})
        );
    }

    #[test]
    fn round_trips_every_part() {
        let m = Message::new(
            Role::Assistant,
            vec![
                ContentPart::Text {
                    text: "checking".into(),
                },
                ContentPart::ToolCall {
                    id: "c1".into(),
                    name: "search".into(),
                    arguments: json!({"q":"protein"}),
                },
            ],
        )
        .unwrap();
        let back: Message = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        let calls: Vec<_> = back.tool_calls().collect();
        assert_eq!(calls, vec![("c1", "search", &json!({"q":"protein"}))]);
    }

    #[test]
    fn text_content_joins_text_parts_only() {
        let m = Message::new(
            Role::User,
            vec![
                ContentPart::Text { text: "a".into() },
                ContentPart::Image {
                    media_type: "image/png".into(),
                    source: MediaSource::Url {
                        url: "https://x/y.png".into(),
                    },
                },
                ContentPart::Text { text: "b".into() },
            ],
        )
        .unwrap();
        assert_eq!(m.text_content(), "a\nb");
    }

    #[test]
    fn reasoning_lives_only_in_assistant_messages_and_round_trips() {
        let part = ContentPart::Reasoning {
            text: "t".into(),
            block: json!({"type": "thinking", "thinking": "t", "signature": "s"}),
        };
        assert!(Message::new(Role::User, vec![part.clone()]).is_err());
        let m = Message::new(
            Role::Assistant,
            vec![part, ContentPart::Text { text: "a".into() }],
        )
        .unwrap();
        let back: Message = serde_json::from_value(serde_json::to_value(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        assert_eq!(m.text_content(), "a");
    }

    #[test]
    fn rejects_bad_part_placement() {
        assert!(Message::new(Role::User, vec![]).is_err());
        let call = ContentPart::ToolCall {
            id: "c".into(),
            name: "n".into(),
            arguments: json!({}),
        };
        assert!(Message::new(Role::User, vec![call]).is_err());
        let result = ContentPart::ToolResult {
            call_id: "c".into(),
            content: "ok".into(),
            is_error: false,
        };
        assert!(Message::new(Role::Assistant, vec![result.clone()]).is_err());
        assert!(Message::new(Role::Tool, vec![result]).is_ok());
    }
}
