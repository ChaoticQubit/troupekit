use crate::harness::{child, is_role, Mode, Spend};
use crate::row;
use std::path::PathBuf;
use std::time::Duration;
use troupekit::agent::UsageLedger;
use troupekit::core::event::Usage;
use troupekit::{Durability, SqliteStore};

const DIR: &str = "E2E_DURABILITY_DIR";
const ROUNDS: usize = 50;
const KEY: &str = "durability";
const MAX_WRITES: u64 = 1_000_000;
const START_WAIT: Duration = Duration::from_secs(60);

/// Opens the store file in the scratch folder with `Durability::Normal`.
/// Input: the folder. Output: the store.
async fn normal(dir: &std::path::Path) -> SqliteStore {
    SqliteStore::builder(dir.join("ledger.db"))
        .durability(Durability::Normal)
        .open()
        .await
        .expect("open the store")
}

/// A kill delay between 20 and 219 ms taken from the clock, so each
/// round stops the writer at a different point. Output: the delay.
fn jitter() -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .subsec_nanos();
    Duration::from_millis(20 + u64::from(nanos % 200))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_durability_keeps_every_commit_through_a_kill() {
    let _row = row!(
        "sqlite.durability_normal",
        "durability::normal_durability_keeps_every_commit_through_a_kill",
        Mode::Offline
    );
    let spend = Spend::open().await;
    let scratch = tempfile::tempdir().expect("temp dir");
    let committed = scratch.path().join("committed");
    let reported = |path: &std::path::Path| {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .count() as u64
    };
    for round in 0..ROUNDS {
        let before = reported(&committed);
        let mut writer = child("durability::commit_writer", "durability-writer", &spend)
            .env(DIR, scratch.path())
            .spawn()
            .expect("start the writer");
        let started = std::time::Instant::now();
        while reported(&committed) == before {
            assert!(
                writer.try_wait().expect("poll the writer").is_none(),
                "round {round}: the writer exited before its first commit"
            );
            assert!(
                started.elapsed() < START_WAIT,
                "round {round}: no commit within a minute"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(jitter()).await;
        writer.kill().expect("kill the writer");
        let _ = writer.wait();
        let reported = reported(&committed);
        assert!(
            reported > before,
            "round {round}: the writer committed nothing"
        );
        let kept = normal(scratch.path())
            .await
            .period_total(KEY)
            .await
            .expect("read the ledger");
        assert!(
            kept >= reported,
            "round {round}: {reported} commits were reported done, {kept} survived the kill"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "worker process of normal_durability_keeps_every_commit_through_a_kill"]
async fn commit_writer() {
    if !is_role("durability-writer") {
        return;
    }
    use std::io::Write;
    let dir = PathBuf::from(std::env::var(DIR).expect("dir"));
    let store = normal(&dir).await;
    let mut report = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("committed"))
        .expect("open the report");
    for _ in 0..MAX_WRITES {
        store
            .record(
                KEY,
                Usage {
                    cost_usd_micros: 1,
                    ..Usage::default()
                },
            )
            .await
            .expect("commit one row");
        writeln!(report, "1").expect("report the commit");
    }
}
