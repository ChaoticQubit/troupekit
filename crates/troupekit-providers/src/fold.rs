use crate::request::{CompletionResponse, Delta, StopReason};
use crate::status::decode_error;
use serde_json::Value;
use std::collections::BTreeMap;
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, Message, Role};

/// Builds one [`CompletionResponse`] from the deltas of one reply.
///
/// Unary and streamed replies both go through it, so they cannot drift.
/// Feed deltas in order with [`push`](Fold::push), then call
/// [`finish`](Fold::finish) once.
///
/// # Examples
///
/// ```
/// use troupekit_providers::fold::Fold;
/// use troupekit_providers::{Delta, StopReason};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mut fold = Fold::new();
/// fold.push(&Delta::TextDelta { text: "Hel".into() })?;
/// fold.push(&Delta::TextDelta { text: "lo".into() })?;
/// fold.push(&Delta::Stop { reason: StopReason::EndTurn })?;
/// assert_eq!(fold.finish()?.message.text_content(), "Hello");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default)]
pub struct Fold {
    parts: Vec<ContentPart>,
    calls: BTreeMap<u32, (usize, String)>,
    hosted: BTreeMap<u32, (usize, String)>,
    reasoning: BTreeMap<u32, (usize, bool)>,
    usage: Usage,
    counted: (bool, bool),
    reported: bool,
    stop: Option<StopReason>,
}

