use crate::run::{FakeModel, Reply, counted};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_agent::io::SimpleIo;
use troupekit_agent::run::{AgentRun, StepOutcome};
use troupekit_agent::{AgentError, AgentTool, DelegateSettings, DelegationTools, Limits, Persona};
use troupekit_core::event::{PauseReason, Usage};
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_providers::{CompletionResponse, Price, StopReason};
use troupekit_tools::ToolRegistry;

const OUTPUT_ONLY: Price = Price {
    input_usd_micros_per_mtok: 0,
    output_usd_micros_per_mtok: 1_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

fn spent(output_tokens: u64) -> Usage {
    Usage {
        input_tokens: 0,
        output_tokens,
        cost_usd_micros: 0,
        ..Default::default()
    }
}

fn call(id: &str, name: &str, arguments: Value, output_tokens: u64) -> Reply {
    let part = ContentPart::ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments,
    };
    Ok(CompletionResponse {
        message: Message::new(Role::Assistant, vec![part]).unwrap(),
        usage: spent(output_tokens),
        stop: StopReason::ToolUse,
    })
}

fn answer(text: &str, output_tokens: u64) -> Reply {
    Ok(CompletionResponse {
        message: Message::text(Role::Assistant, text),
        usage: spent(output_tokens),
        stop: StopReason::EndTurn,
    })
}

fn persona(name: &str, model: &str, tools: &str) -> Persona {
    let text = format!(
        "name = '{name}'\ndisplay_name = 'N'\nrole = 'Works.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = '{model}'\nmax_tokens = 100\nmax_turns = 20\ntools = [{tools}]\n"
    );
    Persona::parse(&format!("test/{name}.toml"), &text).unwrap()
}

fn worker(model: Arc<FakeModel>, noop: Arc<AtomicUsize>) -> AgentTool {
    let mut tools = ToolRegistry::new();
    tools.register(counted("noop", noop)).unwrap();
    let io = Arc::new(SimpleIo::new(tools).with_model("fake/w", model, OUTPUT_ONLY));
    AgentTool::new(
        "worker",
        "Does the work.",
        persona("worker", "fake/w", "'noop'"),
        io,
        DelegateSettings::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn leader_run_cap_bounds_member_spend() {
    let member_calls: Vec<Reply> = (0..8)
        .map(|i| call(&format!("n{i}"), "noop", json!({"q": "x"}), 100))
        .chain([answer("all done", 100)])
        .collect();
    let member_model = FakeModel::new(member_calls);
    let noop = Arc::new(AtomicUsize::new(0));
    let leader_model = FakeModel::new(vec![
        call("w1", "worker", json!({"task": "Do it all."}), 50),
        answer("finished", 50),
    ]);
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(worker(member_model.clone(), noop.clone())))
        .unwrap();
    let io = SimpleIo::new(tools).with_model("fake/m", leader_model.clone(), OUTPUT_ONLY);
    let limits = Limits {
        run: Some(450),
        ..Limits::default()
    };
    let leader = persona("leader", "fake/m", "'worker'");
    let input = vec![Message::text(Role::User, "Go.")];
    let mut run = AgentRun::new(&leader, input, limits, &io).await.unwrap();
    let mut outcome = StepOutcome::Continue;
    for _ in 0..20 {
        outcome = run.step(&io).await;
        if outcome != StepOutcome::Continue {
            break;
        }
    }
    assert!(
        matches!(outcome, StepOutcome::Paused(PauseReason::Budget { .. })),
        "the leader stops at its own cap: {outcome:?}"
    );
    assert_eq!(
        member_model.seen().len(),
        4,
        "the member is capped at the 400 micros the leader had left"
    );
    assert_eq!(noop.load(Ordering::SeqCst), 4);
    assert_eq!(
        run.usage().cost_usd_micros,
        450,
        "the leader's usage holds its own 50 and the member's 400"
    );
    assert_eq!(
        leader_model.seen().len(),
        1,
        "the leader never calls past its cap"
    );
}

#[tokio::test]
async fn member_spend_counts_toward_an_uncapped_leader() {
    let member_model = FakeModel::new(vec![answer("done", 70)]);
    let noop = Arc::new(AtomicUsize::new(0));
    let leader_model = FakeModel::new(vec![
        call("w1", "worker", json!({"task": "Do it."}), 10),
        answer("finished", 10),
    ]);
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(worker(member_model, noop)))
        .unwrap();
    let io = SimpleIo::new(tools).with_model("fake/m", leader_model, OUTPUT_ONLY);
    let leader = persona("leader", "fake/m", "'worker'");
    let input = vec![Message::text(Role::User, "Go.")];
    let mut run = AgentRun::new(&leader, input, Limits::default(), &io)
        .await
        .unwrap();
    let mut outcome = StepOutcome::Continue;
    for _ in 0..20 {
        outcome = run.step(&io).await;
        if outcome != StepOutcome::Continue {
            break;
        }
    }
    assert!(matches!(outcome, StepOutcome::Done(_)), "{outcome:?}");
    assert_eq!(
        run.usage().cost_usd_micros,
        90,
        "10 + 10 of the leader and 70 of the member"
    );
}

#[tokio::test]
async fn delegation_tools_refuse_an_empty_or_duplicate_coworker_set() {
    let err = DelegationTools::new(Vec::new(), DelegateSettings::default())
        .err()
        .unwrap();
    assert!(
        matches!(&err, AgentError::Setup(m) if m.contains("empty")),
        "{err}"
    );
    let noop = Arc::new(AtomicUsize::new(0));
    let one = || worker(FakeModel::new(vec![]), noop.clone());
    let err = DelegationTools::new(
        vec![("w".to_string(), one()), ("w".to_string(), one())],
        DelegateSettings::default(),
    )
    .err()
    .unwrap();
    assert!(
        matches!(&err, AgentError::Setup(m) if m.contains("listed twice")),
        "{err}"
    );
}
