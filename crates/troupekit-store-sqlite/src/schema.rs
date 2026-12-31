use crate::db;
use rusqlite::{Connection, TransactionBehavior};
use troupekit_core::error::CoreError;

/// The `application_id` of every troupekit store file.
/// It is `0x54524B54`, the ASCII bytes `TRKT`.
/// A file with another non-zero id is refused.
pub(crate) const APPLICATION_ID: i32 = 1_414_679_380;

const STEP_1: &str = "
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

const STEP_2: &str = "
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

const STEP_3: &str = "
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

const STEP_4: &str = "
CREATE TABLE branch_write (
  run_id TEXT NOT NULL,
  step INTEGER NOT NULL CHECK (step >= 0),
  branch INTEGER NOT NULL CHECK (branch BETWEEN 0 AND 4294967295),
  node TEXT NOT NULL,
  write_json BLOB NOT NULL,
  PRIMARY KEY (run_id, step, branch)
) STRICT, WITHOUT ROWID;

CREATE TABLE run_fork (
  child TEXT NOT NULL PRIMARY KEY,
  parent TEXT NOT NULL,
  parent_step INTEGER NOT NULL CHECK (parent_step >= 0),
  CHECK (child <> parent)
) STRICT, WITHOUT ROWID;

CREATE INDEX run_fork_parent ON run_fork (parent, child);
";

const STEP_5: &str = "
ALTER TABLE vector_index ADD COLUMN embedder TEXT CHECK (embedder IS NULL OR length(embedder) BETWEEN 1 AND 256);
";

