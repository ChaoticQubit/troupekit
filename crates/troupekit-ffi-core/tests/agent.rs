use crate::host_transport::Offline;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
#[cfg(feature = "sqlite")]
use troupekit_ffi_core::Progress;
use troupekit_ffi_core::{
    init, AgentBuilder, ErrorCode, GraphBuilder, HostError, HostModel, HostModelCaps, HostReply,
    HostRequest, HostTool, RuntimeSettings, TokenSink,
};
#[cfg(feature = "sqlite")]
use troupekit_ffi_core::{until_cancelled, CancelToken};

/// Builds the test agent with a host transport that never reaches the
/// network, so a successful `build` needs no `reqwest` feature.
/// Output: the builder.
fn calc() -> Arc<AgentBuilder> {
    AgentBuilder::new("calc".into())
        .instructions("Add numbers.".into())
        .model("openai/gpt-6-luna".into())
        .api_key("k".into())
        .host_transport(Arc::new(Offline))
}

#[tokio::test]
async fn builder_used_after_build_is_refused() {
    let builder = calc();
    builder.build().await.unwrap();
    let err = builder.build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert_eq!(err.message, "builder already built");
    let err = builder.role("Adds.".into()).build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn input_over_cap_is_refused() {
    let cap = RuntimeSettings::default().max_input_bytes;
    let err = calc()
        .instructions("x".repeat(cap + 1))
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("instructions"), "{err}");
    assert!(err.message.contains(&cap.to_string()), "{err}");
    let handle = calc().build().await.unwrap();
    let err = handle.run("x".repeat(cap + 1)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
}

#[test]
fn init_twice_with_other_settings_is_refused() {
    init(RuntimeSettings::default()).unwrap();
    init(RuntimeSettings::default()).unwrap();
    let mut other = RuntimeSettings::default();
    other.worker_threads = 3;
    let err = init(other).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("already"), "{err}");
}

/// One out-of-range settings edit and the field name its error must cite.
type SettingCase = (fn(&mut RuntimeSettings), &'static str);

#[test]
fn settings_out_of_range_are_refused() {
    let cases: [SettingCase; 6] = [
        (|s| s.worker_threads = 0, "worker_threads"),
        (|s| s.worker_threads = 65, "worker_threads"),
        (|s| s.max_input_bytes = 1023, "max_input_bytes"),
        (
            |s| s.max_input_bytes = 64 * 1024 * 1024 + 1,
            "max_input_bytes",
        ),
        (|s| s.event_buffer = 15, "event_buffer"),
        (|s| s.event_buffer = 1_048_577, "event_buffer"),
    ];
    for (change, field) in cases {
        let mut settings = RuntimeSettings::default();
        change(&mut settings);
        let err = init(settings).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(err.message.contains(field), "{err}");
    }
}

#[tokio::test]
async fn missing_key_names_env_not_value() {
    let err = AgentBuilder::new("calc".into())
        .instructions("Add numbers.".into())
        .model("openai/gpt-6-luna".into())
        .api_key_env("TROUPEKIT_FFI_TEST_NEVER_SET".into())
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::MissingKey);
    assert!(
        err.message.contains("TROUPEKIT_FFI_TEST_NEVER_SET"),
        "{err}"
    );
    assert!(err.run_id.is_none());
}

#[tokio::test]
async fn missing_model_is_config_error() {
    let err = AgentBuilder::new("calc".into())
        .instructions("Add numbers.".into())
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Config, "{err}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn start_then_zero_budget_is_pending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db").display().to_string();
    let handle = calc().sqlite(path).build().await.unwrap();
    let run_id = handle.start("1 + 2".into()).await.unwrap();
    let progress = handle.resume_for(run_id.clone(), 0).await.unwrap();
    assert_eq!(progress, Progress::Pending { run_id });
}

#[tokio::test]
async fn bad_run_id_is_invalid_argument() {
    let handle = calc().build().await.unwrap();
    let err = handle.resume("not-a-run-id".into()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(!err.message.contains("not-a-run-id"), "{err}");
}

#[tokio::test]
async fn bad_api_key_is_refused_without_echo() {
    let err = calc().api_key("   ".into()).build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("api_key"), "{err}");
}

#[tokio::test]
async fn stream_returns_once_the_run_id_is_known() {
    let handle = calc().build().await.unwrap();
    let stream = handle.stream("1 + 2".into()).await.unwrap();
    stream.cancel();
    assert_eq!(stream.run_id().len(), 36);
    assert_eq!(stream.dropped_deltas(), 0);
}

