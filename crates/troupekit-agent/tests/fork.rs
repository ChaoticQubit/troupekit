use crate::run::{calls, persona, setup, step_to_end, text, PRICE, Q};
use serde_json::json;
use std::sync::{Arc, Mutex};
use troupekit_agent::run::{AgentRun, RunState, StepOutcome};
use troupekit_agent::{AgentError, Limits};
use troupekit_core::ids::RunId;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::Checkpoint;
use troupekit_tools::{typed_tool, ToolContext, ToolOutput};

fn ask() -> Vec<Message> {
    vec![Message::text(Role::User, "Plan my week")]
}

#[tokio::test]
async fn fork_has_new_id_and_parent() {
    let s = setup(vec![text("hello")], PRICE);
    let mut run = AgentRun::new(&persona(""), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    assert_eq!(run.parent(), None);
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    let fork = run.fork();
    assert_ne!(fork.run_id(), run.run_id());
    assert_eq!(fork.parent(), Some((run.run_id(), 1)));
    assert_eq!(fork.messages(), run.messages());
    assert_eq!(fork.state(), run.state());
    assert_eq!(fork.usage(), run.usage());
    let cp = fork.checkpoint();
    assert_eq!(cp.step, 0);
    assert_eq!(cp.run_id, fork.run_id());
    let back = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(back.parent(), Some((run.run_id(), 1)));
    assert_eq!(back, fork);
}

/// A format 1 agent checkpoint state of run `run_id` after one model call
/// that cost `usage`, written as a host saved it. Output: the state.
fn v1_state(run_id: &str, usage: serde_json::Value) -> serde_json::Value {
    json!({
        "format": 1,
        "run_id": run_id,
        "spec": {
            "persona": "coach",
            "model": "fake/m",
            "system": "You are Coach.",
            "tools": ["echo"],
            "evals": [],
            "output": null,
            "max_turns": 8,
            "max_tokens": 1024
        },
        "limits": {"call": null, "run": 5000, "scope": null, "user": null},
        "messages": [
            {"role": "user", "parts": [{"type": "text", "text": "Plan my week"}]},
            {"role": "assistant", "parts": [{"type": "text", "text": "Done."}]}
        ],
        "state": {"state": "check", "answer": "Done."},
        "model_calls": 1,
        "repaired": false,
        "usage": usage,
        "seq": 6,
        "steps": 1
    })
}

#[test]
fn v1_agent_checkpoint_reserializes_identically() {
    let run_id = "0190a5b2-7c3d-7e4f-8a1b-2c3d4e5f6a7b";
    let state = v1_state(
        run_id,
        json!({"input_tokens": 10, "output_tokens": 5, "cost_usd_micros": 20}),
    );
    let cp = Checkpoint {
        run_id: serde_json::from_value::<RunId>(json!(run_id)).unwrap(),
        step: 1,
        state: state.clone(),
    };
    let run = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(run.parent(), None);
    let again = run.checkpoint();
    assert_eq!(again.state, state);
    assert!(again.state.get("parent").is_none());
    assert_eq!(again.step, cp.step);
}

/// Usage with every cache count above zero is saved with each count and
/// loads back equal, so leaving zero counts out never drops a nonzero one.
#[test]
fn nonzero_cache_counts_round_trip_through_a_checkpoint() {
    let run_id = "0190a5b2-7c3d-7e4f-8a1b-2c3d4e5f6a7b";
    let usage = troupekit_core::event::Usage {
        input_tokens: 10,
        output_tokens: 5,
        cost_usd_micros: 20,
        cache_read_tokens: 3,
        cache_write_tokens: 4,
        local_cache_hits: 1,
        cache_write_1h_tokens: 2,
    };
    let state = v1_state(run_id, serde_json::to_value(usage).unwrap());
    for field in [
        "cache_read_tokens",
        "cache_write_tokens",
        "local_cache_hits",
        "cache_write_1h_tokens",
    ] {
        assert!(
            state["usage"][field].as_u64().unwrap() > 0,
            "{field} was dropped"
        );
    }
    let cp = Checkpoint {
        run_id: serde_json::from_value::<RunId>(json!(run_id)).unwrap(),
        step: 1,
        state: state.clone(),
    };
    let run = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(run.usage(), usage);
    assert_eq!(run.checkpoint().state, state);
}

async fn tool_turn_then_answer() -> (Checkpoint, crate::run::Setup) {
    let s = setup(
        vec![calls(&[("c1", "echo")]), text("first"), text("second")],
        PRICE,
    );
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("first"))
    );
    assert_eq!(run.messages().len(), 4);
    (run.checkpoint(), s)
}

