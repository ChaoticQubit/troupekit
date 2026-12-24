use crate::error::{ErrorCode, FfiError};
use crate::records::{
    FfiEvent, HostError, HostHeader, HostHttpRequest, HostModelCaps, HostReply, HostRequest,
};
use crate::runtime::check_input;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;
use troupekit_core::http::{HttpError, HttpErrorKind};
use troupekit_core::tool::ToolSpec;
use troupekit_tools::{Tool, ToolContext, ToolError, ToolOutput};
use troupekit_trace::{CallbackSink, Trace, TraceSink};

/// How long troupekit waits on a host callback before it gives up, the
/// read timeout of the built-in reqwest transport. Transport and model
/// waits restart on every chunk or delta; a tool or embedder call, a
/// model's capabilities and a transport's head each get it once.
#[cfg(not(test))]
pub(crate) const HOST_IDLE: Duration = Duration::from_secs(300);

/// `HOST_IDLE` in this crate's unit tests: a stalled host test ends in
/// about a second instead of five minutes, and a loaded runner can
/// stall a producer thread for most of a second without tripping it.
#[cfg(test)]
pub(crate) const HOST_IDLE: Duration = Duration::from_secs(1);

/// How long the stalled hosts of the unit tests block: past `MAX_STUCK`
/// idle limits run back to back and past twice `HOST_IDLE`, short
/// enough that the test runtime's shutdown does not wait long.
#[cfg(test)]
pub(crate) const HOST_STALL: Duration = Duration::from_secs(4);

/// How many callbacks of one wrapped host may still run past their
/// timeout before its next call is refused. Each holds a thread of the
/// runtime's blocking pool until the host returns.
#[cfg(not(test))]
pub(crate) const MAX_STUCK: usize = 16;

#[cfg(not(test))]
const _: () = assert!(MAX_STUCK == 16, "the host trait docs say 16");

/// `MAX_STUCK` in this crate's unit tests, so a test reaches it with a
/// few stalled calls.
#[cfg(test)]
pub(crate) const MAX_STUCK: usize = 2;

const RUNNING: u8 = 0;
const DONE: u8 = 1;
const ABANDONED: u8 = 2;

/// The callbacks of one wrapped host that ran past their timeout and
/// still run on a blocking thread.
#[derive(Default)]
pub(crate) struct Stuck(Arc<AtomicUsize>);

impl Stuck {
    /// Runs `call` on a blocking thread, catching a panic, and returns its
    /// job. Returns `None` without running it while [`MAX_STUCK`] earlier
    /// callbacks of this host still run past their timeout. Calls checked
    /// at once can each pass, so the count can go past the limit by the
    /// calls in flight when they all time out.
    pub(crate) fn spawn<T, F>(&self, call: F) -> Option<HostJob<T>>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        if self.count() >= MAX_STUCK {
            return None;
        }
        let state = Arc::new(AtomicU8::new(RUNNING));
        let finish = Finish {
            state: state.clone(),
            stuck: self.0.clone(),
        };
        let handle = tokio::task::spawn_blocking(move || {
            let _finish = finish;
            catch_unwind(AssertUnwindSafe(call))
        });
        Some(HostJob {
            handle,
            state,
            stuck: self.0.clone(),
        })
    }

    /// Returns how many callbacks of this host still run past their
    /// timeout.
    pub(crate) fn count(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

/// Marks a callback done when its blocking closure ends, returning or
/// panicking, and frees its slot if it had timed out.
struct Finish {
    state: Arc<AtomicU8>,
    stuck: Arc<AtomicUsize>,
}

impl Drop for Finish {
    fn drop(&mut self) {
        if self.state.swap(DONE, Ordering::AcqRel) == ABANDONED {
            let before = self.stuck.fetch_sub(1, Ordering::AcqRel);
            assert!(before > 0, "a stuck slot is freed once");
        }
    }
}

/// A host callback running on a blocking thread. Awaiting it gives the
/// closure's result; [`abandon`](Self::abandon) counts it as stuck until
/// it returns. Dropping it without `abandon`, as a cancelled run does,
/// counts nothing.
pub(crate) struct HostJob<T> {
    handle: tokio::task::JoinHandle<std::thread::Result<T>>,
    state: Arc<AtomicU8>,
    stuck: Arc<AtomicUsize>,
}

impl<T> Future for HostJob<T> {
    type Output = Result<std::thread::Result<T>, tokio::task::JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().handle).poll(cx)
    }
}

