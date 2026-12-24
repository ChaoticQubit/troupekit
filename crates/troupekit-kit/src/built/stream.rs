use super::{BuiltAgent, Input, RunOutcome};
use crate::error::KitError;
use crate::trace::{close_root, in_trace, open_root, take_root};
use async_trait::async_trait;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use troupekit_agent::{
    AgentError, AgentIo, AgentRun, Embedder, EvalRegistry, EventSink, ModelHandle, UsageLedger,
};
use troupekit_core::clock::Clock;
use troupekit_core::error::CoreError;
use troupekit_core::event::{Event, EventBody};
use troupekit_core::ids::RunId;
use troupekit_core::inmem::InMemCheckpoints;
use troupekit_core::store::{
    BranchWrite, Checkpoint, CheckpointStore, ForkLink, InteractionStore, JobQueue, JobState,
    LeaseKeeper, ResponseCache, VectorStore,
};
use troupekit_graph::GraphError;
use troupekit_graph::settle::settle_lost;
use troupekit_tools::{OwedEntry, StopFlag, ToolRegistry};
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
    stop: StopFlag,
    changed: Notify,
    abandoned: AtomicBool,
    last_step: Mutex<Option<&'static str>>,
}

impl Cancel {
    /// Asks the run to stop at its next step boundary and wakes a retry
    /// wait. Never blocks.
    pub(crate) fn set(&self) {
        self.0.set.store(true, Ordering::SeqCst);
        self.0.stop.set();
        self.0.changed.notify_waiters();
    }

    /// Stops the run as `set` does, for a caller that dropped it rather
    /// than asked it to stop, so its trace can tell the two apart.
    fn abandon(&self) {
        self.0.abandoned.store(true, Ordering::SeqCst);
        self.set();
    }

    /// Reports whether the caller dropped the run.
    pub(crate) fn is_abandoned(&self) -> bool {
        self.0.abandoned.load(Ordering::SeqCst)
    }

    /// Records where the run stands after a saved step, or before its
    /// first: `owes` when it `owes` the ledger a cost, else `word`, the
    /// trace word of a step that did not succeed. A stopped run returns
    /// `Cancelled` whatever its last step did, so its trace reads this.
    pub(crate) fn stepped(&self, owes: bool, word: Option<&'static str>) {
        *self
            .0
            .last_step
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = if owes { Some("owes") } else { word };
    }

    /// Returns the word `stepped` kept last, `None` when the run owed
    /// nothing and its last step succeeded or no step ran.
    pub(crate) fn last_step(&self) -> Option<&'static str> {
        *self
            .0
            .last_step
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Reports whether a stop was asked for: true once `set` was called.
    pub(crate) fn is_set(&self) -> bool {
        self.0.set.load(Ordering::SeqCst)
    }

