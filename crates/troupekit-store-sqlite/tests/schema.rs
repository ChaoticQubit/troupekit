use rusqlite::Connection;
use serde_json::json;
use std::path::Path;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{Checkpoint, CheckpointStore};
use troupekit_store_sqlite::{SqliteStore, SCHEMA_VERSION};

fn pragma_i64(path: &Path, name: &str) -> i64 {
    let conn = Connection::open(path).unwrap();
    conn.pragma_query_value(None, name, |row| row.get(0))
        .unwrap()
}

fn pragma_text(path: &Path, name: &str) -> String {
    let conn = Connection::open(path).unwrap();
    conn.pragma_query_value(None, name, |row| row.get(0))
        .unwrap()
}

fn table_names(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap();
    let rows = stmt.query_map([], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

/// The DDL of a 0.1 store file, frozen as it shipped.
/// Builds a version 1 file without the current migration list,
/// so the step 1 to 2 upgrade is tested on real 0.1 bytes.
/// Never edited: a 0.1 file on disk never changes either.
const V1_DDL: &str = "
CREATE TABLE checkpoint (
  run_id TEXT NOT NULL,
  step INTEGER NOT NULL CHECK (step >= 0),
  state_json BLOB NOT NULL,
  PRIMARY KEY (run_id, step)
) STRICT;

CREATE TABLE memory_entry (
  log TEXT NOT NULL,
  idx INTEGER NOT NULL CHECK (idx >= 0),
  message_json BLOB NOT NULL,
  PRIMARY KEY (log, idx)
) STRICT;

CREATE TABLE blob_entry (
  path TEXT NOT NULL PRIMARY KEY,
  bytes BLOB NOT NULL
) STRICT;

CREATE TABLE job (
  run_id TEXT NOT NULL PRIMARY KEY,
  state TEXT NOT NULL CHECK (state IN ('pending', 'leased', 'done', 'failed')),
  claim_at_ms INTEGER,
  token INTEGER CHECK (token IS NULL OR token > 0),
  next_due_ms INTEGER,
  error TEXT,
  attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
  CHECK ((state IN ('pending', 'leased')) = (claim_at_ms IS NOT NULL)),
  CHECK ((state = 'leased') = (token IS NOT NULL)),
  CHECK (next_due_ms IS NULL OR state = 'leased'),
  CHECK ((state = 'failed') = (error IS NOT NULL))
) STRICT;

CREATE INDEX job_claim ON job (claim_at_ms, run_id) WHERE claim_at_ms IS NOT NULL;

CREATE TABLE lease_token (
  id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
  last INTEGER NOT NULL CHECK (last >= 0)
) STRICT;

INSERT INTO lease_token (id, last) VALUES (1, 0);

CREATE TABLE usage_total (
  ledger_key TEXT NOT NULL PRIMARY KEY,
  input_tokens INTEGER NOT NULL CHECK (input_tokens >= 0),
  output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
  cost_usd_micros INTEGER NOT NULL CHECK (cost_usd_micros >= 0)
) STRICT;

PRAGMA application_id = 1414679380;
";

/// Writes a version 1 store at `path` with one row in each 0.1 table.
/// Input: a path that does not exist yet. Output: none; the file holds
/// one checkpoint, memory entry, blob, job and usage row.
fn write_v1_file(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(V1_DDL).unwrap();
    conn.execute_batch(
        "INSERT INTO checkpoint (run_id, step, state_json) VALUES ('r1', 0, X'7B7D');
         INSERT INTO memory_entry (log, idx, message_json) VALUES ('facts/u', 0, X'5B5D');
         INSERT INTO blob_entry (path, bytes) VALUES ('summary/s', X'0102');
         INSERT INTO job (run_id, state, claim_at_ms, attempts) VALUES ('r1', 'pending', 10, 0);
         INSERT INTO usage_total (ledger_key, input_tokens, output_tokens, cost_usd_micros)
           VALUES ('k', 1, 2, 3);",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 1).unwrap();
}

/// Dumps every 0.1 table of the file at `path` as text rows, sorted.
/// Input: a store path. Output: one string per row, prefixed with the
/// table name, so two dumps compare row for row.
fn v1_rows(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let queries = [
        "SELECT 'checkpoint', run_id, step, hex(state_json) FROM checkpoint",
        "SELECT 'memory_entry', log, idx, hex(message_json) FROM memory_entry",
        "SELECT 'blob_entry', path, 0, hex(bytes) FROM blob_entry",
        "SELECT 'job', run_id, claim_at_ms, state FROM job",
        "SELECT 'lease_token', id, last, '' FROM lease_token",
        "SELECT 'usage_total', ledger_key, input_tokens, output_tokens || '/' || cost_usd_micros FROM usage_total",
    ];
    let mut out = Vec::new();
    for query in queries {
        let mut stmt = conn.prepare(query).unwrap();
        let rows = stmt
            .query_map([], |row| {
                let a: String = row.get(0)?;
                let b: rusqlite::types::Value = row.get(1)?;
                let c: rusqlite::types::Value = row.get(2)?;
                let d: String = row.get(3)?;
                Ok(format!("{a}|{b:?}|{c:?}|{d}"))
            })
            .unwrap();
        out.extend(rows.map(Result::unwrap));
    }
    out.sort();
    out
}

#[tokio::test]
async fn v1_file_migrates_to_v3_and_keeps_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.db");
    write_v1_file(&path);
    let before = v1_rows(&path);
    assert_eq!(before.len(), 6);
    drop(SqliteStore::open(&path).await.unwrap());
    assert_eq!(pragma_i64(&path, "user_version"), i64::from(SCHEMA_VERSION));
    assert_eq!(v1_rows(&path), before);
    let tables = table_names(&path);
    for table in [
        "vector_index",
        "chunk",
        "chunk_meta",
        "chunk_fts",
        "index_page",
        "ingest_source",
        "usage_op",
    ] {
        assert!(
            tables.iter().any(|t| t == table),
            "{table} missing: {tables:?}"
        );
    }
}

/// The DDL of migration step 2 as it shipped in 0.2, frozen.
/// Applied after `V1_DDL` it builds a version 2 file without the current
/// migration list, so the step 2 to 3 upgrade is tested on real 0.2 bytes.
/// Never edited: a 0.2 file on disk never changes either.
const V2_DDL: &str = "
CREATE TABLE vector_index (
  name TEXT NOT NULL PRIMARY KEY CHECK (length(name) BETWEEN 1 AND 64),
  dims INTEGER NOT NULL CHECK (dims BETWEEN 1 AND 65536),
  kind TEXT NOT NULL CHECK (kind IN ('brute_force', 'hnsw')),
  params_json TEXT NOT NULL,
  generation INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0),
  created_at_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE chunk (
  key INTEGER PRIMARY KEY AUTOINCREMENT,
  index_name TEXT NOT NULL,
  id TEXT NOT NULL CHECK (length(id) BETWEEN 1 AND 256),
  text TEXT NOT NULL,
  meta_json TEXT NOT NULL,
  vector BLOB NOT NULL,
  UNIQUE (index_name, id)
) STRICT;

CREATE TABLE chunk_meta (
  chunk_key INTEGER NOT NULL,
  key TEXT NOT NULL,
  value TEXT NOT NULL,
  PRIMARY KEY (chunk_key, key)
) STRICT, WITHOUT ROWID;

CREATE INDEX chunk_meta_lookup ON chunk_meta (key, value, chunk_key);

CREATE VIRTUAL TABLE chunk_fts USING fts5(
  text,
  content = 'chunk',
  content_rowid = 'key',
  tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TABLE index_page (
  index_name TEXT NOT NULL,
  page INTEGER NOT NULL CHECK (page >= 0),
  bytes BLOB NOT NULL,
  PRIMARY KEY (index_name, page)
) STRICT, WITHOUT ROWID;

CREATE TABLE ingest_source (
  index_name TEXT NOT NULL,
  scope TEXT NOT NULL,
  source TEXT NOT NULL,
  content_hash TEXT NOT NULL,
  chunks INTEGER NOT NULL CHECK (chunks >= 0),
  status TEXT NOT NULL CHECK (status IN ('done', 'failed')),
  error TEXT,
  at_ms INTEGER NOT NULL,
  CHECK ((status = 'failed') = (error IS NOT NULL)),
  PRIMARY KEY (index_name, scope, source)
) STRICT, WITHOUT ROWID;
";

/// Writes a version 2 store at `path`: the 0.1 rows of `write_v1_file`,
/// three checkpoints of run `run` and one chunk row. Input: a path that
/// does not exist yet and the run id. Output: none; `user_version` is 2.
fn write_v2_file(path: &Path, run: RunId) {
    write_v1_file(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(V2_DDL).unwrap();
    for step in 0..3i64 {
        let state = serde_json::to_vec(&json!({"step": step, "note": "kept"})).unwrap();
        conn.execute(
            "INSERT INTO checkpoint (run_id, step, state_json) VALUES (?1, ?2, ?3)",
            rusqlite::params![run.to_string(), step, state],
        )
        .unwrap();
    }
    conn.execute_batch(
        "INSERT INTO chunk (index_name, id, text, meta_json, vector)
           VALUES ('docs', 'a', 'kept text', '{}', X'0000803F');",
    )
    .unwrap();
    conn.pragma_update(None, "user_version", 2).unwrap();
}

#[tokio::test]
async fn v2_store_file_migrates_and_keeps_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v2.db");
    let run = RunId::new();
    write_v2_file(&path, run);
    let before = v1_rows(&path);
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(pragma_i64(&path, "user_version"), i64::from(SCHEMA_VERSION));
    let history = store.history(run).await.unwrap();
    let expected: Vec<Checkpoint> = (0..3u64)
        .map(|step| Checkpoint {
            run_id: run,
            step,
            state: json!({"step": step, "note": "kept"}),
        })
        .collect();
    assert_eq!(history, expected);
    assert_eq!(store.latest(RunId::new()).await.unwrap(), None);
    assert!(store.branch_writes(run, 3).await.unwrap().is_empty());
    assert!(store.forks(run).await.unwrap().is_empty());
    drop(store);
    assert_eq!(v1_rows(&path), before);
    let tables = table_names(&path);
    for table in ["branch_write", "run_fork", "chunk", "vector_index"] {
        assert!(
            tables.iter().any(|t| t == table),
            "{table} missing: {tables:?}"
        );
    }
    let chunks: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM chunk", [], |r| r.get(0))
        .unwrap();
    assert_eq!(chunks, 1);
}

/// The tables `release/0.4.1` adds as its step 3, verbatim, so a file
/// that release migrated can be built here without its code.
const V041_STEP_3: &str = "
CREATE TABLE usage_hold (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  amount INTEGER NOT NULL CHECK (amount > 0),
  expires_at_ms INTEGER NOT NULL
) STRICT;

CREATE INDEX usage_hold_expiry ON usage_hold (expires_at_ms);

CREATE TABLE usage_hold_key (
  hold INTEGER NOT NULL,
  ledger_key TEXT NOT NULL,
  PRIMARY KEY (ledger_key, hold)
) STRICT, WITHOUT ROWID;

CREATE INDEX usage_hold_key_hold ON usage_hold_key (hold);
";

#[tokio::test]
async fn v3_file_of_0_4_1_gets_every_0_5_table_and_keeps_its_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v3.db");
    let run = RunId::new();
    write_v2_file(&path, run);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V041_STEP_3).unwrap();
        conn.execute_batch(
            "INSERT INTO usage_hold (id, amount, expires_at_ms) VALUES (1, 500, 9000000000000);
             INSERT INTO usage_hold_key (hold, ledger_key) VALUES (1, 'team');",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 3).unwrap();
    }
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(pragma_i64(&path, "user_version"), i64::from(SCHEMA_VERSION));
    assert_eq!(store.history(run).await.unwrap().len(), 3);
    assert!(store.branch_writes(run, 3).await.unwrap().is_empty());
    assert!(store.forks(run).await.unwrap().is_empty());
    once_twice(&store, "team").await;
    drop(store);
    let tables = table_names(&path);
    for table in [
        "branch_write",
        "run_fork",
        "usage_hold",
        "usage_hold_key",
        "usage_op",
    ] {
        assert!(
            tables.iter().any(|t| t == table),
            "{table} missing: {tables:?}"
        );
    }
    let conn = Connection::open(&path).unwrap();
    let embedder: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('vector_index') WHERE name = 'embedder'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(embedder, 1);
    let held: (i64, String) = conn
        .query_row(
            "SELECT h.amount, k.ledger_key FROM usage_hold h JOIN usage_hold_key k ON k.hold = h.id",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(held, (500, "team".to_string()));
}

#[tokio::test]
async fn a_newer_file_is_refused_before_usage_op_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("newer-op.db");
    drop(SqliteStore::open(&path).await.unwrap());
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE IF EXISTS usage_op").unwrap();
        conn.pragma_update(None, "user_version", 9).unwrap();
    }
    assert!(SqliteStore::open(&path).await.is_err());
    assert!(!table_names(&path).iter().any(|t| t == "usage_op"));
    assert_eq!(pragma_i64(&path, "user_version"), 9);
}