impl<T> HostJob<T> {
    /// Counts this callback as stuck after its timeout fired, until the
    /// host returns. Does nothing once it returned or when called again.
    pub(crate) fn abandon(&self) {
        if self.state.load(Ordering::Acquire) != RUNNING {
            return;
        }
        self.stuck.fetch_add(1, Ordering::AcqRel);
        let marked =
            self.state
                .compare_exchange(RUNNING, ABANDONED, Ordering::AcqRel, Ordering::Acquire);
        if marked.is_err() {
            let before = self.stuck.fetch_sub(1, Ordering::AcqRel);
            assert!(before > 0, "the slot taken above is still counted");
        }
    }
}

pub(crate) const MAX_TOOL_NAME_BYTES: usize = 64;
pub(crate) const MAX_TOOL_DESCRIPTION_BYTES: usize = 16 * 1024;
pub(crate) const MAX_TOOL_OUTPUT_BYTES: usize = 1024 * 1024;
#[cfg(feature = "knowledge")]
pub(crate) const MAX_EMBED_BATCH: usize = 256;
#[cfg(feature = "knowledge")]
const MAX_EMBED_DIMS: u32 = 65_536;

/// Receives every event of a stream as it happens, as the callback form
/// of `RunStream::next`. Called on one thread per stream,
/// `troupekit-listener`, never the caller's; a slow listener only
/// slows its own delivery, and the buffer drops text deltas meanwhile.
pub trait EventListener: Send + Sync {
    /// Handles one `event`, in `seq` order within its run id. A panic here
    /// is caught and stops only this listener.
    fn on_event(&self, event: FfiEvent);
}

/// Receives every trace record of a traced build or run, as the
/// callback form of `trace_jsonl`. Called on the thread that writes the
/// record, so it should return fast; keys are scrubbed before the call.
pub trait TraceListener: Send + Sync {
    /// Handles one record: one JSON object on one line, no newline. A
    /// panic here is caught and turns this listener off for the rest of
    /// the trace.
    fn on_record(&self, line: String);
}

/// Wraps `listener` as a trace sink for `trace_to` that catches its
/// panics.
pub(crate) fn trace_sink(listener: Arc<dyn TraceListener>) -> Arc<dyn TraceSink> {
    Arc::new(CallbackSink::new(move |line: &str| {
        listener.on_record(line.to_owned())
    }))
}

/// Parses trace category names, such as `tools`, or fails with
/// `InvalidArgument` naming the first unknown name and every known one.
pub(crate) fn trace_categories(names: &[String]) -> Result<Vec<Trace>, FfiError> {
    let mut found = Vec::with_capacity(names.len());
    for name in names {
        check_input("trace", name)?;
        match name.parse::<Trace>() {
            Ok(category) => found.push(category),
            Err(_) => {
                let known: Vec<&str> = Trace::ALL.iter().map(|t| t.as_str()).collect();
                return Err(FfiError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "trace: unknown category `{name}`; known: {}",
                        known.join(", ")
                    ),
                ));
            }
        }
    }
    assert_eq!(found.len(), names.len());
    Ok(found)
}

/// A tool written in the host language: a name the model calls it by,
/// a description, a JSON Schema for its arguments and the call itself.
/// troupekit checks name and schema when it is added.
pub trait HostTool: Send + Sync {
    /// Returns the tool name: 1 to 64 bytes of `[a-z0-9_]`.
    /// Called once when the tool is added. The model calls the tool by
    /// this name.
    fn name(&self) -> String;

    /// Returns what the tool does, for the model, at most 16 KiB.
    /// Called once when the tool is added.
    fn description(&self) -> String;

    /// Returns the JSON Schema of the arguments as JSON object text
    /// with `"type": "object"`. Called once when the tool is added; any
    /// other text is refused with `InvalidArgument`.
    fn schema_json(&self) -> String;

