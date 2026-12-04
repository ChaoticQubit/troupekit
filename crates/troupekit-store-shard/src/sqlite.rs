use crate::{Directory, Router, Shard, ShardOpener, Sharded, valid_name};
use async_trait::async_trait;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_store_sqlite::{SqliteStore, SqliteStoreBuilder};

/// Most SQLite files a `SqliteShards` store keeps open by default.
pub const DEFAULT_MAX_OPEN: usize = 64;

/// A change applied to every shard file's store builder, such as
/// durability, caps, a clock or an encryption key.
type Configure = Arc<dyn Fn(SqliteStoreBuilder) -> SqliteStoreBuilder + Send + Sync>;

/// Shards kept as SQLite files in one folder, `<folder>/<shard>.db`, each
/// opened on first use with the normal SQLite migrations and closed,
/// least recently used first, past `max_open`. Shard names allow only
/// `[a-z0-9_-]{1,64}`, so a name never reaches a path outside the folder.
pub struct SqliteShards {
    dir: PathBuf,
    max_open: usize,
    configure: Option<Configure>,
}

impl std::fmt::Debug for SqliteShards {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteShards")
            .field("dir", &self.dir)
            .field("max_open", &self.max_open)
            .finish_non_exhaustive()
    }
}

struct FileOpener {
    dir: PathBuf,
    configure: Option<Configure>,
}

#[async_trait]
impl ShardOpener for FileOpener {
    async fn open(&self, name: &str) -> Result<Shard, CoreError> {
        assert!(valid_name(name), "shard names are checked before any open");
        let mut builder = SqliteStore::builder(self.dir.join(format!("{name}.db")));
        if let Some(configure) = &self.configure {
            builder = configure(builder);
        }
        Ok(Shard::new(name, Arc::new(builder.open().await?)))
    }
}

impl SqliteShards {
    /// Shards in the folder `dir`, created at open when missing, with at
    /// most 64 files open. Output: the settings; nothing opens yet.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_open: DEFAULT_MAX_OPEN,
            configure: None,
        }
    }

    /// Sets how many files stay open at most. Output: the settings.
    pub fn max_open(mut self, files: usize) -> Self {
        self.max_open = files;
        self
    }

    /// Applies `f` to every shard file's store builder before it opens.
    /// Output: the settings.
    pub fn configure(
        mut self,
        f: impl Fn(SqliteStoreBuilder) -> SqliteStoreBuilder + Send + Sync + 'static,
    ) -> Self {
        self.configure = Some(Arc::new(f));
        self
    }

    /// Opens `count` files `s0.db` to `s<count-1>.db` routed by
    /// `Router::Hash`. The count is fixed once written. Output: the store,
    /// or `CoreError::Store`.
    pub async fn hash(self, count: usize) -> Result<Sharded, CoreError> {
        let names = (0..count).map(|i| format!("s{i}")).collect();
        self.open(names, Router::Hash).await
    }

    /// Opens one file per shard named in `directory`, its default shard
    /// and each tenant's shard, routed by `Router::Directory`.
    /// Output: the store, or `CoreError::Store`.
    pub async fn directory(self, directory: Directory) -> Result<Sharded, CoreError> {
        let names: BTreeSet<String> = std::iter::once(directory.default.clone())
            .chain(directory.tenants.values().cloned())
            .collect();
        self.open(names.into_iter().collect(), Router::Directory(directory))
            .await
    }

    async fn open(self, names: Vec<String>, router: Router) -> Result<Sharded, CoreError> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| CoreError::Store(format!("shard folder: {e}")))?;
        let opener = Arc::new(FileOpener {
            dir: self.dir,
            configure: self.configure,
        });
        Sharded::open_lazy(names, opener, self.max_open, router).await
    }
}
