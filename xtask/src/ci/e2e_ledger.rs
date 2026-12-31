//! `cargo xtask e2e-ledger` (built with `--features ledger`): prints the
//! e2e run's spend in micro-dollars, read from the usage_total row keyed
//! $E2E_RUN_KEY in the SQLite file $E2E_SPEND_DB plus the unreleased holds on that
//! key; 0 when the file is missing. The e2e workflow feeds it to the results
//! file. `reserve-binding swift` adds the Swift job's worst case to the same
//! row before that job runs, and refuses when it would pass the e2e cap.

use super::{code, fail};

/// The worst case of the Swift job's paid rows in micro-dollars: the three
/// tests of `bindings/swift/TestsReal`, whose personas cap a run at 50 000,
/// 1 300 and 50 000 micro-dollars, each ending at most `ESTIMATE_SLACK`
/// times over its cap. The Swift helper caps its own ledger at this value.
pub(crate) const SWIFT_BOUND_USD_MICROS: u64 =
    super::run_examples::ESTIMATE_SLACK * (50_000 + 1_300 + 50_000);

/// Runs the command. Input: no arguments to print the total, or
/// `reserve-binding swift` to add the Swift rows' worst case to the run row,
/// refusing (exit 1) when it would pass the e2e cap or when, under GitHub
/// Actions, the key or path is not the run's own. Output: the exit code; the
/// total goes to stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    let command = match parse_command(args) {
        Ok(command) => command,
        Err(why) => return code(Err(fail(1, &format!("e2e-ledger: {why}")))),
    };
    let (path, key) = match env_target(
        std::env::var_os("E2E_SPEND_DB"),
        std::env::var_os("E2E_RUN_KEY"),
    ) {
        Ok(Some(target)) => target,
        Ok(None) => return code(Err(fail(1, "e2e-ledger: set E2E_SPEND_DB and E2E_RUN_KEY"))),
        Err(why) => return code(Err(fail(1, &format!("e2e-ledger: {why}")))),
    };
    if command == Command::ReserveSwift {
        let github = |name: &str| std::env::var_os(name);
        return code(
            run_identity(&github, &path, &key)
                .and_then(|()| {
                    reserve(
                        &path,
                        &key,
                        SWIFT_BOUND_USD_MICROS,
                        super::run_examples::SPEND_CAP_USD_MICROS,
                    )
                })
                .map(|total| println!("{total}"))
                .map_err(|why| fail(1, &format!("e2e-ledger: {why}"))),
        );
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

/// What the command was asked to do.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Read,
    ReserveSwift,
}

/// Parses the arguments strictly. Input: the arguments. Output: the command,
/// or the usage error for any other subcommand or arity.
fn parse_command(args: &[String]) -> Result<Command, String> {
    let names: Vec<&str> = args.iter().map(String::as_str).collect();
    match names.as_slice() {
        [] => Ok(Command::Read),
        ["reserve-binding", "swift"] => Ok(Command::ReserveSwift),
        _ => Err(format!(
            "usage: e2e-ledger [reserve-binding swift], got {args:?}"
        )),
    }
}

/// Under GitHub Actions the run's ledger identity is fixed: the key is
/// `$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT` and the file is
/// `$RUNNER_TEMP/e2e-spend.db`; the runner does not let a step override those
/// variables, while `E2E_*` can be set from `$GITHUB_ENV`. Input: an
/// environment lookup, the path and the key. Output: Ok outside Actions, or
/// when both match; else why not.
pub(crate) fn run_identity(
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    path: &std::path::Path,
    key: &str,
) -> Result<(), String> {
    if var("GITHUB_ACTIONS").is_none_or(|v| v.is_empty()) {
        return Ok(());
    }
    let text = |name: &str| {
        var(name)
            .and_then(|v| v.into_string().ok())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                format!("{name} is not set to a non-empty UTF-8 value under GITHUB_ACTIONS")
            })
    };
    let want_key = format!("{}-{}", text("GITHUB_RUN_ID")?, text("GITHUB_RUN_ATTEMPT")?);
    if key != want_key {
        return Err(format!(
            "E2E_RUN_KEY must be {want_key} under GITHUB_ACTIONS, got {key}"
        ));
    }
    let want_path = std::path::Path::new(&text("RUNNER_TEMP")?).join("e2e-spend.db");
    if path != want_path {
        return Err(format!(
            "E2E_SPEND_DB must be {} under GITHUB_ACTIONS, got {}",
            want_path.display(),
            path.display()
        ));
    }
    Ok(())
}

