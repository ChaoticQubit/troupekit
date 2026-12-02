//! Troupekit is an open-source Rust framework for LLM agents that run inside
//! your own program. Write an agent as a Rust function with `#[agent]` or as a
//! persona TOML file, give it tools, memory and documents, and run it in graph
//! workflows that survive a restart. Guide: <https://troupekit.org/>.
//!
//! This is the entry crate. `use troupekit::prelude::*;` gives the `#[agent]`
//! and `#[tool]` macros and the `Agent` and `Graph` builders (feature `kit`,
//! on by default). `Troupe::builder()` wires the five stores, in memory by
//! default or in one SQLite file with `sqlite(path)`, or each in the
//! backend its own setter names, and hands out a `Runner` over them. The engines are re-exported as modules.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

pub use troupekit_agent as agent;
pub use troupekit_core as core;
pub use troupekit_graph as graph;
pub use troupekit_host as host;
#[cfg(feature = "kit")]
#[doc(hidden)]
pub use troupekit_kit::__private;
#[cfg(feature = "local")]
pub use troupekit_kit::LocalChoice;
#[cfg(feature = "kit")]
pub use troupekit_kit::{
    agent, prelude, tool, Agent, AsTool, BuiltAgent, BuiltGraph, Crew, Graph, GraphReport, Handoff,
    Input, IntoToolOutput, Json, KitError, Laws, Progress, RunOutcome, RunStream, Storage,
    StreamSettings, Task, Team, Tool, ToolContext, ToolOutput, MAX_PERSONA_BYTES,
    MAX_STEPS_PER_WINDOW, MIN_LEASE_MS,
};
#[cfg(feature = "knowledge")]
pub use troupekit_kit::{knowledge, AgentMemory, Knowledge};
#[cfg(feature = "local")]
pub use troupekit_local as local;
pub use troupekit_providers as providers;
pub use troupekit_tools as tools;
pub use troupekit_tools::JsonSchema;
pub use troupekit_trace as trace;

#[cfg(feature = "knowledge")]
pub use troupekit_context as context;
#[cfg(feature = "postgres")]
pub use troupekit_store_postgres::{
    PgStore, PgStoreBuilder, PgVectorSettings, PgVectors, Tls, VectorMode,
};
#[cfg(feature = "sqlite")]
pub use troupekit_store_sqlite::{Durability, SqliteStore, SqliteStoreBuilder};
#[cfg(feature = "knowledge")]
pub use troupekit_store_sqlite::{
    HnswParams, IndexKind, OpenReport, Quantization, SqliteVectors, VectorSettings,
};

use std::sync::Arc;
use troupekit_agent::InMemoryLedger;
use troupekit_core::clock::{Clock, SystemClock};
use troupekit_core::error::CoreError;
use troupekit_core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory};
use troupekit_core::store::{BlobStore, CheckpointStore, JobQueue, MemoryLog, UsageLedger};
use troupekit_graph::GraphIo;
use troupekit_host::{InMemQueue, Runner};

enum Store {
    Memory,
    #[cfg(feature = "sqlite")]
    Sqlite(Box<SqliteStoreBuilder>),
}

/// Settings for a `Troupe`. With no store chosen the five stores live in
/// memory and nothing survives a restart. `sqlite` and `sqlite_with` put
/// all five in one file. `checkpoints`, `memory`, `blobs`, `queue` and
/// `ledger` each place one store in any backend, such as a `PgStore`,
/// over whatever the shortcut chose. `clock` sets the job queue's time
/// source.
pub struct TroupeBuilder {
    store: Store,
    clock: Option<Arc<dyn Clock>>,
    slots: Slots,
}

/// The stores set one by one, each replacing the shortcut's store.
#[derive(Default)]
struct Slots {
    checkpoints: Option<Arc<dyn CheckpointStore>>,
    memory: Option<Arc<dyn MemoryLog>>,
    blobs: Option<Arc<dyn BlobStore>>,
    queue: Option<Arc<dyn JobQueue>>,
    ledger: Option<Arc<dyn UsageLedger>>,
}