    /// Runs the tool on `args_json`, arguments that match the schema, and
    /// returns the result text, at most 1 MiB.
    ///
    /// The tool gets only the arguments, not the call's spend cap. It
    /// reports no usage and takes no budget hold, so what it spends is
    /// outside troupekit's budgets; a host tool that costs money meters it
    /// on the host side.
    ///
    /// Runs on a blocking worker thread; after 300 s the run goes on with
    /// a timeout error result. While 16 earlier calls still run past that
    /// timeout, the next call is refused with an error result, unrun.
    ///
    /// # Errors
    ///
    /// A [`HostError`] is shown to the model as an error result.
    fn call(&self, args_json: String) -> Result<String, HostError>;
}

/// A model run by the host, such as the phone's built-in model.
/// troupekit renders each request for the model's `capabilities` and
/// parses tool calls out of plain text when it has no native tools.
pub trait HostModel: Send + Sync {
    /// Returns the model id, for example `apple/foundation`.
    /// Used in events, errors and the catalog key; must not be empty.
    fn id(&self) -> String;

    /// Returns what the model supports.
    /// Read once per request, so it may change when the device does.
    fn capabilities(&self) -> HostModelCaps;

    /// Answers `request`, pushing text deltas to `sink` when streaming, and
    /// returns the whole reply with token counts.
    ///
    /// Runs on a blocking worker thread; 300 s with no delta and no reply
    /// fails the call as stalled. While 16 earlier calls, `capabilities`
    /// included, still run past that timeout, the next call fails unrun
    /// and bills nothing.
    ///
    /// # Errors
    ///
    /// A [`HostError`] fails the model call.
    fn generate(&self, request: HostRequest, sink: Arc<TokenSink>) -> Result<HostReply, HostError>;
}

/// An embedding model run by the host, for knowledge search.
/// Every vector must have `dims` numbers; troupekit checks the shape
/// and sends at most 256 texts per call.
#[cfg(feature = "knowledge")]
pub trait HostEmbedder: Send + Sync {
    /// Returns the length of every vector `embed` returns.
    /// Read once at build; must be above zero.
    fn dims(&self) -> u32;

    /// Embeds `texts`, one vector per text, in order.
    /// Runs on a blocking worker thread; after 300 s the call fails.
    /// While 16 earlier calls still run past that timeout, the next call
    /// fails unrun.
    ///
    /// # Errors
    ///
    /// A [`HostError`] fails the embedding call.
    fn embed(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, HostError>;
}

/// An HTTP client in the host language, used only for model and
/// embedding calls to the resolved vendor. The host must turn off
/// redirect following and report a 3xx as received; troupekit refuses
/// it. The response goes through `HttpSink`: `head`, then `chunk`s.
pub trait HostTransport: Send + Sync {
    /// Sends `request` and reports the response to `sink` before it
    /// returns `Ok` once the body is done.
    ///
    /// Runs on a blocking worker thread; 300 s without the head or between
    /// chunks fails the call as a timeout. While 16 earlier sends still run
    /// past that timeout, the next send fails unrun and bills nothing.
    ///
    /// # Errors
    ///
    /// A [`HostError`] reports a network failure.
    fn send(&self, request: HostHttpRequest, sink: Arc<HttpSink>) -> Result<(), HostError>;
}

/// Where a host model pushes text deltas while it generates. Each
/// delta reaches the run's stream as a `TextDelta` event, except when
/// troupekit emulates tools: then the parsed answer is sent once.
/// Built by troupekit for each `HostModel::generate` call.
#[derive(Debug)]
pub struct TokenSink {
    deltas: Option<tokio::sync::mpsc::Sender<String>>,
    state: Mutex<SinkText>,
    cap: usize,
    active: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct SinkText {
    bytes: usize,
    pending: String,
}

impl TokenSink {
    /// Pushes one text delta of the reply in progress: the new text only,
    /// not the text so far. Never blocks.
    /// Empty deltas and deltas past the reply cap are dropped; while the
    /// queue is full, deltas are joined and sent as one once it drains.
    pub fn delta(&self, text: String) {
        self.active.notify_one();
        let Some(deltas) = &self.deltas else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let total = state.bytes.saturating_add(text.len());
        if total > self.cap {
            return;
        }
        state.bytes = total;
        state.pending.push_str(&text);
        let joined = std::mem::take(&mut state.pending);
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(back)) = deltas.try_send(joined) {
            state.pending = back;
        }
        assert!(state.bytes <= self.cap);
        assert!(state.pending.len() <= state.bytes);
    }