/// The run key, as the e2e suite reads it. Input: the raw `E2E_RUN_KEY`.
/// Output: the key, or why it is refused: a non-UTF-8, empty or padded key
/// would name a different ledger row than the suite's spend.
pub(crate) fn run_key(raw: std::ffi::OsString) -> Result<String, String> {
    let key = raw
        .into_string()
        .map_err(|_| "E2E_RUN_KEY is not valid UTF-8".to_string())?;
    if key.is_empty() {
        return Err("E2E_RUN_KEY is empty".to_string());
    }
    if key != key.trim() {
        return Err("E2E_RUN_KEY must not start or end with whitespace".to_string());
    }
    Ok(key)
}

/// The e2e ledger named by the environment. Input: the raw `E2E_SPEND_DB` and
/// `E2E_RUN_KEY`. Output: None when neither is set, the path and key when both
/// are valid, or why not: exactly one set, an empty, padded or relative path, or a bad key.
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
    let text = path.to_string_lossy();
    if text != text.trim() {
        return Err("E2E_SPEND_DB must not start or end with whitespace".to_string());
    }
    if !std::path::Path::new(&path).is_absolute() {
        return Err(format!(
            "E2E_SPEND_DB must be an absolute path, got {}",
            path.to_string_lossy()
        ));
    }
    Ok(Some((std::path::PathBuf::from(path), run_key(key)?)))
}

/// How long a ledger connection waits on another writer, in milliseconds.
#[cfg(feature = "ledger")]
const BUSY_MS: u64 = 10_000;

/// Reads the run's total inside the caller's transaction, so spend and holds
/// come from one snapshot. Counts every unreleased hold, expired or not: a
/// released hold stores a negative expiry, a debt hold `i64::MAX`. This is
/// deliberately stricter than the store's `read_held`, so a hold left behind
/// by a killed suite process still counts. Input: a connection or transaction
/// and the ledger key. Output: micro-dollars, 0 for no row; the holds count
/// when both of the store's hold tables exist, and exactly one of them is an
/// error. Errors name the reason only; the caller adds the prefix and the path.
#[cfg(feature = "ledger")]
fn read_total(db: &rusqlite::Connection, key: &str) -> Result<i64, String> {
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
             WHERE k.ledger_key = ?1 AND h.expires_at_ms > 0",
            [key],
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

/// The ledger total for one run: the `usage_total` cost plus the unreleased
/// holds on the key, read in one transaction. Input: the database and ledger key.
/// Output: micro-dollars, see `read_total`; the error is the exit code after
/// the message went to stderr.
#[cfg(feature = "ledger")]
pub(crate) fn total(path: &std::path::Path, key: &str) -> Result<i64, u8> {
    total_at(path, key).map_err(|why| fail(1, &why))
}

/// `total` with the error as text. Errors carry one `e2e-ledger:` prefix and
/// the path once.
#[cfg(feature = "ledger")]
fn total_at(path: &std::path::Path, key: &str) -> Result<i64, String> {
    use rusqlite::{Connection, OpenFlags};
    let open = |e: rusqlite::Error| format!("e2e-ledger: open {}: {e}", path.display());
    let mut db =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(open)?;
    db.busy_timeout(std::time::Duration::from_millis(BUSY_MS))
        .map_err(open)?;
    let tx = db
        .transaction()
        .map_err(|e| format!("e2e-ledger: read {}: {e}", path.display()))?;
    read_total(&tx, key).map_err(|why| format!("e2e-ledger: {}: {why}", path.display()))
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
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| unreadable(&e))?;
    db.busy_timeout(std::time::Duration::from_millis(BUSY_MS))
        .map_err(|e| unreadable(&e))?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| unreadable(&e))?;
    let spent = read_total(&tx, key).map_err(|why| unreadable(&why))?;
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
    let after = read_total(&tx, key).map_err(|why| not_recorded(&why))?;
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
    Err(NO_FEATURE.replacen("e2e-ledger: ", "", 1))
}

/// What the xtask says when it was built without the ledger feature.
#[cfg(not(feature = "ledger"))]
const NO_FEATURE: &str = "e2e-ledger: this xtask was built without --features ledger and cannot read the e2e ledger; rerun the same command as `cargo run --locked -p xtask --features ledger -- <same arguments>`";

/// Without the ledger feature there is no SQLite reader. Output: exit 2.
#[cfg(not(feature = "ledger"))]
pub(crate) fn total(_path: &std::path::Path, _key: &str) -> Result<i64, u8> {
    Err(fail(2, NO_FEATURE))
}

#[cfg(all(test, feature = "ledger"))]
mod tests {
    use super::*;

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

