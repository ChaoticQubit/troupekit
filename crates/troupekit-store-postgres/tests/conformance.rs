//! Runs the shared store conformance suite against a real Postgres. Needs
//! `TROUPEKIT_PG_URL`, a plaintext URL to a local server whose role may
//! create schemas. Without it the run prints a skip, and fails instead
//! when `TROUPEKIT_PG_REQUIRED` is set, as CI sets it. Each opened store
//! is a fresh schema; each handle is a new pool, as a second host is, and
//! each peer is a separate process of this test binary.

use async_trait::async_trait;
use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use troupekit_core::clock::{Clock, FixedClock};
use troupekit_core::error::CoreError;
use troupekit_core::secret::Secret;
use troupekit_store_conformance::{
    run, serve_peer, Cap, Cases, Opened, StoreFactory, Stores, BLOB_CAP, DIMS, START_MS,
};
use troupekit_store_postgres::{PgStore, PgVectorSettings, VectorMode};

/// The environment a peer process reads: the server, the schema, its
/// role and the store's time.
const PEER_URL: &str = "TROUPEKIT_CONFORMANCE_PEER_PG_URL";
const PEER_SCHEMA: &str = "TROUPEKIT_CONFORMANCE_PEER_SCHEMA";
const PEER_ROLE: &str = "TROUPEKIT_CONFORMANCE_PEER_ROLE";
const PEER_NOW: &str = "TROUPEKIT_CONFORMANCE_PEER_NOW";

/// The prefix of each line a peer hands back on stdout.
const PEER_LINE: &str = "peer-line ";

/// Opens one new pool onto `schema` at `url` with `clock`, as a host
/// would. Output: every store the pool reaches, or its error.
async fn open_handle(url: &str, schema: &str, clock: Arc<dyn Clock>) -> Result<Stores, CoreError> {
    let store = Arc::new(
        PgStore::builder()
            .url(Secret::new(url.to_string())?)
            .schema(schema)
            .clock(clock)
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
        ledger: Some(store),
        vectors: Some(vectors.clone()),
        keyword: Some(vectors),
    })
}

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
        open_handle(&self.url, &self.schema, self.clock.clone()).await
    }

    async fn run_peers(&self, role: &str, count: usize) -> Result<Vec<Vec<String>>, CoreError> {
        let failed = |e: std::io::Error| CoreError::Store(format!("peer process: {e}"));
        let exe = std::env::current_exe().map_err(failed)?;
        let mut children = Vec::with_capacity(count);
        for _ in 0..count {
            let child = Command::new(&exe)
                .args([
                    "peer_process_entry",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(PEER_URL, &self.url)
                .env(PEER_SCHEMA, &self.schema)
                .env(PEER_ROLE, role)
                .env(PEER_NOW, self.clock.now_ms().to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(failed)?;
            children.push(child);
        }
        let outputs = tokio::task::spawn_blocking(move || {
            children
                .into_iter()
                .map(|c| c.wait_with_output())
                .collect::<Result<Vec<_>, _>>()
        })
        .await
        .map_err(|e| CoreError::Store(format!("peer wait: {e}")))?
        .map_err(failed)?;
        let mut lines = Vec::with_capacity(count);
        for out in outputs {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !out.status.success() || !stdout.contains("1 passed") {
                return Err(CoreError::Store(format!(
                    "peer failed: {stdout}{}",
                    String::from_utf8_lossy(&out.stderr)
                )));
            }
            lines.push(
                stdout
                    .lines()
                    .filter_map(|l| l.split_once(PEER_LINE).map(|(_, rest)| rest))
                    .map(str::to_string)
                    .collect(),
            );
        }
        assert_eq!(lines.len(), count);
        Ok(lines)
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
            Cap::Holds,
            Cap::Vectors,
            Cap::Keyword,
            Cap::Processes,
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
/// fails and no case is skipped: Postgres declares every capability.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_backend_passes_the_suite() {
    let url = match std::env::var("TROUPEKIT_PG_URL") {
        Ok(url) => url,
        Err(_) => {
            assert!(
                std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
                "TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not"
            );
            std::io::stderr()
                .write_all(b"SKIP postgres_backend_passes_the_suite: TROUPEKIT_PG_URL is not set\n")
                .unwrap();
            return;
        }
    };
    let report = run(&Postgres { url }, Cases::all()).await;
    report.assert_clean(&[]);
}

/// The body of one peer process that `run_peers` starts: it opens its own
/// pool onto the schema named in the environment and serves its role.
/// Input: the peer environment; without it the test does nothing, so a
/// plain test run passes it. Output: each line on stdout after a prefix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_process_entry() {
    let Ok(url) = std::env::var(PEER_URL) else {
        return;
    };
    let schema = std::env::var(PEER_SCHEMA).expect("a peer has a schema");
    let role = std::env::var(PEER_ROLE).expect("a peer has a role");
    let now: i64 = std::env::var(PEER_NOW)
        .expect("a peer has the store time")
        .parse()
        .expect("the store time is a number");
    let stores = open_handle(&url, &schema, Arc::new(FixedClock::new(now)))
        .await
        .expect("the peer opens the store");
    for line in serve_peer(&role, stores)
        .await
        .expect("the peer serves its role")
    {
        println!("{PEER_LINE}{line}");
    }
}
