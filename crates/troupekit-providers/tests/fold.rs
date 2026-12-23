use serde_json::json;
use std::time::{Duration, Instant};
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::message::{ContentPart, Role};
use troupekit_providers::fold::Fold;
use troupekit_providers::request::{CompletionResponse, Delta, StopReason};

fn fold(deltas: &[Delta]) -> Result<CompletionResponse, ProviderError> {
    let mut f = Fold::new();
    for d in deltas {
        f.push(d)?;
    }
    f.finish()
}

fn text(t: &str) -> Delta {
    Delta::TextDelta { text: t.into() }
}

fn stop(reason: StopReason) -> Delta {
    Delta::Stop { reason }
}

fn started(index: u32, id: &str, name: &str) -> Delta {
    Delta::ToolCallStarted {
        index,
        id: id.into(),
        name: name.into(),
    }
}

fn args(index: u32, json: &str) -> Delta {
    Delta::ToolCallArgs {
        index,
        json: json.into(),
    }
}

#[test]
fn joins_text_and_keeps_part_order() {
    let r = fold(&[
        text("Mon: "),
        text("run"),
        started(4, "c1", "calendar"),
        args(4, "{\"days\":"),
        args(4, "3}"),
        started(7, "c2", "now"),
        Delta::Usage {
            input_tokens: Some(5),
            output_tokens: Some(1),
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
        },
        Delta::Usage {
            input_tokens: None,
            output_tokens: Some(9),
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
        },
        stop(StopReason::EndTurn),
    ])
    .unwrap();
    assert_eq!(r.message.role, Role::Assistant);
    assert_eq!(
        r.message.parts,
        vec![
            ContentPart::Text {
                text: "Mon: run".into()
            },
            ContentPart::ToolCall {
                id: "c1".into(),
                name: "calendar".into(),
                arguments: json!({"days":3})
            },
            ContentPart::ToolCall {
                id: "c2".into(),
                name: "now".into(),
                arguments: json!({})
            },
        ]
    );
    assert_eq!(
        r.usage,
        Usage {
            input_tokens: 5,
            output_tokens: 9,
            cost_usd_micros: 0,
            ..Default::default()
        }
    );
    assert_eq!(r.stop, StopReason::ToolUse);
}

#[test]
fn text_after_a_tool_call_starts_a_new_part() {
    let r = fold(&[
        text("a"),
        started(0, "c", "n"),
        text("b"),
        stop(StopReason::ToolUse),
    ])
    .unwrap();
    assert_eq!(r.message.parts.len(), 3);
    assert_eq!(r.message.text_content(), "a\nb");
}

#[test]
fn empty_reply_is_one_empty_text_part() {
    let r = fold(&[stop(StopReason::MaxTokens)]).unwrap();
    assert_eq!(
        r.message.parts,
        vec![ContentPart::Text {
            text: String::new()
        }]
    );
    assert_eq!(r.stop, StopReason::MaxTokens);
}

#[test]
fn rejects_broken_delta_sequences() {
    let kind = |d: &[Delta]| fold(d).unwrap_err().kind;
    assert_eq!(kind(&[text("x")]), ProviderErrorKind::Network);
    assert_eq!(
        kind(&[args(1, "{}"), stop(StopReason::EndTurn)]),
        ProviderErrorKind::Decode
    );
    assert_eq!(
        kind(&[
            started(0, "c", "n"),
            started(0, "c", "n"),
            stop(StopReason::EndTurn)
        ]),
        ProviderErrorKind::Decode
    );
    assert_eq!(
        kind(&[
            started(0, "c", "n"),
            args(0, "{nope"),
            stop(StopReason::EndTurn)
        ]),
        ProviderErrorKind::Decode
    );
    assert_eq!(
        kind(&[started(0, "", "n"), stop(StopReason::EndTurn)]),
        ProviderErrorKind::Decode
    );
}

fn thinking(index: u32, block: serde_json::Value) -> Delta {
    Delta::ReasoningStarted { index, block }
}

fn thought(index: u32, text: &str) -> Delta {
    Delta::ReasoningDelta {
        index,
        text: text.into(),
    }
}

fn signed(index: u32, signature: &str) -> Delta {
    Delta::ReasoningSignature {
        index,
        signature: signature.into(),
    }
}

#[test]
fn reasoning_parts_of_a_finished_reply_are_unchanged() {
    let r = fold(&[
        thinking(0, json!({"type": "redacted_thinking", "data": "x"})),
        thinking(1, json!({"type": "thinking"})),
        thought(1, ""),
        thinking(2, json!({"type": "thinking", "thinking": "Pre "})),
        thinking(3, json!({"type": "thinking", "thinking": ""})),
        signed(2, "early"),
        thought(2, "a"),
        thought(3, "c\u{e9}"),
        text("mid"),
        thought(2, "b"),
        thought(3, "d"),
        signed(3, "late"),
        stop(StopReason::EndTurn),
    ])
    .unwrap();
    assert_eq!(
        serde_json::to_string(&r.message).unwrap(),
        r#"{"role":"assistant","parts":[{"type":"reasoning","text":"","block":{"data":"x","type":"redacted_thinking"}},{"type":"reasoning","text":"","block":{"thinking":"","type":"thinking"}},{"type":"reasoning","text":"Pre ab","block":{"signature":"early","thinking":"Pre ab","type":"thinking"}},{"type":"reasoning","text":"céd","block":{"signature":"late","thinking":"céd","type":"thinking"}},{"type":"text","text":"mid"}]}"#
    );
}

#[test]
fn a_cut_off_reasoning_reply_fails_the_same_way() {
    let mut f = Fold::new();
    f.push(&thinking(0, json!({"type": "thinking"}))).unwrap();
    f.push(&thought(0, "half")).unwrap();
    let unknown = f.push(&thought(9, "x")).unwrap_err();
    assert_eq!(unknown.to_string(), "Decode: reasoning for unknown block 9");
    let unsigned = f.push(&signed(9, "x")).unwrap_err();
    assert_eq!(unsigned.to_string(), unknown.to_string());
    assert_eq!(f.usage(), Usage::default());
    assert_eq!(
        f.finish().unwrap_err().to_string(),
        "Network: reply ended before a stop reason"
    );
}

/// The fastest of five folds of `n` thinking deltas of 110 bytes.
fn thinking_time(n: usize) -> Duration {
    let mut deltas = vec![thinking(0, json!({"type": "thinking"}))];
    deltas.resize(n + 1, thought(0, &"x".repeat(110)));
    deltas.push(stop(StopReason::EndTurn));
    (0..5)
        .map(|_| {
            let start = Instant::now();
            let reply = fold(&deltas).unwrap();
            let taken = start.elapsed();
            assert!(matches!(
                &reply.message.parts[0],
                ContentPart::Reasoning { text, .. } if text.len() == n * 110
            ));
            taken
        })
        .min()
        .unwrap()
}

#[test]
fn folding_thinking_takes_linear_time() {
    let (small, large) = (thinking_time(4_000), thinking_time(16_000));
    assert!(
        large < small * 10,
        "4x the deltas took {large:?} against {small:?}"
    );
}
