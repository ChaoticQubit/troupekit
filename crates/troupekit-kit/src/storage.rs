use crate::error::KitError;
use std::fmt;
#[cfg(feature = "sqlite")]
use std::path::PathBuf;
use std::sync::Arc;
use troupekit_core::store::{
    CheckpointStore, InteractionStore, JobQueue, ResponseCache, UsageLedger, VectorStore,
};
#[cfg(feature = "sqlite")]
use troupekit_store_sqlite::{SqliteStore, SqliteStoreBuilder};

pub(crate) type Opened = (
    Option<Arc<dyn CheckpointStore>>,
    Option<Arc<dyn UsageLedger>>,
    Option<Arc<dyn InteractionStore>>,
    Option<Arc<dyn ResponseCache>>,
    Option<Arc<dyn JobQueue>>,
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
    Sqlite(Arc<SqliteSlot>),
    #[cfg(feature = "postgres")]
    Postgres(Arc<PgSlot>),
    Custom(Arc<dyn CheckpointStore>, Option<Arc<dyn JobQueue>>),
}

/// The settings of a SQLite store and the store once opened, shared by
/// every clone of one `Storage`, so a leader and the agents built from its
/// clones use one handle. A failed open is retried at the next build.
#[cfg(feature = "sqlite")]
struct SqliteSlot {
    builder: SqliteStoreBuilder,
    store: tokio::sync::OnceCell<Arc<SqliteStore>>,
}

#[cfg(feature = "sqlite")]
impl SqliteSlot {
    fn new(builder: SqliteStoreBuilder) -> Arc<Self> {
        Arc::new(SqliteSlot {
            builder,
            store: tokio::sync::OnceCell::new(),
        })
    }
}

