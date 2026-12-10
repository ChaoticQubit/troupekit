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
    let (path, key) = match env_target(
        std::env::var_os("E2E_SPEND_DB"),
        std::env::var_os("E2E_RUN_KEY"),
    ) {
        Ok(Some(target)) => target,
        Ok(None) => return code(Err(fail(1, "e2e-ledger: set E2E_SPEND_DB and E2E_RUN_KEY"))),
        Err(why) => return code(Err(fail(1, &format!("e2e-ledger: {why}")))),
    };
    if let Some(micros) = reserve_amount(args) {
        return code(match micros {
            Err(why) => Err(fail(1, &format!("e2e-ledger: {why}"))),
            Ok(m) => super::run_examples::reserve_for_binding(&path, &key, m)
                .map(|total| println!("{total}"))
                .map_err(|why| fail(1, &format!("e2e-ledger: {why}"))),
        });
    }
    match path.try_exists() {
        Ok(false) => {
            println!("0");
            return Ok(0);
        }
        Ok(true) => {}
        Err(e) => {
            return code(Err(fail(
                1,
                &format!("e2e-ledger: cannot read {}: {e}", path.display()),
            )));
        }
    }
    code(total(&path, &key).map(|micros| println!("{micros}")))
}

/// The run key, as the e2e suite reads it. Input: the raw `E2E_RUN_KEY`.
/// Output: the key, or why it is refused: a non-UTF-8 or empty key would
/// name a different ledger row than the suite's spend.
pub(crate) fn run_key(raw: std::ffi::OsString) -> Result<String, String> {
    let key = raw
        .into_string()
        .map_err(|_| "E2E_RUN_KEY is not valid UTF-8".to_string())?;
    if key.is_empty() {
        return Err("E2E_RUN_KEY is empty".to_string());
    }
    Ok(key)
}

/// The e2e ledger named by the environment. Input: the raw `E2E_SPEND_DB` and
/// `E2E_RUN_KEY`. Output: None when neither is set, the path and key when both
/// are valid, or why not: exactly one set, an empty or relative path, or a bad key.
pub(crate) fn env_target(
    path: Option<std::ffi::OsString>,
    key: Option<std::ffi::OsString>,
) -> Result<Option<(std::path::PathBuf, String)>, String> {
    let (path, key) = match (path, key) {
        (None, None) => return Ok(None),
        (Some(path), Some(key)) => (path, key),
        (Some(_), None) => return Err("E2E_SPEND_DB is set but E2E_RUN_KEY is not".to_string()),
        (None, Some(_)) => return Err("E2E_RUN_KEY is set but E2E_SPEND_DB is not".to_string()),
    };
    if path.is_empty() {
        return Err("E2E_SPEND_DB is empty".to_string());
    }
    if !std::path::Path::new(&path).is_absolute() {
        return Err(format!(
            "E2E_SPEND_DB must be an absolute path, got {}",
            path.to_string_lossy()
        ));
    }
    Ok(Some((std::path::PathBuf::from(path), run_key(key)?)))
}

/// The amount of a `reserve-binding <name>` call. Input: the arguments.
/// Output: None for no arguments (the read), else the binding's bound in
/// micro-dollars or why the call is invalid; any other subcommand or arity
/// is invalid.
fn reserve_amount(args: &[String]) -> Option<Result<u64, String>> {
    let first = args.first()?;
    let usage = || "usage: e2e-ledger [reserve-binding python|kotlin]".to_string();
    if first != "reserve-binding" {
        return Some(Err(usage()));
    }
    Some(match (args.get(1), args.len()) {
        (Some(name), 2) => super::run_examples::binding_bound(name)
            .ok_or_else(|| format!("unknown binding {name}, use python or kotlin")),
        _ => Err(usage()),
    })
}

/// How long a ledger connection waits on another writer, in milliseconds.
#[cfg(feature = "ledger")]
const BUSY_MS: u64 = 10_000;

/// The hold-expiry cutoff: now in milliseconds. Output: the cutoff, or why
/// the clock cannot give one.
#[cfg(feature = "ledger")]
fn clock_ms() -> Result<i64, String> {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("clock: {e}"))?;
    i64::try_from(d.as_millis()).map_err(|_| "clock overflow".to_string())
}

