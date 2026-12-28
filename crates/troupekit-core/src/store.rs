use crate::error::CoreError;
use crate::event::Usage;
use crate::ids::RunId;
use crate::message::Message;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Saved state of a run after one step.
///
/// Steps start at 0 and rise by one per saved checkpoint. `state` is the
/// run's serialized state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub run_id: RunId,
    pub step: u64,
    pub state: Value,
}

/// Durable run snapshots.
///
/// [`save`](CheckpointStore::save) accepts only the next step and returns
/// [`CoreError::Conflict`] otherwise, so two workers can never both advance
/// the same run.
#[async_trait]
pub trait CheckpointStore: Send + Sync {
    /// Saves `cp` when its step is the next one for its run.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Conflict`] when `cp.step` is not the next step
    /// of the run; any other error is a backend failure.
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError>;
    /// Returns the highest saved checkpoint of `run_id`, or `None` for an
    /// unknown run.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError>;

    /// Returns the kept checkpoints of `run_id`, lowest step first.
    ///
    /// The default lists [`latest`](CheckpointStore::latest) as zero or one
    /// checkpoint, which is exact for a store that keeps only the latest
    /// step.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails; the default returns the
    /// error of `latest`.
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        Ok(self.latest(run_id).await?.into_iter().collect())
    }

    /// Returns the kept checkpoint of `run_id` at step `step`, or `None`
    /// when that step is not kept. The default searches `history`; a store
    /// that keeps many steps reads the one step instead.
    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        Ok(self
            .history(run_id)
            .await?
            .into_iter()
            .find(|cp| cp.step == step))
    }

    /// Deletes all but the `keep_last` highest steps of `run_id` and returns
    /// how many it deleted.
    ///
    /// The latest step is never deleted, so [`save`](CheckpointStore::save)
    /// keeps its next-step rule. The default deletes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Store`] when `keep_last` is 0. An override also
    /// returns an error when its backend fails.
    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        let _ = run_id;
        if keep_last == 0 {
            return Err(CoreError::Store(
                "prune keep_last must be at least 1".into(),
            ));
        }
        Ok(0)
    }

    /// Durably keeps the write of one finished branch of step `step` of
    /// `run_id`. Returns true when the write is durable. The default keeps
    /// whole steps only and returns false, so the engine knows the branch
    /// will run again after a crash.
    ///
    /// A store that keeps branch writes must accept every `u32` branch index
    /// and give it back unchanged: indexes from `1 << 31` up are the engine's
    /// own and belong to no branch.
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        let _ = (run_id, step, write);
        Ok(false)
    }

    /// Returns the kept branch writes of step `step` of `run_id`, lowest
    /// branch index first. The default keeps none and returns an empty
    /// list, so a resumed run runs every branch of the step again.
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        let _ = (run_id, step);
        Ok(Vec::new())
    }

    /// Deletes the kept branch writes of `run_id` at steps below `below` and
    /// returns how many it deleted. `save` and `prune` never delete a write,
    /// since a checkpoint can still carry an earlier step's writes; the caller
    /// passes the lowest step its saved run still reads. The default keeps none.
    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        let _ = (run_id, below);
        Ok(0)
    }

    /// Records that `link.child` was forked from `link.parent`.
    /// Returns true when the link is kept. The default keeps no lineage
    /// and returns false.
    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        let _ = link;
        Ok(false)
    }

    /// Binds run `child` to the owner of `parent` before `child`'s first
    /// read or write, so a child run never lands where its parent does not
    /// live. With `key` the engine derived `child` as
    /// `RunId::derived(parent, key)`. With no key `child` is a run id a
    /// checkpoint written before 0.5 kept, which the store cannot derive
    /// and so never trusts by its bytes. Idempotent. Returns
    /// `CoreError::Store` when a keyed `child` is not
    /// `RunId::derived(parent, key)`, when a keyless `child` has a derived
    /// id, or when `child` already belongs to another owner or exists
    /// without one. The default has no owners and does nothing, so a plain
    /// store resumes a pre-0.5 checkpoint unchanged.
    async fn adopt_child(
        &self,
        parent: RunId,
        key: Option<&str>,
        child: RunId,
    ) -> Result<(), CoreError> {
        let _ = (parent, key, child);
        Ok(())
    }

    /// Returns the kept fork links whose parent is `parent`.
    /// Children of children are not listed; walk them one level at a time.
    /// The default keeps none and returns an empty list.
    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        let _ = parent;
        Ok(Vec::new())
    }
}

/// The result of one finished parallel branch within one step: the branch
/// index, the node it worked on and its serialized post-work state.
/// A store that keeps branch writes lets a resumed run apply finished
/// branches instead of running them again.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchWrite {
    branch: u32,
    node: String,
    write: Value,
}

impl BranchWrite {
    /// Builds the write of branch index `branch` that worked on `node`
    /// with post-work state `write`.
    /// Returns the write.
    pub fn new(branch: u32, node: impl Into<String>, write: Value) -> Self {
        Self {
            branch,
            node: node.into(),
            write,
        }
    }

    /// Returns the branch index within its step.
    /// Indices below `1 << 31` follow the run's branch order at the start of
    /// the step, and a resumed run applies the write to the branch at this
    /// index. Indexes from `1 << 31` up are the engine's own and belong to no
    /// branch.
    pub fn branch(&self) -> u32 {
        self.branch
    }

    /// Returns the id of the node the branch worked on.
    /// A resumed run refuses the write when the branch at its index sits
    /// at another node.
    pub fn node(&self) -> &str {
        &self.node
    }

