//! One API over the core stores for every memory scope.

use crate::chunk::ChunkConfig;
use crate::embed::Embedder;
use crate::error::ContextError;
use crate::facts::FactBook;
use crate::ingest::{Document, ingest};
use crate::retrieve::{Hit, RetrievalConfig, retrieve};
use std::sync::Arc;
use troupekit_core::clock::Clock;
use troupekit_core::ids::RunId;
use troupekit_core::message::Message;
use troupekit_core::store::{Filter, MemoryLog, VectorStore};

const RUN_LOG_PREFIX: &str = "run/";

/// One API over the core stores for every memory scope: run history and
/// profile facts in a [`MemoryLog`], scoped knowledge in a [`VectorStore`],
/// and retrieval across linked scopes with the given embedder and clock.
///
/// # Examples
///
/// ```
/// use std::collections::BTreeMap;
/// use std::sync::Arc;
/// use troupekit_context::chunk::ChunkConfig;
/// use troupekit_context::embed::HashingEmbedder;
/// use troupekit_context::ingest::{Document, Origin};
/// use troupekit_context::memory::Memory;
/// use troupekit_context::retrieve::RetrievalConfig;
/// use troupekit_core::clock::FixedClock;
/// use troupekit_core::inmem::{InMemMemory, InMemVectors};
/// use troupekit_core::store::Filter;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let now = 1_700_000_000_000;
/// let memory = Memory::new(
///     Arc::new(InMemMemory::default()),
///     Arc::new(InMemVectors::new(64)),
///     Arc::new(HashingEmbedder::new(64)),
///     Arc::new(FixedClock::new(now)),
/// )?;
///
/// let doc = Document {
///     scope: "goal:1".into(),
///     source: "notes.md".into(),
///     text: "Eat a protein breakfast every morning.".into(),
///     at_ms: now,
///     origin: Origin::Internal,
///     meta: BTreeMap::new(),
/// };
/// let cfg = ChunkConfig { max_tokens: 64, overlap_tokens: 8 };
/// assert_eq!(memory.ingest(&doc, &cfg).await?, 1);
///
/// let hits = memory
///     .search("protein", &["goal:1"], &Filter::default(), &RetrievalConfig::default())
///     .await?;
/// assert_eq!(hits[0].record.text, "Eat a protein breakfast every morning.");
/// # Ok(())
/// # }
/// ```
pub struct Memory {
    log: Arc<dyn MemoryLog>,
    vectors: Arc<dyn VectorStore>,
    embedder: Arc<dyn Embedder>,
    clock: Arc<dyn Clock>,
    facts: FactBook,
}

impl Memory {
    /// Bundles the stores, the embedder and the clock into one memory.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::Invalid`] when the embedder's dimension differs
    /// from the vector store's.
    pub fn new(
        log: Arc<dyn MemoryLog>,
        vectors: Arc<dyn VectorStore>,
        embedder: Arc<dyn Embedder>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ContextError> {
        if embedder.dims() != vectors.dims() {
            return Err(ContextError::Invalid(format!(
                "embedder has {} dimensions, store has {}",
                embedder.dims(),
                vectors.dims()
            )));
        }
        let facts = FactBook::new(log.clone());
        Ok(Self {
            log,
            vectors,
            embedder,
            clock,
            facts,
        })
    }

    /// Reads the message history of `run`, oldest first.
    ///
    /// An unknown run reads as empty.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::Core`] when the log fails.
    pub async fn history(&self, run: RunId) -> Result<Vec<Message>, ContextError> {
        Ok(self.log.read(&run_log(run)).await?)
    }

    /// Appends `entries` to the history of `run` if it still has `expected_len`
    /// messages, and returns the new length.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::Core`] holding
    /// [`CoreError::Conflict`](troupekit_core::error::CoreError::Conflict) when
    /// another writer got there first, and [`ContextError::Core`] for any
    /// other log failure.
    pub async fn append_history(
        &self,
        run: RunId,
        expected_len: u64,
        entries: Vec<Message>,
    ) -> Result<u64, ContextError> {
        Ok(self
            .log
            .append(&run_log(run), expected_len, entries)
            .await?)
    }

    /// Returns the profile facts book, which shares this memory's log.
    /// Facts are stored per subject and listed newest per key.
    /// See [`FactBook`] for the rules.
    pub fn facts(&self) -> &FactBook {
        &self.facts
    }

    /// Chunks, embeds and stores `doc` in its scope with `cfg` limits, and
    /// returns the chunk count.
    ///
    /// Re-ingesting a source replaces its chunks by id.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`ingest`]: invalid input
    /// or limits, a failed embedding call, or a store failure.
    pub async fn ingest(&self, doc: &Document, cfg: &ChunkConfig) -> Result<usize, ContextError> {
        ingest(self.vectors.as_ref(), self.embedder.as_ref(), doc, cfg).await
    }

    /// Retrieves the best chunks for `query` across the linked `scopes`,
    /// restricted by `base`, such as a tenant filter, and returns the ranked
    /// hits. See [`retrieve`] for the scoring.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`retrieve`]: invalid
    /// input or config, a failed embedding call, or a store failure.
    pub async fn search(
        &self,
        query: &str,
        scopes: &[&str],
        base: &Filter,
        cfg: &RetrievalConfig,
    ) -> Result<Vec<Hit>, ContextError> {
        retrieve(
            self.vectors.as_ref(),
            self.embedder.as_ref(),
            self.clock.as_ref(),
            query,
            scopes,
            base,
            cfg,
        )
        .await
    }
}

/// Builds the log name `run/<run_id>` holding the history of `run`.
/// Run logs and fact logs use different prefixes in the shared log.
fn run_log(run: RunId) -> String {
    format!("{RUN_LOG_PREFIX}{run}")
}