    /// Returns the flag that `set` also sets, which the run hands to the
    /// tools it calls so a member run stops with its leader.
    pub(crate) fn stop(&self) -> StopFlag {
        self.0.stop.clone()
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

/// A run's job lease, held while a kit graph steps or edits the run so
/// host workers and other processes on the queue never step it meanwhile.
/// `release` ends it as `prior` left the job. A private lease, on a run no
/// worker queued or on a failed or done job, reports `prior` as `None`, a
/// failure or `Done`, so it ends only with `complete` or `fail`, never
/// `reschedule`, and never becomes a job; a failed or done job stays so.
pub(crate) struct Held {
    queue: Arc<dyn JobQueue>,
    keeper: LeaseKeeper,
    prior: Option<JobState>,
}

impl Held {
    /// Leases `run_id`'s job on `queue` for `lease_ms` and keeps renewing
    /// it. Output: the held lease, `None` while another holder's lease is
    /// live, or the queue's error, the lease ended, for a queue that
    /// cannot renew it.
    pub(crate) async fn take(
        queue: Arc<dyn JobQueue>,
        run_id: RunId,
        lease_ms: i64,
        _io: Arc<dyn AgentIo>,
    ) -> Result<Option<Held>, CoreError> {
        let Some((lease, prior)) = queue.claim(run_id, lease_ms).await? else {
            return Ok(None);
        };
        assert_eq!(lease.run_id, run_id, "a claim leases the run asked for");
        let kept = match queue.renews() {
            true => LeaseKeeper::start(queue.clone(), lease.clone(), lease_ms).await,
            false => Err(match queue.renew(&lease, lease_ms).await {
                Err(e) => e,
                Ok(()) => CoreError::Store("the job queue does not renew leases".into()),
            }),
        };
        match kept {
            Ok(keeper) => Ok(Some(Held {
                queue,
                keeper,
                prior,
            })),
            Err(e) => {
                let _ended = end_lease(queue.as_ref(), &lease, prior).await;
                Err(e)
            }
        }
    }

    /// Returns the keeper the holder checks before each save. Read only.
    pub(crate) fn keeper(&self) -> LeaseKeeper {
        self.keeper.clone()
    }

    /// Stops renewing and ends the lease as `prior` left the job. Output:
    /// `Ok`, also for a lease already lost, or the queue error.
    pub(crate) async fn release(self) -> Result<(), CoreError> {
        self.keeper.stop();
        let lease = self.keeper.lease();
        match end_lease(self.queue.as_ref(), lease, self.prior).await {
            Err(CoreError::Conflict { .. } | CoreError::NotFound(_)) => Ok(()),
            ended => ended,
        }
    }
}

/// Leases run `run_id`'s job on `queue`, if any, for `lease_ms`,
/// ending it as `Held` does. Output: `Some` lease, `Some(None)`
/// without a queue, `None` while another holder's lease is live, or
/// `Config` naming `owner` for a queue that cannot lease it.
pub(crate) async fn try_lease(
    owner: &str,
    queue: Option<&Arc<dyn JobQueue>>,
    run_id: RunId,
    lease_ms: i64,
    io: Arc<dyn AgentIo>,
) -> Result<Option<Option<Held>>, KitError> {
    let Some(queue) = queue else {
        return Ok(Some(None));
    };
    match Held::take(queue.clone(), run_id, lease_ms, io).await {
        Ok(held) => Ok(held.map(Some)),
        Err(e) => Err(KitError::config(
            owner,
            format!("run {run_id} cannot be leased: {e}"),
        )),
    }
}

/// Leases run `run_id` as `try_lease` does. Output: the lease, `None`
/// without a queue, or `Config` while another holder's lease is live,
/// naming about how long it has left.
pub(crate) async fn lease(
    owner: &str,
    queue: Option<&Arc<dyn JobQueue>>,
    run_id: RunId,
    lease_ms: i64,
    io: Arc<dyn AgentIo>,
) -> Result<Option<Held>, KitError> {
    if let Some(held) = try_lease(owner, queue, run_id, lease_ms, io).await? {
        return Ok(held);
    }
    let queue = queue.expect("only a job queue refuses a lease");
    Err(held_elsewhere(owner, queue.as_ref(), run_id).await)
}

/// Records once what run `run_id` owed, `owed`, on `ledger` when `e` says
/// another holder took the run before its step was saved, as
/// `settle_lost` does. Output: `LeaseLost` naming what the ledger
/// refused, or `e` unchanged otherwise.
pub(crate) async fn settle_if_lost(
    run_id: RunId,
    ledger: &dyn UsageLedger,
    owed: Vec<OwedEntry>,
    e: KitError,
) -> KitError {
    match lost_conflict(e) {
        Ok(source) => KitError::LeaseLost {
            run_id,
            unsettled: settle_lost(run_id, ledger, owed).await,
            source,
        },
        Err(e) => e,
    }
}

/// Splits the store conflict out of `e`, at any wrapping depth. Output:
/// the conflict, or `e` unchanged when it is not one.
fn lost_conflict(e: KitError) -> Result<CoreError, KitError> {
    match e {
        KitError::Store(c @ CoreError::Conflict { .. })
        | KitError::Graph(GraphError::Store(c @ CoreError::Conflict { .. }))
        | KitError::Agent(AgentError::Store(c @ CoreError::Conflict { .. })) => Ok(c),
        KitError::InRun { run_id, source } => {
            lost_conflict(*source).map_err(|source| KitError::InRun {
                run_id,
                source: Box::new(source),
            })
        }
        other => Err(other),
    }
}

tokio::task_local! {
    /// The lease of the run whose `leased` task is running, for member
    /// stores built before the run, which cannot be handed its keeper.
    static HELD: LeaseKeeper;
}

/// A checkpoint store that renews a run's lease, `keeper` or else that of
/// the run whose task calls it, before a save, which a lost lease refuses,
/// and before a prune or branch-write drop, which a lost lease skips: a
/// lost holder never saves or deletes what the next holder reads. Branch
/// writes and reads pass through, kept for the next holder.
pub(crate) struct LeasedStore {
    inner: Arc<dyn CheckpointStore>,
    keeper: Option<LeaseKeeper>,
}

impl LeasedStore {
    /// Renews the lease this store checks, if any. Output: `Ok` while it
    /// is held or there is none, or `Conflict` once it was lost.
    async fn check(&self) -> Result<(), CoreError> {
        let keeper = match &self.keeper {
            Some(keeper) => Some(keeper.clone()),
            None => HELD.try_with(LeaseKeeper::clone).ok(),
        };
        match keeper {
            Some(keeper) => keeper.check().await,
            None => Ok(()),
        }
    }
}

/// Returns `store` behind the lease of whichever run's task saves to it,
/// for a member's store, which is built once and saved to by every run
/// that calls the member. Output: the member's store.
pub(crate) fn held_store(store: Arc<dyn CheckpointStore>) -> Arc<dyn CheckpointStore> {
    Arc::new(LeasedStore {
        inner: store,
        keeper: None,
    })
}

/// Returns `store` behind `keeper`'s lease when there is one. Output: the
/// store a held run saves to.
pub(crate) fn kept_store(
    store: Arc<dyn CheckpointStore>,
    keeper: Option<LeaseKeeper>,
) -> Arc<dyn CheckpointStore> {
    match keeper {
        Some(keeper) => Arc::new(LeasedStore {
            inner: store,
            keeper: Some(keeper),
        }),
        None => store,
    }
}

#[async_trait]
impl CheckpointStore for LeasedStore {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.check().await?;
        self.inner.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.latest(run_id).await
    }

    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.inner.history(run_id).await
    }

    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.at(run_id, step).await
    }

    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        if self.check().await.is_err() {
            return Ok(0);
        }
        self.inner.prune(run_id, keep_last).await
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.inner.save_branch(run_id, step, write).await
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.inner.branch_writes(run_id, step).await
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        if self.check().await.is_err() {
            return Ok(0);
        }
        self.inner.drop_branch_writes(run_id, below).await
    }

    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        self.inner.link_fork(link).await
    }

    async fn adopt_child(
        &self,
        parent: RunId,
        key: Option<&str>,
        child: RunId,
    ) -> Result<(), CoreError> {
        self.inner.adopt_child(parent, key, child).await
    }

    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        self.inner.forks(parent).await
    }
}