#[tokio::test]
async fn a_current_file_opens_while_another_connection_holds_the_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("busy.db");
    drop(SqliteStore::open(&path).await.unwrap());
    let holder = Connection::open(&path).unwrap();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let opened = SqliteStore::builder(&path).busy_timeout_ms(50).open().await;
    holder.execute_batch("ROLLBACK").unwrap();
    assert!(
        opened.is_ok(),
        "open waited on the write lock: {:?}",
        opened.err()
    );
    assert_eq!(pragma_i64(&path, "user_version"), i64::from(SCHEMA_VERSION));
}

#[tokio::test]
async fn failing_step_2_leaves_version_1() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v1.db");
    write_v1_file(&path);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE ingest_source (x INTEGER)")
            .unwrap();
    }
    let before = v1_rows(&path);
    let err = SqliteStore::open(&path).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Store(m) if m.contains("migration step 2 failed")),
        "{err:?}"
    );
    assert_eq!(pragma_i64(&path, "user_version"), 1);
    assert_eq!(v1_rows(&path), before);
    let tables = table_names(&path);
    for table in [
        "vector_index",
        "chunk",
        "chunk_meta",
        "chunk_fts",
        "index_page",
    ] {
        assert!(
            !tables.iter().any(|t| t == table),
            "{table} left behind: {tables:?}"
        );
    }
}

