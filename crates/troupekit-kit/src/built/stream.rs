use super::{BuiltAgent, Input, RunOutcome};
use crate::error::KitError;
use crate::trace::{close_root, in_trace, open_root};
use async_trait::async_trait;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use troupekit_agent::{
    AgentError, AgentIo, AgentRun, EvalRegistry, EventSink, ModelHandle, UsageLedger,
};
use troupekit_core::clock::Clock;
use troupekit_core::event::{Event, EventBody};
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::CheckpointStore;
use troupekit_tools::ToolRegistry;
use troupekit_trace::Trace;

/// Buffer settings of one streamed run. `capacity` (default 4096, from
/// `MIN_CAPACITY` to `MAX_CAPACITY`) bounds queued events: when full a new
/// text delta is dropped and counted; lifecycle events are always kept.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSettings {
    pub capacity: usize,
}

impl StreamSettings {
    /// Smallest `capacity` `stream_with` accepts.
    /// Below it a burst of lifecycle events would crowd out every delta.
    /// Fixed at 16.
    pub const MIN_CAPACITY: usize = 16;

    /// Largest `capacity` `stream_with` accepts.
    /// Bounds the memory one unread stream can hold.
    /// Fixed at 1 048 576 events.
    pub const MAX_CAPACITY: usize = 1_048_576;

    pub(crate) fn check(&self, agent: &str) -> Result<(), KitError> {
        let range = StreamSettings::MIN_CAPACITY..=StreamSettings::MAX_CAPACITY;
        if range.contains(&self.capacity) {
            return Ok(());
        }
        Err(KitError::config(
            agent,
            format!(
                "stream capacity must be {} to {}, got {}",
                range.start(),
                range.end(),
                self.capacity
            ),
        ))
    }
}

impl Default for StreamSettings {
    /// Returns the default buffer of 4096 events.
    /// Enough for a long answer read at UI speed.
    /// Change `capacity` before passing it to `stream_with`.
    fn default() -> Self {
        StreamSettings { capacity: 4096 }
    }
}

/// A stop request shared by a stream and its run task. The run checks it
/// between steps, never inside one, so a model call in flight finishes and
/// is billed before the run stops. Setting it twice is a no-op.
#[derive(Clone, Default)]
pub(crate) struct Cancel(Arc<CancelState>);

#[derive(Default)]
struct CancelState {
    set: AtomicBool,
    changed: Notify,
}

impl Cancel {
    /// Asks the run to stop at its next step boundary and wakes a retry
    /// wait. Never blocks.
    pub(crate) fn set(&self) {
        self.0.set.store(true, Ordering::SeqCst);
        self.0.changed.notify_waiters();
    }

    /// Reports whether a stop was asked for: true once `set` was called.
    pub(crate) fn is_set(&self) -> bool {
        self.0.set.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.is_set() {
                return;
            }
            changed.await;
        }
    }

    /// Sleeps for `duration` unless a stop is asked for first, and
    /// returns true when a stop cut the wait short.
    pub(crate) async fn sleep(&self, duration: Duration) -> bool {
        tokio::time::timeout(duration, self.wait()).await.is_ok()
    }
}

