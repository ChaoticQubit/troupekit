use crate::error::KitError;
use std::fmt;
#[cfg(feature = "sqlite")]
use std::path::PathBuf;
use std::sync::Arc;
use troupekit_core::store::{
    CheckpointStore, InteractionStore, ResponseCache, UsageLedger, VectorStore,
};

pub(crate) type Opened = (
    Option<Arc<dyn CheckpointStore>>,
    Option<Arc<dyn UsageLedger>>,
    Option<Arc<dyn InteractionStore>>,
    Option<Arc<dyn ResponseCache>>,
);

/// Where an agent or graph keeps run checkpoints. `memory()` (the
/// default) gives an agent a fresh store per run and a built graph one
/// store with history for its life; `sqlite(path)` and `custom(store)`
/// keep runs across processes.
#[derive(Clone)]
pub struct Storage(Kind);

#[derive(Clone)]
enum Kind {
    Memory,
    #[cfg(feature = "sqlite")]
    Sqlite(PathBuf),
    Custom(Arc<dyn CheckpointStore>),
}

impl Storage {
    /// Reports whether this is `Storage::memory()`, the default, which a
    /// subgraph may keep since the outer graph's storage holds its run.
    /// Read only.
    pub(crate) fn is_memory(&self) -> bool {
        matches!(self.0, Kind::Memory)
    }

    #[cfg(feature = "knowledge")]
    pub(crate) fn sqlite_path(&self) -> Option<&std::path::Path> {
        match &self.0 {
            Kind::Sqlite(path) => Some(path),
            _ => None,
        }
    }

    /// Keeps checkpoints in memory: an agent's are dropped when its run
    /// ends; a built graph keeps every run's steps until it is dropped, so
    /// its runs resume, fork and replay in this process. The default.
    pub fn memory() -> Self {
        Storage(Kind::Memory)
    }

    /// Keeps checkpoints in the SQLite file at `path`, opened at `build`.
    /// Enables `resume(run_id)`, also from a later process. A route's daily
    /// cloud spend is kept there too. Needs the `sqlite` feature, on by default.
    #[cfg(feature = "sqlite")]
    pub fn sqlite(path: impl Into<PathBuf>) -> Self {
        Storage(Kind::Sqlite(path.into()))
    }

    /// Keeps checkpoints in `store`, shared by every run.
    /// Enables `resume(run_id)`.
    /// Use it for a store the host already opened.
    pub fn custom(store: Arc<dyn CheckpointStore>) -> Self {
        Storage(Kind::Custom(store))
    }

    /// Opens the checkpoint store and, for `sqlite`, the same file as the
    /// durable default ledger for a route's daily cloud spend and as the
    /// interaction record and the local response cache. Output: the store,
    /// the ledger, the record store and the response cache; `memory` and
    /// `custom` give only the checkpoint store, if any.
    pub(crate) async fn open(&self) -> Result<Opened, KitError> {
        match &self.0 {
            Kind::Memory => Ok((None, None, None, None)),
            #[cfg(feature = "sqlite")]
            Kind::Sqlite(path) => {
                let store = Arc::new(troupekit_store_sqlite::SqliteStore::open(path).await?);
                Ok((
                    Some(store.clone()),
                    Some(store.clone()),
                    Some(store.clone()),
                    Some(store),
                ))
            }
            Kind::Custom(store) => Ok((Some(store.clone()), None, None, None)),
        }
    }
}

impl Storage {
    /// Opens the vectors of matches by meaning in the `sqlite` file, in an
    /// index named by the embedder's size and id, so vectors of another
    /// embedder never meet them and no knowledge index shares them.
    /// Input: the embedder's dims and id. Output: the store, or `None`
    /// for `memory` and `custom` storage.
    pub(crate) async fn cache_vectors(
        &self,
        dims: usize,
        embedder: Option<&str>,
    ) -> Result<Option<Arc<dyn VectorStore>>, KitError> {
        assert!(dims > 0, "a cache embedder has a size");
        match &self.0 {
            #[cfg(feature = "sqlite")]
            Kind::Sqlite(path) => {
                use troupekit_store_sqlite::{SqliteStore, VectorSettings};
                let store = SqliteStore::open(path).await?;
                let mut settings = VectorSettings::new(dims);
                if let Some(id) = embedder {
                    settings = settings.with_embedder(id);
                }
                let name = cache_index_name(dims, embedder);
                Ok(Some(Arc::new(store.vectors(&name, settings).await?)))
            }
            _ => {
                let _ = embedder;
                Ok(None)
            }
        }
    }
}

/// Names the SQLite index of cache vectors for an embedder: `_cache_`,
/// the dims and a fixed FNV-1a hash of the id, which stays the same
/// across builds and Rust versions. Output: a valid index name.
#[cfg(feature = "sqlite")]
fn cache_index_name(dims: usize, embedder: Option<&str>) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in embedder.unwrap_or("").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let name = format!("_cache_{dims}_{hash:016x}");
    assert!(name.len() <= 64);
    name
}

impl Default for Storage {
    fn default() -> Self {
        Storage::memory()
    }
}

impl fmt::Debug for Storage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Kind::Memory => f.write_str("Storage::memory()"),
            #[cfg(feature = "sqlite")]
            Kind::Sqlite(path) => write!(f, "Storage::sqlite({path:?})"),
            Kind::Custom(_) => f.write_str("Storage::custom(..)"),
        }
    }
}
