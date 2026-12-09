//! `cargo xtask e2e-ledger` (built with `--features ledger`): prints the
//! e2e run's spend in micro-dollars, read from the usage_total row keyed
//! $E2E_RUN_KEY in the SQLite file $E2E_SPEND_DB; 0 when the file or row is
//! missing. The e2e workflow feeds it to the results file. `run-examples`
//! adds each started example's declared worst case to the same row.

use super::{code, fail};

/// Runs the command. Input: no arguments to print the total, or `reserve-binding
/// python|kotlin` to add that binding row's worst case to the run row, refusing (exit 1)
/// when it would pass the e2e cap. Output: the exit code; the total goes to
/// stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    let (Some(path), Some(key)) = (
        std::env::var_os("E2E_SPEND_DB"),
        std::env::var_os("E2E_RUN_KEY"),
    ) else {
        return code(Err(fail(1, "e2e-ledger: set E2E_SPEND_DB and E2E_RUN_KEY")));
    };
    let path = std::path::PathBuf::from(path);
    if let Some(micros) = reserve_amount(args) {
        let key = key.to_string_lossy();
        return code(match micros {
            Err(why) => Err(fail(1, &format!("e2e-ledger: {why}"))),
            Ok(m) => super::run_examples::reserve_for_binding(&path, &key, m)
                .map(|total| println!("{total}"))
                .map_err(|why| fail(1, &format!("e2e-ledger: {why}"))),
        });
    }
    if !path.exists() {
        println!("0");
        return Ok(0);
    }
    code(total(&path, &key.to_string_lossy()).map(|micros| println!("{micros}")))
}

/// The amount of a `reserve-binding <name>` call. Input: the arguments.
/// Output: None when the call is not a reserve, else the binding's bound in
/// micro-dollars or why the call is invalid.
fn reserve_amount(args: &[String]) -> Option<Result<u64, String>> {
    if args.first().map(String::as_str) != Some("reserve-binding") {
        return None;
    }
    Some(match (args.get(1), args.len()) {
        (Some(name), 2) => super::run_examples::binding_bound(name)
            .ok_or_else(|| format!("unknown binding {name}, use python or kotlin")),
        _ => Err("usage: e2e-ledger reserve-binding python|kotlin".to_string()),
    })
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

/// Adds one example's spend to the run's ledger row, creating the table and
/// row when absent. Input: the database, ledger key and micro-dollars to
/// add. Output: the new run total in micro-dollars.
#[cfg(feature = "ledger")]
pub(crate) fn add(path: &std::path::Path, key: &str, micros: u64) -> Result<i64, u8> {
    use rusqlite::Connection;
    let micros = i64::try_from(micros).map_err(|_| fail(1, "e2e-ledger: spend overflows"))?;
    let db = Connection::open(path)
        .map_err(|e| fail(1, &format!("e2e-ledger: open {}: {e}", path.display())))?;
    db.execute_batch(
        "create table if not exists usage_total (
           ledger_key text not null primary key,
           input_tokens integer not null check (input_tokens >= 0),
           output_tokens integer not null check (output_tokens >= 0),
           cost_usd_micros integer not null check (cost_usd_micros >= 0)
         ) strict;",
    )
    .map_err(|e| fail(1, &format!("e2e-ledger: schema {}: {e}", path.display())))?;
    db.execute(
        "insert into usage_total (ledger_key, input_tokens, output_tokens, cost_usd_micros)
         values (?1, 0, 0, ?2)
         on conflict (ledger_key) do update set cost_usd_micros = cost_usd_micros + excluded.cost_usd_micros",
        rusqlite::params![key, micros],
    )
    .map_err(|e| fail(1, &format!("e2e-ledger: write {}: {e}", path.display())))?;
    drop(db);
    total(path, key)
}

