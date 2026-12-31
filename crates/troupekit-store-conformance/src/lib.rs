//! One conformance suite for every troupekit store backend. A backend's
//! test file implements `StoreFactory` and calls `run`; each case opens a
//! fresh, empty store, runs against the real database through the store
//! traits only, and runs only where the factory declares its capability.
//!
//! A store that keeps branch writes is held to every `u32` branch index:
//! each comes back unchanged and lowest first.

use async_trait::async_trait;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::store::{
    BlobStore, CheckpointStore, JobQueue, KeywordStore, MemoryLog, UsageLedger, VectorStore,
};

mod blobs;
mod checkpoints;
mod ledger;
mod memory;
mod processes;
mod queue;
mod vectors;

pub use processes::{ROLE_CLAIM, ROLE_RECORD, serve_peer};

/// The time every store opened for a case starts at, in Unix milliseconds.
/// Cases compute due times and expiries from it and `Opened::advance`.
pub const START_MS: i64 = 1_700_000_000_000;

/// The vector length a factory opens its vector store with.
pub const DIMS: usize = 8;

/// The blob size a factory declaring `Cap::BlobCap` caps `put` at, in bytes.
pub const BLOB_CAP: u64 = 64 * 1024;

/// How long a hold lasts in a store opened by a factory declaring
/// `Cap::Holds`, in milliseconds: one hour, the stores' default.
pub const HOLD_MS: i64 = 3_600_000;

/// What a backend keeps. A case runs only when every capability it needs
/// is declared; a store whose trait default keeps nothing declares none.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Cap {
    Checkpoints,
    History,
    BranchWrites,
    Forks,
    Memory,
    Blobs,
    BlobCap,
    Queue,
    Ledger,
    Holds,
    Vectors,
    Keyword,
    Processes,
}

/// The stores one handle reaches. A slot is `None` when the backend does
/// not implement that trait; every handle of one `Opened` reaches the same
/// data. `keyword` searches the records upserted through `vectors`.
#[derive(Clone, Default)]
pub struct Stores {
    pub checkpoints: Option<Arc<dyn CheckpointStore>>,
    pub memory: Option<Arc<dyn MemoryLog>>,
    pub blobs: Option<Arc<dyn BlobStore>>,
    pub queue: Option<Arc<dyn JobQueue>>,
    pub ledger: Option<Arc<dyn UsageLedger>>,
    pub vectors: Option<Arc<dyn VectorStore>>,
    pub keyword: Option<Arc<dyn KeywordStore>>,
}

/// One fresh, empty store a case works on, with its own time.
#[async_trait]
pub trait Opened: Send + Sync {
    /// Opens another handle onto the same data, as a second host would:
    /// a new connection where the backend has connections. Output: the
    /// handle's stores, or the backend's error.
    async fn handle(&self) -> Result<Stores, CoreError>;

    /// Moves the store's time forward by `ms` milliseconds, for every
    /// handle. Input: a non-negative duration. Output: none.
    fn advance(&self, ms: i64);

    /// Returns the store's current time in Unix milliseconds, `START_MS`
    /// plus every `advance` so far.
    fn now_ms(&self) -> i64;

    /// Starts `count` processes that each open their own handle onto this
    /// store at `now_ms`, call `serve_peer(role, ..)` and print its lines;
    /// waits for all of them. A backend declaring `Cap::Processes`
    /// overrides it. Output: each peer's lines, or the error of a peer that
    /// failed. Default: `CoreError::Store`, the store lives in one process.
    async fn run_peers(&self, role: &str, count: usize) -> Result<Vec<Vec<String>>, CoreError> {
        let _ = (role, count);
        Err(CoreError::Store(
            "this backend has no peer processes".into(),
        ))
    }
}

/// Opens stores of one backend for the suite.
#[async_trait]
pub trait StoreFactory: Send + Sync {
    /// Returns the backend's name, printed in the report.
    fn name(&self) -> &str;

    /// Returns what the backend keeps; the suite skips every case that
    /// needs a capability not listed.
    fn caps(&self) -> BTreeSet<Cap>;

    /// Opens a fresh, empty store at `START_MS`, with vectors of `DIMS`
    /// and, under `Cap::BlobCap`, blobs capped at `BLOB_CAP`. Output: the
    /// store, or the backend's error.
    async fn open(&self) -> Result<Box<dyn Opened>, CoreError>;
}

/// Which cases to run: every case, or only the named ones.
#[derive(Clone, Debug, Default)]
pub struct Cases(Option<BTreeSet<String>>);

