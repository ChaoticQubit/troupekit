use async_trait::async_trait;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use troupekit_core::clock::{Clock, FixedClock};
use troupekit_core::error::CoreError;
use troupekit_store_conformance::{
    run, Cap, Cases, Opened, StoreFactory, Stores, BLOB_CAP, DIMS, START_MS,
};
use troupekit_store_sqlite::{SqliteStore, VectorSettings};

/// SQLite files, one per opened store.
struct Sqlite;

/// One SQLite file: every handle is its own connection to the file.
struct SqliteFile {
    _dir: tempfile::TempDir,
    path: PathBuf,
    clock: Arc<FixedClock>,
}

#[async_trait]
impl Opened for SqliteFile {
    async fn handle(&self) -> Result<Stores, CoreError> {
        let store = Arc::new(
            SqliteStore::builder(&self.path)
                .clock(self.clock.clone())
                .max_blob_bytes(BLOB_CAP)
                .open()
                .await?,
        );
        let index = Arc::new(store.vectors("docs", VectorSettings::new(DIMS)).await?);
        Ok(Stores {
            checkpoints: Some(store.clone()),
            memory: Some(store.clone()),
            blobs: Some(store.clone()),
            queue: Some(store.clone()),
            ledger: Some(store),
            vectors: Some(index.clone()),
            keyword: Some(index),
        })
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
    }

    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }
}

#[async_trait]
impl StoreFactory for Sqlite {
    fn name(&self) -> &str {
        "sqlite"
    }

    fn caps(&self) -> BTreeSet<Cap> {
        BTreeSet::from([
            Cap::Checkpoints,
            Cap::History,
            Cap::BranchWrites,
            Cap::Forks,
            Cap::Memory,
            Cap::Blobs,
            Cap::BlobCap,
            Cap::Queue,
            Cap::Ledger,
            Cap::Vectors,
            Cap::Keyword,
        ])
    }

    async fn open(&self) -> Result<Box<dyn Opened>, CoreError> {
        let dir = tempfile::tempdir().map_err(|e| CoreError::Store(e.to_string()))?;
        let path = dir.path().join("store.db");
        Ok(Box::new(SqliteFile {
            _dir: dir,
            path,
            clock: Arc::new(FixedClock::new(START_MS)),
        }))
    }
}

/// The SQLite backend passes every case it declares the capability for.
/// Input: the suite. Output: passes when nothing fails and only the cases
/// that need a missing capability are skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_backend_passes_the_suite() {
    let report = run(&Sqlite, Cases::all()).await;
    report.assert_clean(&[]);
}