/// The settings of a Postgres store and the store once opened, shared by
/// every clone of one `Storage`, so agents and graphs built from clones
/// share one connection pool. A failed open is retried at the next build.
#[cfg(feature = "postgres")]
struct PgSlot {
    builder: troupekit_store_postgres::PgStoreBuilder,
    store: tokio::sync::OnceCell<Arc<troupekit_store_postgres::PgStore>>,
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
            Kind::Sqlite(store) => Some(store.builder.path()),
            _ => None,
        }
    }

    /// Opens the SQLite file at `path`: with this storage's settings and
    /// key when it is the storage file, plain and default otherwise, so a
    /// knowledge or memory file of its own is never encrypted.
    /// Input: the path. Output: the store.
    #[cfg(feature = "knowledge")]
    pub(crate) async fn open_sqlite(
        &self,
        path: &std::path::Path,
    ) -> Result<SqliteStore, KitError> {
        match &self.0 {
            Kind::Sqlite(slot) if slot.builder.path() == path => {
                Ok(slot.builder.clone().open().await?)
            }
            _ => Ok(SqliteStore::open(path).await?),
        }
    }

    /// Keeps checkpoints in memory: an agent's are dropped when its run
    /// ends; a built graph keeps every run's steps until it is dropped, so
    /// its runs resume, fork and replay in this process. The default.
    pub fn memory() -> Self {
        Storage(Kind::Memory)
    }

    /// Keeps checkpoints in the SQLite file at `path`, opened at `build`.
    ///
    /// Enables [`BuiltAgent::resume`](crate::BuiltAgent::resume), also from
    /// a later process. A route's daily cloud spend is kept there too.
    /// Needs the `sqlite` feature, on by default.
    #[cfg(feature = "sqlite")]
    pub fn sqlite(path: impl Into<PathBuf>) -> Self {
        Storage(Kind::Sqlite(SqliteSlot::new(SqliteStore::builder(
            path.into(),
        ))))
    }

    /// Keeps checkpoints in the SQLite file `store` describes, with its
    /// durability and, on a `sqlcipher` build, its key. The ledger, record,
    /// cache and knowledge or memory sharing that file open it the same
    /// way; knowledge or memory on a file of their own stay plain. The key
    /// is a `Secret`, which does not zeroize. Input: the store builder.
    #[cfg(feature = "sqlite")]
    pub fn sqlite_store(store: SqliteStoreBuilder) -> Self {
        Storage(Kind::Sqlite(SqliteSlot::new(store)))
    }

    /// Keeps checkpoints in the Postgres database `store` describes, opened
    /// at the first `build` and shared by every clone of this storage.
    /// Enables `resume(run_id)` from any host. A route's daily cloud spend
    /// is kept there too, so every host counts the same total. Knowledge
    /// and agent memory still default to a SQLite file. Needs the
    /// `postgres` feature. Input: the store builder. Output: the storage.
    #[cfg(feature = "postgres")]
    pub fn postgres(store: troupekit_store_postgres::PgStoreBuilder) -> Self {
        Storage(Kind::Postgres(Arc::new(PgSlot {
            builder: store,
            store: tokio::sync::OnceCell::new(),
        })))
    }

    /// Keeps checkpoints in `store`, shared by every run.
    /// Enables `resume(run_id)`. Runs are held against other callers in
    /// this process only; use `custom_with_queue` to hold them across
    /// processes and host workers. Use it for a store the host opened.
    pub fn custom(store: Arc<dyn CheckpointStore>) -> Self {
        Storage(Kind::Custom(store, None))
    }

    /// Keeps checkpoints in `store` and leases each run's job on `queue`
    /// while a graph steps or edits it, so other processes and host
    /// workers on that queue never step it meanwhile. `queue` must renew
    /// leases. Input: the store and its queue. Output: the storage.
    pub fn custom_with_queue(store: Arc<dyn CheckpointStore>, queue: Arc<dyn JobQueue>) -> Self {
        Storage(Kind::Custom(store, Some(queue)))
    }

    /// Opens the checkpoint store and, for `sqlite`, the same file as the
    /// durable default ledger for a route's daily cloud spend and as the
    /// interaction record, the local response cache and the job queue.
    /// Output: the store, the ledger, the record store, the response cache
    /// and the job queue: all five for `sqlite`; the store, ledger and queue
    /// for `postgres`; the store and its queue if given for `custom`;
    /// nothing for `memory`.
    pub(crate) async fn open(&self) -> Result<Opened, KitError> {
        match &self.0 {
            Kind::Memory => Ok((None, None, None, None, None)),
            #[cfg(feature = "sqlite")]
            Kind::Sqlite(slot) => {
                let store = slot
                    .store
                    .get_or_try_init(|| async { slot.builder.clone().open().await.map(Arc::new) })
                    .await?
                    .clone();
                Ok((
                    Some(store.clone()),
                    Some(store.clone()),
                    Some(store.clone()),
                    Some(store.clone()),
                    Some(store),
                ))
            }
            #[cfg(feature = "postgres")]
            Kind::Postgres(slot) => {
                let store = slot
                    .store
                    .get_or_try_init(|| async { slot.builder.clone().open().await.map(Arc::new) })
                    .await?
                    .clone();
                Ok((
                    Some(store.clone()),
                    Some(store.clone()),
                    None,
                    None,
                    Some(store),
                ))
            }
            Kind::Custom(store, queue) => {
                Ok((Some(store.clone()), None, None, None, queue.clone()))
            }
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
            Kind::Sqlite(slot) => {
                use troupekit_store_sqlite::VectorSettings;
                let store = slot.builder.clone().open().await?;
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
            Kind::Sqlite(store) => write!(f, "Storage::sqlite({:?})", store.builder.path()),
            #[cfg(feature = "postgres")]
            Kind::Postgres(_) => f.write_str("Storage::postgres(..)"),
            Kind::Custom(_, None) => f.write_str("Storage::custom(..)"),
            Kind::Custom(_, Some(_)) => f.write_str("Storage::custom_with_queue(..)"),
        }
    }
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use super::Storage;
    use troupekit_core::secret::Secret;
    use troupekit_store_postgres::PgStore;

    #[test]
    fn postgres_storage_debug_never_shows_the_builder() {
        let secret = "pw-never-shown";
        let storage = Storage::postgres(
            PgStore::builder()
                .host("db.example.com")
                .password(Secret::new(secret.into()).unwrap()),
        );
        let clone = storage.clone();
        assert_eq!(format!("{clone:?}"), "Storage::postgres(..)");
        assert!(!format!("{storage:?}").contains(secret));
        assert!(!storage.is_memory());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn postgres_storage_opens_one_store_for_every_clone() {
        use std::io::Write;
        let Ok(url) = std::env::var("TROUPEKIT_PG_URL") else {
            assert!(
                std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
                "TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not"
            );
            std::io::stderr()
                .write_all(b"skipped: TROUPEKIT_PG_URL is not set\n")
                .unwrap();
            return;
        };
        let schema = format!(
            "k_{}_{}",
            std::process::id(),
            troupekit_core::ids::RunId::new()
                .to_string()
                .replace('-', "")
        );
        let storage = Storage::postgres(
            PgStore::builder()
                .url(Secret::new(url).unwrap())
                .schema(&schema),
        );
        let (first, first_ledger, _, _, _) = storage.open().await.unwrap();
        let (second, second_ledger, _, _, _) = storage.clone().open().await.unwrap();
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "clones share one store"
        );
        assert!(
            first_ledger.is_some() && second_ledger.is_some(),
            "the store is the ledger"
        );
        let run = troupekit_core::ids::RunId::new();
        first
            .save(troupekit_core::store::Checkpoint {
                run_id: run,
                step: 0,
                state: serde_json::json!(0),
            })
            .await
            .unwrap();
        assert!(second.latest(run).await.unwrap().is_some());
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod sqlite_tests {
    use super::Storage;

    #[tokio::test]
    async fn sqlite_storage_opens_one_store_for_every_clone() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::sqlite(dir.path().join("k.db"));
        let (first, ..) = storage.open().await.unwrap();
        let (second, ..) = storage.clone().open().await.unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&first.unwrap(), &second.unwrap()),
            "clones share one store"
        );
    }
}
