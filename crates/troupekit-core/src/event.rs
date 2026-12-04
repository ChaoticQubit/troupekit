use crate::ids::RunId;
use serde::{Deserialize, Serialize};
use std::ops::{Add, AddAssign};

/// Token and cost totals for a step or a run.
///
/// Cost is in millionths of a US dollar. Totals combine with `+` and `+=`,
/// which saturate at `u64::MAX` per field: a total never wraps below the
/// real spend, so an overflowed cost still crosses every budget limit.
/// `input_tokens` is the whole prompt; `cache_read_tokens` and
/// `cache_write_tokens` are the parts of it a provider cache served or
/// stored, and `local_cache_hits` counts replies served by the local cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd_micros: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_read_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub local_cache_hits: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cache_write_1h_tokens: u64,
}

/// Leaves a zero cache count out of a serialized `Usage`, so usage with
/// no cache traffic saves the same JSON as before the cache fields, and a
/// saved checkpoint reserializes unchanged. Input: the count.
fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Add for Usage {
    type Output = Usage;
    fn add(self, o: Usage) -> Usage {
        Usage {
            input_tokens: self.input_tokens.saturating_add(o.input_tokens),
            output_tokens: self.output_tokens.saturating_add(o.output_tokens),
            cost_usd_micros: self.cost_usd_micros.saturating_add(o.cost_usd_micros),
            cache_read_tokens: self.cache_read_tokens.saturating_add(o.cache_read_tokens),
            cache_write_tokens: self.cache_write_tokens.saturating_add(o.cache_write_tokens),
            local_cache_hits: self.local_cache_hits.saturating_add(o.local_cache_hits),
            cache_write_1h_tokens: self
                .cache_write_1h_tokens
                .saturating_add(o.cache_write_1h_tokens),
        }
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, o: Usage) {
        *self = *self + o;
    }
}

/// Why a run stopped and waits.
///
/// A human approval at a node, a human answer at a node, or a budget limit.
/// Serializes with a `kind` tag in snake case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PauseReason {
    Approval { node: String },
    Question { node: String },
    Budget { limit: String },
}

/// What happened in a run.
///
/// One enum feeds the UI stream, telemetry and checkpoints. Serializes with
/// a `type` tag in snake case; `StepStarted` names the persona slug of an
/// agent node's step, left out when there is none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventBody {
    RunStarted {
        workflow: String,
    },
    StepStarted {
        step: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persona: Option<String>,
    },
    TextDelta {
        text: String,
    },
    ToolCallStarted {
        call_id: String,
        name: String,
    },
    ToolCallFinished {
        call_id: String,
        is_error: bool,
    },
    StepFinished {
        step: String,
        usage: Usage,
    },
    RunPaused {
        reason: PauseReason,
    },
    RunFinished {
        usage: Usage,
    },
    RunFailed {
        error: String,
    },
}

/// One numbered event of one run.
///
/// `seq` increases by one per event within a run and `at_ms` is the Unix
/// time in milliseconds when it happened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub run_id: RunId,
    pub seq: u64,
    pub at_ms: i64,
    pub body: EventBody,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn usage_written_by_0_4_loads_with_zero_cache_counts() {
        let old = json!({"input_tokens": 3, "output_tokens": 4, "cost_usd_micros": 5});
        let usage: Usage = serde_json::from_value(old).unwrap();
        assert_eq!(
            usage,
            Usage {
                input_tokens: 3,
                output_tokens: 4,
                cost_usd_micros: 5,
                ..Default::default()
            }
        );
    }

    #[test]
    fn usage_sums_carry_the_cache_counts() {
        let a = Usage {
            cache_read_tokens: 2,
            cache_write_tokens: 3,
            local_cache_hits: 1,
            ..Default::default()
        };
        let sum = a + a;
        assert_eq!(
            (
                sum.cache_read_tokens,
                sum.cache_write_tokens,
                sum.local_cache_hits
            ),
            (4, 6, 2)
        );
    }

    #[test]
    fn usage_sums_saturate() {
        let top = Usage {
            input_tokens: u64::MAX,
            output_tokens: 1,
            cost_usd_micros: u64::MAX,
            ..Default::default()
        };
        let one = Usage {
            input_tokens: 1,
            output_tokens: 1,
            cost_usd_micros: 1,
            ..Default::default()
        };
        let sum = Usage {
            input_tokens: u64::MAX,
            output_tokens: 2,
            cost_usd_micros: u64::MAX,
            ..Default::default()
        };
        assert_eq!(top + one, sum);
    }

    #[test]
    fn usage_adds() {
        let mut u = Usage {
            input_tokens: 10,
            output_tokens: 5,
            cost_usd_micros: 30,
            ..Default::default()
        };
        u += Usage {
            input_tokens: 1,
            output_tokens: 2,
            cost_usd_micros: 3,
            ..Default::default()
        };
        assert_eq!(
            u,
            Usage {
                input_tokens: 11,
                output_tokens: 7,
                cost_usd_micros: 33,
                ..Default::default()
            }
        );
    }

    #[test]
    fn usage_add_saturates_instead_of_wrapping() {
        let max = Usage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX - 1,
            cost_usd_micros: u64::MAX,
            ..Default::default()
        };
        let one = Usage {
            input_tokens: 1,
            output_tokens: 5,
            cost_usd_micros: 1,
            ..Default::default()
        };
        let sum = max + one;
        assert_eq!(
            sum,
            Usage {
                input_tokens: u64::MAX,
                output_tokens: u64::MAX,
                cost_usd_micros: u64::MAX,
                ..Default::default()
            }
        );
        let mut total = one;
        total += max;
        assert_eq!(total, sum);
        assert!(total.cost_usd_micros >= max.cost_usd_micros);
    }

    #[test]
    fn event_json_is_tagged() {
        let id = RunId::new();
        let e = Event {
            run_id: id,
            seq: 3,
            at_ms: 9,
            body: EventBody::RunPaused {
                reason: PauseReason::Approval {
                    node: "approve_plan".into(),
                },
            },
        };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(
            v["body"],
            json!({"type":"run_paused","reason":{"kind":"approval","node":"approve_plan"}})
        );
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn step_started_persona_is_optional() {
        let old: EventBody =
            serde_json::from_value(json!({"type":"step_started","step":"plan/call_model"}))
                .unwrap();
        assert_eq!(
            old,
            EventBody::StepStarted {
                step: "plan/call_model".into(),
                persona: None
            }
        );
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"type":"step_started","step":"plan/call_model"})
        );
        let new = EventBody::StepStarted {
            step: "plan/call_model".into(),
            persona: Some("goal-planner".into()),
        };
        let v = serde_json::to_value(&new).unwrap();
        assert_eq!(
            v,
            json!({"type":"step_started","step":"plan/call_model","persona":"goal-planner"})
        );
        assert_eq!(serde_json::from_value::<EventBody>(v).unwrap(), new);
    }
}