#[tokio::test]
async fn fork_at_message_truncates_and_continues() {
    let (cp, s) = tool_turn_then_answer().await;
    let extra = Message::text(Role::User, "Add the gym too");
    let mut fork = AgentRun::fork_at_message(&cp, 3, Some(extra.clone())).unwrap();
    assert_eq!(fork.parent(), Some((cp.run_id, cp.step)));
    assert_ne!(fork.run_id(), cp.run_id);
    assert_eq!(fork.state(), &RunState::CallModel);
    assert_eq!(fork.messages().len(), 4);
    assert_eq!(fork.messages()[2].role, Role::Tool);
    assert_eq!(fork.messages()[3], extra);
    assert_eq!(
        step_to_end(&mut fork, &s.io).await,
        StepOutcome::Done(json!("second"))
    );
    let seen = s.model.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2].messages[..3], seen[1].messages[..3]);
    assert_eq!(seen[2].messages[3], extra);
    assert_eq!(AgentRun::from_checkpoint(&cp).unwrap().messages().len(), 4);
}

#[tokio::test]
async fn fork_cut_from_a_run_that_hit_max_turns_makes_a_model_call() {
    let mut replies: Vec<_> = (0..8)
        .map(|i| calls(&[(&format!("c{i}"), "echo")]))
        .collect();
    replies.push(text("fresh"));
    let s = setup(replies, PRICE);
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Failed("max_turns 8 reached".into())
    );
    assert_eq!(run.model_calls(), 8);
    let again = Message::text(Role::User, "Try a shorter plan");
    let mut fork = AgentRun::fork_at_message(&run.checkpoint(), 1, Some(again)).unwrap();
    assert_eq!(fork.model_calls(), 0, "the cut keeps no assistant turn");
    assert_eq!(fork.retries(), 0);
    assert_eq!(fork.retry_at_ms(), None);
    assert!(!fork.host_failed());
    assert_eq!(
        fork.usage(),
        run.usage(),
        "spend caps still count the source"
    );
    assert_eq!(
        step_to_end(&mut fork, &s.io).await,
        StepOutcome::Done(json!("fresh"))
    );
    assert_eq!(s.model.seen().len(), 9);
}

#[tokio::test]
async fn fork_at_message_inside_tool_exchange_is_refused() {
    let (cp, _s) = tool_turn_then_answer().await;
    let refused = |r: Result<AgentRun, AgentError>| match r {
        Err(AgentError::Setup(m)) => m,
        other => panic!("expected a setup error, got {other:?}"),
    };
    let inside = refused(AgentRun::fork_at_message(&cp, 2, None));
    assert!(inside.contains("user or tool message"), "{inside}");
    let after_answer = refused(AgentRun::fork_at_message(&cp, 4, None));
    assert!(
        after_answer.contains("user or tool message"),
        "{after_answer}"
    );
    let zero = refused(AgentRun::fork_at_message(&cp, 0, None));
    assert!(zero.contains("1 to 4"), "{zero}");
    let past = refused(AgentRun::fork_at_message(&cp, 5, None));
    assert!(past.contains("1 to 4"), "{past}");
    let not_user = Message::text(Role::Assistant, "I said so");
    let role = refused(AgentRun::fork_at_message(&cp, 1, Some(not_user)));
    assert!(role.contains("user message"), "{role}");
    let ok = AgentRun::fork_at_message(&cp, 1, None).unwrap();
    assert_eq!(ok.messages().len(), 1);
}

#[tokio::test]
async fn fork_at_message_between_split_tool_results_is_refused() {
    let call = |id: &str| ContentPart::ToolCall {
        id: id.into(),
        name: "echo".into(),
        arguments: json!({"q": "x"}),
    };
    let result = |id: &str| {
        let part = ContentPart::ToolResult {
            call_id: id.into(),
            content: "got x".into(),
            is_error: false,
        };
        Message::new(Role::Tool, vec![part]).unwrap()
    };
    let input = vec![
        Message::text(Role::User, "Plan my week"),
        Message::new(Role::Assistant, vec![call("c2")]).unwrap(),
        result("c2"),
        Message::new(Role::Assistant, vec![call("c1"), call("c2")]).unwrap(),
        result("c1"),
        result("c2"),
    ];
    let s = setup(vec![], PRICE);
    let run = AgentRun::new(&persona(""), input, Limits::default(), &s.io)
        .await
        .unwrap();
    let cp = run.checkpoint();
    let earlier = AgentRun::fork_at_message(&cp, 3, None).unwrap();
    assert_eq!(earlier.messages().len(), 3);
    match AgentRun::fork_at_message(&cp, 5, None) {
        Err(AgentError::Setup(m)) => assert!(m.contains("`c2` without a result"), "{m}"),
        other => panic!("expected a setup error, got {other:?}"),
    }
    let ok = AgentRun::fork_at_message(&cp, 6, None).unwrap();
    assert_eq!(ok.messages().len(), 6);
}