    /// Returns the branch's serialized post-work state.
    /// Its shape belongs to the engine that wrote it.
    /// The store keeps it as opaque JSON.
    pub fn write(&self) -> &Value {
        &self.write
    }
}

/// A lineage link: run `child` was forked from step `parent_step` of run
/// `parent`. The child holds a copy of that checkpoint, so pruning the
/// parent never breaks the child.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkLink {
    child: RunId,
    parent: RunId,
    parent_step: u64,
}

impl ForkLink {
    /// Builds the link from run `child` to step `parent_step` of `parent`.
    /// Returns the link.
    pub fn new(child: RunId, parent: RunId, parent_step: u64) -> Self {
        Self {
            child,
            parent,
            parent_step,
        }
    }

    /// Returns the forked run.
    /// It starts at step 0 with a copy of the parent checkpoint.
    /// Its id differs from the parent's.
    pub fn child(&self) -> RunId {
        self.child
    }

    /// Returns the run the fork was taken from.
    /// That run's checkpoints are never written by the fork.
    /// Lineage walks from child to parent.
    pub fn parent(&self) -> RunId {
        self.parent
    }

    /// Returns the parent step the fork copied.
    /// It names one checkpoint of the parent run.
    /// The fork's own steps restart at 0.
    pub fn parent_step(&self) -> u64 {
        self.parent_step
    }
}

/// Append-only message logs keyed by name.
#[async_trait]
pub trait MemoryLog: Send + Sync {
    async fn append(
        &self,
        log: &str,
        expected_len: u64,
        entries: Vec<Message>,
    ) -> Result<u64, CoreError>;
    async fn read(&self, log: &str) -> Result<Vec<Message>, CoreError>;
}

/// One embedded chunk stored in a [`VectorStore`].
///
/// Holds the id, the embedding, the source text and string metadata used
/// by [`Filter`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorRecord {
    pub id: String,
    pub vector: Vec<f32>,
    pub text: String,
    pub meta: BTreeMap<String, String>,
}

/// A search hit from a [`VectorStore`] or a [`KeywordStore`].
///
/// Carries the record's id, text and metadata plus its score; higher
/// scores are closer. A [`VectorStore`] scores by cosine similarity to the
/// query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scored {
    pub id: String,
    pub score: f32,
    pub text: String,
    pub meta: BTreeMap<String, String>,
}

/// Equality filter on record metadata.
///
/// Every key and value pair in the filter must match the record; an empty
/// filter matches every record.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Filter(pub BTreeMap<String, String>);

impl Filter {
    /// Returns true when every filter pair is present in `meta` with the
    /// same value.
    pub fn matches(&self, meta: &BTreeMap<String, String>) -> bool {
        self.0.iter().all(|(k, v)| meta.get(k) == Some(v))
    }
}

/// Object-safe vector index of a fixed dimension, so a store can be chosen
/// at runtime. `upsert` and `search` return `CoreError::DimensionMismatch`
/// for vectors whose length is not `dims`. `delete` removes the records
/// with the given ids, skips unknown ids and returns how many it removed;
/// the default removes nothing, so a store without it keeps every record.
#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Returns the vector length this index accepts.
    fn dims(&self) -> usize;
    /// Inserts `records`, replacing any record with the same id.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::DimensionMismatch`] when a record's vector
    /// length is not [`dims`](VectorStore::dims); any other error is a
    /// backend failure.
    async fn upsert(&self, records: Vec<VectorRecord>) -> Result<(), CoreError>;
    async fn search(
        &self,
        query: &[f32],
        k: usize,
        filter: &Filter,
    ) -> Result<Vec<Scored>, CoreError>;
    async fn delete(&self, ids: &[String]) -> Result<u64, CoreError> {
        let _ = ids;
        Ok(0)
    }
}

/// Object-safe keyword search over stored text, so a store can be chosen
/// at runtime.
#[async_trait]
pub trait KeywordStore: Send + Sync {
    async fn search_text(
        &self,
        query: &str,
        k: usize,
        filter: &Filter,
    ) -> Result<Vec<Scored>, CoreError>;
}

/// Byte storage by path, for attached files and media.
#[async_trait]
pub trait BlobStore: Send + Sync {
    /// Stores `bytes` at `path`, replacing any existing bytes there.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<(), CoreError>;
    /// Returns the bytes stored at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::NotFound`] for an unknown path; any other error
    /// is a backend failure.
    async fn get(&self, path: &str) -> Result<Vec<u8>, CoreError>;
}

/// Returns the cosine similarity of `a` and `b`.
///
/// The value lies in -1.0..=1.0, or is 0.0 when either vector is all
/// zeros.
///
/// # Panics
///
/// Panics when `a` and `b` differ in length; callers check dimensions
/// first.
///
/// # Examples
///
/// ```
/// use troupekit_core::store::cosine;
///
/// assert_eq!(cosine(&[1.0, 0.0], &[1.0, 0.0]), 1.0);
/// assert_eq!(cosine(&[1.0, 0.0], &[0.0, 0.0]), 0.0);
/// ```
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!(a.len(), b.len(), "cosine of unequal lengths");
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na * nb)
}

/// A claimed job from a [`JobQueue`].
///
/// Holds the run to step, the lease token that proves the claim and how
/// many times the job was claimed since it last completed or was
/// rescheduled. A token from an expired, re-claimed lease is stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub run_id: RunId,
    pub token: u64,
    pub attempts: u32,
}