impl Fold {
    /// Starts an empty fold for one reply.
    ///
    /// Push every delta of the reply, then call [`finish`](Fold::finish).
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one `delta`: text joins the previous text part, argument
    /// fragments join their call, usage overwrites the totals so far.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `Decode` for a tool call without
    /// an id or a name, a call or hosted block started twice, or arguments
    /// for no call.
    pub fn push(&mut self, delta: &Delta) -> Result<(), ProviderError> {
        match delta {
            Delta::TextDelta { text } => {
                if text.is_empty() {
                    return Ok(());
                }
                match self.parts.last_mut() {
                    Some(ContentPart::Text { text: last }) => last.push_str(text),
                    _ => self.parts.push(ContentPart::Text { text: text.clone() }),
                }
            }
            Delta::ToolCallStarted { index, id, name } => {
                if id.is_empty() || name.is_empty() {
                    return Err(decode_error("tool call without an id or a name"));
                }
                if self.calls.contains_key(index) {
                    return Err(decode_error(format!("tool call {index} started twice")));
                }
                self.calls.insert(*index, (self.parts.len(), String::new()));
                self.parts.push(ContentPart::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: Value::Null,
                });
            }
            Delta::Hosted { index, tool, block } => {
                if self.calls.contains_key(index) || self.hosted.contains_key(index) {
                    return Err(decode_error(format!("block {index} started twice")));
                }
                self.hosted
                    .insert(*index, (self.parts.len(), String::new()));
                self.parts.push(ContentPart::Hosted {
                    tool: tool.clone(),
                    block: block.clone(),
                });
            }
            Delta::ReasoningStarted { index, block } => {
                if self.reasoning.contains_key(index) {
                    return Err(decode_error(format!("reasoning {index} started twice")));
                }
                self.reasoning.insert(*index, (self.parts.len(), false));
                self.parts.push(ContentPart::Reasoning {
                    text: reasoning_text(block),
                    block: block.clone(),
                });
            }
            Delta::ReasoningDelta { index, text } => {
                let (part, block, streamed) = self.reasoning_part(*index)?;
                if !*streamed {
                    block[REASONING_TEXT_KEY] = Value::String(String::new());
                    *streamed = true;
                }
                part.push_str(text);
            }
            Delta::ReasoningSignature { index, signature } => {
                let (_, block, _) = self.reasoning_part(*index)?;
                block["signature"] = Value::String(signature.clone());
            }
            Delta::ToolCallArgs { index, json } => match self
                .calls
                .get_mut(index)
                .or_else(|| self.hosted.get_mut(index))
            {
                Some((_, raw)) => raw.push_str(json),
                None => {
                    return Err(decode_error(format!(
                        "arguments for unknown tool call {index}"
                    )));
                }
            },
            Delta::Usage {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cache_write_1h_tokens,
            } => {
                self.counted.0 |= input_tokens.is_some();
                self.counted.1 |= output_tokens.is_some();
                self.reported |= [
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    cache_write_1h_tokens,
                ]
                .iter()
                .any(|n| n.is_some());
                let u = &mut self.usage;
                for (slot, value) in [
                    (&mut u.input_tokens, input_tokens),
                    (&mut u.output_tokens, output_tokens),
                    (&mut u.cache_read_tokens, cache_read_tokens),
                    (&mut u.cache_write_tokens, cache_write_tokens),
                    (&mut u.cache_write_1h_tokens, cache_write_1h_tokens),
                ] {
                    if let Some(n) = value {
                        *slot = *n;
                    }
                }
            }
            Delta::Stop { reason } => self.stop = Some(reason.clone()),
        }
        Ok(())
    }

    /// The text, block and streamed flag of the reasoning part at `index`.
    /// The flag says that [`finish`](Fold::finish) must write the text into
    /// the block. Returns `Decode` when no reasoning block started there.
    fn reasoning_part(
        &mut self,
        index: u32,
    ) -> Result<(&mut String, &mut Value, &mut bool), ProviderError> {
        let (pos, streamed) = self
            .reasoning
            .get_mut(&index)
            .ok_or_else(|| decode_error(format!("reasoning for unknown block {index}")))?;
        match &mut self.parts[*pos] {
            ContentPart::Reasoning { text, block } => Ok((text, block, streamed)),
            _ => unreachable!("a reasoning slot always points at its reasoning part"),
        }
    }

    /// The usage the deltas so far report, at zero cost, so a reply that
    /// fails after its usage arrived can still be billed. Output: the
    /// totals the last usage delta set, zero before any.
    pub fn usage(&self) -> Usage {
        Usage {
            cost_usd_micros: 0,
            ..self.usage
        }
    }

    /// Reports whether usage deltas have set both the input and the output
    /// count, so the totals are complete and a failed reply is billed them
    /// exactly; a fold missing either bills the bound.
    pub(crate) fn usage_complete(&self) -> bool {
        self.counted.0 && self.counted.1
    }

    /// Reports whether any usage delta has set any count, even to zero, so
    /// a partial report of zero is told apart from no report at all.
    pub(crate) fn usage_reported(&self) -> bool {
        self.reported
    }

    /// Reports whether a stop delta was pushed, which a reply sends at its
    /// end, so a stream read to its end without one was cut off.
    pub(crate) fn stopped(&self) -> bool {
        self.stop.is_some()
    }

    /// Ends the reply and builds the response.
    ///
    /// Tool arguments are parsed as JSON (empty means `{}`), and an end-turn
    /// stop with tool calls becomes `ToolUse`.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] of kind `Network` when no stop reason
    /// arrived, and of kind `Decode` when tool arguments or a hosted tool's
    /// input are not JSON.
    pub fn finish(self) -> Result<CompletionResponse, ProviderError> {
        let Fold {
            mut parts,
            calls,
            hosted,
            reasoning,
            usage,
            counted: _,
            reported: _,
            stop,
        } = self;
        let Some(mut stop) = stop else {
            return Err(ProviderError::new(
                ProviderErrorKind::Network,
                "reply ended before a stop reason",
            ));
        };
        write_reasoning_text(&mut parts, &reasoning);
        for (pos, raw) in hosted.values().filter(|(_, raw)| !raw.trim().is_empty()) {
            let parsed: Value = serde_json::from_str(raw)
                .map_err(|e| decode_error(format!("hosted tool input is not JSON: {e}")))?;
            match &mut parts[*pos] {
                ContentPart::Hosted { block, .. } => block["input"] = parsed,
                _ => unreachable!("a hosted slot always points at its hosted part"),
            }
        }
        for (pos, raw) in calls.values() {
            let parsed = if raw.trim().is_empty() {
                Value::Object(Default::default())
            } else {
                serde_json::from_str(raw)
                    .map_err(|e| decode_error(format!("tool arguments are not JSON: {e}")))?
            };
            match &mut parts[*pos] {
                ContentPart::ToolCall { arguments, .. } => *arguments = parsed,
                _ => unreachable!("a call slot always points at its tool call part"),
            }
        }
        if !calls.is_empty() && stop == StopReason::EndTurn {
            stop = StopReason::ToolUse;
        }
        if parts.is_empty() {
            parts.push(ContentPart::Text {
                text: String::new(),
            });
        }
        let message =
            Message::new(Role::Assistant, parts).map_err(|e| decode_error(e.to_string()))?;
        Ok(CompletionResponse {
            message,
            usage: Usage {
                cost_usd_micros: 0,
                ..usage
            },
            stop,
        })
    }
}

/// Copies the text of each streamed reasoning part into its block, once
/// per reply: a copy on every delta would take quadratic time.
/// Input: the parts and each reasoning slot with its streamed flag.
fn write_reasoning_text(parts: &mut [ContentPart], slots: &BTreeMap<u32, (usize, bool)>) {
    for (pos, _) in slots.values().filter(|(_, streamed)| *streamed) {
        match &mut parts[*pos] {
            ContentPart::Reasoning { text, block } => {
                block[REASONING_TEXT_KEY] = Value::String(text.clone());
            }
            _ => unreachable!("a reasoning slot always points at its reasoning part"),
        }
    }
}

/// The key of a reasoning block that holds its readable text: Anthropic
/// `thinking` blocks carry it there, and Gemini thought parts are
/// rebuilt with it so both fold the same way.
const REASONING_TEXT_KEY: &str = "thinking";

/// The readable text a reasoning `block` starts with: its `thinking`
/// field, or empty for a redacted block. Output: the text.
fn reasoning_text(block: &Value) -> String {
    block[REASONING_TEXT_KEY]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}