#[tokio::test]
async fn fts5_is_available() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    drop(SqliteStore::open(&path).await.unwrap());
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "INSERT INTO chunk (index_name, id, text, meta_json, vector)
           VALUES ('docs', 'a', 'Résumé of the refund policy', '{}', X'0000803F');
         INSERT INTO chunk_fts (rowid, text) SELECT key, text FROM chunk;",
    )
    .unwrap();
    let hits: Vec<String> = conn
        .prepare("SELECT c.id FROM chunk_fts JOIN chunk c ON c.key = chunk_fts.rowid WHERE chunk_fts MATCH 'resume' ORDER BY bm25(chunk_fts)")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(hits, ["a"]);
}

#[tokio::test]
async fn file_reopens_at_the_same_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    drop(SqliteStore::open(&path).await.unwrap());
    let tables = table_names(&path);
    drop(SqliteStore::open(&path).await.unwrap());
    assert_eq!(pragma_i64(&path, "user_version"), i64::from(SCHEMA_VERSION));
    assert_eq!(SCHEMA_VERSION, 7);
    assert_eq!(table_names(&path), tables);
    assert_eq!(
        tables,
        [
            "blob_entry",
            "branch_write",
            "checkpoint",
            "chunk",
            "chunk_fts",
            "chunk_fts_config",
            "chunk_fts_data",
            "chunk_fts_docsize",
            "chunk_fts_idx",
            "chunk_meta",
            "index_page",
            "ingest_source",
            "interaction",
            "job",
            "lease_token",
            "memory_entry",
            "response_cache",
            "run_fork",
            "sqlite_sequence",
            "tool_interaction",
            "usage_hold",
            "usage_hold_key",
            "usage_op",
            "usage_total",
            "vector_index"
        ]
    );
    assert_eq!(pragma_i64(&path, "application_id"), 1_414_679_380);
}