/// Refuses `owner` run `run_id`, which another worker leases on `queue`,
/// naming about how long that lease has left on the queue's clock, or
/// the default length when the queue cannot tell, since a killed process
/// holds the run until then. Output: the `Config` error.
pub(crate) async fn held_elsewhere(owner: &str, queue: &dyn JobQueue, run_id: RunId) -> KitError {
    let message = match queue.lease_left_ms(run_id).await {
        Ok(Some(left_ms)) => {
            let secs = left_ms.max(0).saturating_add(999) / 1_000;
            format!(
                "run {run_id} is held by another worker; its lease ends in about {secs} s, \
                 and a killed process holds the run until then; wait and retry"
            )
        }
        Ok(None) => format!(
            "run {run_id} is held by another worker until its holder's lease ends \
             ({} s by default, 300 s for a host worker); wait and retry",
            crate::graph::DEFAULT_LEASE_MS / 1_000
        ),
        Err(e) => return KitError::in_run(run_id, e.into()),
    };
    KitError::config(owner, message)
}

/// Ends `lease` with its job as `prior` left it: ended or failed as it
/// was, due when it was, due at the end of an expired lease it took over,
/// a time on the queue's own clock. Output: the queue error.
async fn end_lease(
    queue: &dyn JobQueue,
    lease: &troupekit_core::store::Lease,
    prior: Option<JobState>,
) -> Result<(), CoreError> {
    match prior {
        None | Some(JobState::Done) => queue.complete(lease).await,
        Some(JobState::Failed { error }) => queue.fail(lease, &error).await,
        Some(JobState::Pending { due_ms }) => queue.reschedule(lease, due_ms).await,
        Some(JobState::Leased { until_ms, .. }) => queue.reschedule(lease, until_ms).await,
    }
}