/// Where one run's job stands.
///
/// `Pending` waits for `due_ms`; `Leased` is held until `until_ms`, with
/// `next_due_ms` from an enqueue during the lease; `Done` and `Failed` end
/// it until the next enqueue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    Pending {
        due_ms: i64,
    },
    Leased {
        token: u64,
        until_ms: i64,
        next_due_ms: Option<i64>,
    },
    Done,
    Failed {
        error: String,
    },
}

/// Jobs keyed by run, at most one live job per run.
///
/// [`claim_due`](JobQueue::claim_due) leases due jobs and expired leases,
/// earliest first; [`complete`](JobQueue::complete),
/// [`fail`](JobQueue::fail) and [`reschedule`](JobQueue::reschedule) end a
/// lease.
#[async_trait]
pub trait JobQueue: Send + Sync {
    /// Schedules the job of `run_id` to fall due at `due_ms`.
    ///
    /// A pending job keeps the earlier of its due time and `due_ms`; a
    /// leased job keeps the time to fall due again once its lease ends; a
    /// done or failed job, or a run with no job, becomes pending at
    /// `due_ms`.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError>;
    /// Leases at most `limit` due jobs and expired leases, earliest first,
    /// each for `lease_ms` milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError>;
    /// Ends `lease`: the job is done, unless an enqueue arrived during the
    /// lease, which makes it pending again at that time.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Conflict`] for a stale lease and
    /// [`CoreError::NotFound`] when the run has no job; any other error is a
    /// backend failure.
    async fn complete(&self, lease: &Lease) -> Result<(), CoreError>;
    /// Marks the job of `lease` failed with `error`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Conflict`] for a stale lease and
    /// [`CoreError::NotFound`] when the run has no job; any other error is a
    /// backend failure.
    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError>;
    /// Ends `lease` and schedules its job to fall due again at the earlier
    /// of `due_ms` and any time enqueued during the lease.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Conflict`] for a stale lease and
    /// [`CoreError::NotFound`] when the run has no job; any other error is a
    /// backend failure.
    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError>;
    /// Ends `lease` as `reschedule` does but keeps the job's attempt count,
    /// so the next claim's `attempts` counts this try too: a host retrying
    /// paid work that could not be saved bounds it across workers and
    /// restarts. Returns `Conflict` for a stale or ended lease.
    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError>;
    /// Leases the job of `run_id` now for `lease_ms`, due or not, so a
    /// change made between steps holds the run as a worker does. Returns
    /// the lease and the state it replaced (`None` for a run never
    /// enqueued), or `None` while an unexpired lease holds the job. An
    /// expired lease `claim` took on a run no worker queued reports what
    /// that lease replaced: the failure of a failed job or `Done` for a
    /// done job, which the new lease keeps, else `None`, so a holder that
    /// died never erases it. Ending a lease on a done job with `complete`
    /// leaves the job done.
    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError>;
    /// Reports whether `renew` works on this queue. A host fails a job it
    /// cannot keep leased instead of stepping it. Override it to return
    /// true together with `renew`. Read only.
    fn renews(&self) -> bool {
        false
    }

    /// Extends `lease` to end `lease_ms` from now, keeping its token, so
    /// a step longer than one lease keeps the run. Returns `Conflict` for
    /// a stale or ended lease, or `NotFound` once a private lease ended.
    /// The default returns `Store` naming the queue type, which hosts and
    /// kit graphs refuse at start.
    async fn renew(&self, lease: &Lease, lease_ms: i64) -> Result<(), CoreError> {
        let _ = (lease, lease_ms);
        Err(CoreError::Store(format!(
            "job queue {} does not renew leases",
            std::any::type_name::<Self>()
        )))
    }

    /// Returns the ms the live lease on run `run_id`'s job has left, on
    /// this queue's own clock, for a caller that `claim` refused; a renew
    /// resets it. `None` when no lease is live. The default `None` is for
    /// a queue that cannot tell. Read only.
    async fn lease_left_ms(&self, run_id: RunId) -> Result<Option<i64>, CoreError> {
        let _ = run_id;
        Ok(None)
    }
}

/// The shortest job lease, in ms, a kit graph, kit agent or host worker
/// takes: renewed every third of its length, a shorter lease leaves a
/// renew no time for its round trip. Fixed at 1_000. Each renew is cut after
/// a third of the lease, so a queue whose renew takes that long or longer
/// loses the lease at the first `check`, and a step that runs while renews
/// become that slow can be paid again. A renew that never answers uses up
/// that third, so an outage of silent renews can make a step be paid
/// again too: one longer than about a fifth of the lease, or of any length
/// when a good renew takes about a tenth of the lease or more. A time limit
/// in the queue does not lift this. Set the lease well over ten times the
/// slowest renew and five times the longest such outage.
pub const MIN_LEASE_MS: u64 = 1_000;

/// Checks that `lease_ms` is at least `MIN_LEASE_MS`, comparing without a
/// lossy cast. Output: `Ok`, or the text naming `lease_ms` and the floor,
/// for the caller's own error.
pub fn check_lease_ms(lease_ms: i64) -> Result<(), String> {
    let floor = i64::try_from(MIN_LEASE_MS).expect("the lease floor fits an i64");
    if lease_ms >= floor {
        return Ok(());
    }
    Err(format!(
        "lease_ms {lease_ms} is under the {MIN_LEASE_MS} ms floor (MIN_LEASE_MS); \
         set at least {MIN_LEASE_MS}"
    ))
}