static CLAIMS: Mutex<BTreeMap<RunId, Arc<tokio::sync::Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// The right to step one run in this process. Every path that steps a
/// run holds its claim from before it loads the checkpoint until its
/// work task ends, so two callers never make the same step's model and
/// tool calls. Other processes on one store are not covered. Dropping it,
/// also while still waiting, removes the run's entry once unused.
pub(crate) struct Claim {
    run_id: RunId,
    lock: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Claim {
    fn entry(run_id: RunId) -> Claim {
        let lock = CLAIMS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(run_id)
            .or_default()
            .clone();
        Claim {
            run_id,
            lock,
            guard: None,
        }
    }

    /// Waits until no other caller steps `run_id`, then claims it.
    pub(crate) async fn wait(run_id: RunId) -> Claim {
        let mut claim = Claim::entry(run_id);
        claim.guard = Some(Arc::clone(&claim.lock).lock_owned().await);
        claim
    }

    /// Claims `run_id` when no other caller steps it; `None` while another
    /// caller holds it.
    pub(crate) fn try_take(run_id: RunId) -> Option<Claim> {
        let mut claim = Claim::entry(run_id);
        claim.guard = Some(Arc::clone(&claim.lock).try_lock_owned().ok()?);
        Some(claim)
    }
}

impl Drop for Claim {
    /// Releases the claim and drops the table entry when this was its last
    /// user.
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            Arc::strong_count(&self.lock) >= 2,
            "the table and this claim hold the lock"
        );
        if Arc::strong_count(&self.lock) == 2 {
            claims.remove(&self.run_id);
        }
    }
}

/// Runs `work` on its own task and waits for it. Dropping the returned
/// future sets `work`'s stop flag instead of dropping `work`, so a model
/// call in flight finishes and is billed before the run ends Cancelled.
/// The task holds `claim` until `work` ends, also after the caller drops.
/// Returns the result of `work`.
pub(crate) async fn detached<T, F>(
    claim: Claim,
    work: impl FnOnce(Cancel) -> F,
) -> Result<T, KitError>
where
    F: std::future::Future<Output = Result<T, KitError>> + Send + 'static,
    T: Send + 'static,
{
    let run_id = claim.run_id;
    let cancel = Cancel::default();
    let work = work(cancel.clone());
    let work = async move {
        let _claim = claim;
        work.await
    };
    let task = match troupekit_trace::current() {
        Some(scope) => tokio::spawn(scope.in_scope(work)),
        None => tokio::spawn(work),
    };
    let _cancel = CancelOnDrop(&cancel);
    match task.await {
        Ok(result) => result,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(_) => Err(KitError::Cancelled { run_id }),
    }
}

/// A run in progress that yields its events in `seq` order. Every method
/// takes `&self`, so one task may read events while another cancels or
/// waits in `finish`. Dropping the last owner cancels the run.
pub struct RunStream<T = RunOutcome> {
    run_id: RunId,
    queue: Arc<Queue>,
    cancel: Cancel,
    task: tokio::sync::Mutex<Option<JoinHandle<Result<T, KitError>>>>,
}

impl<T> RunStream<T> {
    pub(crate) fn spawn<F>(
        run_id: RunId,
        queue: Arc<Queue>,
        cancel: Cancel,
        task: F,
    ) -> RunStream<T>
    where
        F: std::future::Future<Output = Result<T, KitError>> + Send + 'static,
        T: Send + 'static,
    {
        let closer = Closer(queue.clone());
        let task = async move {
            let _closer = closer;
            task.await
        };
        let task = match troupekit_trace::current() {
            Some(scope) => tokio::spawn(scope.in_scope(task)),
            None => tokio::spawn(task),
        };
        RunStream {
            run_id,
            queue,
            cancel,
            task: tokio::sync::Mutex::new(Some(task)),
        }
    }

    /// Waits for the next event of the run.
    ///
    /// Returns `None` once the run is over and every queued event has been
    /// read. Safe to call from several tasks.
    pub async fn next(&self) -> Option<Event> {
        self.queue.pop().await
    }

    /// Returns the run id, known before the first event.
    /// Store it to resume the run after a cancel or a restart.
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Returns how many text deltas were dropped because the buffer was
    /// full. The answer in [`finish`](Self::finish) is complete either way.
    pub fn dropped_deltas(&self) -> u64 {
        self.queue.dropped()
    }

    /// Stops the run after the step in flight, also while another task
    /// waits in `next` or `finish`. A model call already sent finishes and
    /// is billed and saved first, so `resume` never sends it again.
    /// Calling it twice, or after the end, is a no-op.
    pub fn cancel(&self) {
        self.cancel.set();
    }

