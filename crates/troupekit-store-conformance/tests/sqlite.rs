use async_trait::async_trait;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use troupekit_core::clock::{Clock, FixedClock};
use troupekit_core::error::CoreError;
use troupekit_store_conformance::{
    run, serve_peer, Cap, Cases, Opened, StoreFactory, Stores, BLOB_CAP, DIMS, START_MS,
};
use troupekit_store_sqlite::{SqliteStore, VectorSettings};

/// The environment a peer process reads: the store file, its role and
/// the store's time.
const PEER_DB: &str = "TROUPEKIT_CONFORMANCE_PEER_DB";
const PEER_ROLE: &str = "TROUPEKIT_CONFORMANCE_PEER_ROLE";
const PEER_NOW: &str = "TROUPEKIT_CONFORMANCE_PEER_NOW";

/// The prefix of each line a peer hands back on stdout.
const PEER_LINE: &str = "peer-line ";

/// Opens one connection to the SQLite file at `path` with `clock`, as a
/// host would. Output: every store the connection reaches, or its error.
async fn open_handle(path: &Path, clock: Arc<dyn Clock>) -> Result<Stores, CoreError> {
    let store = Arc::new(
        SqliteStore::builder(path)
            .clock(clock)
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
        open_handle(&self.path, self.clock.clone()).await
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
                .env(PEER_DB, &self.path)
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
            Cap::Holds,
            Cap::Vectors,
            Cap::Keyword,
            Cap::Processes,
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

/// The body of one peer process that `run_peers` starts: it opens its own
/// connection to the file named in the environment and serves its role.
/// Input: the peer environment; without it the test does nothing, so a
/// plain test run passes it. Output: each line on stdout after a prefix.
#[tokio::test]
async fn peer_process_entry() {
    let Ok(db) = std::env::var(PEER_DB) else {
        return;
    };
    let role = std::env::var(PEER_ROLE).expect("a peer has a role");
    let now: i64 = std::env::var(PEER_NOW)
        .expect("a peer has the store time")
        .parse()
        .expect("the store time is a number");
    let stores = open_handle(Path::new(&db), Arc::new(FixedClock::new(now)))
        .await
        .expect("the peer opens the store");
    for line in serve_peer(&role, stores)
        .await
        .expect("the peer serves its role")
    {
        println!("{PEER_LINE}{line}");
    }
}