#[tokio::test]
async fn forked_tool_calls_get_new_idempotency_keys() {
    let keys = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = keys.clone();
    let mut s = setup(vec![calls(&[("c1", "keys")])], PRICE);
    s.io.tools
        .register(Arc::new(typed_tool(
            "keys",
            "records keys",
            move |_args: Q, ctx: ToolContext| {
                let seen = seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(ctx.idempotency_key.clone().unwrap());
                    Ok(ToolOutput::text("ok"))
                }
            },
        )))
        .unwrap();
    let mut run = AgentRun::new(
        &persona("tools = ['keys']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    assert!(matches!(run.state(), RunState::CallTools { .. }));
    let mut fork = run.fork();
    assert_eq!(run.step(&s.io).await, StepOutcome::Continue);
    assert_eq!(fork.step(&s.io).await, StepOutcome::Continue);
    let keys = keys.lock().unwrap().clone();
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0], format!("{}:2:0", run.run_id()));
    assert_eq!(keys[1], format!("{}:1:0", fork.run_id()));
    assert_ne!(keys[0], keys[1]);
}

#[tokio::test]
async fn fork_at_message_refuses_a_cut_between_tool_results() {
    let s = setup(
        vec![calls(&[("c1", "echo"), ("c2", "echo")]), text("first")],
        PRICE,
    );
    let mut run = AgentRun::new(
        &persona("tools = ['echo']"),
        ask(),
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert_eq!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(json!("first"))
    );
    let mut cp = run.checkpoint();
    let messages = cp.state["messages"].as_array_mut().unwrap();
    assert_eq!(messages[2]["role"], json!("tool"));
    let parts = messages[2]["parts"].as_array().unwrap().clone();
    assert_eq!(parts.len(), 2, "one tool message holds both results");
    messages[2]["parts"] = json!([parts[0]]);
    messages.insert(3, json!({"role": "tool", "parts": [parts[1]]}));
    let err = AgentRun::fork_at_message(&cp, 3, None).unwrap_err();
    assert!(
        matches!(&err, AgentError::Setup(m) if m.contains("`c2`")),
        "{err}"
    );
    let whole = AgentRun::fork_at_message(&cp, 4, None).unwrap();
    assert_eq!(whole.messages().len(), 4);
}

/// A checkpoint an earlier 0.5 build saved lists each handed entry as key,
/// usage and hold id, with no hand-over time. It still loads, and saves
/// back unchanged until a restore stamps the entry with its clock time.
#[test]
fn a_handed_entry_saved_without_its_time_still_loads() {
    let run_id = "0190a5b2-7c3d-7e4f-8a1b-2c3d4e5f6a7b";
    let usage = json!({"input_tokens": 10, "output_tokens": 5, "cost_usd_micros": 20});
    let mut state = v1_state(run_id, usage.clone());
    state["handed_out"] = json!([["user:1", usage, 7]]);
    let cp = Checkpoint {
        run_id: serde_json::from_value::<RunId>(json!(run_id)).unwrap(),
        step: 1,
        state: state.clone(),
    };
    let run = AgentRun::from_checkpoint(&cp).unwrap();
    assert_eq!(run.checkpoint().state, state);
}

/// A 0.4 checkpoint lists each owed entry as key, usage and hold id with
/// no spend time. It loads and saves back unchanged; an entry with its
/// spend time as a fourth item does too, and so does one with its call's
/// record-once op as a fifth; a fifth item that is not text is refused.
#[test]
fn an_owed_entry_saved_without_its_spend_time_still_loads() {
    let run_id = "0190a5b2-7c3d-7e4f-8a1b-2c3d4e5f6a7b";
    let usage = json!({"input_tokens": 10, "output_tokens": 5, "cost_usd_micros": 20});
    let mut state = v1_state(run_id, usage.clone());
    state["unrecorded"] = json!([["user:1", usage, 7]]);
    let cp = |state: &serde_json::Value| Checkpoint {
        run_id: serde_json::from_value::<RunId>(json!(run_id)).unwrap(),
        step: 1,
        state: state.clone(),
    };
    let run = AgentRun::from_checkpoint(&cp(&state)).unwrap();
    assert_eq!(run.checkpoint().state, state);
    state["unrecorded"] = json!([["user:1", usage, 7, 1_700_000_000_000_i64]]);
    let run = AgentRun::from_checkpoint(&cp(&state)).unwrap();
    assert_eq!(run.checkpoint().state, state);
    state["unrecorded"] = json!([["user:1", usage, 7, 1, 2]]);
    assert!(AgentRun::from_checkpoint(&cp(&state)).is_err());
    state["unrecorded"] = json!([["user:1", usage, null, 1_700_000_000_000_i64, "a/b"]]);
    let run = AgentRun::from_checkpoint(&cp(&state)).unwrap();
    assert_eq!(run.checkpoint().state, state);
    assert_eq!(run.owed_entries()[0].op.as_deref(), Some("a/b"));
}