/// Keeps a lease alive while its holder steps the run: `start` renews it
/// once, so a queue that cannot renew is refused before any step, then a
/// task renews it every third of `lease_ms`, sooner after a failed renew.
/// `check` renews it before a save. Every renew asks the queue at least
/// once, and one that fails or does not answer is tried again while nine
/// tenths of `lease_ms` have not passed, by the local clock, since the last
/// good one was asked. The lease is given up for good only when a `check`
/// fails or the queue answers `Conflict` or `NotFound`; until then the task
/// keeps asking. Clones share one keeper; dropping the last stops the
/// renewals, also on a panic.
#[derive(Clone)]
pub struct LeaseKeeper {
    kept: std::sync::Arc<Kept>,
}

struct Kept {
    term: std::sync::Arc<Term>,
    beat: tokio::task::AbortHandle,
}

struct Term {
    queue: std::sync::Arc<dyn JobQueue>,
    lease: Lease,
    lease_ms: i64,
    until: std::sync::Mutex<tokio::time::Instant>,
    lost: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    meanwhile: fn(&Term),
}

impl Term {
    fn length(lease_ms: i64) -> Duration {
        Duration::from_millis(u64::try_from(lease_ms).expect("a lease lasts some time"))
    }

    /// The local time to give up a lease renewed by a call made at `asked`:
    /// a tenth of its length before the queue can end it.
    fn end(asked: tokio::time::Instant, lease_ms: i64) -> tokio::time::Instant {
        let length = Term::length(lease_ms);
        asked + (length - length / 10)
    }

    /// Asks the queue at least once and retries until the local end.
    /// Output: `false` when no ask succeeded in that time, or once the lease
    /// is given up, then for every later call too. `ends` gives it up when
    /// the time is over, judged under the lock a success moves it with.
    async fn renew(&self, ends: bool) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let length = Term::length(self.lease_ms);
        let mut tried = false;
        while !self.lost.load(SeqCst) {
            #[cfg(test)]
            (self.meanwhile)(self);
            let asked = tokio::time::Instant::now();
            let until = {
                let until = self.until.lock().expect("no holder panics");
                if tried && asked >= *until {
                    if ends {
                        self.lost.store(true, SeqCst);
                    }
                    return false;
                }
                *until
            };
            let turn = asked + length / 3;
            let answer_by = if tried { until.min(turn) } else { turn };
            tried = true;
            let renew = self.queue.renew(&self.lease, self.lease_ms);
            match tokio::time::timeout_at(answer_by, renew).await {
                Ok(Ok(())) => {
                    let mut until = self.until.lock().expect("no holder panics");
                    *until = (*until).max(Term::end(asked, self.lease_ms));
                    return true;
                }
                Ok(Err(CoreError::Conflict { .. } | CoreError::NotFound(_))) => {
                    self.lost.store(true, SeqCst);
                }
                Ok(Err(_)) | Err(_) => {
                    let again = tokio::time::Instant::now() + length / 20;
                    tokio::time::sleep_until(until.min(again)).await;
                }
            }
        }
        false
    }
}

impl Drop for Kept {
    /// Stops the renewal task. Output: none.
    fn drop(&mut self) {
        self.beat.abort();
    }
}

impl LeaseKeeper {
    /// Renews `lease` on `queue` for `lease_ms` now and starts renewing it
    /// every third of `lease_ms`. Input: the queue, its lease and the
    /// lease length. Output: the keeper, or the first renew's error.
    pub async fn start(
        queue: std::sync::Arc<dyn JobQueue>,
        lease: Lease,
        lease_ms: i64,
    ) -> Result<LeaseKeeper, CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let asked = tokio::time::Instant::now();
        queue.renew(&lease, lease_ms).await?;
        let term = std::sync::Arc::new(Term {
            queue,
            lease,
            lease_ms,
            until: std::sync::Mutex::new(Term::end(asked, lease_ms)),
            lost: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            meanwhile: |_| {},
        });
        let every = Duration::from_millis(u64::try_from(lease_ms / 3).unwrap_or(0).max(1));
        let beat = tokio::spawn({
            let term = term.clone();
            async move {
                let mut pause = every;
                loop {
                    tokio::time::sleep(pause).await;
                    let renewed = term.renew(false).await;
                    if term.lost.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    pause = if renewed { every } else { every / 6 };
                }
            }
        })
        .abort_handle();
        Ok(LeaseKeeper {
            kept: std::sync::Arc::new(Kept { term, beat }),
        })
    }

    /// Renews the lease now, before its holder saves a step, waiting out a
    /// failing queue as long as the lease has time: up to nine tenths of
    /// `lease_ms` while no renew succeeds. Output: `Ok` while the lease is
    /// held, or `Conflict` once it was given up, so the step is not saved
    /// over a run another holder may step.
    pub async fn check(&self) -> Result<(), CoreError> {
        let term = &self.kept.term;
        if term.renew(true).await {
            return Ok(());
        }
        Err(CoreError::Conflict {
            expected: 0,
            actual: term.lease.token,
        })
    }

    /// Stops the renewals, before the holder ends the lease. Output: none.
    pub fn stop(&self) {
        self.kept.beat.abort();
    }

    /// Returns the kept lease. Read only.
    pub fn lease(&self) -> &Lease {
        &self.kept.term.lease
    }
}

/// A spend limit for one period, such as a goal's or a user's month.
/// `key` names the ledger total (for example `goal:42`); the ledger decides
/// what the period is. Amounts are millionths of a US dollar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeriodLimit {
    pub key: String,
    pub max_usd_micros: u64,
}

/// What [`UsageLedger::hold`] did with an amount.
///
/// `Held` names the hold to release; `Crossed` gives the index of the
/// first cap the amount would cross; `Unsupported` means the ledger keeps
/// no holds, so the caller has to hold the amount itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Held(u64),
    Crossed(usize),
    Unsupported,
}

