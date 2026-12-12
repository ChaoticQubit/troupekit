use serde::Deserialize;
use serde_json::{Map, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_agent::{Limits, MemorySource, PersonaLoader, SimpleIo, VecSink};
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_graph::testing::{FnModel, text_reply};
use troupekit_graph::{Flow, GraphOutcome, GraphRun, SimpleGraphIo};
use troupekit_providers::{CompletionResponse, Price, StopReason};
use troupekit_tools::{StopFlag, ToolContext, ToolOutput, ToolRegistry, typed_tool};

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

const WRITER: &str = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";
const HELPER: &str = "name = 'helper'\ndisplay_name = 'H'\nrole = 'Helps.'\ngoal = 'Answer.'\ninstructions = 'Help.'\nmodel = 'fake/h'\ntools = ['halt']\n";
const FLOW: &str = "name = 'ov'\nstart = 'a'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'out'\ndelegates = ['helper']\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

#[derive(Deserialize, troupekit_tools::JsonSchema)]
#[schema(crate = "::troupekit_tools")]
struct Q {
    #[allow(dead_code)]
    q: String,
}

fn call(
    name: &str,
    arguments: serde_json::Value,
) -> Result<CompletionResponse, troupekit_core::error::ProviderError> {
    Ok(CompletionResponse {
        message: Message {
            role: Role::Assistant,
            parts: vec![ContentPart::ToolCall {
                id: "c1".into(),
                name: name.into(),
                arguments,
            }],
        },
        usage: troupekit_core::event::Usage::default(),
        stop: StopReason::ToolUse,
    })
}

fn has_result(req: &troupekit_providers::CompletionRequest) -> Option<String> {
    req.messages
        .iter()
        .flat_map(|m| &m.parts)
        .find_map(|p| match p {
            ContentPart::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
}

#[tokio::test]
async fn a_stopped_graph_run_stops_the_member_an_agent_node_delegates_to() {
    let stop = StopFlag::default();
    let halt = stop.clone();
    let member_calls = Arc::new(AtomicUsize::new(0));
    let seen = member_calls.clone();
    let leader = Arc::new(FnModel::new("fake/m", |req| match has_result(req) {
        Some(content) => text_reply(&content, 10),
        None => call("delegate_work", json!({"coworker": "helper", "task": "go"})),
    }));
    let helper = Arc::new(FnModel::new("fake/h", move |req| {
        seen.fetch_add(1, Ordering::SeqCst);
        match has_result(req) {
            Some(_) => text_reply("late answer", 10),
            None => call("halt", json!({"q": "x"})),
        }
    }));
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(typed_tool(
            "halt",
            "Stops the run.",
            move |_: Q, _ctx: ToolContext| {
                let halt = halt.clone();
                async move {
                    halt.set();
                    Ok(ToolOutput::text("stopped"))
                }
            },
        )))
        .unwrap();
    let mut agent = SimpleIo::new(tools)
        .with_model("fake/m", leader, PRICE)
        .with_model("fake/h", helper, PRICE);
    agent.events = Arc::new(VecSink::default());
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), WRITER.to_string()),
            ("helper.toml".to_string(), HELPER.to_string()),
        ],
    ))]);
    let io = SimpleGraphIo::new(Arc::new(agent), personas);
    let flow = Flow::parse("test/r.toml", FLOW).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    run.set_stop(stop);
    let mut out = GraphOutcome::Continue;
    for _ in 0..40 {
        out = run.step(&io).await;
        if out != GraphOutcome::Continue {
            break;
        }
    }
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    assert!(format!("{out:?}").contains("cancelled"), "{out:?}");
    assert_eq!(
        member_calls.load(Ordering::SeqCst),
        1,
        "the member made a model call after the stop"
    );
}