    /// Takes the text still waiting because the queue was full, so the
    /// run can send it after the host returns; empty when nothing waits.
    pub(crate) fn take_pending(&self) -> String {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut state.pending)
    }

    pub(crate) fn channel(
        forward: bool,
        cap: usize,
        queue: usize,
    ) -> (Arc<TokenSink>, tokio::sync::mpsc::Receiver<String>) {
        assert!(queue > 0);
        let (sender, receiver) = tokio::sync::mpsc::channel(queue);
        let sink = TokenSink {
            deltas: forward.then_some(sender),
            state: Mutex::new(SinkText::default()),
            cap,
            active: tokio::sync::Notify::new(),
        };
        (Arc::new(sink), receiver)
    }

    /// Waits for the host's next `delta` call, forwarded or not, so the
    /// run can tell a host that streams from one that stalled. Returns
    /// once a delta came since the last wait.
    pub(crate) async fn active(&self) {
        self.active.notified().await;
    }
}

/// Where a host transport reports an HTTP response: `head` once with
/// the status, the final URL and the headers, then `chunk` for each
/// part of the body. Built by troupekit for each `send` call.
pub struct HttpSink {
    state: Mutex<SinkState>,
    cap: usize,
}

struct SinkState {
    head: Option<tokio::sync::oneshot::Sender<crate::host_transport::Head>>,
    chunks: Option<tokio::sync::mpsc::Sender<Result<Vec<u8>, HttpError>>>,
    bytes: usize,
}

impl std::fmt::Debug for HttpSink {
    /// Writes the byte cap and the bytes taken so far.
    /// The body is not shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes;
        f.debug_struct("HttpSink")
            .field("cap", &self.cap)
            .field("bytes", &bytes)
            .finish_non_exhaustive()
    }
}

impl HttpSink {
    pub(crate) fn open(
        head: tokio::sync::oneshot::Sender<crate::host_transport::Head>,
        chunks: tokio::sync::mpsc::Sender<Result<Vec<u8>, HttpError>>,
        cap: usize,
    ) -> HttpSink {
        HttpSink {
            state: Mutex::new(SinkState {
                head: Some(head),
                chunks: Some(chunks),
                bytes: 0,
            }),
            cap,
        }
    }

    pub(crate) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.head = None;
        state.chunks = None;
    }

    /// Reports the response head: `status`, the `url` it came from (the
    /// request URL, since redirects are never followed), and `headers`.
    /// Call it once, before any chunk; a second is ignored.
    pub fn head(&self, status: u16, url: String, headers: Vec<HostHeader>) {
        let sender = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .head
            .take();
        if let Some(sender) = sender {
            let headers = headers.into_iter().map(|h| (h.name, h.value)).collect();
            let _ = sender.send(crate::host_transport::Head {
                status,
                url,
                headers,
            });
        }
    }

    /// Reports the next part of the response body. Call it from the
    /// host's own thread, after `head`. It blocks while the reader is
    /// behind, and bytes past the reply cap end the body. Returns true
    /// while the core reads on; false once the sink is closed, the reply
    /// is over the cap or `head` was not sent, and the host must then stop
    /// reading and cancel the request.
    pub fn chunk(&self, bytes: Vec<u8>) -> bool {
        let (sender, over) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.head.is_some() {
                return false;
            }
            let total = state.bytes.saturating_add(bytes.len());
            let over = total > self.cap;
            state.bytes = total.min(self.cap.saturating_add(1));
            let sender = if over {
                state.chunks.take()
            } else {
                state.chunks.clone()
            };
            (sender, over)
        };
        let Some(sender) = sender else {
            return false;
        };
        if over {
            let _ = sender.blocking_send(Err(HttpError::new(
                HttpErrorKind::Rejected,
                "host transport reply is over the reply cap",
            )));
            return false;
        }
        sender.blocking_send(Ok(bytes)).is_ok()
    }
}