/// The most characters a record-once op may hold: the `usage_op` CHECK
/// `length(op) BETWEEN 1 AND 512` of the SQLite and Postgres stores,
/// which count characters, not bytes.
pub const RECORD_OP_MAX_CHARS: usize = 512;

/// Checks that `op` is 1 to [`RECORD_OP_MAX_CHARS`] characters, the rule
/// every [`record_once`](UsageLedger::record_once) applies before it writes
/// anything.
///
/// # Errors
///
/// Returns [`CoreError::InvalidMessage`] naming the character count when
/// `op` is empty or longer than [`RECORD_OP_MAX_CHARS`] characters.
///
/// # Examples
///
/// ```
/// use troupekit_core::store::check_record_op;
///
/// assert!(check_record_op("ingest:1").is_ok());
/// assert!(check_record_op("").is_err());
/// ```
pub fn check_record_op(op: &str) -> Result<(), CoreError> {
    let chars = op.chars().count();
    if chars == 0 || chars > RECORD_OP_MAX_CHARS {
        return Err(CoreError::InvalidMessage(format!(
            "a record-once op is 1 to {RECORD_OP_MAX_CHARS} characters, got {chars}"
        )));
    }
    Ok(())
}

/// Returns a ledger id no earlier call in this process returned, from 1 up.
///
/// A ledger takes one when it is built and returns it from
/// [`UsageLedger::instance_id`].
///
/// # Examples
///
/// ```
/// use troupekit_core::store::next_ledger_id;
///
/// let first = next_ledger_id();
/// assert!(first >= 1);
/// assert!(next_ledger_id() > first);
/// ```
pub fn next_ledger_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Returns a random hold id in `1..=i64::MAX` from the OS random source,
/// so no caller can name the hold of another run by counting. A caller of
/// [`UsageLedger::hold_debt_once`] draws one before its first try.
///
/// # Panics
///
/// Panics when the OS random source fails.
///
/// # Examples
///
/// ```
/// use troupekit_core::store::random_hold_id;
///
/// let id = random_hold_id();
/// assert!(id >= 1 && i64::try_from(id).is_ok());
/// ```
pub fn random_hold_id() -> u64 {
    loop {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).expect("the OS random source works");
        let id = u64::from_be_bytes(bytes) >> 1;
        if id > 0 {
            return id;
        }
    }
}

/// Spend totals per key for the current period, kept by the host (for
/// example one row per goal and month). `period_total` returns millionths
/// of a US dollar spent so far; `record` adds one call's usage. A record
/// that would take any total of a key above `i64::MAX` returns
/// `CoreError::Store` and changes nothing: spend is never clamped. A
/// ledger shared by several processes overrides `hold`, `held`, `release`
/// and `record_held`, so a call's worst case is held where every process
/// sees it and its cost replaces the hold on each key in one write.
#[async_trait]
pub trait UsageLedger: Send + Sync {
    /// Returns the spend recorded under `key` for the current period, in
    /// millionths of a US dollar.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
    async fn period_total(&self, key: &str) -> Result<u64, CoreError>;
    /// Adds one call's `usage` under `key`.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError>;

    /// Returns an id no other ledger of this process ever had, or `None`.
    ///
    /// A ledger takes its id from [`next_ledger_id`] when it is built.
    /// Callers of one id wait for each other and share the holds and the
    /// unwritten spend this process keeps, such as a hold a panic keeps. So
    /// a clone of a ledger whose store keeps the holds takes an id of its
    /// own, and a clone of any other returns the same one.
    ///
    /// With `None` and a [`hold`](UsageLedger::hold) that answers
    /// [`Hold::Unsupported`], work that can cost money under `Limits.scope`
    /// or `Limits.user` is refused as a ledger error before it starts: a paid
    /// call, a tool that asks for held room, also one that costs nothing, or
    /// the build of an agent with knowledge. Under a route's
    /// `cloud_usd_per_day` such a ledger is not refused: the route still stops
    /// at its cap, but counts only the calls in flight on this ledger value.
    ///
    /// Holds kept in this process count per id. When ledgers of different ids
    /// or several processes write the same totals, only a store that keeps the
    /// holds stops them from passing a cap together.
    ///
    /// A wrapper that forwards this id forwards
    /// [`keeps_holds`](UsageLedger::keeps_holds) too, or tenants over it wait
    /// for each other and the spend of a route can stay unwritten. Defaults to
    /// `None`.
    fn instance_id(&self) -> Option<u64> {
        None
    }

    /// Returns whether [`hold`](UsageLedger::hold) keeps holds in the
    /// ledger's own store.
    ///
    /// Return `true` only when `hold` never answers [`Hold::Unsupported`]: an
    /// admission that gets that answer then fails.
    ///
    /// A scoping wrapper over such a ledger can take its own
    /// [`instance_id`](UsageLedger::instance_id), since the store counts
    /// the holds of every wrapper together. Defaults to `false`.
    fn keeps_holds(&self) -> bool {
        false
    }

    /// Returns how long one capped admission may wait on this ledger.
    ///
    /// The wait covers its turn behind other admissions on the ledger plus
    /// its `hold`, `held` and `period_total` calls. Past it the admission
    /// fails as a ledger error, holds nothing and no model call is made.
    /// Defaults to 30 seconds; a slow remote ledger may return more. A read
    /// that awaits needs a Tokio runtime with timers (`enable_time`).
    fn admission_timeout(&self) -> Duration {
        Duration::from_secs(30)
    }

