use crate::status::bad_request;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use troupekit_core::error::ProviderError;
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};
use troupekit_core::tool::{ToolSpec, WEB_SEARCH};

/// What a blank tool result is sent as, since vendors reject blank text.
///
/// The model still sees that its call ran and returned nothing. Used by
/// [`CompletionRequest::sendable`].
pub const NO_OUTPUT: &str = "(no output)";

/// Which caches a call may use: none, the local response cache, the
/// vendor's prompt cache, or both. `CompletionRequest::cache` of `None`
/// means `Provider`. Serializes in snake case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheMode {
    Off,
    Local,
    #[default]
    Provider,
    Both,
}

impl CacheMode {
    /// Whether the vendor's prompt cache is asked for. Output: true for
    /// `Provider` and `Both`.
    pub fn uses_provider(self) -> bool {
        matches!(self, CacheMode::Provider | CacheMode::Both)
    }

    /// Whether the local response cache is used. Output: true for
    /// `Local` and `Both`.
    pub fn uses_local(self) -> bool {
        matches!(self, CacheMode::Local | CacheMode::Both)
    }
}

/// Input tokens `CompletionRequest::max_input_tokens` adds once per
/// request for what a provider puts around it: its tool-use system
/// prompt, role markers and message framing.
pub const REQUEST_OVERHEAD_TOKENS: u64 = 1024;

/// Input tokens [`CompletionRequest::max_input_tokens`] counts for each
/// image sent by URL, whose few URL bytes say nothing of its size.
pub const IMAGE_URL_TOKENS: u64 = 4096;

/// One call to a chat model: the conversation, the tools it may call and
/// the output limits.
///
/// `model` is the wire model id the caller expects, or `None` for the model
/// the handle was connected to.
///
/// # Examples
///
/// ```
/// use troupekit_core::message::{Message, Role};
/// use troupekit_providers::CompletionRequest;
///
/// let mut req = CompletionRequest::user("Summarise the attached notes.", 512);
/// req.system = Some("You are terse.".into());
/// req.messages.push(Message::text(Role::Assistant, "Ready."));
/// assert!(req.validate().is_ok());
/// assert_eq!(req.system_text().as_deref(), Some("You are terse."));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionRequest {
    pub model: Option<String>,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    pub temperature: Option<f64>,
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_scope: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_reasoning: bool,
}

/// Reports whether `media_type` names an image: `image/` (any case)
/// followed by a subtype.
fn is_image_type(media_type: &str) -> bool {
    media_type
        .split_once('/')
        .is_some_and(|(kind, sub)| kind.eq_ignore_ascii_case("image") && !sub.trim().is_empty())
}

impl CompletionRequest {
    /// Builds a request holding one user message with `text`, capped at
    /// `max_tokens` output tokens.
    ///
    /// Every other field starts empty.
    pub fn user(text: impl Into<String>, max_tokens: u32) -> Self {
        Self {
            model: None,
            system: None,
            messages: vec![Message::text(Role::User, text)],
            tools: Vec::new(),
            max_tokens,
            temperature: None,
            output_schema: None,
            cache: None,
            cache_scope: None,
            keep_reasoning: false,
        }
    }

    /// Returns an upper estimate of the input tokens this request is billed
    /// for.
    ///
    /// The estimate is one token per byte of the system text and of the
    /// JSON of the messages, tool specs and output schema, since a token
    /// covers at least one byte, plus the fixed allowances
    /// [`IMAGE_URL_TOKENS`] per image sent by URL and
    /// [`REQUEST_OVERHEAD_TOKENS`]. Search results a hosted search adds are
    /// not counted.
    pub fn max_input_tokens(&self) -> u64 {
        let bytes = self.system.as_ref().map_or(0, String::len)
            + json_len(&self.messages)
            + json_len(&self.tools)
            + self.output_schema.as_ref().map_or(0, json_len);
        let images = self
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .filter(|p| {
                matches!(
                    p,
                    ContentPart::Image {
                        source: MediaSource::Url { .. },
                        ..
                    }
                )
            })
            .count();
        let bytes = u64::try_from(bytes).expect("byte count fits in u64");
        let images = u64::try_from(images).expect("image count fits in u64");
        let total = bytes
            .saturating_add(images.saturating_mul(IMAGE_URL_TOKENS))
            .saturating_add(REQUEST_OVERHEAD_TOKENS);
        assert!(total >= REQUEST_OVERHEAD_TOKENS);
        total
    }

    /// Returns the most hosted web searches one call with this request can
    /// run: the `max_uses` of every hosted web search tool, summed.
    pub fn max_web_searches(&self) -> u64 {
        self.tools
            .iter()
            .filter_map(|t| t.hosted)
            .filter(|h| h.name() == WEB_SEARCH)
            .map(|h| u64::from(h.max_uses()))
            .sum()
    }