#[tokio::test]
async fn stream_input_over_cap_is_refused() {
    let handle = calc().build().await.unwrap();
    let cap = RuntimeSettings::default().max_input_bytes;
    let err = handle.stream("x".repeat(cap + 1)).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn explicit_laws_are_unsupported_until_enforced() {
    let err = calc().law("never refund".into()).build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
    let err = calc()
        .laws("laws/LAWS.bend".into())
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
    assert!(!err.message.contains(".."), "{err}");
}

#[tokio::test]
async fn law_input_checks_run_before_unsupported() {
    let cap = RuntimeSettings::default().max_input_bytes;
    let err = calc().law("x".repeat(cap + 1)).build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    let err = calc().laws("x".repeat(cap + 1)).build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    let err = calc()
        .laws("../laws/LAWS.bend".into())
        .build()
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Config);
    assert!(err.message.contains(".."), "{err}");
}

/// A host tool and host model that count every host call made on them,
/// so a test can prove no host code ran. Output: the counter.
#[derive(Default)]
struct Counted {
    calls: AtomicU32,
}

impl Counted {
    fn hit(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

impl HostTool for Counted {
    fn name(&self) -> String {
        self.hit();
        "count".into()
    }

    fn description(&self) -> String {
        self.hit();
        "Counts.".into()
    }

    fn schema_json(&self) -> String {
        self.hit();
        r#"{"type":"object"}"#.into()
    }

    fn call(&self, _args_json: String) -> Result<String, HostError> {
        self.hit();
        Ok(String::new())
    }
}

impl HostModel for Counted {
    fn id(&self) -> String {
        self.hit();
        "host/count".into()
    }

    fn capabilities(&self) -> HostModelCaps {
        self.hit();
        HostModelCaps::default()
    }

    fn generate(
        &self,
        _request: HostRequest,
        _sink: Arc<TokenSink>,
    ) -> Result<HostReply, HostError> {
        self.hit();
        Ok(HostReply::default())
    }
}

#[tokio::test]
async fn built_builder_runs_no_host_code() {
    let builder = calc();
    builder.build().await.unwrap();
    let counted = Arc::new(Counted::default());
    builder.tool(counted.clone());
    builder.host_model(counted.clone());
    builder.host_model_priced(counted.clone(), 1, 1);
    assert_eq!(counted.calls.load(Ordering::SeqCst), 0);
    let err = builder.build().await.unwrap_err();
    assert_eq!(err.message, "builder already built");
}

#[tokio::test]
async fn broken_builder_runs_no_host_code() {
    let builder = calc().law("never refund".into());
    let counted = Arc::new(Counted::default());
    builder.tool(counted.clone());
    builder.host_model(counted.clone());
    assert_eq!(counted.calls.load(Ordering::SeqCst), 0);
    let err = builder.build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported);
}

#[test]
fn broken_graph_builder_runs_no_host_code() {
    let cap = RuntimeSettings::default().max_input_bytes;
    let graph = GraphBuilder::new("x".repeat(cap + 1));
    let counted = Arc::new(Counted::default());
    graph.step("count".into(), counted.clone());
    assert_eq!(counted.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn built_builder_keeps_no_host_transport() {
    let builder = calc();
    builder.build().await.unwrap();
    let transport = Arc::new(Offline);
    builder.host_transport(transport.clone());
    assert_eq!(Arc::strong_count(&transport), 1);
    assert!(format!("{builder:?}").contains("host_transport: false"));
}

#[test]
fn open_builder_keeps_its_host_transport() {
    let builder = AgentBuilder::new("calc".into());
    let transport = Arc::new(Offline);
    builder.host_transport(transport.clone());
    assert_eq!(Arc::strong_count(&transport), 2);
}

/// A host model with native tools whose first call waits on `gate`, then
/// calls `echo`; every later call answers "back". Each call reports 3
/// input and 1 output token. Input: none. Output: `calls` counts calls.
#[cfg(feature = "sqlite")]
struct GatedEcho {
    gate: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    calls: AtomicU32,
}

#[cfg(feature = "sqlite")]
impl HostModel for GatedEcho {
    fn id(&self) -> String {
        "host/gated-echo".into()
    }

    fn capabilities(&self) -> HostModelCaps {
        let mut caps = HostModelCaps::default();
        caps.tools = true;
        caps
    }

    fn generate(
        &self,
        _request: HostRequest,
        _sink: Arc<TokenSink>,
    ) -> Result<HostReply, HostError> {
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        let mut reply = HostReply::default();
        reply.input_tokens = 3;
        reply.output_tokens = 1;
        if first {
            let _ = self
                .gate
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
            reply.tool_calls_json =
                Some(r#"[{"id":"c1","name":"echo","arguments":{"text":"hi"}}]"#.into());
        } else {
            reply.text = "back".into();
        }
        Ok(reply)
    }
}

/// A tool named `echo` that returns its `text` argument unchanged.
/// Input: the arguments JSON. Output: the raw arguments text.
#[cfg(feature = "sqlite")]
struct Echo;

#[cfg(feature = "sqlite")]
impl HostTool for Echo {
    fn name(&self) -> String {
        "echo".into()
    }

    fn description(&self) -> String {
        "Repeats the text it is given.".into()
    }

    fn schema_json(&self) -> String {
        r#"{"type":"object","properties":{"text":{"type":"string"}}}"#.into()
    }

    fn call(&self, args_json: String) -> Result<String, HostError> {
        Ok(args_json)
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn cancel_token_stops_run_before_next_model_call() {
    let dir = tempfile::tempdir().unwrap();
    let (open, gate) = std::sync::mpsc::channel();
    let model = Arc::new(GatedEcho {
        gate: std::sync::Mutex::new(gate),
        calls: AtomicU32::new(0),
    });
    let handle = AgentBuilder::new("helper".into())
        .instructions("Use the echo tool, then answer.".into())
        .host_model(model.clone())
        .tool(Arc::new(Echo))
        .max_turns(4)
        .sqlite(dir.path().join("runs.db").to_string_lossy().into_owned())
        .build()
        .await
        .unwrap();
    let run_id = handle.start("hi".into()).await.unwrap();
    let token = CancelToken::new();
    let call = tokio::spawn({
        let handle = handle.clone();
        let token = token.clone();
        let run_id = run_id.clone();
        async move { until_cancelled(Some(&token), handle.resume(run_id)).await }
    });
    for _ in 0..500 {
        if model.calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        model.calls.load(Ordering::SeqCst),
        1,
        "the first call waits"
    );
    token.cancel();
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(5), call)
        .await
        .expect("a set token ends the call while the model call is in flight")
        .unwrap();
    assert_eq!(cancelled.unwrap_err().code, ErrorCode::Cancelled);
    open.send(()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        model.calls.load(Ordering::SeqCst),
        1,
        "the run stopped after its call in flight"
    );
    assert_eq!(handle.resume(run_id.clone()).await.unwrap(), "back");
    assert_eq!(
        model.calls.load(Ordering::SeqCst),
        2,
        "the call in flight is never sent again"
    );
    let history = handle.history(run_id).await.unwrap();
    let last = history.last().expect("the run keeps checkpoints");
    let state: serde_json::Value = serde_json::from_str(&last.state_json).unwrap();
    assert_eq!(state["usage"]["input_tokens"], 6, "each call billed once");
    assert_eq!(state["usage"]["output_tokens"], 2, "each call billed once");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn cancel_token_stops_every_call_it_guards() {
    let token = CancelToken::new();
    let guarded = |token: Arc<CancelToken>| {
        tokio::spawn(async move {
            until_cancelled(Some(&token), std::future::pending::<Result<(), _>>()).await
        })
    };
    let first = guarded(token.clone());
    let second = guarded(token.clone());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    token.cancel();
    for call in [first, second] {
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), call)
            .await
            .expect("a set token ends every call it guards")
            .unwrap();
        assert_eq!(ended.unwrap_err().code, ErrorCode::Cancelled);
    }
}

#[test]
fn store_key_hides_its_text() {
    let key = troupekit_ffi_core::StoreKey::new("s3cret-store-key".into()).unwrap();
    assert!(!format!("{key:?}").contains("s3cret"), "{key:?}");
    let err = troupekit_ffi_core::StoreKey::new("  ".into()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Config, "{err}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_with_defaults_reopens_a_sqlite_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db").display().to_string();
    let first = calc().sqlite(path.clone()).build().await.unwrap();
    let run_id = first.start("1 + 2".into()).await.unwrap();
    drop(first);
    let options = troupekit_ffi_core::SqliteOptions::default();
    let handle = calc()
        .sqlite_with(path, options, None)
        .build()
        .await
        .unwrap();
    let progress = handle.resume_for(run_id.clone(), 0).await.unwrap();
    assert_eq!(progress, Progress::Pending { run_id });
}

#[cfg(feature = "sqlcipher")]
#[tokio::test]
async fn store_key_locks_the_file() {
    use troupekit_ffi_core::{SqliteOptions, StoreKey};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locked.db").display().to_string();
    let key = || Some(StoreKey::new("s3cret-store-key".into()).unwrap());
    let first = calc()
        .sqlite_with(path.clone(), SqliteOptions::default(), key())
        .build()
        .await
        .unwrap();
    let run_id = first.start("1 + 2".into()).await.unwrap();
    drop(first);
    for other in [None, Some(StoreKey::new("wrong-store-key".into()).unwrap())] {
        let err = calc()
            .sqlite_with(path.clone(), SqliteOptions::default(), other)
            .build()
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Store, "{err}");
        assert!(!err.message.contains("store-key"), "{err}");
    }
    let handle = calc()
        .sqlite_with(path, SqliteOptions::default(), key())
        .build()
        .await
        .unwrap();
    let progress = handle.resume_for(run_id.clone(), 0).await.unwrap();
    assert_eq!(progress, Progress::Pending { run_id });
}

#[tokio::test]
async fn lease_ms_out_of_range_is_config_at_build() {
    for lease_ms in [0, troupekit_kit::MIN_LEASE_MS - 1] {
        let err = calc().lease_ms(lease_ms).build().await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{lease_ms}: {err}");
        assert!(err.message.contains("MIN_LEASE_MS"), "{lease_ms}: {err}");
    }
    for lease_ms in [i64::MAX as u64 + 1, u64::MAX] {
        let err = calc().lease_ms(lease_ms).build().await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{lease_ms}: {err}");
        assert!(err.message.contains("lease_ms"), "{err}");
    }
    calc()
        .lease_ms(troupekit_kit::MIN_LEASE_MS)
        .build()
        .await
        .unwrap();
}

#[tokio::test]
async fn graph_lease_ms_out_of_range_is_config_at_build() {
    for lease_ms in [0, troupekit_kit::MIN_LEASE_MS - 1] {
        let graph = GraphBuilder::new("g".into())
            .agent("a".into(), calc())
            .lease_ms(lease_ms);
        let err = graph.build().await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Config, "{lease_ms}: {err}");
        assert!(err.message.contains("MIN_LEASE_MS"), "{lease_ms}: {err}");
    }
    let graph = GraphBuilder::new("g".into())
        .agent("a".into(), calc())
        .lease_ms(u64::MAX);
    let err = graph.build().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Config, "{err}");
    GraphBuilder::new("g".into())
        .agent("a".into(), calc())
        .lease_ms(troupekit_kit::MIN_LEASE_MS)
        .build()
        .await
        .unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn lease_ms_reaches_the_kit_lease() {
    use troupekit_core::store::JobQueue;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.db");
    let (open, gate) = std::sync::mpsc::channel();
    let model = Arc::new(GatedEcho {
        gate: std::sync::Mutex::new(gate),
        calls: AtomicU32::new(0),
    });
    let handle = AgentBuilder::new("helper".into())
        .instructions("Use the echo tool, then answer.".into())
        .host_model(model.clone())
        .tool(Arc::new(Echo))
        .max_turns(4)
        .lease_ms(1_000)
        .sqlite(path.to_string_lossy().into_owned())
        .build()
        .await
        .unwrap();
    let run_id = handle.start("hi".into()).await.unwrap();
    let call = tokio::spawn({
        let handle = handle.clone();
        let run_id = run_id.clone();
        async move { handle.resume(run_id).await }
    });
    for _ in 0..500 {
        if model.calls.load(Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        model.calls.load(Ordering::SeqCst),
        1,
        "the first call waits"
    );
    let other = troupekit_store_sqlite::SqliteStore::open(&path)
        .await
        .unwrap();
    let left = other.lease_left_ms(run_id.parse().unwrap()).await.unwrap();
    assert!(
        left.is_some_and(|ms| ms > 0 && ms <= 1_000),
        "the run's lease is not the 1 s it was given: {left:?}"
    );
    open.send(()).unwrap();
    assert_eq!(call.await.unwrap().unwrap(), "back");
}
