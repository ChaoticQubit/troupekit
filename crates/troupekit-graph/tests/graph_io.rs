use serde_json::{Map, json};
use std::sync::Arc;
use troupekit_agent::{Limits, MemorySource, PersonaLoader, SimpleIo, VecSink};
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::message::{ContentPart, Message, Role};
use troupekit_core::store::CheckpointStore;
use troupekit_graph::testing::{FnModel, text_reply};
use troupekit_graph::{Flow, GraphIo, GraphOutcome, GraphRun, SimpleGraphIo};
use troupekit_providers::{CompletionResponse, Price, StopReason};
use troupekit_tools::ToolRegistry;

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
const HELPER: &str = "name = 'helper'\ndisplay_name = 'H'\nrole = 'Helps.'\ngoal = 'Answer.'\ninstructions = 'Help.'\nmodel = 'fake/h'\n";
const FLOW: &str = "name = 'ov'\nstart = 'a'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'out'\ndelegates = ['helper']\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

fn leader() -> Arc<FnModel> {
    Arc::new(FnModel::new("fake/m", |req| {
        let done = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            });
        match done {
            Some(content) => text_reply(&content, 10),
            None => Ok(CompletionResponse {
                message: Message {
                    role: Role::Assistant,
                    parts: vec![ContentPart::ToolCall {
                        id: "c1".into(),
                        name: "delegate_work".into(),
                        arguments: json!({"coworker": "helper", "task": "say hi"}),
                    }],
                },
                usage: troupekit_core::event::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd_micros: 0,
                    ..Default::default()
                },
                stop: StopReason::ToolUse,
            }),
        }
    }))
}

fn simple_io(sink: &Arc<VecSink>) -> SimpleGraphIo {
    let helper = Arc::new(FnModel::new("fake/h", |_| text_reply("member says hi", 10)));
    let mut agent = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", leader(), PRICE)
        .with_model("fake/h", helper, PRICE);
    agent.events = sink.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), WRITER.to_string()),
            ("helper.toml".to_string(), HELPER.to_string()),
        ],
    ))]);
    SimpleGraphIo::new(Arc::new(agent), personas)
}

#[test]
fn simple_graph_io_has_no_member_store_until_one_is_given() {
    let sink = Arc::new(VecSink::default());
    let io = simple_io(&sink);
    assert!(io.checkpoints().is_none());
    let store: Arc<dyn CheckpointStore> = Arc::new(InMemCheckpoints::default());
    assert!(io.with_checkpoints(store).checkpoints().is_some());
}

#[tokio::test]
async fn a_delegated_member_checkpoints_to_the_simple_io_store() {
    let sink = Arc::new(VecSink::default());
    let store = Arc::new(InMemCheckpoints::default());
    let io = simple_io(&sink).with_checkpoints(store.clone());
    let flow = Flow::parse("test/r.toml", FLOW).unwrap();
    let mut run = GraphRun::start(flow, Map::new(), Limits::default(), &io)
        .await
        .unwrap();
    let mut out = GraphOutcome::Continue;
    for _ in 0..40 {
        out = run.step(&io).await;
        if out != GraphOutcome::Continue {
            break;
        }
    }
    assert!(matches!(out, GraphOutcome::Done(_)), "{out:?}");
    let mut ids: Vec<_> = sink.events().iter().map(|e| e.run_id).collect();
    ids.sort_by_key(ToString::to_string);
    ids.dedup();
    let mut stored = 0;
    for id in ids {
        if store.latest(id).await.unwrap().is_some() {
            stored += 1;
        }
    }
    assert!(
        stored >= 1,
        "the member run left no checkpoint in the store"
    );
}