    /// Checks the request before any protocol encodes it.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `BadRequest` for no messages, a
    /// zero token cap, a temperature outside 0 to 2, a blank or repeated
    /// tool name, or a media part sent by URL whose type is not `image/*`,
    /// since [`max_input_tokens`](CompletionRequest::max_input_tokens)
    /// bounds such a part only as an image.
    pub fn validate(&self) -> Result<(), ProviderError> {
        if self.messages.is_empty() {
            return Err(bad_request("request has no messages"));
        }
        if self.max_tokens == 0 {
            return Err(bad_request("max_tokens must be above zero"));
        }
        if let Some(t) = self.temperature
            && !(0.0..=2.0).contains(&t)
        {
            return Err(bad_request("temperature must be between 0 and 2"));
        }
        for part in self.messages.iter().flat_map(|m| &m.parts) {
            if let ContentPart::Image {
                media_type,
                source: MediaSource::Url { .. },
            } = part
                && !is_image_type(media_type)
            {
                return Err(bad_request(format!(
                    "media type {media_type:?} sent by URL is not an image"
                )));
            }
        }
        let mut names = HashSet::new();
        for tool in &self.tools {
            if tool.name.trim().is_empty() {
                return Err(bad_request("tool name is blank"));
            }
            if !names.insert(tool.name.as_str()) {
                return Err(bad_request(format!("tool name {} is repeated", tool.name)));
            }
        }
        Ok(())
    }

    /// Returns the copy a wire sends: blank text parts are dropped, hosted
    /// blocks too unless `keep_hosted`, reasoning unless `keep_hosted` and
    /// it is an Anthropic thinking block, a message left with no part is
    /// dropped, and a blank tool result reads `(no output)` so it still
    /// answers its call. Returns `BadRequest` when no message is left.
    pub fn sendable(&self, keep_hosted: bool) -> Result<CompletionRequest, ProviderError> {
        self.sendable_with(keep_hosted, false)
    }

    /// Like [`sendable`](CompletionRequest::sendable), and with
    /// `keep_openai_reasoning` also keeps the reasoning blocks whose type is
    /// `reasoning`, the OpenAI Responses items a reply is replayed with.
    pub(crate) fn sendable_with(
        &self,
        keep_hosted: bool,
        keep_openai_reasoning: bool,
    ) -> Result<CompletionRequest, ProviderError> {
        let mut out = self.clone();
        out.messages = self
            .messages
            .iter()
            .filter_map(|m| {
                let parts: Vec<ContentPart> = m
                    .parts
                    .iter()
                    .filter(|p| !matches!(p, ContentPart::Text { text } if text.trim().is_empty()))
                    .filter(|p| keep_hosted || !matches!(p, ContentPart::Hosted { .. }))
                    .filter(|p| match p {
                        ContentPart::Reasoning { block, .. } => match block["type"].as_str() {
                            Some("thinking" | "redacted_thinking") => keep_hosted,
                            Some("reasoning") => keep_openai_reasoning,
                            _ => false,
                        },
                        _ => true,
                    })
                    .cloned()
                    .map(|p| match p {
                        ContentPart::ToolResult {
                            call_id,
                            content,
                            is_error,
                        } if content.trim().is_empty() => ContentPart::ToolResult {
                            call_id,
                            content: NO_OUTPUT.into(),
                            is_error,
                        },
                        other => other,
                    })
                    .collect();
                (!parts.is_empty()).then_some(Message {
                    role: m.role,
                    parts,
                })
            })
            .collect();
        if out.messages.iter().all(|m| m.role == Role::System) {
            return Err(bad_request("request has no message with content"));
        }
        assert!(
            out.messages.iter().all(|m| !m.parts.is_empty()),
            "kept messages have parts"
        );
        Ok(out)
    }

    /// Joins `system` and the text of every system-role message, in order,
    /// with blank lines between them, or returns `None` when there is no
    /// system text.
    ///
    /// Every protocol sends this one text.
    pub fn system_text(&self) -> Option<String> {
        let parts: Vec<String> = self
            .system
            .iter()
            .cloned()
            .chain(
                self.messages
                    .iter()
                    .filter(|m| m.role == Role::System)
                    .map(Message::text_content),
            )
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }
}

/// Why a model stopped producing output.
///
/// Vendor reasons are normalized; unknown ones are kept as `Other`.
/// `PauseTurn` means a server-side tool loop paused: send the reply back
/// unchanged to continue. Serializes in snake case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    PauseTurn,
    Other(String),
}

/// The finished reply to one [`CompletionRequest`].
///
/// Holds the assistant message, token usage (cost filled in by the cost
/// meter) and the stop reason. Unary and streamed calls return the same
/// value for the same reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionResponse {
    pub message: Message,
    pub usage: Usage,
    pub stop: StopReason,
}

/// One piece of a reply as it arrives. Tool calls, hosted tool blocks and
/// reasoning blocks are keyed by `index`; JSON arguments and reasoning
/// text arrive as fragments, and a reasoning signature replaces the one
/// its block started with. Usage values are running totals. Serializes
/// with a `type` tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Delta {
    TextDelta {
        text: String,
    },
    ToolCallStarted {
        index: u32,
        id: String,
        name: String,
    },
    ToolCallArgs {
        index: u32,
        json: String,
    },
    Hosted {
        index: u32,
        tool: Option<String>,
        block: Value,
    },
    ReasoningStarted {
        index: u32,
        block: Value,
    },
    ReasoningDelta {
        index: u32,
        text: String,
    },
    ReasoningSignature {
        index: u32,
        signature: String,
    },
    Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_1h_tokens: Option<u64>,
    },
    Stop {
        reason: StopReason,
    },
}

/// Returns the length in bytes of `value` serialized as JSON.
fn json_len<T: Serialize + ?Sized>(value: &T) -> usize {
    serde_json::to_vec(value)
        .expect("request parts serialize")
        .len()
}