    /// Checks `amount`, above zero, against each `(key, max)` cap and holds
    /// it when every cap fits.
    ///
    /// A cap fits when the period total plus the live holds on the key plus
    /// `amount` does not pass `max`. When every cap fits, `amount` is held
    /// once under each distinct key, in the same step. A call dropped before
    /// it returns, as past
    /// [`admission_timeout`](UsageLedger::admission_timeout), must leave no
    /// hold behind. Default: [`Hold::Unsupported`], which refuses work
    /// that can cost money under `Limits.scope` or `Limits.user` unless the
    /// ledger has an [`instance_id`](UsageLedger::instance_id).
    ///
    /// # Errors
    ///
    /// The default never fails. An override returns an error when its
    /// backend fails.
    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        let _ = (caps, amount);
        Ok(Hold::Unsupported)
    }

    /// Returns the sum of the live holds on `key`, in millionths of a US
    /// dollar.
    ///
    /// Default 0, for a ledger that keeps no holds.
    ///
    /// # Errors
    ///
    /// The default never fails. An override returns an error when its
    /// backend fails.
    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        let _ = key;
        Ok(0)
    }

    /// Ends the hold `id` that `hold` or `hold_debt` returned, so it no
    /// longer counts against any cap. A ledger that implements
    /// `record_held` keeps what the hold already recorded, so a later
    /// `record_held` for a key the hold recorded still does nothing. An
    /// unknown or expired id is a no-op. Default: a no-op.
    ///
    /// It must end in bounded time, by success or error: the trace of the
    /// call that took the hold stays open until it does. Set a limit on
    /// whatever it waits for. By default the SQLite store waits at most 5 s
    /// for a locked database. The Postgres store waits at most 10 s for a
    /// free pooled connection and 10 s to open one, and lets the server run
    /// each statement for at most 30 s. It drops a lost TCP connection after
    /// about 60 s by default. On macOS and Windows that covers only a lost
    /// connection with nothing left unacknowledged; with data still
    /// unacknowledged, no bound is promised there. A proxy or pooler that
    /// keeps the connection alive and never answers is not bounded.
    async fn release(&self, id: u64) -> Result<(), CoreError> {
        let _ = id;
        Ok(())
    }

    /// Ends the hold `id` as `release` does, only when it is live and every
    /// key it still holds passes `scope`, in one step with the key check.
    ///
    /// The keys checked are the keys left on the hold: a key a
    /// `record_held` already took off it is not checked. Returns whether
    /// the hold ended. An unknown, expired or released id, a hold with no
    /// key left, a debt hold taken by `hold_debt`, or a hold with any key
    /// outside `scope`, is a no-op that returns `Ok(false)`: a debt ends
    /// only by `record_held` or `record_once`. `scope` must depend on the
    /// key alone.
    ///
    /// # Errors
    ///
    /// The default always returns an error, because a ledger that keeps no
    /// record of a hold's keys cannot check them, and it never falls back
    /// to `release`. An override returns an error when its backend fails.
    async fn release_within(
        &self,
        id: u64,
        scope: &(dyn for<'a> Fn(&'a str) -> bool + Send + Sync),
    ) -> Result<bool, CoreError> {
        let _ = (id, scope);
        Err(CoreError::Store(
            "this ledger cannot check the keys of a hold".into(),
        ))
    }

    /// Records `usage` under `key` for the call hold `hold` covers, at
    /// most once.
    ///
    /// In one write it adds the usage and ends the hold on `key`, and does
    /// nothing when the hold, live, expired or released, no longer holds
    /// `key`, so a record repeated after a cancelled settle or a restored
    /// checkpoint never counts twice. A hold the ledger no longer knows
    /// records as [`record`](UsageLedger::record) does.
    /// Default: `record`, for a ledger that keeps no holds.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails; the default returns the
    /// error of `record`.
    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        let _ = hold;
        self.record(key, usage).await
    }

    /// Records `usage` under `key` for operation `op` at most once per
    /// `(op, key)`, keeping the op 30 days and at least its longest hold.
    /// The default falls back to `record`, so a repeat adds again: a ledger
    /// shared by several processes must override it, or an op settled by
    /// two of them counts twice and a run stops early, never late. A ledger
    /// whose `record` can commit and then return an error must override it
    /// too, or the retry of a write that landed counts it twice.
    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        check_record_op(op)?;
        self.record(key, usage).await
    }

    /// Holds `amount`, above zero, once under each distinct key with no
    /// expiry and no cap check, for spend already paid that `record` could
    /// not write, so the caps keep counting it until `record_held(key,
    /// usage, id)` records and ends it on each key, or `release(id)`. A
    /// settle that succeeded is never re-run: a retry counts once only
    /// while the store keeps the released hold (30 days on SQLite).
    /// Output: the hold id, or `None` for a ledger with no durable holds
    /// (the default).
    async fn hold_debt(&self, keys: &[&str], amount: u64) -> Result<Option<u64>, CoreError> {
        let _ = (keys, amount);
        Ok(None)
    }

    /// [`hold_debt`](Self::hold_debt) under `id`, at most once: the caller
    /// draws `id` with [`random_hold_id`] before its first try and uses it
    /// again for every repeat. A repeat with the same id, keys and amount
    /// returns the same id and holds nothing more.
    /// The default falls back to `hold_debt` and ignores `id`, so a repeat
    /// holds again: a ledger whose write can commit and still return an
    /// error must override it, or the retry of a write that landed holds
    /// the debt twice.
    /// Output: the id the debt is held under, or `None` for a ledger with
    /// no durable holds.
    ///
    /// The keys a repeat is compared with are those still on the debt, so
    /// once `record_held` took a key off, a repeat that names it is refused
    /// while the other keys stay held: a refusal does not mean that nothing
    /// is held. SQLite and Postgres know an ended id for 30 days; after
    /// their sweep a repeat of it holds the amount again.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails. A ledger that overrides
    /// this also returns one for an id outside `1..=i64::MAX`, and for an
    /// id taken by anything but a live debt with these keys and amount.
    async fn hold_debt_once(
        &self,
        id: u64,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, CoreError> {
        let _ = id;
        self.hold_debt(keys, amount).await
    }

    /// Opts into retrying knowledge payments after errors or cancellation.
    /// Return true only when `record_once` deduplicates by operation and key,
    /// `hold_debt_once` deduplicates by id or keeps no holds, and `release`
    /// is idempotent. Keep these guarantees for at least 30 days.
    fn supports_ingest_replay(&self) -> bool {
        false
    }

    /// True only if `record_held` counts a key at most once per hold id
    /// while the ledger keeps the hold, live, ended or released, for at
    /// least 30 days after it ends. The default false means a member's
    /// handed debt is recorded only by its caller.
    fn records_held_once(&self) -> bool {
        false
    }
}