#[tokio::test]
async fn file_uses_wal_and_full_sync_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = SqliteStore::open(&path).await.unwrap();
    assert_eq!(pragma_text(&path, "journal_mode"), "wal");
    drop(store);
}

#[cfg(unix)]
#[tokio::test]
async fn new_file_is_private_to_its_owner() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = SqliteStore::open(&path).await.unwrap();
    let wal = dir.path().join("store.db-wal");
    for file in [&path, &wal] {
        let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", file.display());
    }
    drop(store);
}

#[tokio::test]
async fn foreign_file_is_refused_and_left_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "application_id", 7).unwrap();
        conn.execute_batch("CREATE TABLE t (x INTEGER)").unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let err = SqliteStore::open(&path).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Store(m) if m.contains("not a troupekit store")),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(pragma_text(&path, "journal_mode"), "delete");
}

#[tokio::test]
async fn newer_file_is_refused_and_left_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("newer.db");
    drop(SqliteStore::open(&path).await.unwrap());
    {
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        conn.pragma_update(None, "user_version", 9).unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let err = SqliteStore::open(&path).await.unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains('9') && text.contains(&SCHEMA_VERSION.to_string()),
        "{text}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(pragma_text(&path, "journal_mode"), "delete");
}

#[tokio::test]
async fn versioned_file_without_the_id_is_refused_and_left_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("versioned.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE notes (x INTEGER)")
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let err = SqliteStore::open(&path).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Store(m) if m.contains("not a troupekit store")),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(pragma_text(&path, "journal_mode"), "delete");
    assert_eq!(pragma_i64(&path, "user_version"), 1);
    assert_eq!(table_names(&path), ["notes"]);
}

