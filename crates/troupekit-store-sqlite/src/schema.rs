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

/// The record-once table, text for text 0.5's step 6, made on a version 3
/// file after `migrate` without a version change. 0.5's step 6 then finds
/// it in place and leaves it, since both statements say `IF NOT EXISTS`.
/// Never edited.
pub(crate) const USAGE_OP: &str = "
CREATE TABLE IF NOT EXISTS usage_op (
  op TEXT NOT NULL CHECK (length(op) BETWEEN 1 AND 512),
  ledger_key TEXT NOT NULL,
  at_ms INTEGER NOT NULL,
  PRIMARY KEY (op, ledger_key)
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS usage_op_at ON usage_op (at_ms);
";

/// Makes `usage_op` with `USAGE_OP` on a file at version `latest`, left
/// at that version. When the table and its index are already there it
/// only reads, so open never waits on another writer for it; otherwise it
/// makes them in one `BEGIN IMMEDIATE` transaction. A file at any other
/// version is refused untouched. Output: `Ok` or `CoreError::Store`.
pub(crate) fn make_usage_op(conn: &mut Connection, latest: u32) -> Result<(), CoreError> {
    if usage_op_made(conn)? {
        return at_version(read_header(conn)?, latest);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)?;
    at_version(read_header(&tx)?, latest)?;
    tx.execute_batch(USAGE_OP).map_err(db)?;
    assert!(usage_op_made(&tx)?, "usage_op and its index were made");
    assert_eq!(
        read_header(&tx)?.user_version,
        latest,
        "usage_op keeps the version"
    );
    tx.commit().map_err(db)
}

/// Tells whether the file has both the `usage_op` table and its
/// `usage_op_at` index, in one read. Input: the connection.
/// Output: true when both are there, or the database error.
fn usage_op_made(conn: &Connection) -> Result<bool, CoreError> {
    let found: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE \
             (type = 'table' AND name = 'usage_op') OR (type = 'index' AND name = 'usage_op_at')",
            [],
            |row| row.get(0),
        )
        .map_err(db)?;
    assert!((0..=2).contains(&found), "one table and one index");
    Ok(found == 2)
}

/// Refuses a `header` whose version is not `latest`, such as a file a
/// newer troupekit migrated meanwhile. Input: the header and the latest
/// version. Output: `Ok` or `CoreError::Store`.
fn at_version(header: Header, latest: u32) -> Result<(), CoreError> {
    let version = header.user_version;
    if version != latest {
        return Err(CoreError::Store(format!(
            "store is version {version}, this troupekit reads up to {latest}"
        )));
    }
    Ok(())
}

/// Ordered migration scripts. Step `n` takes a file from version `n - 1`
/// to `n`. A released step is never edited; a schema change is a new step
/// appended at the end.
pub(crate) const STEPS: &[&str] = &[STEP_1, STEP_2, STEP_3];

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
/// commits meanwhile is seen whole or not at all. Input: an open
/// connection. Output: the header, or `CoreError::Store` when the file
/// cannot be read, for example a wrong key.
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
/// Output: `Ok` when migrating is safe.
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
/// sets `user_version` to `steps.len()`. A file already at that version is
/// only read, so open never waits on another writer for it; below it the
/// version is read again inside the transaction. Any error rolls back every
/// step of this call. Output: the version the file is at afterwards.
pub(crate) fn migrate(conn: &mut Connection, steps: &[&str]) -> Result<u32, CoreError> {
    let latest = u32::try_from(steps.len()).expect("step list fits in u32");
    assert!(latest > 0, "migration step list is empty");
    let seen = read_header(conn)?;
    check_header(seen, latest)?;
    if seen.user_version == latest {
        assert_eq!(
            seen.application_id, APPLICATION_ID,
            "a versioned file has the id"
        );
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
                "job",
                "lease_token",
                "memory_entry",
                "sqlite_sequence",
                "usage_hold",
                "usage_hold_key",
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
        conn.pragma_update(None, "user_version", 5).unwrap();
        let err = migrate(&mut conn, STEPS).unwrap_err();
        assert_eq!(
            err,
            CoreError::Store(format!(
                "store is version 5, this troupekit reads up to {}",
                crate::SCHEMA_VERSION
            ))
        );
        assert_eq!(read_header(&conn).unwrap().user_version, 5);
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

    #[test]
    fn usage_op_in_place_is_checked_without_the_write_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("op.db");
        let mut conn = Connection::open(&path).unwrap();
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"));
        migrate(&mut conn, STEPS).unwrap();
        make_usage_op(&mut conn, crate::SCHEMA_VERSION).unwrap();
        let holder = Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        conn.busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        make_usage_op(&mut conn, crate::SCHEMA_VERSION).unwrap();
        holder.execute_batch("ROLLBACK").unwrap();
        assert_eq!(
            read_header(&conn).unwrap().user_version,
            crate::SCHEMA_VERSION
        );
    }
}