/// Names one ledger object by its address, so a caller run and a member
/// run can tell whether they write the same ledger. Only equality means
/// anything, and only while both ledgers live; two zero-sized ledgers of
/// one type compare equal. Build it with `LedgerId::of`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LedgerId(usize);

impl LedgerId {
    /// Returns the id of `ledger`, the address of the object behind it.
    /// The same object behind any wrapper that forwards the reference
    /// gives the same id.
    pub fn of(ledger: &dyn UsageLedger) -> LedgerId {
        LedgerId(std::ptr::from_ref(ledger).cast::<()>() as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers each renew from a script told how many came before it.
    struct Scripted(AtomicUsize, Script);

    type Script = Box<dyn Fn(usize) -> Result<(), CoreError> + Send + Sync>;

    #[async_trait]
    impl JobQueue for Scripted {
        async fn enqueue(&self, _: RunId, _: i64) -> Result<(), CoreError> {
            unreachable!()
        }
        async fn claim_due(&self, _: usize, _: i64) -> Result<Vec<Lease>, CoreError> {
            unreachable!()
        }
        async fn complete(&self, _: &Lease) -> Result<(), CoreError> {
            unreachable!()
        }
        async fn fail(&self, _: &Lease, _: &str) -> Result<(), CoreError> {
            unreachable!()
        }
        async fn reschedule(&self, _: &Lease, _: i64) -> Result<(), CoreError> {
            unreachable!()
        }
        async fn retry(&self, _: &Lease, _: i64) -> Result<(), CoreError> {
            unreachable!()
        }
        async fn claim(
            &self,
            _: RunId,
            _: i64,
        ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
            unreachable!()
        }
        async fn renew(&self, _: &Lease, _: i64) -> Result<(), CoreError> {
            (self.1)(self.0.fetch_add(1, Ordering::SeqCst))
        }
    }

    /// Moves the deadline on, as another caller's successful renew does, at
    /// the second time this thread's caller is about to judge it.
    fn another_renews(term: &Term) {
        std::thread_local!(static TURN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
        if TURN.replace(TURN.get() + 1) == 1 {
            let end = Term::end(tokio::time::Instant::now(), term.lease_ms);
            *term.until.lock().unwrap() = end;
        }
    }

    #[tokio::test]
    async fn a_renew_of_another_caller_stops_a_check_from_giving_the_lease_up() {
        let queue = std::sync::Arc::new(Scripted(
            AtomicUsize::new(0),
            Box::new(|asked| match asked {
                0 => Err(CoreError::Store("renew refused".into())),
                _ => Ok(()),
            }),
        ));
        let lease = Lease {
            run_id: RunId::new(),
            token: 1,
            attempts: 1,
        };
        let term = Term {
            queue: queue.clone(),
            lease,
            lease_ms: 3_000,
            until: Mutex::new(tokio::time::Instant::now()),
            lost: Default::default(),
            meanwhile: another_renews,
        };
        let keeper = LeaseKeeper {
            kept: std::sync::Arc::new(Kept {
                term: std::sync::Arc::new(term),
                beat: tokio::spawn(async {}).abort_handle(),
            }),
        };
        assert!(
            keeper.check().await.is_ok(),
            "the renewed lease was given up"
        );
        assert_eq!(queue.0.load(Ordering::SeqCst), 2, "a yes needs the store");
    }

    #[tokio::test(start_paused = true)]
    async fn a_store_back_in_the_last_tenth_of_a_lease_keeps_it() {
        let begun = tokio::time::Instant::now();
        let length = Duration::from_millis(6_000);
        let back = begun + Duration::from_millis(5_500);
        let end = Mutex::new(begun + length);
        let queue = std::sync::Arc::new(Scripted(
            AtomicUsize::new(0),
            Box::new(move |asked| {
                let now = tokio::time::Instant::now();
                let mut end = end.lock().unwrap();
                if now >= *end {
                    return Err(CoreError::Conflict {
                        expected: 0,
                        actual: 1,
                    });
                }
                if asked > 0 && now < back {
                    return Err(CoreError::Store("the store is down".into()));
                }
                *end = now + length;
                Ok(())
            }),
        ));
        let lease = Lease {
            run_id: RunId::new(),
            token: 1,
            attempts: 1,
        };
        let keeper = LeaseKeeper::start(queue, lease, 6_000).await.unwrap();
        tokio::time::sleep_until(begun + Duration::from_millis(6_300)).await;
        assert!(keeper.check().await.is_ok(), "the lease ended unasked");
    }

    #[derive(Default)]
    struct LatestOnly(Mutex<Option<Checkpoint>>);

    #[async_trait]
    impl CheckpointStore for LatestOnly {
        async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
            *self.0.lock().unwrap() = Some(cp);
            Ok(())
        }

        async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .clone()
                .filter(|cp| cp.run_id == run_id))
        }
    }

