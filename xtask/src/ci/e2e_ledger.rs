//! `cargo xtask e2e-ledger` (built with `--features ledger`): prints the
//! e2e run's spend in micro-dollars, read from the usage_total row keyed
//! $E2E_RUN_KEY in the SQLite file $E2E_SPEND_DB; 0 when the file or row is
//! missing. The e2e workflow feeds it to the results file.

use super::{code, fail};

/// Runs the command. Input: no arguments. Output: the exit code; the
/// total goes to stdout.
pub fn main(_args: &[String]) -> Result<u8, String> {
    let (Some(path), Some(key)) = (
        std::env::var_os("E2E_SPEND_DB"),
        std::env::var_os("E2E_RUN_KEY"),
    ) else {
        return code(Err(fail(1, "e2e-ledger: set E2E_SPEND_DB and E2E_RUN_KEY")));
    };
    let path = std::path::PathBuf::from(path);
    if !path.exists() {
        println!("0");
        return Ok(0);
    }
    code(total(&path, &key.to_string_lossy()).map(|micros| println!("{micros}")))
}

/// The ledger total for one run. Input: the database and ledger key.
/// Output: the cost in micro-dollars, 0 for no row.
#[cfg(feature = "ledger")]
pub(crate) fn total(path: &std::path::Path, key: &str) -> Result<i64, u8> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| fail(1, &format!("e2e-ledger: open {}: {e}", path.display())))?;
    let row: Option<Option<i64>> = db
        .query_row(
            "select cost_usd_micros from usage_total where ledger_key = ?",
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| fail(1, &format!("e2e-ledger: read {}: {e}", path.display())))?;
    let micros = row.flatten().unwrap_or(0);
    assert!(micros >= 0, "spend is never negative");
    Ok(micros)
}

/// Without the ledger feature there is no SQLite reader. Output: exit 2.
#[cfg(not(feature = "ledger"))]
pub(crate) fn total(_path: &std::path::Path, _key: &str) -> Result<i64, u8> {
    Err(fail(
        2,
        "e2e-ledger: run cargo run --locked -q -p xtask --features ledger -- e2e-ledger",
    ))
}

#[cfg(all(test, feature = "ledger"))]
mod tests {
    use super::*;

    #[test]
    fn reads_the_run_row_and_zero_for_another_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "create table usage_total (ledger_key text primary key, cost_usd_micros integer);
             insert into usage_total values ('run-1', 4200), ('run-2', null);",
        )
        .unwrap();
        drop(db);
        assert_eq!(total(&path, "run-1"), Ok(4200));
        assert_eq!(total(&path, "run-2"), Ok(0));
        assert_eq!(total(&path, "other"), Ok(0));
    }
}
