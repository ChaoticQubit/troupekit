//! Runs the shared store conformance suite against a real Postgres. Needs
//! `TROUPEKIT_PG_URL`, a plaintext URL to a local server whose role may
//! create schemas. Without it the run prints a skip, and fails instead
//! when `TROUPEKIT_PG_REQUIRED` is set, as CI sets it. Each opened store
//! is a fresh schema; each handle is a new pool, as a second host is.

use async_trait::async_trait;
use std::collections::BTreeSet;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use troupekit_core::clock::{Clock, FixedClock};
use troupekit_core::error::CoreError;
use troupekit_core::secret::Secret;
use troupekit_store_conformance::{
    run, Cap, Cases, Opened, StoreFactory, Stores, BLOB_CAP, DIMS, START_MS,
};
use troupekit_store_postgres::{PgStore, PgVectorSettings, VectorMode};

/// Opens fresh schemas on the server at `url`.
struct Postgres {
    url: String,
}

/// One fresh schema with its own clock.
struct PgSchema {
    url: String,
    schema: String,
    clock: Arc<FixedClock>,
}

/// Returns a schema name no other case or run uses.
fn fresh_schema() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!(
        "c_{}_{}_{}",
        std::process::id(),
        nanos,
        N.fetch_add(1, Ordering::Relaxed)
    )
}

#[async_trait]
impl Opened for PgSchema {
    async fn handle(&self) -> Result<Stores, CoreError> {
        let store = Arc::new(
            PgStore::builder()
                .url(Secret::new(self.url.clone())?)
                .schema(&self.schema)
                .clock(self.clock.clone())
                .max_blob_bytes(BLOB_CAP)
                .open()
                .await?,
        );
        let vectors = Arc::new(
            store
                .vectors(
                    "conformance",
                    PgVectorSettings::new(DIMS).with_mode(VectorMode::Portable),
                )
                .await?,
        );
        Ok(Stores {
            checkpoints: Some(store.clone()),
            memory: Some(store.clone()),
            blobs: Some(store.clone()),
            queue: Some(store.clone()),
            ledger: Some(store.clone()),
            vectors: Some(vectors.clone()),
            keyword: Some(vectors),
            ..Stores::default()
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
impl StoreFactory for Postgres {
    fn name(&self) -> &str {
        "postgres"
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
        Ok(Box::new(PgSchema {
            url: self.url.clone(),
            schema: fresh_schema(),
            clock: Arc::new(FixedClock::new(START_MS)),
        }))
    }
}

/// The Postgres backend passes every case it declares the capability for.
/// Input: the suite and `TROUPEKIT_PG_URL`. Output: passes when nothing
/// fails and no declared case is skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_backend_passes_the_suite() {
    let url = match std::env::var("TROUPEKIT_PG_URL") {
        Ok(url) => url,
        Err(_) => {
            assert!(
                std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
                "TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not"
            );
            writeln!(
                std::io::stderr(),
                "SKIP postgres_backend_passes_the_suite: TROUPEKIT_PG_URL is not set"
            )
            .unwrap();
            return;
        }
    };
    let report = run(&Postgres { url }, Cases::all()).await;
    report.assert_clean(&[]);
}