/// Spawns `work` in the current trace scope. Output: its handle.
fn spawn_scoped<T: Send + 'static>(
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> JoinHandle<T> {
    match troupekit_trace::current() {
        Some(scope) => tokio::spawn(scope.in_scope(work)),
        None => tokio::spawn(work),
    }
}

/// Runs `work` while `held`, run `run_id`'s lease if any, is kept: on a
/// task of its own that is never aborted, then ends the lease once `work`
/// ended, a panic included. Called inside `detached`, so the lease ends
/// also after the caller drops. Output: `work`'s result, or the lease's
/// end error after a `work` that succeeded.
pub(crate) async fn leased<T: Send + 'static>(
    run_id: RunId,
    held: Option<Held>,
    work: impl std::future::Future<Output = Result<T, KitError>> + Send + 'static,
) -> Result<T, KitError> {
    let Some(held) = held else {
        return work.await;
    };
    let ran = spawn_scoped(HELD.scope(held.keeper(), work)).await;
    let released = held.release().await;
    let result = match ran {
        Ok(result) => result,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(_) => Err(KitError::Cancelled { run_id }),
    };
    match (result, released) {
        (Ok(_), Err(e)) => Err(KitError::in_run(run_id, e.into())),
        (result, _) => result,
    }
}

/// Runs `work` on its own task and waits for it. Dropping the returned
/// future sets `work`'s stop flag instead of dropping `work`, so a model
/// call in flight finishes and is billed before the run ends Cancelled.
/// The task holds `claim` until `work` ends, also after the caller drops,
/// and ends the caller's root span, if any, when `work` ends.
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
    let work = Box::pin(work(cancel.clone()));
    let root = take_root();
    let stop = cancel.clone();
    let task = spawn_scoped(async move {
        let _claim = claim;
        match root {
            Some(root) => root.close(run_id, &stop, work).await,
            None => work.await,
        }
    });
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
        self.0.abandon();
    }
}