/// Runs `call`, a read of host code, and turns a panic in it into a
/// `Panic` error naming `what`, so no host panic crosses the boundary.
pub(crate) fn guarded<T>(
    what: &str,
    call: impl FnOnce() -> Result<T, FfiError>,
) -> Result<T, FfiError> {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(result) => result,
        Err(_) => Err(FfiError::new(
            ErrorCode::Panic,
            format!("host {what} panicked"),
        )),
    }
}

/// The live kit tool of each wrapped host tool, keyed by the host tool's
/// address. An adapter holds its host tool, so an address is not reused
/// while its entry still upgrades.
static WRAPPED: LazyLock<Mutex<HashMap<usize, Weak<HostToolAdapter>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Checks host tool `host` and wraps it as a kit tool: name 1 to 64
/// bytes of `[a-z0-9_]`, description at most 16 KiB, schema a JSON
/// object schema with `"type": "object"` that compiles. One host tool
/// given to several agents yields the same kit tool, so a graph sees it
/// as one shared tool. Fails with `InvalidArgument` naming the bad part.
pub(crate) fn wrap_tool(host: Arc<dyn HostTool>) -> Result<Arc<dyn Tool>, FfiError> {
    let key = Arc::as_ptr(&host).cast::<()>() as usize;
    let live = || {
        let wrapped = WRAPPED.lock().unwrap_or_else(PoisonError::into_inner);
        wrapped.get(&key).and_then(Weak::upgrade)
    };
    if let Some(live) = live() {
        assert!(std::ptr::addr_eq(
            Arc::as_ptr(&live.host),
            Arc::as_ptr(&host)
        ));
        let tool: Arc<dyn Tool> = live;
        return Ok(tool);
    }
    let made = Arc::new(host_tool(host)?);
    let mut wrapped = WRAPPED.lock().unwrap_or_else(PoisonError::into_inner);
    let adapter = match wrapped.get(&key).and_then(Weak::upgrade) {
        Some(raced) => raced,
        None => {
            wrapped.retain(|_, weak| weak.strong_count() > 0);
            wrapped.insert(key, Arc::downgrade(&made));
            made
        }
    };
    let tool: Arc<dyn Tool> = adapter;
    Ok(tool)
}

/// Checks host tool `host` as `wrap_tool` does and returns the adapter
/// itself, for a graph step that takes a tool by value. Fails with
/// `InvalidArgument` naming the bad part.
pub(crate) fn host_tool(host: Arc<dyn HostTool>) -> Result<HostToolAdapter, FfiError> {
    let name = host.name();
    let name_ok = !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if !name_ok {
        return Err(FfiError::new(
            ErrorCode::InvalidArgument,
            "host tool name must be 1 to 64 bytes of [a-z0-9_]",
        ));
    }
    let description = host.description();
    if description.len() > MAX_TOOL_DESCRIPTION_BYTES {
        return Err(FfiError::new(
            ErrorCode::InvalidArgument,
            format!("host tool `{name}` description is over 16 KiB"),
        ));
    }
    let schema_text = host.schema_json();
    crate::runtime::check_input("host tool schema", &schema_text)?;
    let schema = match serde_json::from_str::<Value>(&schema_text) {
        Ok(schema @ Value::Object(_)) => schema,
        _ => {
            return Err(FfiError::new(
                ErrorCode::InvalidArgument,
                format!("host tool `{name}` schema must be a JSON object"),
            ));
        }
    };
    if let Err(why) = troupekit_tools::compile_schema(&schema) {
        return Err(FfiError::new(
            ErrorCode::InvalidArgument,
            format!("host tool `{name}` schema: {why}"),
        ));
    }
    assert!(schema.is_object());
    let spec = ToolSpec {
        name,
        description,
        schema,
        hosted: None,
    };
    Ok(HostToolAdapter {
        host,
        spec,
        stuck: Stuck::default(),
    })
}

pub(crate) struct HostToolAdapter {
    host: Arc<dyn HostTool>,
    spec: ToolSpec,
    stuck: Stuck,
}