#[tokio::test]
async fn table_named_like_an_internal_one_is_still_foreign() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lookalike.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sqliteXnotes (x INTEGER)")
            .unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let err = SqliteStore::open(&path).await.unwrap_err();
    assert!(
        matches!(&err, CoreError::Store(m) if m.contains("not a troupekit store")),
        "{err:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(table_names(&path), ["sqliteXnotes"]);
}

#[cfg(unix)]
#[tokio::test]
async fn dangling_symlink_path_is_a_store_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("link.db");
    std::os::unix::fs::symlink(dir.path().join("missing.db"), &path).unwrap();
    let err = SqliteStore::open(&path).await.unwrap_err();
    assert!(matches!(&err, CoreError::Store(_)), "{err:?}");
}

/// A run id 0.4 made with `RunId::new` (UUID v7), and one it derived from
/// that run with key `f:0` (UUID v8), as the text 0.4 stored.
const RUN_0_4: &str = "019ad2b4-7c1e-7a3f-9b2d-4e5f60718293";
const CHILD_0_4: &str = "4d6f7688-0d51-859e-b599-45eafe638f76";

/// Writes a store at `path` in the 0.4.0 layout (schema version 2) with
/// run ids as 0.4 wrote them: two checkpoints of `RUN_0_4`, one of
/// `CHILD_0_4` and a pending job for each. The id text is literal, never
/// made by this build. Input: a path that does not exist yet.
fn write_0_4_file(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(V1_DDL).unwrap();
    conn.execute_batch(V2_DDL).unwrap();
    for (run, step) in [(RUN_0_4, 0i64), (RUN_0_4, 1), (CHILD_0_4, 0)] {
        let state = serde_json::to_vec(&json!({"run_id": run, "step": step})).unwrap();
        conn.execute(
            "INSERT INTO checkpoint (run_id, step, state_json) VALUES (?1, ?2, ?3)",
            rusqlite::params![run, step, state],
        )
        .unwrap();
    }
    for (run, due) in [(RUN_0_4, 10i64), (CHILD_0_4, 20)] {
        conn.execute(
            "INSERT INTO job (run_id, state, claim_at_ms, attempts) VALUES (?1, 'pending', ?2, 0)",
            rusqlite::params![run, due],
        )
        .unwrap();
    }
    conn.pragma_update(None, "user_version", 2).unwrap();
}

