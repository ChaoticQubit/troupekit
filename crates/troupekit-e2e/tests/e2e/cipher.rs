use crate::harness::{nonce, Mode, Spend, ANTHROPIC};
use crate::row;
use std::sync::Arc;
use troupekit::core::secret::Secret;
use troupekit::prelude::*;
use troupekit::SqliteStore;

const KEY: &str = "e2e-cipher-key-4f1b9c2d7a";

/// Repeat the user's message back word for word.
#[agent(model = "anthropic/claude-haiku-5-5")]
fn echo() {}

#[tokio::test]
async fn encrypted_store_keeps_the_run_unreadable_at_rest() {
    let row = row!(
        "sqlite.cipher",
        "cipher::encrypted_store_keeps_the_run_unreadable_at_rest",
        Mode::Online
    );
    if !ANTHROPIC.ready() {
        return row.skip();
    }
    let spend = Spend::open().await;
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("private.db");
    let word = nonce("cipher");
    let store = SqliteStore::builder(&path)
        .key(Secret::new(KEY.to_string()).expect("key"))
        .open()
        .await
        .expect("open the encrypted store");
    let built = spend
        .cap(echo().checkpoints(Storage::custom(Arc::new(store))))
        .build()
        .await
        .expect("build on the encrypted store");
    let answer = built
        .run(format!("Say {word}"))
        .await
        .expect("run saved to the encrypted store");
    assert!(answer.contains(&word), "{answer}");
    drop(built);
    let bytes = std::fs::read(&path).expect("read the file");
    assert!(bytes.len() >= 16, "the store file is too short");
    assert_ne!(
        &bytes[..16],
        b"SQLite format 3\0",
        "the file is not encrypted"
    );
    let wal = path.with_extension("db-wal");
    for file in [path.clone(), wal] {
        if let Ok(bytes) = std::fs::read(&file) {
            assert!(
                !bytes.windows(word.len()).any(|w| w == word.as_bytes()),
                "the prompt is readable in {}",
                file.display()
            );
        }
    }
    assert!(
        SqliteStore::open(&path).await.is_err(),
        "the file opened without its key"
    );
}