#[async_trait]
impl Tool for HostToolAdapter {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    async fn call(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let host = self.host.clone();
        let args_json = args.to_string();
        let Some(mut job) = self.stuck.spawn(move || host.call(args_json)) else {
            return Ok(ToolOutput::error(format!(
                "host tool `{}` is refused: {MAX_STUCK} earlier calls still run past the {} s timeout",
                self.spec.name,
                HOST_IDLE.as_secs()
            )));
        };
        let called = tokio::time::timeout(HOST_IDLE, &mut job).await;
        if called.is_err() {
            job.abandon();
        }
        let panicked = || ToolOutput::error(format!("host tool `{}` panicked", self.spec.name));
        let output = match called {
            Ok(Ok(Ok(Ok(text)))) => ToolOutput::text(text),
            Ok(Ok(Ok(Err(error)))) => ToolOutput::error(error.message),
            Ok(Ok(Err(_)) | Err(_)) => panicked(),
            Err(_) => ToolOutput::error(format!(
                "host tool `{}` did not answer within {} s",
                self.spec.name,
                HOST_IDLE.as_secs()
            )),
        };
        if output.content.len() > MAX_TOOL_OUTPUT_BYTES {
            return Ok(ToolOutput::error("tool output over 1 MiB"));
        }
        assert!(output.content.len() <= MAX_TOOL_OUTPUT_BYTES);
        Ok(output)
    }

    fn needs_held_room(&self) -> bool {
        false
    }
}

/// Checks host embedder `host` and wraps it as a kit embedder: `dims`
/// read once, 1 to 65 536. Each call sends at most 256 texts to the host
/// and checks every batch's count, length and finite values. Fails with
/// `InvalidArgument` for a bad `dims`.
#[cfg(feature = "knowledge")]
pub(crate) fn wrap_embedder(
    host: Arc<dyn HostEmbedder>,
) -> Result<Arc<dyn troupekit_context::embed::Embedder>, FfiError> {
    let dims = host.dims();
    if dims == 0 || dims > MAX_EMBED_DIMS {
        return Err(FfiError::new(
            ErrorCode::InvalidArgument,
            "host embedder dims must be 1 to 65536",
        ));
    }
    assert!(dims > 0);
    Ok(Arc::new(HostEmbedderAdapter {
        host,
        dims: dims as usize,
        stuck: Stuck::default(),
    }))
}

#[cfg(feature = "knowledge")]
struct HostEmbedderAdapter {
    host: Arc<dyn HostEmbedder>,
    dims: usize,
    stuck: Stuck,
}

#[cfg(feature = "knowledge")]
#[async_trait]
impl troupekit_context::embed::Embedder for HostEmbedderAdapter {
    fn dims(&self) -> usize {
        self.dims
    }

    async fn embed(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, troupekit_context::ContextError> {
        use troupekit_context::ContextError;
        let mut vectors = Vec::with_capacity(texts.len());
        for batch in texts.chunks(MAX_EMBED_BATCH) {
            let host = self.host.clone();
            let sent = batch.to_vec();
            let Some(mut job) = self.stuck.spawn(move || host.embed(sent)) else {
                return Err(ContextError::Embed(format!(
                    "host embedder is refused: {MAX_STUCK} earlier batches still run past the {} s timeout",
                    HOST_IDLE.as_secs()
                )));
            };
            let called = tokio::time::timeout(HOST_IDLE, &mut job).await;
            let Ok(called) = called else {
                job.abandon();
                return Err(ContextError::Embed(format!(
                    "host embedder did not answer within {} s",
                    HOST_IDLE.as_secs()
                )));
            };
            let got = match called {
                Ok(Ok(Ok(got))) => got,
                Ok(Ok(Err(error))) => {
                    return Err(ContextError::Embed(format!(
                        "host embedder: {}",
                        error.message
                    )));
                }
                Ok(Err(_)) | Err(_) => {
                    return Err(ContextError::Embed("host embedder panicked".into()));
                }
            };
            if got.len() != batch.len() {
                return Err(ContextError::Embed(format!(
                    "host embedder returned {} vectors for {} texts",
                    got.len(),
                    batch.len()
                )));
            }
            if got
                .iter()
                .any(|v| v.len() != self.dims || v.iter().any(|x| !x.is_finite()))
            {
                return Err(ContextError::Embed(format!(
                    "host embedder vectors must be {} finite numbers",
                    self.dims
                )));
            }
            vectors.extend(got);
        }
        assert_eq!(vectors.len(), texts.len());
        Ok(vectors)
    }
}