    #[derive(Default)]
    struct Book(Mutex<u64>);

    #[async_trait]
    impl UsageLedger for Book {
        async fn period_total(&self, _key: &str) -> Result<u64, CoreError> {
            Ok(*self.0.lock().unwrap())
        }

        async fn record(&self, _key: &str, usage: Usage) -> Result<(), CoreError> {
            *self.0.lock().unwrap() += usage.cost_usd_micros;
            Ok(())
        }
    }

    #[test]
    fn ledger_id_tells_one_ledger_from_another() {
        let shared: std::sync::Arc<dyn UsageLedger> = std::sync::Arc::new(Book::default());
        let again = shared.clone();
        let other = Book::default();
        assert_eq!(LedgerId::of(shared.as_ref()), LedgerId::of(again.as_ref()));
        assert_ne!(LedgerId::of(shared.as_ref()), LedgerId::of(&other));
    }

    #[tokio::test]
    async fn store_without_branch_writes_reports_not_durable() {
        let store = LatestOnly::default();
        let run = RunId::new();
        let write = BranchWrite::new(1, "left", serde_json::json!({"at": "leave"}));
        assert_eq!(write.branch(), 1);
        assert_eq!(write.node(), "left");
        assert!(!store.save_branch(run, 3, write).await.unwrap());
        assert!(store.branch_writes(run, 3).await.unwrap().is_empty());
        let parent = RunId::new();
        let link = ForkLink::new(run, parent, 7);
        assert_eq!(
            (link.child(), link.parent(), link.parent_step()),
            (run, parent, 7)
        );
        assert!(!store.link_fork(link).await.unwrap());
        assert!(store.forks(parent).await.unwrap().is_empty());
    }
}

/// Where a recorded reply came from: the model, or the local response
/// cache without a model call. Serializes in snake case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplySource {
    Model,
    LocalCache,
}

/// One recorded model call of a run. `request` and `response` are the
/// provider-neutral request and reply as JSON, already redacted, so any
/// store keeps them without knowing their types. `seq` orders the calls
/// of one step; times are milliseconds since the Unix epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionRow {
    pub run_id: RunId,
    pub step: u64,
    pub seq: u64,
    pub persona: String,
    pub model: String,
    pub source: ReplySource,
    pub request: Value,
    pub response: Value,
    pub usage: Usage,
    pub started_ms: i64,
    pub finished_ms: i64,
}

/// One recorded tool call of a run: its arguments and its result, already
/// redacted. Times are milliseconds since the Unix epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolRow {
    pub run_id: RunId,
    pub step: u64,
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub result: String,
    pub is_error: bool,
    pub started_ms: i64,
    pub finished_ms: i64,
}

/// The record of every model and tool call of a run. `record_call` keeps the
/// first row for a run, step and seq and `record_tool` the first for a
/// run, step and call id; both return false for a later duplicate, so a
/// resumed step that records again changes nothing. Reads list rows in
/// step order, then seq or call id order; `delete_run` returns the rows
/// it removed.
#[async_trait]
pub trait InteractionStore: Send + Sync {
    async fn record_call(&self, row: InteractionRow) -> Result<bool, CoreError>;
    async fn record_tool(&self, row: ToolRow) -> Result<bool, CoreError>;
    async fn interactions(&self, run_id: RunId) -> Result<Vec<InteractionRow>, CoreError>;
    async fn tool_calls(&self, run_id: RunId) -> Result<Vec<ToolRow>, CoreError>;
    async fn delete_run(&self, run_id: RunId) -> Result<u64, CoreError>;
}

/// One stored reply of the local response cache. `key` is the canonical
/// request bytes and `hash` an index over them; a lookup compares `key`
/// byte for byte, so two keys with one hash never share a reply.
/// `expires_ms` is when the entry stops answering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub scope: String,
    pub hash: u64,
    pub key: Vec<u8>,
    pub reply: Value,
    pub expires_ms: i64,
}

/// Local response cache, partitioned by `scope`. `cached` returns the reply
/// stored under exactly `key` in `scope` while `now_ms` is before its
/// expiry; `cache` replaces any entry with the same scope and key;
/// `prune_cache` deletes every entry expired at `now_ms` and returns how many.
/// `take_expired` deletes at most `limit` entries expired at `now_ms`
/// whose key starts with `prefix`, oldest expiry first, and returns their
/// keys; the default deletes and returns none.
#[async_trait]
pub trait ResponseCache: Send + Sync {
    async fn cached(
        &self,
        scope: &str,
        hash: u64,
        key: &[u8],
        now_ms: i64,
    ) -> Result<Option<Value>, CoreError>;
    async fn cache(&self, entry: CacheEntry) -> Result<(), CoreError>;
    async fn prune_cache(&self, now_ms: i64) -> Result<u64, CoreError>;
    async fn take_expired(
        &self,
        now_ms: i64,
        prefix: &[u8],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, CoreError> {
        let _ = (now_ms, prefix, limit);
        Ok(Vec::new())
    }
}