/// Reads the run's total inside the caller's transaction, so spend and holds
/// come from one snapshot. Input: a connection or transaction, the ledger key
/// and the hold-expiry cutoff, sampled before the transaction began so a hold
/// that settled meanwhile is still counted once. Output: micro-dollars, 0 for
/// no row; the holds count when both of the store's hold tables exist, and
/// exactly one of them is an error. Errors name the reason only; the caller
/// adds the prefix and the path.
#[cfg(feature = "ledger")]
fn read_total(db: &rusqlite::Connection, key: &str, cutoff_ms: i64) -> Result<i64, String> {
    use rusqlite::OptionalExtension;
    let row: Option<Option<i64>> = db
        .query_row(
            "select cost_usd_micros from usage_total where ledger_key = ?",
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("read: {e}"))?;
    let spent = row.flatten().unwrap_or(0);
    assert!(spent >= 0, "spend is never negative");
    let tables: i64 = db
        .query_row(
            "select count(*) from sqlite_master where type = 'table' and name in ('usage_hold', 'usage_hold_key')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("read: {e}"))?;
    if tables == 1 {
        return Err("only one of usage_hold and usage_hold_key exists".to_string());
    }
    let held: i64 = if tables == 2 {
        db.query_row(
            "SELECT coalesce(sum(h.amount), 0) FROM usage_hold_key k \
             JOIN usage_hold h ON h.id = k.hold \
             WHERE k.ledger_key = ?1 AND h.expires_at_ms > ?2",
            rusqlite::params![key, cutoff_ms],
            |r| r.get(0),
        )
        .map_err(|e| format!("read holds: {e}"))?
    } else {
        0
    };
    assert!(held >= 0, "a hold is never negative");
    spent
        .checked_add(held)
        .ok_or_else(|| "spend and holds overflow".to_string())
}

/// The ledger total for one run: the `usage_total` cost plus the live holds
/// on the key, read in one transaction. Input: the database and ledger key.
/// Output: micro-dollars, see `read_total`.
#[cfg(feature = "ledger")]
pub(crate) fn total(path: &std::path::Path, key: &str) -> Result<i64, u8> {
    total_at(path, key, clock_ms)
}

/// `total` with the cutoff clock injected; it is called once, before the
/// read transaction begins.
#[cfg(feature = "ledger")]
fn total_at(
    path: &std::path::Path,
    key: &str,
    clock: impl FnOnce() -> Result<i64, String>,
) -> Result<i64, u8> {
    use rusqlite::{Connection, OpenFlags};
    let cutoff = clock().map_err(|why| fail(1, &format!("e2e-ledger: {why}")))?;
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| fail(1, &format!("e2e-ledger: open {}: {e}", path.display())))?;
    db.busy_timeout(std::time::Duration::from_millis(BUSY_MS))
        .map_err(|e| fail(1, &format!("e2e-ledger: open {}: {e}", path.display())))?;
    let tx = db
        .transaction()
        .map_err(|e| fail(1, &format!("e2e-ledger: read {}: {e}", path.display())))?;
    read_total(&tx, key, cutoff)
        .map_err(|why| fail(1, &format!("e2e-ledger: {}: {why}", path.display())))
}

/// Reserves a worst-case spend in the run's ledger row before the spend
/// can happen. Input: the database, ledger key, micro-dollars and the cap.
/// Output: the new total, or why it was refused. The check, the write and
/// the readback share one `BEGIN IMMEDIATE` transaction, so two reservers
/// cannot both pass the cap and a failed readback leaves no charge. xtask
/// never creates the file: the store makes it with its own schema, so a
/// missing, empty or unreadable ledger is refused and counts as fully spent.
///
/// # Errors
/// The file is missing or empty, cannot be read, the bound does not fit under
/// the cap, or the write or readback failed.
#[cfg(feature = "ledger")]
pub(crate) fn reserve(
    path: &std::path::Path,
    key: &str,
    micros: u64,
    cap: u64,
) -> Result<u64, String> {
    reserve_at(path, key, micros, cap, clock_ms)
}