impl Cases {
    /// Selects every case. Output: the filter.
    pub fn all() -> Cases {
        Cases(None)
    }

    /// Selects only the cases named in `names`. Output: the filter.
    pub fn only(names: &[&str]) -> Cases {
        Cases(Some(names.iter().map(|n| (*n).to_string()).collect()))
    }

    fn admits(&self, name: &str) -> bool {
        self.0.as_ref().is_none_or(|names| names.contains(name))
    }
}

/// What one `run` did: the cases that passed, the ones skipped for a
/// missing capability, and each failed case with its message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub passed: Vec<&'static str>,
    pub skipped: Vec<&'static str>,
    pub failed: Vec<(&'static str, String)>,
}

impl Report {
    /// Fails the calling test unless at least one case ran, none failed
    /// and exactly `skipped` were skipped, so a capability a backend loses
    /// turns the run red. Input: the expected skipped names. Output: none;
    /// panics with every failure.
    pub fn assert_clean(&self, skipped: &[&str]) {
        let failures: Vec<String> = self
            .failed
            .iter()
            .map(|(name, why)| format!("{name}: {why}"))
            .collect();
        assert!(
            failures.is_empty(),
            "failed cases:\n{}",
            failures.join("\n")
        );
        assert!(!self.passed.is_empty(), "no case ran");
        assert_eq!(self.skipped, skipped, "skipped cases changed");
    }
}

/// The outcome of one case: Ok, or the reason it failed.
pub(crate) type Outcome = Result<(), String>;

/// A boxed case future borrowing its store.
pub(crate) type CaseFuture<'a> = Pin<Box<dyn Future<Output = Outcome> + Send + 'a>>;

/// One case: its name, the capabilities it needs and its body.
pub(crate) struct Case {
    pub(crate) name: &'static str,
    pub(crate) needs: &'static [Cap],
    pub(crate) body: for<'a> fn(&'a dyn Opened) -> CaseFuture<'a>,
}

/// Every case of the suite, in run order.
fn cases() -> Vec<Case> {
    let mut all = Vec::new();
    all.extend(checkpoints::cases());
    all.extend(memory::cases());
    all.extend(blobs::cases());
    all.extend(queue::cases());
    all.extend(ledger::cases());
    all.extend(vectors::cases());
    all.extend(processes::cases());
    assert!(all.iter().map(|c| c.name).collect::<BTreeSet<_>>().len() == all.len());
    all
}

#[expect(
    clippy::print_stdout,
    reason = "the test report names each skipped case on stdout"
)]
fn print_skipped(backend: &str, case: &str, needs: &[Cap]) {
    println!("{backend}: skipped {case} (needs {needs:?})");
}

/// Runs the admitted cases against `factory`, each on a fresh store, and
/// prints each skipped case by name. A failing case does not stop the
/// others. Input: the factory and the filter. Output: the report; call
/// `Report::assert_clean` on it.
pub async fn run(factory: &dyn StoreFactory, filter: Cases) -> Report {
    let caps = factory.caps();
    let mut report = Report::default();
    for case in cases().into_iter().filter(|c| filter.admits(c.name)) {
        if !case.needs.iter().all(|cap| caps.contains(cap)) {
            print_skipped(factory.name(), case.name, case.needs);
            report.skipped.push(case.name);
            continue;
        }
        let outcome = match factory.open().await {
            Ok(opened) => (case.body)(opened.as_ref()).await,
            Err(e) => Err(format!("open failed: {e}")),
        };
        match outcome {
            Ok(()) => report.passed.push(case.name),
            Err(why) => report.failed.push((case.name, why)),
        }
    }
    report
}

/// Returns `Err(message)` from the enclosing case when `cond` is false.
macro_rules! ensure {
    ($cond:expr_2021, $($why:tt)+) => {
        if let false = $cond {
            return Err(format!($($why)+));
        }
    };
}
pub(crate) use ensure;

/// Turns a store error into a case failure naming the call.
/// Input: the result and the call's name. Output: the value, or the failure.
pub(crate) fn ok<T>(result: Result<T, CoreError>, call: &str) -> Result<T, String> {
    result.map_err(|e| format!("{call} failed: {e}"))
}

/// Returns the slot a case needs, or a failure naming it, for a factory
/// that declares a capability but leaves its store out.
pub(crate) fn slot<T: ?Sized>(store: &Option<Arc<T>>, name: &str) -> Result<Arc<T>, String> {
    store
        .clone()
        .ok_or_else(|| format!("the factory declares {name} but its handle has none"))
}