    /// Waits for the run to end and returns its result, once.
    ///
    /// Dropping this future before the run ends cancels the run, like
    /// [`cancel`](Self::cancel).
    ///
    /// # Errors
    ///
    /// Returns the run's own error (as from [`BuiltAgent::run`]),
    /// [`KitError::Cancelled`] after a cancel, or [`KitError::Config`] on a
    /// second call.
    ///
    /// # Panics
    ///
    /// Resumes the panic when the run's task panicked.
    pub async fn finish(&self) -> Result<T, KitError> {
        let mut slot = self.task.lock().await;
        let Some(task) = slot.as_mut() else {
            return Err(KitError::config(
                &self.run_id.to_string(),
                "finish was already called for this stream",
            ));
        };
        let _cancel = CancelOnDrop(&self.cancel);
        let joined = task.await;
        *slot = None;
        match joined {
            Ok(result) => result,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => Err(KitError::Cancelled {
                run_id: self.run_id,
            }),
        }
    }
}

/// Cancels the run when dropped. Held by `finish` while it joins, so a
/// `finish` future dropped mid-join (a timeout) stops the run after the
/// step in flight; once the join is done the cancel is a no-op.
struct CancelOnDrop<'a>(&'a Cancel);

impl Drop for CancelOnDrop<'_> {
    /// Asks the run to stop at its next step boundary.
    /// Safe on a run that has already ended.
    /// Never blocks.
    fn drop(&mut self) {
        self.0.set();
    }
}

impl<T> Drop for RunStream<T> {
    /// Cancels the run when the stream is dropped, so an unread stream
    /// stops calling the model after the step in flight, which is billed;
    /// `finish` guards its own future the same way. A no-op once it ended.
    fn drop(&mut self) {
        self.cancel.set();
    }
}

impl<T> std::fmt::Debug for RunStream<T> {
    /// Writes the run id and the dropped delta count.
    /// The queued events are not shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunStream")
            .field("run_id", &self.run_id)
            .field("dropped_deltas", &self.dropped_deltas())
            .finish_non_exhaustive()
    }
}

impl BuiltAgent {
    /// Starts a run on `input` and returns its event stream once the run
    /// id is known, with the default buffer. Needs no durable storage.
    ///
    /// # Errors
    ///
    /// [`KitError::Agent`] when the input cannot start a run, such as an
    /// empty conversation, and [`KitError::Store`] when the first
    /// checkpoint cannot be saved. Errors of the run itself come from
    /// [`RunStream::finish`].
    pub async fn stream(&self, input: impl Into<Input>) -> Result<RunStream, KitError> {
        self.stream_with(input, StreamSettings::default()).await
    }

    /// Starts a streamed run on `input` with `settings`. Events also reach
    /// the agent's own [`events`](crate::Agent::events) sink.
    ///
    /// # Errors
    ///
    /// [`KitError::Config`] when the capacity is out of range, else as
    /// [`stream`](Self::stream).
    pub async fn stream_with(
        &self,
        input: impl Into<Input>,
        settings: StreamSettings,
    ) -> Result<RunStream, KitError> {
        let inner = &self.inner;
        settings.check(&inner.persona.name)?;
        let traced = inner.trace.clone();
        let mut span = open_root(
            traced.as_ref(),
            Trace::Agents,
            "agent.run",
            &inner.persona.name,
        );
        let queue = Arc::new(Queue::new(settings.capacity));
        let io = StreamIo {
            base: self.clone(),
            queue: queue.clone(),
        };
        let setup = async {
            let messages = self.messages(input.into()).await?;
            let run = AgentRun::new(&inner.persona, messages, inner.limits.clone(), &io).await?;
            let claim = Claim::wait(run.run_id()).await;
            let store: Arc<dyn CheckpointStore> = match &inner.store {
                Some(store) => store.clone(),
                None => Arc::new(InMemCheckpoints::default()),
            };
            store.save(run.checkpoint()).await?;
            Ok::<_, KitError>((run, store, claim))
        };
        let (mut run, store, claim) = match in_trace(traced.clone(), span.instrument(setup)).await {
            Ok(ready) => ready,
            Err(err) => {
                span.fail("run did not start");
                return Err(err);
            }
        };
        let run_id = run.run_id();
        span.record("run_id", run_id.to_string());
        let agent = self.clone();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let task = in_trace(traced, async move {
            let _claim = claim;
            let work = agent.finish(&io, &mut run, store.as_ref(), &stop);
            close_root(span, work).await
        });
        assert_eq!(queue.dropped(), 0);
        Ok(RunStream::spawn(run_id, queue, cancel, task))
    }
}