/// `reserve` with the cutoff clock injected; it is called once, before the
/// reservation transaction begins.
#[cfg(feature = "ledger")]
fn reserve_at(
    path: &std::path::Path,
    key: &str,
    micros: u64,
    cap: u64,
    clock: impl FnOnce() -> Result<i64, String>,
) -> Result<u64, String> {
    use rusqlite::{Connection, OpenFlags, TransactionBehavior};
    let amount = i64::try_from(micros).map_err(|_| "its worst case overflows".to_string())?;
    let unreadable = |why: &dyn std::fmt::Display| {
        format!(
            "e2e ledger {} cannot be read ({why}), so its budget counts as used",
            path.display()
        )
    };
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "e2e ledger {} does not exist; the store creates it, xtask does not",
                path.display()
            ));
        }
        Err(e) => return Err(unreadable(&e)),
        Ok(m) if m.len() == 0 => {
            return Err(format!(
                "e2e ledger {} is empty; refusing to initialize it, its budget counts as used",
                path.display()
            ));
        }
        Ok(_) => {}
    }
    let cutoff = clock()?;
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| unreadable(&e))?;
    db.busy_timeout(std::time::Duration::from_millis(BUSY_MS))
        .map_err(|e| unreadable(&e))?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| unreadable(&e))?;
    let spent = read_total(&tx, key, cutoff).map_err(|why| unreadable(&why))?;
    let spent =
        u64::try_from(spent).map_err(|_| "e2e ledger holds a negative total".to_string())?;
    if cap.saturating_sub(spent) < micros {
        return Err(format!(
            "its worst case of {micros} micro-dollars does not fit under the e2e cap of {cap} after {spent} already in the e2e ledger"
        ));
    }
    let not_recorded = |why: &dyn std::fmt::Display| {
        format!("its spend was not recorded in the e2e ledger ({why})")
    };
    tx.execute(
        "insert into usage_total (ledger_key, input_tokens, output_tokens, cost_usd_micros)
         values (?1, 0, 0, ?2)
         on conflict (ledger_key) do update set cost_usd_micros = cost_usd_micros + excluded.cost_usd_micros",
        rusqlite::params![key, amount],
    )
    .map_err(|e| not_recorded(&e))?;
    let after = read_total(&tx, key, cutoff).map_err(|why| not_recorded(&why))?;
    tx.commit().map_err(|e| not_recorded(&e))?;
    Ok(u64::try_from(after).unwrap_or(u64::MAX))
}

/// Without the ledger feature there is no SQLite writer. Output: why.
#[cfg(not(feature = "ledger"))]
pub(crate) fn reserve(
    _path: &std::path::Path,
    _key: &str,
    _micros: u64,
    _cap: u64,
) -> Result<u64, String> {
    Err(
        "this xtask was built without --features ledger and cannot write the e2e ledger; rerun the same command as `cargo run --locked -p xtask --features ledger -- <same arguments>`"
            .to_string(),
    )
}

/// Without the ledger feature there is no SQLite reader. Output: exit 2.
#[cfg(not(feature = "ledger"))]
pub(crate) fn total(_path: &std::path::Path, _key: &str) -> Result<i64, u8> {
    Err(fail(
        2,
        "e2e-ledger: this xtask was built without --features ledger and cannot read the e2e ledger; rerun the same command as `cargo run --locked -p xtask --features ledger -- <same arguments>`",
    ))
}

#[cfg(all(test, feature = "ledger"))]
mod tests {
    use super::*;

