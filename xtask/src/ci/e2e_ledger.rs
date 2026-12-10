//! `cargo xtask e2e-ledger` (built with `--features ledger`): prints the
//! e2e run's spend in micro-dollars, read from the usage_total row keyed
//! $E2E_RUN_KEY in the SQLite file $E2E_SPEND_DB plus the unreleased holds on that
//! key; 0 when the file is missing. The e2e workflow feeds it to the results
//! file. It takes no arguments.

use super::{code, fail};

/// Runs the command. Input: no arguments; any argument is a usage error.
/// Output: the exit code; the total goes to stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    if let Err(why) = no_arguments(args) {
        return code(Err(fail(1, &format!("e2e-ledger: {why}"))));
    }
    let (path, key) = match env_target(
        std::env::var_os("E2E_SPEND_DB"),
        std::env::var_os("E2E_RUN_KEY"),
    ) {
        Ok(Some(target)) => target,
        Ok(None) => return code(Err(fail(1, "e2e-ledger: set E2E_SPEND_DB and E2E_RUN_KEY"))),
        Err(why) => return code(Err(fail(1, &format!("e2e-ledger: {why}")))),
    };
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

/// Refuses any argument. Input: the arguments. Output: why they are refused.
fn no_arguments(args: &[String]) -> Result<(), String> {
    match args.first() {
        None => Ok(()),
        Some(first) => Err(format!(
            "usage: e2e-ledger takes no arguments, got {first:?}"
        )),
    }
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
/// are valid, or why not: exactly one set, an empty path, or a bad key.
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

    #[test]
    fn total_counts_every_unreleased_hold_and_ignores_released_and_other_keys() {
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
            (5, 9, -1, "run-1"),
            (6, 11, i64::MAX, "run-1"),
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
        assert_eq!(total(&path, "run-1"), Ok(1_401));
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
    fn an_empty_path_is_refused_like_an_empty_key() {
        let why = env_target(os(""), os("run-1")).unwrap_err();
        assert!(why.contains("E2E_SPEND_DB is empty"), "{why}");
        assert!(env_target(os("/x/spend.db"), os("")).is_err());
    }

    #[test]
    fn any_argument_is_refused() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(no_arguments(&a(&[])), Ok(()));
        for bad in [&["other"][..], &["reserve-binding", "python"], &[""]] {
            assert!(no_arguments(&a(bad)).is_err(), "{bad:?}");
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