const STEP_6: &str = "
CREATE TABLE IF NOT EXISTS usage_op (
  op TEXT NOT NULL CHECK (length(op) BETWEEN 1 AND 512),
  ledger_key TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  PRIMARY KEY (op, ledger_key)
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS usage_op_at ON usage_op (at_ms);
";

const STEP_7: &str = "
CREATE TABLE interaction (
  run_id TEXT NOT NULL,
  step INTEGER NOT NULL CHECK (step >= 0),
  seq INTEGER NOT NULL CHECK (seq >= 0),
  row_json BLOB NOT NULL,
  PRIMARY KEY (run_id, step, seq)
) STRICT, WITHOUT ROWID;

CREATE TABLE tool_interaction (
  run_id TEXT NOT NULL,
  step INTEGER NOT NULL CHECK (step >= 0),
  call_id TEXT NOT NULL,
  row_json BLOB NOT NULL,
  PRIMARY KEY (run_id, step, call_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE response_cache (
  id INTEGER PRIMARY KEY,
  scope TEXT NOT NULL,
  key BLOB NOT NULL,
  key_hash INTEGER NOT NULL,
  reply_json BLOB NOT NULL,
  expires_ms INTEGER NOT NULL
) STRICT;

CREATE INDEX response_cache_hash ON response_cache (scope, key_hash);
CREATE INDEX response_cache_expiry ON response_cache (expires_ms);
";

const STEP_8: &str = "
ALTER TABLE job ADD COLUMN private INTEGER NOT NULL DEFAULT 0
  CHECK (private IN (0, 1) AND (private = 0 OR state = 'failed'
    OR (state = 'leased' AND next_due_ms IS NULL)));
ALTER TABLE job ADD COLUMN held_error TEXT
  CHECK (held_error IS NULL OR (private = 1 AND state = 'leased'));
ALTER TABLE job ADD COLUMN held_done INTEGER NOT NULL DEFAULT 0
  CHECK (held_done IN (0, 1) AND (held_done = 0 OR
    (private = 1 AND state = 'leased' AND held_error IS NULL)));
";

/// Ordered migration scripts. Step `n` takes a file from version `n - 1`
/// to `n`. A released step is never edited; a schema change is a new step
/// appended at the end. Step 3 is the step v0.4.1 released; 0.5's steps
/// follow it, so a file opened by 0.4.1 gets every 0.5 table.
pub(crate) const STEPS: &[&str] = &[
    STEP_1, STEP_2, STEP_3, STEP_4, STEP_5, STEP_6, STEP_7, STEP_8,
];

/// What the header of a store file says before any migration.
/// Read by `read_header` on any connection, keyed or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) application_id: i32,
    pub(crate) user_version: u32,
    pub(crate) has_tables: bool,
}

/// Reads `application_id`, `user_version` and whether the file has tables
/// in one statement, so one snapshot: another connection's migration that
/// commits meanwhile is seen whole or not at all. A file that cannot be
/// read, for example under a wrong key, is `CoreError::Store`.
pub(crate) fn read_header(conn: &Connection) -> Result<Header, CoreError> {
    let (application_id, user_version, has_tables): (i32, i64, bool) = conn
        .query_row(
            "SELECT a.application_id, v.user_version, \
             EXISTS (SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite\\_%' ESCAPE '\\') \
             FROM pragma_application_id AS a, pragma_user_version AS v",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(db)?;
    let user_version = u32::try_from(user_version)
        .map_err(|_| CoreError::Store(format!("corrupt store: bad version {user_version}")))?;
    Ok(Header {
        application_id,
        user_version,
        has_tables,
    })
}

/// Refuses a header this troupekit must not touch: a foreign
/// `application_id`, a versioned file without the troupekit id, an
/// unversioned file that already has tables, or a version above `latest`.
pub(crate) fn check_header(header: Header, latest: u32) -> Result<(), CoreError> {
    if header.application_id != 0 && header.application_id != APPLICATION_ID {
        return Err(CoreError::Store("not a troupekit store".into()));
    }
    if header.user_version > 0 && header.application_id != APPLICATION_ID {
        return Err(CoreError::Store("not a troupekit store".into()));
    }
    if header.user_version == 0 && header.has_tables {
        return Err(CoreError::Store("not a troupekit store".into()));
    }
    if header.user_version > latest {
        return Err(CoreError::Store(format!(
            "store is version {}, this troupekit reads up to {latest}",
            header.user_version
        )));
    }
    Ok(())
}

/// Applies the missing `steps` in one `BEGIN IMMEDIATE` transaction and
/// sets `user_version` to `steps.len()`; a file already at that version
/// is only read, so opening it never waits on another writer. Any error
/// rolls back every step of this call. Returns the version the file is at
/// afterwards.
pub(crate) fn migrate(conn: &mut Connection, steps: &[&str]) -> Result<u32, CoreError> {
    let latest = u32::try_from(steps.len()).expect("step list fits in u32");
    assert!(latest > 0, "migration step list is empty");
    let current = read_header(conn)?;
    check_header(current, latest)?;
    if current.user_version == latest {
        return Ok(latest);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)?;
    let header = read_header(&tx)?;
    check_header(header, latest)?;
    let from = header.user_version;
    for (index, step) in steps.iter().enumerate().skip(from as usize) {
        tx.execute_batch(step)
            .map_err(|e| CoreError::Store(format!("migration step {} failed: {e}", index + 1)))?;
    }
    tx.pragma_update(None, "user_version", latest).map_err(db)?;
    let after = read_header(&tx)?;
    assert_eq!(after.user_version, latest, "user_version not written");
    assert!(
        from == latest || after.application_id == APPLICATION_ID,
        "step 1 sets the id"
    );
    tx.commit().map_err(db)?;
    Ok(latest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    fn tables(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    /// Step 3 exactly as v0.4.1 released it. A file 0.4.1 opened is at
    /// version 3 with these tables.
    const RELEASED_0_4_1_STEP_3: &str = "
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

    fn columns(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY name")
            .unwrap();
        let rows = stmt.query_map([table], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    /// Step 6 exactly as the 0.5 line ships it and 0.4.3 copies it byte for
    /// byte: the record-once op table, created only when missing, so a
    /// version 3 file that 0.4.3 gave the table still migrates. A file that
    /// has it at version 6 gets the cache tables from step 7.
    const LANDED_0_5_STEP_6: &str = "
CREATE TABLE IF NOT EXISTS usage_op (
  op TEXT NOT NULL CHECK (length(op) BETWEEN 1 AND 512),
  ledger_key TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  PRIMARY KEY (op, ledger_key)
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS usage_op_at ON usage_op (at_ms);
";

    /// An up-to-date file opens while another connection holds the write
    /// lock: migrate only reads its version and takes no write lock.
    #[test]
    fn an_up_to_date_file_migrates_while_another_connection_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("busy.db");
        let mut first = Connection::open(&path).unwrap();
        assert_eq!(migrate(&mut first, STEPS).unwrap(), crate::SCHEMA_VERSION);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut conn = Connection::open(&path).unwrap();
        conn.busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        assert_eq!(migrate(&mut conn, STEPS).unwrap(), crate::SCHEMA_VERSION);
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn step_6_is_the_record_once_step_the_0_5_line_landed() {
        assert_eq!(STEPS[5], LANDED_0_5_STEP_6);
        assert_eq!(crate::SCHEMA_VERSION, 8);
    }

    /// A version 3 file that 0.4.3 gave the record-once table at open, with
    /// the step 6 text, migrates to the latest version. The table keeps
    /// refusing an empty op and still takes each (op, key) pair once.
    #[test]
    fn a_version_3_file_that_already_has_the_op_table_migrates() {
        let mut conn = memory();
        assert_eq!(migrate(&mut conn, &STEPS[..3]).unwrap(), 3);
        conn.execute_batch(STEPS[5]).unwrap();
        assert_eq!(read_header(&conn).unwrap().user_version, 3);
        assert_eq!(migrate(&mut conn, STEPS).unwrap(), crate::SCHEMA_VERSION);
        assert_eq!(
            read_header(&conn).unwrap().user_version,
            crate::SCHEMA_VERSION
        );
        let insert = |conn: &Connection, op: &str| {
            conn.execute(
                "INSERT INTO usage_op (op, ledger_key, at_ms) VALUES (?1, 'user:1', 1)",
                [op],
            )
        };
        insert(&conn, "r:1@0#0").unwrap();
        assert!(
            insert(&conn, "r:1@0#0").is_err(),
            "an (op, key) pair is taken once"
        );
        assert!(insert(&conn, "").is_err(), "an empty op is refused");
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage_op", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 1);
    }

    /// Opens a version 6 file holding one record-once op through the
    /// store. The file must reach the newest version with the cache
    /// tables, and the kept op must still stop a repeated record from
    /// counting again.
    #[tokio::test]
    async fn a_version_6_file_gets_the_cache_tables_and_keeps_its_ops() {
        use troupekit_core::store::UsageLedger;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v6.db");
        let now_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        {
            let mut conn = Connection::open(&path).unwrap();
            assert_eq!(migrate(&mut conn, &STEPS[..6]).unwrap(), 6);
            assert!(!tables(&conn).iter().any(|t| t == "response_cache"));
            conn.execute(
                "INSERT INTO usage_op (op, ledger_key, at_ms) VALUES ('r:1@0#0', 'user:1', ?1)",
                [now_ms],
            )
            .unwrap();
        }
        let store = crate::SqliteStore::open(&path).await.unwrap();
        let usage = troupekit_core::event::Usage {
            cost_usd_micros: 40,
            ..Default::default()
        };
        store.record_once("user:1", usage, "r:1@0#0").await.unwrap();
        assert_eq!(
            store.period_total("user:1").await.unwrap(),
            0,
            "an op the version 6 file kept counted again after the upgrade"
        );
        store.record_once("user:1", usage, "r:1@0#1").await.unwrap();
        assert_eq!(store.period_total("user:1").await.unwrap(), 40);
        drop(store);
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            read_header(&conn).unwrap().user_version,
            crate::SCHEMA_VERSION
        );
        let names = tables(&conn);
        for table in [
            "usage_op",
            "interaction",
            "tool_interaction",
            "response_cache",
        ] {
            assert!(
                names.iter().any(|n| n == table),
                "{table} missing: {names:?}"
            );
        }
    }

    /// A version 7 file with a pending and a leased job migrates to the
    /// newest version with both jobs kept and neither private, so a worker
    /// still takes a queued job and an expired worker lease. A private row
    /// must be a lease with no enqueue during it.
    #[test]
    fn a_version_7_file_keeps_its_jobs_and_none_is_private() {
        let mut conn = memory();
        assert_eq!(migrate(&mut conn, &STEPS[..7]).unwrap(), 7);
        conn.execute_batch(
            "INSERT INTO job (run_id, state, claim_at_ms, attempts) VALUES ('p', 'pending', 5, 0);
             INSERT INTO job (run_id, state, claim_at_ms, token, attempts) VALUES ('l', 'leased', 9, 3, 1);",
        )
        .unwrap();
        assert_eq!(migrate(&mut conn, STEPS).unwrap(), crate::SCHEMA_VERSION);
        let private: Vec<(String, i64)> = conn
            .prepare("SELECT run_id, private FROM job ORDER BY run_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(private, [("l".to_string(), 0), ("p".to_string(), 0)]);
        let insert = |sql: &str| conn.execute_batch(sql);
        assert!(insert(
            "INSERT INTO job (run_id, state, claim_at_ms, attempts, private) VALUES ('q', 'pending', 5, 0, 1)"
        )
        .is_err(), "a pending job was private");
        assert!(insert(
            "INSERT INTO job (run_id, state, claim_at_ms, token, next_due_ms, attempts, private) VALUES ('n', 'leased', 9, 4, 7, 0, 1)"
        )
        .is_err(), "a private lease had an enqueue");
        insert(
            "INSERT INTO job (run_id, state, claim_at_ms, token, attempts, private) VALUES ('k', 'leased', 9, 5, 0, 1)",
        )
        .unwrap();
        insert(
            "INSERT INTO job (run_id, state, error, attempts, private) VALUES ('f', 'failed', 'x', 0, 1)",
        )
        .unwrap();
        assert!(insert(
            "INSERT INTO job (run_id, state, claim_at_ms, token, attempts, held_error) VALUES ('w', 'leased', 9, 6, 0, 'x')"
        )
        .is_err(), "a worker lease held a failure");
        assert!(insert(
            "INSERT INTO job (run_id, state, error, attempts, private, held_error) VALUES ('g', 'failed', 'x', 0, 1, 'x')"
        )
        .is_err(), "a failed job held a failure");
        insert(
            "INSERT INTO job (run_id, state, claim_at_ms, token, attempts, private, held_error) VALUES ('h', 'leased', 9, 7, 0, 1, 'x')",
        )
        .unwrap();
        assert!(insert(
            "INSERT INTO job (run_id, state, claim_at_ms, token, attempts, held_done) VALUES ('d', 'leased', 9, 8, 0, 1)"
        )
        .is_err(), "a worker lease held a done job");
        assert!(insert(
            "INSERT INTO job (run_id, state, claim_at_ms, token, attempts, private, held_error, held_done) VALUES ('e', 'leased', 9, 9, 0, 1, 'x', 1)"
        )
        .is_err(), "a lease held a failure and a done job");
        insert(
            "INSERT INTO job (run_id, state, claim_at_ms, token, attempts, private, held_done) VALUES ('i', 'leased', 9, 10, 0, 1, 1)",
        )
        .unwrap();
    }

    #[test]
    fn step_3_is_the_step_0_4_1_released() {
        assert_eq!(STEPS[2], RELEASED_0_4_1_STEP_3);
    }

    #[test]
    fn a_file_0_4_1_opened_gets_every_later_table() {
        let mut conn = memory();
        assert_eq!(
            migrate(&mut conn, &[STEP_1, STEP_2, RELEASED_0_4_1_STEP_3]).unwrap(),
            3
        );
        assert_eq!(migrate(&mut conn, STEPS).unwrap(), crate::SCHEMA_VERSION);
        let names = tables(&conn);
        for table in ["usage_hold", "usage_hold_key", "branch_write", "run_fork"] {
            assert!(
                names.iter().any(|n| n == table),
                "{table} missing: {names:?}"
            );
        }
        assert!(
            columns(&conn, "vector_index")
                .iter()
                .any(|c| c == "embedder"),
            "vector_index.embedder missing"
        );
    }

    #[test]
    fn fresh_database_migrates_to_latest() {
        let mut conn = memory();
        assert_eq!(migrate(&mut conn, STEPS).unwrap(), crate::SCHEMA_VERSION);
        let header = read_header(&conn).unwrap();
        assert_eq!(header.user_version, crate::SCHEMA_VERSION);
        assert_eq!(header.application_id, APPLICATION_ID);
        assert_eq!(
            tables(&conn),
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
        let last: i64 = conn
            .query_row("SELECT last FROM lease_token", [], |r| r.get(0))
            .unwrap();
        assert_eq!(last, 0);
    }

    #[test]
    fn header_read_beside_a_first_migration_is_never_mixed() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};
        let files: u32 = 200;
        for _ in 0..files {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("race.db");
            let mut writer = Connection::open(&path).unwrap();
            let mode: String = writer
                .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
                .unwrap();
            assert!(mode.eq_ignore_ascii_case("wal"));
            let reader = Connection::open(&path).unwrap();
            reader
                .busy_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let started = Arc::new(Barrier::new(2));
            let migrated = Arc::new(AtomicBool::new(false));
            let watcher = std::thread::spawn({
                let started = Arc::clone(&started);
                let migrated = Arc::clone(&migrated);
                move || {
                    let mut reads: u64 = 0;
                    loop {
                        let last = migrated.load(Ordering::Acquire);
                        let header = read_header(&reader).unwrap();
                        let checked = check_header(header, crate::SCHEMA_VERSION);
                        assert!(checked.is_ok(), "mixed header {header:?}: {checked:?}");
                        reads += 1;
                        if reads == 1 {
                            started.wait();
                        }
                        if last {
                            return (reads, header);
                        }
                    }
                }
            });
            started.wait();
            migrate(&mut writer, STEPS).unwrap();
            migrated.store(true, Ordering::Release);
            let (reads, last) = watcher.join().unwrap();
            assert!(reads >= 2);
            assert_eq!(last.user_version, crate::SCHEMA_VERSION);
            assert_eq!(last.application_id, APPLICATION_ID);
        }
    }

    #[test]
    fn second_migration_changes_nothing() {
        let mut conn = memory();
        migrate(&mut conn, STEPS).unwrap();
        let before = tables(&conn);
        assert_eq!(migrate(&mut conn, STEPS).unwrap(), crate::SCHEMA_VERSION);
        assert_eq!(tables(&conn), before);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM lease_token", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn newer_file_is_refused_with_both_versions() {
        let mut conn = memory();
        migrate(&mut conn, STEPS).unwrap();
        let newer = crate::SCHEMA_VERSION + 1;
        conn.pragma_update(None, "user_version", newer).unwrap();
        let err = migrate(&mut conn, STEPS).unwrap_err();
        assert_eq!(
            err,
            CoreError::Store(format!(
                "store is version {newer}, this troupekit reads up to {}",
                crate::SCHEMA_VERSION
            ))
        );
        assert_eq!(read_header(&conn).unwrap().user_version, newer);
    }

    #[test]
    fn foreign_application_id_is_refused() {
        let mut conn = memory();
        conn.pragma_update(None, "application_id", 42).unwrap();
        let err = migrate(&mut conn, STEPS).unwrap_err();
        assert_eq!(err, CoreError::Store("not a troupekit store".into()));
        assert!(tables(&conn).is_empty());
    }

    #[test]
    fn unversioned_database_with_tables_is_refused() {
        let mut conn = memory();
        conn.execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        let err = migrate(&mut conn, STEPS).unwrap_err();
        assert_eq!(err, CoreError::Store("not a troupekit store".into()));
        assert_eq!(tables(&conn), ["other"]);
        assert_eq!(read_header(&conn).unwrap().user_version, 0);
    }

    #[test]
    fn versioned_database_without_the_id_is_refused() {
        let mut conn = memory();
        conn.execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        let err = migrate(&mut conn, STEPS).unwrap_err();
        assert_eq!(err, CoreError::Store("not a troupekit store".into()));
        assert_eq!(tables(&conn), ["other"]);
        let header = read_header(&conn).unwrap();
        assert_eq!(header.user_version, 1);
        assert_eq!(header.application_id, 0);
    }

    #[test]
    fn failing_step_rolls_back_every_step() {
        let mut conn = memory();
        let steps = [STEP_1, "CREATE TABLE broken (;"];
        let err = migrate(&mut conn, &steps).unwrap_err();
        assert!(
            matches!(&err, CoreError::Store(m) if m.contains("step 2")),
            "{err:?}"
        );
        let header = read_header(&conn).unwrap();
        assert_eq!(header.user_version, 0);
        assert_eq!(header.application_id, 0);
        assert!(tables(&conn).is_empty());
    }
}
