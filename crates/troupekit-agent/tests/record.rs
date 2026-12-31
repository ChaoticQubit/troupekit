use crate::run::{PRICE, Q, ask, persona, run_to_end, setup, step_to_end, text, usage};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_agent::run::{AgentRun, StepOutcome};
use troupekit_agent::{AgentError, Limits, Persona, SimpleIo};
use troupekit_core::clock::FixedClock;
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemInteractions;
use troupekit_core::message::{ContentPart, MediaSource, Message, Role};
use troupekit_core::store::{InteractionRow, InteractionStore, ReplySource, ToolRow};
use troupekit_providers::{
    CompletionRequest, CompletionResponse, Delta, FailedCall, Model, StopReason,
};
use troupekit_tools::{ToolContext, ToolOutput, ToolRegistry, typed_tool};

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
    assert!(
        calls
            .iter()
            .all(|c| c.source == ReplySource::Model && c.persona == "coach")
    );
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

struct FlakyStore {
    inner: InMemInteractions,
    fail_left: AtomicUsize,
    cap: usize,
}

impl FlakyStore {
    fn new(fail: usize, cap: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: InMemInteractions::default(),
            fail_left: AtomicUsize::new(fail),
            cap,
        })
    }

    fn refuse<T: serde::Serialize>(&self, row: &T) -> Result<(), CoreError> {
        let len = serde_json::to_string(row).unwrap().len();
        if len > self.cap {
            return Err(CoreError::TooLarge(format!("row is {len} bytes")));
        }
        let left = self.fail_left.load(Ordering::SeqCst);
        if left > 0 {
            self.fail_left.store(left - 1, Ordering::SeqCst);
            return Err(CoreError::Store("disk full".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl InteractionStore for FlakyStore {
    async fn record_call(&self, row: InteractionRow) -> Result<bool, CoreError> {
        self.refuse(&row)?;
        self.inner.record_call(row).await
    }
    async fn record_tool(&self, row: ToolRow) -> Result<bool, CoreError> {
        self.refuse(&row)?;
        self.inner.record_tool(row).await
    }
    async fn interactions(&self, run_id: RunId) -> Result<Vec<InteractionRow>, CoreError> {
        self.inner.interactions(run_id).await
    }
    async fn tool_calls(&self, run_id: RunId) -> Result<Vec<ToolRow>, CoreError> {
        self.inner.tool_calls(run_id).await
    }
    async fn delete_run(&self, run_id: RunId) -> Result<u64, CoreError> {
        self.inner.delete_run(run_id).await
    }
}

const RECORD_ON: &str = "[record]\nenabled = true";

#[tokio::test]
async fn a_failed_record_write_never_pays_for_the_model_call_again() {
    let mut s = setup(vec![text("done"), text("unused")], PRICE);
    let store = FlakyStore::new(2, usize::MAX);
    s.io.interactions = Some(store.clone());
    let mut run = AgentRun::new(&persona(RECORD_ON), ask(), Limits::default(), &s.io)
        .await
        .unwrap();
    for _ in 0..2 {
        let out = step_to_end(&mut run, &s.io).await;
        assert!(
            matches!(&out, StepOutcome::Retry { error, .. } if error.contains("disk full")),
            "{out:?}"
        );
        run = AgentRun::from_checkpoint(&run.checkpoint()).unwrap();
    }
    assert!(matches!(
        step_to_end(&mut run, &s.io).await,
        StepOutcome::Done(_)
    ));
    assert_eq!(
        s.model.seen().len(),
        1,
        "the billed reply is never asked for again"
    );
    assert_eq!(run.usage().input_tokens, 10, "billed once");
    assert_eq!(store.interactions(run.run_id()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_oversized_row_drops_its_images_with_a_marker() {
    let mut s = setup(vec![text("done")], PRICE);
    let store = FlakyStore::new(0, 3_000);
    s.io.interactions = Some(store.clone());
    let image = ContentPart::Image {
        media_type: "image/png".into(),
        source: MediaSource::Base64 {
            data: "A".repeat(4_000),
        },
    };
    let input = vec![
        Message::new(
            Role::User,
            vec![
                ContentPart::Text {
                    text: "what is this".into(),
                },
                image,
            ],
        )
        .unwrap(),
    ];
    let mut run = AgentRun::new(&persona(RECORD_ON), input, Limits::default(), &s.io)
        .await
        .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(_)
    ));
    let stored = serde_json::to_string(&store.interactions(run.run_id()).await.unwrap()).unwrap();
    assert!(!stored.contains("AAAAAAAA"), "{stored}");
    assert!(stored.contains("image dropped from the record"), "{stored}");
    assert!(stored.contains("what is this"), "text is kept");
}

#[tokio::test]
async fn a_row_still_too_large_without_images_omits_its_bodies() {
    let mut s = setup(vec![text("done")], PRICE);
    let store = FlakyStore::new(0, 3_000);
    s.io.interactions = Some(store.clone());
    let input = vec![Message::text(Role::User, "x".repeat(4_000))];
    let mut run = AgentRun::new(&persona(RECORD_ON), input, Limits::default(), &s.io)
        .await
        .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &s.io).await,
        StepOutcome::Done(_)
    ));
    let rows = store.interactions(run.run_id()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].request["omitted"].is_string());
    assert_eq!(
        rows[0].usage.input_tokens, 10,
        "usage is kept for the audit"
    );
}

struct ReachedVendor;

#[async_trait]
impl Model for ReachedVendor {
    fn id(&self) -> &str {
        "fake/m"
    }
    async fn complete(&self, _req: &CompletionRequest) -> crate::run::Reply {
        unreachable!("billed path only")
    }
    async fn stream(
        &self,
        _req: &CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> crate::run::Reply {
        unreachable!("billed path only")
    }
    async fn complete_billed(
        &self,
        _req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        Err(self.failed())
    }
    async fn stream_billed(
        &self,
        _req: &CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        Err(self.failed())
    }
}

impl ReachedVendor {
    fn failed(&self) -> FailedCall {
        FailedCall {
            error: ProviderError::new(
                ProviderErrorKind::BadRequest,
                "context too long for ada@example.com",
            ),
            usage: usage(10, 0),
        }
    }
}

#[tokio::test]
async fn a_failed_call_that_reached_the_vendor_is_recorded_with_its_error() {
    let mut io =
        SimpleIo::new(ToolRegistry::new()).with_model("fake/m", Arc::new(ReachedVendor), PRICE);
    io.clock = Arc::new(FixedClock::new(1_000));
    let store = Arc::new(InMemInteractions::default());
    io.interactions = Some(store.clone());
    let extra = "[record]\nenabled = true\n[record.redact]\nkinds = ['email']";
    let mut run = AgentRun::new(&persona(extra), ask(), Limits::default(), &io)
        .await
        .unwrap();
    assert!(matches!(
        run_to_end(&mut run, &io).await,
        StepOutcome::Failed(_)
    ));
    let rows = store.interactions(run.run_id()).await.unwrap();
    assert_eq!(rows.len(), 1);
    let error = rows[0].response["error"].as_str().unwrap();
    assert!(
        error.contains("context too long") && error.contains("[email]"),
        "{error}"
    );
    assert_eq!(rows[0].usage.input_tokens, 10);
}

#[tokio::test]
async fn the_record_asks_the_model_to_keep_reasoning() {
    let s = setup(vec![text("done"), text("done")], PRICE);
    let mut io = s.io;
    io.interactions = Some(Arc::new(InMemInteractions::default()));
    for extra in ["", RECORD_ON] {
        let mut run = AgentRun::new(&persona(extra), ask(), Limits::default(), &io)
            .await
            .unwrap();
        run_to_end(&mut run, &io).await;
    }
    let seen = s.model.seen();
    assert_eq!(
        seen.iter().map(|r| r.keep_reasoning).collect::<Vec<_>>(),
        [false, true]
    );
    assert!(
        seen.iter()
            .all(|r| r.cache_scope.as_deref() == Some("coach"))
    );
}
