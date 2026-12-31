use crate::support::scratch_dir;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Barrier;
use troupekit_trace::{LogLevel, Trace, TraceError, Tracer, set_log_dir, trace};

const CASE: &str = "TROUPEKIT_TEST_LOG_DIR_CASE";
const ROUNDS: usize = 50;
const THREADS: usize = 8;

fn command(case: &str, base: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "log_dir::child", "--test-threads=1"])
        .env(CASE, case)
        .env_remove("TROUPEKIT_LOG_DIR")
        .env_remove("TROUPEKIT_LOG")
        .current_dir(base);
    command
}

fn succeed(mut command: Command) {
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "child failed: {stdout}{stderr}");
    assert_eq!(stderr, "");
}

fn in_child(case: &str) {
    let base = scratch_dir(&format!("log-dir-{case}"));
    succeed(command(case, &base));
    fs::remove_dir_all(base).unwrap();
}

fn record() {
    let tracer = Tracer::builder().log(LogLevel::Info).build().unwrap();
    tracer.enter(|| trace!(Trace::Tools, "tool.result", ok = true));
}

fn logs_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .collect()
}

fn assert_logged(dir: &Path) {
    let files = logs_in(dir);
    assert_eq!(files.len(), 1, "one log in {dir:?}");
    let text = fs::read_to_string(&files[0]).unwrap();
    assert!(text.contains("tool.result"), "{text}");
}

fn named(base: &Path) {
    let dir = base.join("app");
    set_log_dir(&dir).unwrap();
    assert!(!dir.exists() && !base.join("logs").exists());
    record();
    assert_logged(&dir);
    assert!(!base.join("logs").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&logs_in(&dir)[0])), (0o700, 0o600));
    }
}

fn variable(base: &Path) {
    set_log_dir(base.join("app")).unwrap();
    set_log_dir(base.join("other")).unwrap();
    record();
    assert_logged(&base.join("from-variable"));
    assert!(!base.join("app").exists() && !base.join("other").exists());
}

fn empty(base: &Path) {
    assert_eq!(set_log_dir(""), Err(TraceError::EmptyLogDir));
    set_log_dir(base.join("app")).unwrap();
}

fn relative(base: &Path) {
    set_log_dir("app").unwrap();
    let moved = base.join("moved");
    fs::create_dir(&moved).unwrap();
    std::env::set_current_dir(&moved).unwrap();
    record();
    assert_logged(&base.join("app"));
    assert_eq!(fs::read_dir(moved).unwrap().count(), 0);
}

fn twice() {
    let here = std::env::current_dir().unwrap();
    set_log_dir("app").unwrap();
    set_log_dir("app").unwrap();
    set_log_dir(here.join("app")).unwrap();
}

fn another_before(base: &Path) {
    set_log_dir(base.join("first")).unwrap();
    assert_eq!(
        set_log_dir(base.join("second")),
        Err(TraceError::LogDirInUse)
    );
    record();
    assert_logged(&base.join("first"));
    assert!(!base.join("second").exists());
}

fn another_after_named(base: &Path) {
    set_log_dir(base.join("first")).unwrap();
    record();
    let refused = set_log_dir(base.join("second")).unwrap_err();
    assert!(!refused.to_string().contains("second"), "{refused}");
    set_log_dir(base.join("first")).unwrap();
    assert!(!base.join("second").exists());
}

fn after_default(base: &Path) {
    record();
    assert_eq!(set_log_dir(base.join("late")), Err(TraceError::LogDirInUse));
    set_log_dir("logs").unwrap();
    record();
    assert!(!base.join("late").exists());
    assert!(!logs_in(&base.join("logs")).is_empty());
}

fn threads(base: &Path) {
    let start = Barrier::new(THREADS);
    let results: Vec<_> = std::thread::scope(|scope| {
        let callers: Vec<_> = (0..THREADS)
            .map(|n| {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    set_log_dir(base.join(n.to_string()))
                })
            })
            .collect();
        callers.into_iter().map(|c| c.join().unwrap()).collect()
    });
    let winners: Vec<usize> = (0..THREADS).filter(|&n| results[n].is_ok()).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    record();
    assert_logged(&base.join(winners[0].to_string()));
    let made = (0..THREADS).filter(|n| base.join(n.to_string()).exists());
    assert_eq!(made.count(), 1);
}

fn against_the_first_record(base: &Path) {
    let start = Barrier::new(2);
    let called = std::thread::scope(|scope| {
        scope.spawn(|| {
            start.wait();
            record();
        });
        start.wait();
        set_log_dir(base.join("app"))
    });
    record();
    let (used, unused) = match called {
        Ok(()) => ("app", "logs"),
        Err(_) => ("logs", "app"),
    };
    assert!(!logs_in(&base.join(used)).is_empty(), "{called:?}");
    assert!(!base.join(unused).exists(), "{called:?}");
}

#[test]
fn child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    let base = std::env::current_dir().unwrap();
    match case.as_str() {
        "named" => named(&base),
        "variable" => variable(&base),
        "empty" => empty(&base),
        "relative" => relative(&base),
        "twice" => twice(),
        "another-before" => another_before(&base),
        "another-after-named" => another_after_named(&base),
        "after-default" => after_default(&base),
        "threads" => threads(&base),
        "first-record" => against_the_first_record(&base),
        other => panic!("unknown case {other}"),
    }
}

#[test]
fn records_go_to_the_named_folder_and_it_is_private() {
    in_child("named");
}

#[test]
fn the_variable_wins_over_the_call() {
    let base = scratch_dir("log-dir-variable");
    let mut child = command("variable", &base);
    child.env("TROUPEKIT_LOG_DIR", base.join("from-variable"));
    succeed(child);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn an_empty_path_is_refused() {
    in_child("empty");
}

#[test]
fn a_relative_folder_stays_where_it_was_named() {
    in_child("relative");
}

#[test]
fn the_same_folder_may_be_named_again() {
    in_child("twice");
}

#[test]
fn another_folder_is_refused_before_the_first_record() {
    in_child("another-before");
}

#[test]
fn another_folder_is_refused_after_the_first_record() {
    in_child("another-after-named");
    in_child("after-default");
}

#[test]
fn of_threads_with_different_folders_exactly_one_wins() {
    for _ in 0..ROUNDS {
        in_child("threads");
    }
}

#[test]
fn a_call_racing_the_first_record_never_succeeds_in_vain() {
    for _ in 0..ROUNDS {
        in_child("first-record");
    }
}
