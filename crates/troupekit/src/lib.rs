//! Troupekit is an open-source Rust framework for LLM agents that run inside
//! your own program. Write an agent as a Rust function with `#[agent]` or as a
//! persona TOML file, give it tools, memory and documents, and run it in graph
//! workflows that survive a restart. Guide: <https://troupekit.org/>.
//!
//! This is the entry crate and the one most programs depend on.
//! `use troupekit::prelude::*;` gives the `#[agent]` and `#[tool]` macros and
//! the [`Agent`] and [`Graph`] builders. [`Troupe::builder`] wires the five
//! stores, in memory by default or in one SQLite file with
//! [`TroupeBuilder::sqlite`], and hands out a [`host::Runner`] over them. The
//! engine crates are re-exported as modules ([`agent`](mod@agent), [`core`], [`graph`],
//! [`host`], [`providers`], [`tools`], [`trace`]) for programs that need
//! more than the builders.
//!
//! # Features
//!
//! - `kit` (default): the builders, macros and prelude from `troupekit-kit`.
//! - `sqlite` (default): [`SqliteStore`] and the SQLite-backed [`Troupe`].
//! - `reqwest` (default): the HTTP transport for cloud models.
//! - `knowledge`: agent memory, document search, the `context` module and
//!   the SQLite vector store.
//! - `sqlcipher`: an encrypted SQLite file, with SQLCipher and OpenSSL
//!   vendored; `sqlcipher-system` links the system crypto library instead.
//! - `local`: on-device models, the `local` module and `LocalChoice`;
//!   `llama` adds the llama.cpp backend and compiles C++ code.
//!
//! # Examples
//!
//! An agent written as a function. The doc comment is its instructions.
//!
//! ```no_run
//! use troupekit::prelude::*;
//!
//! /// Greet the user by name.
//! #[agent(model = "openai/gpt-6-luna")]
//! fn greeter() {}
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), KitError> {
//! println!("{}", greeter().run("I am Ada").await?);
//! # Ok(())
//! # }
//! ```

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
    Agent, AsTool, BuiltAgent, BuiltGraph, Graph, GraphReport, Input, IntoToolOutput, Json,
    KitError, Laws, MAX_PERSONA_BYTES, MAX_STEPS_PER_WINDOW, Progress, RunOutcome, RunStream,
    Storage, StreamSettings, Tool, ToolContext, ToolOutput, agent, prelude, tool,
};
#[cfg(feature = "knowledge")]
pub use troupekit_kit::{AgentMemory, Knowledge, knowledge};
#[cfg(feature = "local")]
pub use troupekit_local as local;
pub use troupekit_providers as providers;
pub use troupekit_tools as tools;
pub use troupekit_trace as trace;

#[cfg(feature = "knowledge")]
pub use troupekit_context as context;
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

/// Builder for a [`Troupe`].
///
/// With no store chosen the five stores live in memory and nothing survives
/// a restart. [`sqlite`](Self::sqlite) and [`sqlite_with`](Self::sqlite_with)
/// put all five in one file. [`clock`](Self::clock) sets the job queue's time
/// source.
pub struct TroupeBuilder {
    store: Store,
    clock: Option<Arc<dyn Clock>>,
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

    /// Sets the job queue's clock, in memory or SQLite.
    ///
    /// It replaces the clock of a builder given to
    /// [`sqlite_with`](Self::sqlite_with). Use the clock of the runner's io.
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
        match self.store {
            Store::Memory => {
                let clock = self.clock.unwrap_or_else(|| Arc::new(SystemClock));
                Ok(Troupe {
                    checkpoints: Arc::new(InMemCheckpoints::default()),
                    memory: Arc::new(InMemMemory::default()),
                    blobs: Arc::new(InMemBlobs::default()),
                    queue: Arc::new(InMemQueue::new(clock)),
                    ledger: Arc::new(InMemoryLedger::default()),
                })
            }
            #[cfg(feature = "sqlite")]
            Store::Sqlite(builder) => {
                let builder = match self.clock {
                    Some(clock) => builder.clock(clock),
                    None => *builder,
                };
                let store = Arc::new(builder.open().await?);
                Ok(Troupe {
                    checkpoints: store.clone(),
                    memory: store.clone(),
                    blobs: store.clone(),
                    queue: store.clone(),
                    ledger: store,
                })
            }
        }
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

    /// Returns the usage ledger.
    ///
    /// The builder does not plug it in: set `io.ledger = troupe.ledger()` on
    /// the [`agent::SimpleIo`] behind the runner's io, or spend totals stay in
    /// memory and reset on restart.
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