impl<T> Drop for RunStream<T> {
    /// Cancels the run when the stream is dropped, so an unread stream
    /// stops calling the model after the step in flight, which is billed;
    /// `finish` guards its own future the same way. A no-op once it ended.
    fn drop(&mut self) {
        self.cancel.abandon();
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
    /// the agent's own `.events(..)` sink. Fails with `Config` when the
    /// capacity is out of range or the agent leads a team, whose runs are
    /// graph runs and would otherwise run the leader alone, else as `stream`.
    pub async fn stream_with(
        &self,
        input: impl Into<Input>,
        settings: StreamSettings,
    ) -> Result<RunStream, KitError> {
        let inner = &self.inner;
        if self.is_team() {
            let m = "stream is not built yet for a team agent; use run";
            return Err(KitError::config(&inner.persona.name, m));
        }
        settings.check(&inner.persona.name)?;
        let scope = inner.trace.scope();
        let mut span = open_root(
            inner.trace.traced.as_ref(),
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
        let (mut run, store, claim) = match in_trace(scope.clone(), span.instrument(setup)).await {
            Ok(ready) => ready,
            Err(err) => {
                span.fail("run did not start");
                span.record("reason", err.code());
                return Err(err);
            }
        };
        let run_id = run.run_id();
        span.record("run_id", run_id.to_string());
        let agent = self.clone();
        let cancel = Cancel::default();
        let stop = cancel.clone();
        let stop_seen = cancel.clone();
        let task = in_trace(scope, async move {
            let _claim = claim;
            let lessor = agent.clone();
            let work = Box::pin(
                lessor.with_lease(run_id, store, move |store, _| async move {
                    agent.finish(&io, &mut run, store.as_ref(), &stop).await
                }),
            );
            close_root(span, &stop_seen, work).await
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
        self.inner.io.as_ref()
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

    fn interactions(&self) -> Option<&dyn InteractionStore> {
        self.base.io().interactions()
    }

    fn response_cache(&self) -> Option<&dyn ResponseCache> {
        self.base.io().response_cache()
    }

    fn cache_embedder(&self) -> Option<&dyn Embedder> {
        self.base.io().cache_embedder()
    }

    fn cache_vectors(&self) -> Option<&dyn VectorStore> {
        self.base.io().cache_vectors()
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use troupekit_agent::SimpleIo;
    use troupekit_core::store::Lease;
    use troupekit_store_sqlite::SqliteStore;

    /// A store that counts the prunes and branch-write drops it was asked
    /// for and keeps nothing.
    #[derive(Default)]
    struct Cleanups(AtomicUsize);

    #[async_trait]
    impl CheckpointStore for Cleanups {
        async fn save(&self, _cp: Checkpoint) -> Result<(), CoreError> {
            Ok(())
        }

        async fn latest(&self, _run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
            Ok(None)
        }

        async fn prune(&self, _run_id: RunId, _keep_last: u64) -> Result<u64, CoreError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(1)
        }

        async fn drop_branch_writes(&self, _run_id: RunId, _below: u64) -> Result<u64, CoreError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(1)
        }
    }

    /// A leased store prunes and drops branch writes while its lease is
    /// held, and once another holder ended the lease skips both, deleting
    /// nothing, so a step already saved is not reported lost.
    #[tokio::test]
    async fn a_leased_store_that_lost_its_lease_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteStore::open(dir.path().join("runs.db")).await.unwrap());
        let run_id = RunId::new();
        let (lease, prior) = db.claim(run_id, 60_000).await.unwrap().unwrap();
        assert_eq!(prior, None);
        let queue: Arc<dyn JobQueue> = db.clone();
        let keeper = LeaseKeeper::start(queue, lease.clone(), 60_000)
            .await
            .unwrap();
        let cleanups = Arc::new(Cleanups::default());
        let store = kept_store(cleanups.clone(), Some(keeper));
        assert_eq!(store.prune(run_id, 1).await.unwrap(), 1);
        assert_eq!(store.drop_branch_writes(run_id, 1).await.unwrap(), 1);
        assert_eq!(cleanups.0.load(Ordering::SeqCst), 2);
        db.complete(&lease).await.unwrap();
        assert_eq!(store.prune(run_id, 1).await.unwrap(), 0);
        assert_eq!(store.drop_branch_writes(run_id, 1).await.unwrap(), 0);
        assert_eq!(
            cleanups.0.load(Ordering::SeqCst),
            2,
            "a lost holder deleted data"
        );
    }

    struct FixedClock(i64);

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    /// A queue whose claim reports an expired lease it took over, and
    /// that records the due time of the reschedule ending it.
    struct TakenOver {
        until_ms: i64,
        rescheduled: Mutex<Option<i64>>,
    }

    #[async_trait]
    impl JobQueue for TakenOver {
        async fn enqueue(&self, _run_id: RunId, _due_ms: i64) -> Result<(), CoreError> {
            Ok(())
        }

        async fn claim_due(&self, _limit: usize, _lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
            Ok(Vec::new())
        }

        async fn complete(&self, _lease: &Lease) -> Result<(), CoreError> {
            Ok(())
        }

        async fn fail(&self, _lease: &Lease, _error: &str) -> Result<(), CoreError> {
            Ok(())
        }

        async fn reschedule(&self, _lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
            *self.rescheduled.lock().unwrap() = Some(due_ms);
            Ok(())
        }

        async fn retry(&self, _lease: &Lease, _due_ms: i64) -> Result<(), CoreError> {
            Ok(())
        }

        async fn claim(
            &self,
            run_id: RunId,
            _lease_ms: i64,
        ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
            let lease = Lease {
                run_id,
                token: 2,
                attempts: 1,
            };
            let prior = JobState::Leased {
                token: 1,
                until_ms: self.until_ms,
                next_due_ms: None,
            };
            Ok(Some((lease, Some(prior))))
        }

        fn renews(&self) -> bool {
            true
        }

        async fn renew(&self, _lease: &Lease, _lease_ms: i64) -> Result<(), CoreError> {
            Ok(())
        }
    }

    /// Releasing a lease taken over from an expired holder reschedules the
    /// job at that lease's end on the queue's clock, never at the kit's
    /// clock, which may differ from it.
    #[tokio::test]
    async fn a_taken_over_lease_is_rescheduled_on_the_queue_clock() {
        let queue = Arc::new(TakenOver {
            until_ms: 1_000,
            rescheduled: Mutex::new(None),
        });
        let mut simple = SimpleIo::new(ToolRegistry::new());
        simple.clock = Arc::new(FixedClock(9_000_000_000));
        let io: Arc<dyn AgentIo> = Arc::new(simple);
        let held = Held::take(queue.clone(), RunId::new(), 60_000, io)
            .await
            .unwrap()
            .unwrap();
        held.release().await.unwrap();
        assert_eq!(*queue.rescheduled.lock().unwrap(), Some(1_000));
    }
}