#[tokio::test]
async fn run_ids_written_by_0_4_still_parse() {
    use troupekit_core::store::JobQueue;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v0_4.db");
    write_0_4_file(&path);
    let store = SqliteStore::open(&path).await.unwrap();
    let run: RunId = RUN_0_4.parse().unwrap();
    let child: RunId = CHILD_0_4.parse().unwrap();
    assert_eq!(run.to_string(), RUN_0_4);
    assert_eq!(child.to_string(), CHILD_0_4);
    assert_eq!(RunId::derived(run, "f:0"), child, "derived ids match 0.4");
    let history = store.history(run).await.unwrap();
    assert_eq!(history.iter().map(|cp| cp.step).collect::<Vec<_>>(), [0, 1]);
    assert!(history.iter().all(|cp| cp.run_id == run));
    let state_id: RunId = serde_json::from_value(history[1].state["run_id"].clone()).unwrap();
    assert_eq!(state_id, run);
    let latest = store.latest(child).await.unwrap().unwrap();
    assert_eq!((latest.run_id, latest.step), (child, 0));
    let leases = store.claim_due(10, 500).await.unwrap();
    let mut claimed: Vec<String> = leases.iter().map(|l| l.run_id.to_string()).collect();
    claimed.sort();
    let mut expected = vec![RUN_0_4.to_string(), CHILD_0_4.to_string()];
    expected.sort();
    assert_eq!(claimed, expected);
}

/// Records 700 under `key` twice with one op and 50 once with another,
/// and checks the repeat added nothing. Input: the store and a key.
async fn once_twice(store: &SqliteStore, key: &str) {
    use troupekit_core::event::Usage;
    use troupekit_core::store::UsageLedger;
    let spend = |micros| Usage {
        cost_usd_micros: micros,
        ..Usage::default()
    };
    let before = store.period_total(key).await.unwrap();
    store
        .record_once(key, spend(700), "run:1:0@7")
        .await
        .unwrap();
    store
        .record_once(key, spend(700), "run:1:0@7")
        .await
        .unwrap();
    store
        .record_once(key, spend(50), "run:1:0@8")
        .await
        .unwrap();
    assert_eq!(store.period_total(key).await.unwrap(), before + 750);
}

#[tokio::test]
async fn a_repeated_op_records_once_across_a_reopen() {
    use troupekit_core::event::Usage;
    use troupekit_core::store::UsageLedger;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.db");
    let store = SqliteStore::open(&path).await.unwrap();
    once_twice(&store, "user:ada").await;
    drop(store);
    let store = SqliteStore::open(&path).await.unwrap();
    let spend = Usage {
        cost_usd_micros: 700,
        ..Usage::default()
    };
    store
        .record_once("user:ada", spend, "run:1:0@7")
        .await
        .unwrap();
    assert_eq!(store.period_total("user:ada").await.unwrap(), 750);
}