pub(crate) struct Queue {
    state: Mutex<QueueState>,
    ready: Notify,
    capacity: usize,
}

struct QueueState {
    events: VecDeque<Event>,
    dropped: u64,
    closed: bool,
}

impl Queue {
    pub(crate) fn new(capacity: usize) -> Queue {
        assert!(capacity >= StreamSettings::MIN_CAPACITY);
        assert!(capacity <= StreamSettings::MAX_CAPACITY);
        Queue {
            state: Mutex::new(QueueState {
                events: VecDeque::new(),
                dropped: 0,
                closed: false,
            }),
            ready: Notify::new(),
            capacity,
        }
    }

    fn push(&self, event: Event) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        let delta = matches!(event.body, EventBody::TextDelta { .. });
        if delta && state.events.len() >= self.capacity {
            state.dropped += 1;
            return;
        }
        state.events.push_back(event);
        drop(state);
        self.ready.notify_one();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        drop(state);
        self.ready.notify_waiters();
        self.ready.notify_one();
    }

    async fn pop(&self) -> Option<Event> {
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(event) = state.events.pop_front() {
                    return Some(event);
                }
                if state.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dropped
    }
}

struct Closer(Arc<Queue>);

impl Drop for Closer {
    /// Closes the queue when the run task ends for any reason: an answer,
    /// an error with no final event such as `Retries`, a panic or a
    /// cancel. `next` then returns `None` after the queued events.
    fn drop(&mut self) {
        self.0.close();
    }
}

impl EventSink for Queue {
    fn emit(&self, event: Event) {
        self.push(event);
    }
}

pub(crate) trait BaseIo: Send + Sync + 'static {
    fn io(&self) -> &dyn AgentIo;
}

impl BaseIo for BuiltAgent {
    fn io(&self) -> &dyn AgentIo {
        &self.inner.io
    }
}

impl BaseIo for Arc<dyn AgentIo> {
    fn io(&self) -> &dyn AgentIo {
        self.as_ref()
    }
}

/// The io of one streamed run: everything from `base`, except that each
/// event goes to the stream's queue and then to `base`'s own sink, so a
/// user sink set with `.events(..)` still sees every event.
pub(crate) struct StreamIo<B> {
    pub(crate) base: B,
    pub(crate) queue: Arc<Queue>,
}

impl<B: BaseIo> EventSink for StreamIo<B> {
    fn emit(&self, event: Event) {
        self.queue.push(event.clone());
        self.base.io().events().emit(event);
    }
}

#[async_trait]
impl<B: BaseIo> AgentIo for StreamIo<B> {
    async fn model(&self, selector: &str) -> Result<ModelHandle, AgentError> {
        self.base.io().model(selector).await
    }

    fn tools(&self) -> &ToolRegistry {
        self.base.io().tools()
    }

    fn evals(&self) -> &EvalRegistry {
        self.base.io().evals()
    }

    fn ledger(&self) -> &dyn UsageLedger {
        self.base.io().ledger()
    }

    fn events(&self) -> &dyn EventSink {
        self
    }

    fn clock(&self) -> &dyn Clock {
        self.base.io().clock()
    }
}