impl TroupeBuilder {
    /// Keeps every store in one SQLite file at `path`, with every store
    /// setting at its default.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let troupe = troupekit::Troupe::builder().sqlite("app.db").build().await?;
    /// let checkpoints = troupe.checkpoints();
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "sqlite")]
    pub fn sqlite(self, path: impl AsRef<std::path::Path>) -> Self {
        self.sqlite_with(SqliteStore::builder(path))
    }

    /// Keeps every store in one SQLite file opened from `store`, so any
    /// store setting (durability, caps, busy timeout, key) applies.
    #[cfg(feature = "sqlite")]
    pub fn sqlite_with(mut self, store: SqliteStoreBuilder) -> Self {
        self.store = Store::Sqlite(Box::new(store));
        self
    }

    /// Keeps run checkpoints in `store`, whatever the shortcut chose.
    /// Input: the store. Output: the builder.
    pub fn checkpoints(mut self, store: Arc<dyn CheckpointStore>) -> Self {
        self.slots.checkpoints = Some(store);
        self
    }

    /// Keeps message logs in `store`, whatever the shortcut chose.
    /// Input: the store. Output: the builder.
    pub fn memory(mut self, store: Arc<dyn MemoryLog>) -> Self {
        self.slots.memory = Some(store);
        self
    }

    /// Keeps blobs in `store`, whatever the shortcut chose.
    /// Input: the store. Output: the builder.
    pub fn blobs(mut self, store: Arc<dyn BlobStore>) -> Self {
        self.slots.blobs = Some(store);
        self
    }

    /// Claims jobs from `queue`, whatever the shortcut chose. `clock` does
    /// not reach it: give the queue its clock before passing it.
    /// Input: the queue. Output: the builder.
    pub fn queue(mut self, queue: Arc<dyn JobQueue>) -> Self {
        self.slots.queue = Some(queue);
        self
    }

    /// Keeps usage totals in `ledger`, whatever the shortcut chose. Hosts
    /// that share one spend cap must share one ledger.
    /// Input: the ledger. Output: the builder.
    pub fn ledger(mut self, ledger: Arc<dyn UsageLedger>) -> Self {
        self.slots.ledger = Some(ledger);
        self
    }

    /// Sets the job queue's clock, in memory or SQLite. It replaces the
    /// clock of a builder given to `sqlite_with`, and does not reach a
    /// queue given to `queue`. Use the clock of the runner's io.
    /// Input: the clock. Output: the builder.
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Opens the chosen stores. Needs a tokio runtime for SQLite.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Store`] when the SQLite file cannot be created,
    /// is foreign or newer, or a store setting is out of range. The
    /// in-memory stores never fail.
    pub async fn build(self) -> Result<Troupe, CoreError> {
        let slots = self.slots;
        let base = match self.store {
            Store::Memory => {
                let clock = self.clock.unwrap_or_else(|| Arc::new(SystemClock));
                Troupe {
                    checkpoints: Arc::new(InMemCheckpoints::default()),
                    memory: Arc::new(InMemMemory::default()),
                    blobs: Arc::new(InMemBlobs::default()),
                    queue: Arc::new(InMemQueue::new(clock)),
                    ledger: Arc::new(InMemoryLedger::default()),
                }
            }
            #[cfg(feature = "sqlite")]
            Store::Sqlite(builder) => {
                let builder = match self.clock {
                    Some(clock) => builder.clock(clock),
                    None => *builder,
                };
                let store = Arc::new(builder.open().await?);
                Troupe {
                    checkpoints: store.clone(),
                    memory: store.clone(),
                    blobs: store.clone(),
                    queue: store.clone(),
                    ledger: store,
                }
            }
        };
        Ok(Troupe {
            checkpoints: slots.checkpoints.unwrap_or(base.checkpoints),
            memory: slots.memory.unwrap_or(base.memory),
            blobs: slots.blobs.unwrap_or(base.blobs),
            queue: slots.queue.unwrap_or(base.queue),
            ledger: slots.ledger.unwrap_or(base.ledger),
        })
    }
}

/// The five stores of one Troupekit host, shared by every runner built
/// from it.
///
/// Cheap to clone. Build it with [`Troupe::builder`].
///
/// # Examples
///
/// ```
/// # #[tokio::main]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let troupe = troupekit::Troupe::builder().build().await?;
/// let queue = troupe.queue();
/// let ledger = troupe.ledger();
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Troupe {
    checkpoints: Arc<dyn CheckpointStore>,
    memory: Arc<dyn MemoryLog>,
    blobs: Arc<dyn BlobStore>,
    queue: Arc<dyn JobQueue>,
    ledger: Arc<dyn UsageLedger>,
}

impl Troupe {
    /// Starts a builder with in-memory stores and the system clock.
    ///
    /// Nothing opens until [`TroupeBuilder::build`].
    pub fn builder() -> TroupeBuilder {
        TroupeBuilder {
            store: Store::Memory,
            clock: None,
            slots: Slots::default(),
        }
    }

    /// Returns the checkpoint store runs are saved to.
    pub fn checkpoints(&self) -> Arc<dyn CheckpointStore> {
        self.checkpoints.clone()
    }

    /// Returns the message log store.
    pub fn memory(&self) -> Arc<dyn MemoryLog> {
        self.memory.clone()
    }

    /// Returns the blob store.
    pub fn blobs(&self) -> Arc<dyn BlobStore> {
        self.blobs.clone()
    }

    /// Returns the job queue runners claim work from.
    pub fn queue(&self) -> Arc<dyn JobQueue> {
        self.queue.clone()
    }

    /// Returns the usage ledger. The runner does not plug it in: set
    /// `io.ledger = troupe.ledger()` on the `SimpleIo` given to the runner,
    /// or spend totals stay in memory and reset on restart.
    pub fn ledger(&self) -> Arc<dyn UsageLedger> {
        self.ledger.clone()
    }

    /// Builds a runner with the default lease over this troupe's queue and
    /// checkpoints, using `io`.
    ///
    /// Call it again for another worker on the same stores.
    pub fn runner(&self, io: Arc<dyn GraphIo>) -> Runner {
        Runner::new(self.queue.clone(), self.checkpoints.clone(), io)
    }
}