/// Reserves a worst-case spend in the run's ledger row before the spend
/// can happen. Input: the database, ledger key, micro-dollars and the cap.
/// Output: the new total, or why it was refused: the ledger is unreadable
/// (treated as fully spent), the bound does not fit under the cap, or the
/// write failed. A missing file reads as 0.
pub(crate) fn reserve(
    path: &std::path::Path,
    key: &str,
    micros: u64,
    cap: u64,
) -> Result<u64, String> {
    let spent = if path.exists() {
        match total(path, key) {
            Ok(t) => {
                u64::try_from(t).map_err(|_| "e2e ledger holds a negative total".to_string())?
            }
            Err(_) => {
                return Err(format!(
                    "e2e ledger {} cannot be read, so its budget counts as used",
                    path.display()
                ));
            }
        }
    } else {
        0
    };
    if cap.saturating_sub(spent) < micros {
        return Err(format!(
            "its worst case of {micros} micro-dollars does not fit under the e2e cap of {cap} after {spent} already in the e2e ledger"
        ));
    }
    match add(path, key, micros) {
        Ok(t) => Ok(u64::try_from(t).unwrap_or(u64::MAX)),
        Err(_) => Err("its spend was not recorded in the e2e ledger".to_string()),
    }
}

/// Without the ledger feature there is no SQLite writer. Output: exit 2.
#[cfg(not(feature = "ledger"))]
pub(crate) fn add(_path: &std::path::Path, _key: &str, _micros: u64) -> Result<i64, u8> {
    Err(fail(
        2,
        "e2e-ledger: run cargo run --locked -q -p xtask --features ledger -- run-examples",
    ))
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
    fn reserve_arguments_parse_strictly() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(reserve_amount(&a(&[])), None);
        assert_eq!(reserve_amount(&a(&["other"])), None);
        assert_eq!(reserve_amount(&a(&["reserve", "200000"])), None);
        assert_eq!(
            reserve_amount(&a(&["reserve-binding", "python"])),
            Some(Ok(400_000))
        );
        assert_eq!(
            reserve_amount(&a(&["reserve-binding", "kotlin"])),
            Some(Ok(200_000))
        );
        for bad in [
            &["reserve-binding"][..],
            &["reserve-binding", "x"],
            &["reserve-binding", "python", "kotlin"],
        ] {
            assert!(matches!(reserve_amount(&a(bad)), Some(Err(_))), "{bad:?}");
        }
    }

    #[test]
    fn reserve_records_under_the_cap_and_refuses_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        assert_eq!(reserve(&path, "run-1", 200_000, 500_000), Ok(200_000));
        assert_eq!(reserve(&path, "run-1", 300_000, 500_000), Ok(500_000));
        assert!(reserve(&path, "run-1", 1, 500_000).is_err());
        assert_eq!(total(&path, "run-1"), Ok(500_000));
    }

    #[test]
    fn reserve_refuses_an_unreadable_ledger_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        std::fs::write(&path, b"not a database, not a database, not a database").unwrap();
        assert!(reserve(&path, "run-1", 1, 500_000).is_err());
    }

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

    #[test]
    fn adding_example_spend_accumulates_in_the_same_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        assert_eq!(add(&path, "run-1", 300), Ok(300));
        assert_eq!(add(&path, "run-1", 1_200), Ok(1_500));
        assert_eq!(add(&path, "run-2", 7), Ok(7));
        assert_eq!(total(&path, "run-1"), Ok(1_500));
        assert_eq!(total(&path, "run-2"), Ok(7));
    }

    #[test]
    fn adding_on_top_of_the_suite_rows_keeps_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "create table usage_total (ledger_key text not null primary key, input_tokens integer not null, output_tokens integer not null, cost_usd_micros integer not null);
             insert into usage_total values ('run-1', 5, 6, 4200);",
        )
        .unwrap();
        drop(db);
        assert_eq!(add(&path, "run-1", 800), Ok(5_000));
        let db = rusqlite::Connection::open(&path).unwrap();
        let tokens: (i64, i64) = db
            .query_row(
                "select input_tokens, output_tokens from usage_total where ledger_key = 'run-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(tokens, (5, 6));
    }
}
