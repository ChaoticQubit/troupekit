use crate::run::{ask, persona, run_to_end, setup, text, usage, PRICE, Q};
use serde_json::{json, Value};
use std::sync::Arc;
use troupekit_agent::run::{AgentRun, StepOutcome};
use troupekit_agent::{AgentError, Limits, Persona};
use troupekit_core::inmem::InMemInteractions;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::{InteractionStore, ReplySource};
use troupekit_providers::{CompletionResponse, StopReason};
use troupekit_tools::{typed_tool, ToolContext, ToolOutput};

fn call(name: &str, arguments: Value) -> crate::run::Reply {
    Ok(CompletionResponse {
        message: Message::new(
            Role::Assistant,
            vec![ContentPart::ToolCall {
                id: "c1".into(),
                name: name.into(),
                arguments,
            }],
        )
        .unwrap(),
        usage: usage(10, 5),
        stop: StopReason::ToolUse,
    })
}

fn leaky() -> Arc<dyn troupekit_tools::Tool> {
    Arc::new(typed_tool(
        "leaky",
        "returns a secret",
        |_args: Q, _ctx: ToolContext| async move {
            Ok(ToolOutput::text(r#"{"password": "hunter2", "note": "ok"}"#))
        },
    ))
}

async fn recorded(
    extra: &str,
    replies: Vec<crate::run::Reply>,
    input: &str,
) -> (Arc<InMemInteractions>, AgentRun) {
    let mut s = setup(replies, PRICE);
    s.io.tools.register(leaky()).unwrap();
    let store = Arc::new(InMemInteractions::default());
    s.io.interactions = Some(store.clone());
    let p = persona(extra);
    let mut run = AgentRun::new(
        &p,
        vec![Message::text(Role::User, input)],
        Limits::default(),
        &s.io,
    )
    .await
    .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done { .. }
    ));
    (store, run)
}

#[tokio::test]
async fn off_by_default_writes_nothing() {
    let replies = vec![call("echo", json!({"q": "x"})), text("done")];
    let (store, run) = recorded("tools = ['echo']", replies, "Plan my week").await;
    assert!(store.interactions(run.run_id()).await.unwrap().is_empty());
    assert!(store.tool_calls(run.run_id()).await.unwrap().is_empty());
}

#[tokio::test]
async fn every_model_and_tool_call_is_recorded_redacted() {
    let replies = vec![call("echo", json!({"q": "ada@example.com"})), text("done")];
    let extra = "tools = ['echo']\n[record]\nenabled = true\n[record.redact]\nkinds = ['email']";
    let (store, run) = recorded(extra, replies, "Mail ada@example.com").await;
    let calls = store.interactions(run.run_id()).await.unwrap();
    let tools = store.tool_calls(run.run_id()).await.unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(tools.len(), 1);
    assert_eq!(calls.iter().map(|c| c.seq).collect::<Vec<_>>(), [0, 1]);
    assert!(calls
        .iter()
        .all(|c| c.source == ReplySource::Model && c.persona == "coach"));
    assert_eq!(tools[0].name, "echo");
    let stored = serde_json::to_string(&(calls, tools)).unwrap();
    assert!(!stored.contains("ada@example.com"), "{stored}");
    assert!(stored.contains("[email]"));
}

#[tokio::test]
async fn field_rules_reach_payloads_and_spare_our_own_keys() {
    let replies = vec![
        call(
            "leaky",
            json!({"q": "x", "customer": {"ssn": "123-45-6789"}}),
        ),
        text("done"),
    ];
    let extra = "tools = ['leaky']\n[record]\nenabled = true\n[record.redact]\nfields = ['name', '/customer/ssn', 'password']";
    let (store, run) = recorded(extra, replies, "Plan my week").await;
    let tools = store.tool_calls(run.run_id()).await.unwrap();
    assert_eq!(tools[0].name, "leaky", "a `name` rule keeps tool names");
    assert_eq!(tools[0].arguments["customer"]["ssn"], json!("[field]"));
    let result: Value = serde_json::from_str(&tools[0].result).unwrap();
    assert_eq!(result, json!({"password": "[field]", "note": "ok"}));
    let calls = store.interactions(run.run_id()).await.unwrap();
    let stored = serde_json::to_string(&calls).unwrap();
    assert!(
        !stored.contains("hunter2") && !stored.contains("123-45-6789"),
        "{stored}"
    );
    assert!(stored.contains(r#""name":"leaky""#), "{stored}");
}

#[tokio::test]
async fn record_on_without_a_store_fails_setup() {
    let s = setup(vec![text("done")], PRICE);
    let p = persona("[record]\nenabled = true");
    let err = AgentRun::new(&p, ask(), Limits::default(), &s.io)
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&err, AgentError::Setup(m) if m.contains("interaction store")),
        "{err}"
    );
}

#[test]
fn a_bad_redact_pattern_names_the_setting() {
    let text = "name = 'coach'\ndisplay_name = 'Coach'\nrole = 'r'\ngoal = 'g'\ninstructions = 'i'\nmodel = 'fake/m'\n[record]\nenabled = true\n[[record.redact.pattern]]\nname = 'order'\nregex = 'ORD-('";
    let err = Persona::parse("test/coach.toml", text).unwrap_err();
    assert!(err.to_string().contains("record.redact"), "{err}");
    let off = Persona::parse(
        "test/coach.toml",
        &text.replace("enabled = true", "enabled = false"),
    )
    .unwrap();
    assert_eq!(off.record, None);
}