    fn add_hold(db: &rusqlite::Connection, id: i64, amount: i64, expires: i64, key: &str) {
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

    #[test]
    fn total_counts_every_unreleased_hold_and_ignores_released_and_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute("insert into usage_total values ('run-1', 0, 0, 1000)", [])
            .unwrap();
        let now = now_ms();
        add_hold(&db, 1, 300, now + 3_600_000, "run-1");
        add_hold(&db, 2, 70, now - 1_000, "run-1");
        add_hold(&db, 3, 5_000, now + 3_600_000, "run-2");
        add_hold(&db, 4, 20, now + 3_600_000, "run-1");
        add_hold(&db, 5, 4_000, -(now - 500), "run-1");
        add_hold(&db, 6, 600, i64::MAX, "run-1");
        drop(db);
        assert_eq!(total(&path, "run-1"), Ok(1_990));
        assert_eq!(total(&path, "run-2"), Ok(5_000));
        assert_eq!(total(&path, "none"), Ok(0));
    }

    #[test]
    fn an_expired_unreleased_hold_counts_and_a_released_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        add_hold(&db, 1, 90, 1, "run-1");
        add_hold(&db, 2, 40, -1, "run-1");
        drop(db);
        assert_eq!(total(&path, "run-1"), Ok(90));
    }

    #[test]
    fn reserve_counts_an_expired_unreleased_hold_and_not_a_released_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        add_hold(&db, 1, 400_000, 1, "run-1");
        add_hold(&db, 2, 300_000, -1, "run-1");
        drop(db);
        assert!(reserve(&path, "run-1", 200_000, 500_000).is_err());
        assert_eq!(reserve(&path, "run-1", 100_000, 500_000), Ok(500_000));
    }

    #[test]
    fn an_unreleased_hold_alone_counts_without_a_total_row() {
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
    fn a_zero_byte_ledger_is_an_error_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        std::fs::write(&path, b"").unwrap();
        assert!(total(&path, "run-1").is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn an_expired_but_unreleased_hold_counts_and_a_released_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute_batch(
            "insert into usage_total values ('run-1', 0, 0, 1000);
             insert into usage_hold (id, amount, expires_at_ms) values (1, 100, 1), (2, 40, -5000);
             insert into usage_hold_key values (1, 'run-1'), (2, 'run-1');",
        )
        .unwrap();
        drop(db);
        assert_eq!(total(&path, "run-1"), Ok(1_100));
    }

    #[test]
    fn total_reads_spend_and_holds_in_one_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.pragma_update(None, "journal_mode", "wal").unwrap();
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
        let why = total_at(&path, "run-1").unwrap_err();
        assert_eq!(why.matches(&shown).count(), 1, "{why}");
        assert_eq!(why.matches("e2e-ledger").count(), 1, "{why}");
        let why = total_at(&path.join("gone"), "run-1").unwrap_err();
        assert_eq!(why.matches("e2e-ledger").count(), 1, "{why}");
    }

    const STORE_TOTAL: &str = "create table usage_total (ledger_key text not null primary key, input_tokens integer not null check (input_tokens >= 0), output_tokens integer not null check (output_tokens >= 0), cost_usd_micros integer not null check (cost_usd_micros >= 0)) strict;";

    fn store_file(path: &std::path::Path) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(STORE_TOTAL)
            .unwrap();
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
    fn reserve_counts_the_suite_rows_already_in_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        store_file(&path);
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "insert into usage_total values ('run-1', 5, 6, 4800000)",
                [],
            )
            .unwrap();
        assert!(reserve(&path, "run-1", 405_200, 5_000_000).is_err());
        assert_eq!(reserve(&path, "run-1", 200_000, 5_000_000), Ok(5_000_000));
        assert_eq!(reserve(&path, "run-2", 405_200, 5_000_000), Ok(405_200));
    }

    #[test]
    fn reserve_refuses_an_unreadable_ledger_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let junk = b"not a database, not a database, not a database";
        std::fs::write(&path, junk).unwrap();
        assert!(reserve(&path, "run-1", 1, 500_000).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), junk);
    }

    #[test]
    fn reserve_counts_every_unreleased_hold_and_not_a_released_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(HOLD_SCHEMA).unwrap();
        db.execute_batch(
            "insert into usage_hold (id, amount, expires_at_ms) values (1, 200000, 1), (2, 150000, -5000);
             insert into usage_hold_key values (1, 'run-1'), (2, 'run-1');",
        )
        .unwrap();
        db.execute(
            "insert into usage_hold (id, amount, expires_at_ms) values (3, 100000, ?1)",
            [now_ms() + 3_600_000],
        )
        .unwrap();
        db.execute("insert into usage_hold_key values (3, 'run-1')", [])
            .unwrap();
        drop(db);
        assert!(reserve(&path, "run-1", 200_001, 500_000).is_err());
        assert_eq!(reserve(&path, "run-1", 200_000, 500_000), Ok(500_000));
    }

    #[test]
    fn a_zero_byte_ledger_is_refused_by_reserve_and_left_alone() {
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

    #[test]
    fn reserve_errors_carry_one_path_and_no_command_prefix() {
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
    fn the_swift_bound_is_four_times_its_three_persona_caps() {
        assert_eq!(SWIFT_BOUND_USD_MICROS, 405_200);
    }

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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        assert_eq!(
            env_target(Some(path.clone().into()), os("run-1")),
            Ok(Some((path, "run-1".to_string())))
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
    fn a_padded_run_key_is_refused_naming_the_variable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db").display().to_string();
        for key in ["1-1 ", "1-1\n", " 1-1"] {
            let why = env_target(os(&path), os(key)).unwrap_err();
            assert!(
                why.contains("E2E_RUN_KEY") && why.contains("whitespace"),
                "{why}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_padded_path_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStringExt;
        let raw = std::ffi::OsString::from_vec(b"/tmp/x\xff.db ".to_vec());
        let why = env_target(Some(raw), os("run-1")).unwrap_err();
        assert!(why.contains("whitespace"), "{why}");
    }

    #[test]
    fn a_padded_path_is_refused_naming_the_variable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db").display().to_string();
        for raw in [format!("{path} "), format!("{path}\n"), format!(" {path}")] {
            let why = env_target(os(&raw), os("run-1")).unwrap_err();
            assert!(
                why.contains("E2E_SPEND_DB") && why.contains("whitespace"),
                "{why}"
            );
        }
    }

    #[test]
    fn an_empty_path_is_refused_like_an_empty_key() {
        let why = env_target(os(""), os("run-1")).unwrap_err();
        assert!(why.contains("E2E_SPEND_DB is empty"), "{why}");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.db");
        let why = env_target(Some(path.into()), os("")).unwrap_err();
        assert!(why.contains("E2E_RUN_KEY is empty"), "{why}");
    }

    #[test]
    fn arguments_parse_strictly() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_command(&a(&[])), Ok(Command::Read));
        assert_eq!(
            parse_command(&a(&["reserve-binding", "swift"])),
            Ok(Command::ReserveSwift)
        );
        for bad in [
            &["other"][..],
            &[""],
            &["reserve-binding"],
            &["reserve-binding", "python"],
            &["reserve-binding", "kotlin"],
            &["reserve-binding", "swift", "swift"],
            &["reserve-bidning", "swift"],
        ] {
            assert!(parse_command(&a(bad)).is_err(), "{bad:?}");
        }
    }

    fn lookup(
        pairs: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).into())
        }
    }

    const ACTIONS: &[(&str, &str)] = &[
        ("GITHUB_ACTIONS", "true"),
        ("GITHUB_RUN_ID", "42"),
        ("GITHUB_RUN_ATTEMPT", "2"),
        ("RUNNER_TEMP", "/r/tmp"),
    ];

    #[test]
    fn outside_actions_any_identity_is_accepted() {
        let var = lookup(&[]);
        assert_eq!(
            run_identity(&var, std::path::Path::new("/x/a.db"), "any"),
            Ok(())
        );
    }

    #[test]
    fn under_actions_only_the_runs_own_key_and_path_pass() {
        let var = lookup(ACTIONS);
        let good = std::path::Path::new("/r/tmp/e2e-spend.db");
        assert_eq!(run_identity(&var, good, "42-2"), Ok(()));
        assert!(run_identity(&var, good, "42-1").is_err());
        assert!(run_identity(&var, good, "other").is_err());
        assert!(run_identity(&var, std::path::Path::new("/r/tmp/other.db"), "42-2").is_err());
        assert!(
            run_identity(
                &var,
                std::path::Path::new("/elsewhere/e2e-spend.db"),
                "42-2"
            )
            .is_err()
        );
    }

    #[test]
    fn under_actions_a_missing_run_variable_fails() {
        for missing in ["GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "RUNNER_TEMP"] {
            let kept: Vec<_> = ACTIONS
                .iter()
                .filter(|(k, _)| *k != missing)
                .copied()
                .collect();
            let kept: &'static [(&'static str, &'static str)] = Box::leak(kept.into_boxed_slice());
            let var = lookup(kept);
            let why = run_identity(&var, std::path::Path::new("/r/tmp/e2e-spend.db"), "42-2")
                .unwrap_err();
            assert!(why.contains(missing), "{why}");
        }
    }
}

#[cfg(all(test, not(feature = "ledger")))]
mod no_feature_tests {
    use super::*;

    #[test]
    fn the_hint_without_the_feature_reruns_the_same_command() {
        assert!(NO_FEATURE.contains("same command"), "{NO_FEATURE}");
        assert!(
            NO_FEATURE
                .contains("cargo run --locked -p xtask --features ledger -- <same arguments>"),
            "{NO_FEATURE}"
        );
        assert!(!NO_FEATURE.contains("run-examples"), "{NO_FEATURE}");
        assert_eq!(total(std::path::Path::new("x.db"), "k"), Err(2));
    }
}