    #[test]
    fn reserve_arguments_parse_strictly() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(reserve_amount(&a(&[])), None);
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
            &["other"],
            &["reserve", "200000"],
            &["reserve-bidning", "python"],
            &["reserve-binding", ""],
        ] {
            assert!(matches!(reserve_amount(&a(bad)), Some(Err(_))), "{bad:?}");
        }
    }

    #[test]
    fn reserve_records_under_the_cap_and_refuses_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        store_file(&path);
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
        store_file(&path);
        assert_eq!(reserve(&path, "run-1", 300, u64::MAX), Ok(300));
        assert_eq!(reserve(&path, "run-1", 1_200, u64::MAX), Ok(1_500));
        assert_eq!(reserve(&path, "run-2", 7, u64::MAX), Ok(7));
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
        assert_eq!(reserve(&path, "run-1", 800, u64::MAX), Ok(5_000));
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

    const HOLD_SCHEMA: &str = "create table usage_total (ledger_key text not null primary key, input_tokens integer not null, output_tokens integer not null, cost_usd_micros integer not null);
         create table usage_hold (id integer primary key autoincrement, amount integer not null, expires_at_ms integer not null);
         create table usage_hold_key (hold integer not null, ledger_key text not null, primary key (ledger_key, hold));";

    fn now_ms() -> i64 {
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    #[test]
    fn total_counts_live_holds_and_ignores_expired_and_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute("insert into usage_total values ('run-1', 0, 0, 1000)", [])
            .unwrap();
        let now = now_ms();
        for (id, amount, expires, key) in [
            (1, 300, now + 3_600_000, "run-1"),
            (2, 70, now - 1_000, "run-1"),
            (3, 5_000, now + 3_600_000, "run-2"),
            (4, 20, now + 3_600_000, "run-1"),
        ] {
            db.execute(
                "insert into usage_hold (id, amount, expires_at_ms) values (?1, ?2, ?3)",
                rusqlite::params![id, amount, expires],
            )
            .unwrap();
            db.execute(
                "insert into usage_hold_key (hold, ledger_key) values (?1, ?2)",
                rusqlite::params![id, key],
            )
            .unwrap();
        }
        drop(db);
        assert_eq!(total(&path, "run-1"), Ok(1_320));
        assert_eq!(total(&path, "run-2"), Ok(5_000));
        assert_eq!(total(&path, "none"), Ok(0));
    }

    #[test]
    fn a_live_hold_alone_counts_without_a_total_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute(
            "insert into usage_hold (id, amount, expires_at_ms) values (1, 90, ?1)",
            [now_ms() + 3_600_000],
        )
        .unwrap();
        db.execute("insert into usage_hold_key values (1, 'run-1')", [])
            .unwrap();
        drop(db);
        assert_eq!(total(&path, "run-1"), Ok(90));
    }

    #[test]
    fn a_half_present_hold_schema_is_an_error_not_zero() {
        for only in [
            "create table usage_hold (id integer primary key autoincrement, amount integer not null, expires_at_ms integer not null);",
            "create table usage_hold_key (hold integer not null, ledger_key text not null, primary key (ledger_key, hold));",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("spend.db");
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(
                "create table usage_total (ledger_key text not null primary key, input_tokens integer not null, output_tokens integer not null, cost_usd_micros integer not null);
                 insert into usage_total values ('run-1', 0, 0, 1000);",
            )
            .unwrap();
            db.execute_batch(only).unwrap();
            drop(db);
            assert!(total(&path, "run-1").is_err(), "{only}");
        }
    }

    #[test]
    fn no_hold_tables_at_all_counts_the_spend_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "create table usage_total (ledger_key text not null primary key, input_tokens integer not null, output_tokens integer not null, cost_usd_micros integer not null);
             insert into usage_total values ('run-1', 0, 0, 1000);",
        )
        .unwrap();
        drop(db);
        assert_eq!(total(&path, "run-1"), Ok(1_000));
    }

    #[test]
    fn reserve_counts_a_live_hold_against_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute(
            "insert into usage_hold (id, amount, expires_at_ms) values (1, 400000, ?1)",
            [now_ms() + 3_600_000],
        )
        .unwrap();
        db.execute("insert into usage_hold_key values (1, 'run-1')", [])
            .unwrap();
        drop(db);
        assert!(reserve(&path, "run-1", 200_000, 500_000).is_err());
        assert_eq!(reserve(&path, "run-1", 100_000, 500_000), Ok(500_000));
    }

    const STORE_TOTAL: &str = "create table usage_total (ledger_key text not null primary key, input_tokens integer not null check (input_tokens >= 0), output_tokens integer not null check (output_tokens >= 0), cost_usd_micros integer not null check (cost_usd_micros >= 0)) strict;";

    fn store_file(path: &std::path::Path) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(STORE_TOTAL)
            .unwrap();
    }

    #[test]
    fn a_zero_byte_ledger_is_refused_with_a_clear_error_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        std::fs::write(&path, b"").unwrap();
        let why = reserve(&path, "run-1", 1, 500_000).unwrap_err();
        assert!(why.contains("empty"), "{why}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn a_missing_ledger_is_refused_and_never_created_by_xtask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let why = reserve(&path, "run-1", 1, 500_000).unwrap_err();
        assert!(why.contains("does not exist"), "{why}");
        assert!(!path.exists());
    }

    #[test]
    fn an_unreadable_path_is_not_reported_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, b"x").unwrap();
        let path = file.join("spend.db");
        let why = reserve(&path, "run-1", 1, 500_000).unwrap_err();
        assert!(why.contains("cannot be read"), "{why}");
        assert!(!why.contains("does not exist"), "{why}");
    }

    fn settle_hold(path: &std::path::Path) -> Result<i64, String> {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch(
            "update usage_total set cost_usd_micros = 1100; delete from usage_hold_key; delete from usage_hold;",
        )
        .unwrap();
        Ok(HOLD_EXPIRES_MS + 1)
    }

    const HOLD_EXPIRES_MS: i64 = 5_000;

    fn held_db(path: &std::path::Path) {
        let db = rusqlite::Connection::open(path).unwrap();
        db.pragma_update(None, "journal_mode", "wal").unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute_batch(
            "insert into usage_total values ('run-1', 0, 0, 1000);
             insert into usage_hold (id, amount, expires_at_ms) values (1, 100, 5000);
             insert into usage_hold_key values (1, 'run-1');",
        )
        .unwrap();
    }

    #[test]
    fn total_samples_the_cutoff_before_the_snapshot_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        held_db(&path);
        let p = path.clone();
        assert_eq!(total_at(&path, "run-1", move || settle_hold(&p)), Ok(1_100));
    }

    #[test]
    fn reserve_samples_the_cutoff_before_the_snapshot_starts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        held_db(&path);
        let p = path.clone();
        assert_eq!(
            reserve_at(&path, "run-1", 50, u64::MAX, move || settle_hold(&p)),
            Ok(1_150)
        );
    }

    #[test]
    fn errors_carry_one_prefix_and_one_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(
            "create table usage_total (ledger_key text not null primary key, input_tokens integer not null, output_tokens integer not null, cost_usd_micros integer);
             create table usage_hold (id integer primary key, amount integer not null, expires_at_ms integer not null);",
        )
        .unwrap();
        drop(db);
        let shown = path.display().to_string();
        let why = reserve(&path, "run-1", 1, 500_000).unwrap_err();
        assert_eq!(why.matches(&shown).count(), 1, "{why}");
        assert!(!why.contains("e2e-ledger"), "{why}");
        let code = total(&path, "run-1").unwrap_err();
        assert_eq!(code, 1);
        let why = read_total_message(&path);
        assert!(
            !why.contains(&shown) && !why.contains("e2e-ledger"),
            "{why}"
        );
    }

    fn read_total_message(path: &std::path::Path) -> String {
        let db = rusqlite::Connection::open(path).unwrap();
        read_total(&db, "run-1", 0).unwrap_err()
    }

    #[test]
    fn a_failed_readback_leaves_no_charge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute_batch(
            "insert into usage_total values ('run-1', 0, 0, 5);
             create trigger bump after update on usage_total begin
               insert into usage_hold (amount, expires_at_ms) values (9223372036854775807, 9223372036854775807);
               insert into usage_hold_key (hold, ledger_key) values (last_insert_rowid(), new.ledger_key);
             end;",
        )
        .unwrap();
        assert!(reserve(&path, "run-1", 100, 500_000).is_err());
        let cost: i64 = db
            .query_row(
                "select cost_usd_micros from usage_total where ledger_key = 'run-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cost, 5);
    }

    #[test]
    fn concurrent_reservers_on_one_file_never_pass_the_cap() {
        for round in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("spend.db");
            store_file(&path);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (path, barrier) = (path.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        reserve(&path, "run-1", 100_000, 500_000).is_ok()
                    })
                })
                .collect();
            let granted = handles
                .into_iter()
                .filter_map(|h| h.join().unwrap().then_some(()))
                .count();
            assert_eq!(granted, 5, "round {round}");
        }
    }

    #[test]
    fn total_reads_spend_and_holds_in_one_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute_batch(
            "insert into usage_total values ('run-1', 0, 0, 1000);
             insert into usage_hold (id, amount, expires_at_ms) values (1, 100, 9223372036854775807);
             insert into usage_hold_key values (1, 'run-1');",
        )
        .unwrap();
        drop(db);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut db = rusqlite::Connection::open(&path).unwrap();
                db.busy_timeout(std::time::Duration::from_secs(10)).unwrap();
                db.pragma_update(None, "synchronous", "OFF").unwrap();
                let mut to_hold = true;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let tx = db.transaction().unwrap();
                    let (cost, hold) = if to_hold { (900, 200) } else { (1000, 100) };
                    tx.execute("update usage_total set cost_usd_micros = ?1", [cost])
                        .unwrap();
                    tx.execute("update usage_hold set amount = ?1", [hold])
                        .unwrap();
                    tx.commit().unwrap();
                    to_hold = !to_hold;
                }
            })
        };
        for _ in 0..500 {
            assert_eq!(total(&path, "run-1"), Ok(1_100));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    #[test]
    fn a_run_key_must_be_utf8_and_non_empty() {
        assert_eq!(run_key("run-1".into()), Ok("run-1".to_string()));
        assert!(run_key(std::ffi::OsString::new()).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bad = std::ffi::OsString::from_vec(vec![b'r', 0xff]);
            assert!(run_key(bad).is_err());
        }
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    fn os(s: &str) -> Option<std::ffi::OsString> {
        Some(s.into())
    }

    #[test]
    fn neither_variable_set_is_no_target() {
        assert_eq!(env_target(None, None), Ok(None));
    }

    #[test]
    fn both_variables_set_name_the_target() {
        assert_eq!(
            env_target(os("/x/spend.db"), os("run-1")),
            Ok(Some(("/x/spend.db".into(), "run-1".to_string())))
        );
    }

    #[test]
    fn exactly_one_variable_set_is_refused_naming_both() {
        for (path, key) in [(os("/x/spend.db"), None), (None, os("run-1"))] {
            let why = env_target(path, key).unwrap_err();
            assert!(
                why.contains("E2E_SPEND_DB") && why.contains("E2E_RUN_KEY"),
                "{why}"
            );
        }
    }

    #[test]
    fn a_relative_path_is_refused_naming_the_variable() {
        for raw in ["spend.db", "./spend.db", "../x/spend.db"] {
            let why = env_target(os(raw), os("run-1")).unwrap_err();
            assert!(
                why.contains("E2E_SPEND_DB") && why.contains("absolute") && why.contains(raw),
                "{why}"
            );
        }
    }

    #[test]
    fn an_empty_path_is_refused_like_an_empty_key() {
        let why = env_target(os(""), os("run-1")).unwrap_err();
        assert!(why.contains("E2E_SPEND_DB is empty"), "{why}");
        assert!(env_target(os("/x/spend.db"), os("")).is_err());
    }
}

#[cfg(all(test, not(feature = "ledger")))]
mod no_feature_tests {
    use super::*;

    #[test]
    fn the_hint_without_the_feature_reruns_the_same_command() {
        let why = reserve(std::path::Path::new("x.db"), "k", 1, 2).unwrap_err();
        assert!(why.contains("--features ledger"), "{why}");
        assert!(!why.contains("run-examples"), "{why}");
        assert!(why.contains("same command"), "{why}");
        assert!(
            why.contains("cargo run --locked -p xtask --features ledger --"),
            "{why}"
        );
    }
}
