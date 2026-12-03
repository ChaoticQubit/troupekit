use crate::error::CoreError;
use crate::event::Usage;
use crate::ids::RunId;
use crate::message::Message;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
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
}

/// Append-only message logs keyed by name.
#[async_trait]
pub trait MemoryLog: Send + Sync {
    /// Appends `entries` to `log` when it still has `expected_len` entries
    /// and returns the new length.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Conflict`] when the log does not hold
    /// `expected_len` entries; any other error is a backend failure.
    async fn append(
        &self,
        log: &str,
        expected_len: u64,
        entries: Vec<Message>,
    ) -> Result<u64, CoreError>;
    /// Returns every entry of `log` in append order.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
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
/// at runtime.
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
    /// Returns at most `k` records matching `filter`, closest to `query`
    /// first.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::DimensionMismatch`] when `query`'s length is not
    /// [`dims`](VectorStore::dims); any other error is a backend failure.
    async fn search(
        &self,
        query: &[f32],
        k: usize,
        filter: &Filter,
    ) -> Result<Vec<Scored>, CoreError>;
}

/// Object-safe keyword search over stored text, so a store can be chosen
/// at runtime.
#[async_trait]
pub trait KeywordStore: Send + Sync {
    /// Ranks records by BM25, higher scores first, keeps only records whose
    /// meta matches `filter` and returns at most `k` hits.
    ///
    /// Query text is plain words, never a query language.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend fails.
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

/// Spend totals per key for the current period, kept by the host, for
/// example one row per goal and month.
///
/// [`period_total`](UsageLedger::period_total) returns millionths of a US
/// dollar spent so far; [`record`](UsageLedger::record) adds one call's
/// usage. A ledger shared by several processes overrides
/// [`hold`](UsageLedger::hold), [`held`](UsageLedger::held),
/// [`release`](UsageLedger::release) and
/// [`record_held`](UsageLedger::record_held), so a call's worst case is held
/// where every process sees it and its cost replaces the hold on each key
/// in one write.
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
    /// hold behind. Default: [`Hold::Unsupported`].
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

    /// Ends the hold `id` that [`hold`](UsageLedger::hold) returned, so it
    /// no longer counts against any cap.
    ///
    /// A ledger that implements [`record_held`](UsageLedger::record_held)
    /// keeps what the hold already recorded, so a later `record_held` for a
    /// key the hold recorded still does nothing. An unknown or expired id is
    /// a no-op. Default: a no-op.
    ///
    /// # Errors
    ///
    /// The default never fails. An override returns an error when its
    /// backend fails.
    async fn release(&self, id: u64) -> Result<(), CoreError> {
        let _ = id;
        Ok(())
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

    /// Records `usage` under `key` for the operation `op` names, at most
    /// once per `(op, key)`.
    ///
    /// A repeat, such as a record retried after a failed checkpoint save
    /// restored older state, adds nothing. A ledger keeps an op for at least
    /// 30 days and at least its longest hold. Default: falls back to
    /// [`record`](UsageLedger::record), so a ledger that does not override
    /// it gets no record-once protection and a repeat adds again.
    ///
    /// # Errors
    ///
    /// An override returns [`CoreError::InvalidMessage`] from
    /// [`check_record_op`] for an op outside 1 to [`RECORD_OP_MAX_CHARS`]
    /// characters, and an error when its backend fails. The default returns
    /// the error of `record` and does not check `op`.
    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        let _ = op;
        self.record(key, usage).await
    }
}
