//! `cargo xtask run-examples [--check]`: runs every example in the table
//! below, skipping one whose key or model is not set (unless E2E_REQUIRE
//! names that need), and appends one JSON row per example to $E2E_RESULTS.
//! `--check` only fails when an example on disk is missing from the table.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use super::{cargo, fail, repo_root, run};

/// One table row: crate, example, features, need, arguments, and the
/// declared worst-case spend of one run of the example in micro-dollars
/// (0 for an example that calls no paid model).
type Row = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    u64,
);

/// The e2e spend cap in micro-dollars, the same 5 USD as
/// `RUN_CAP_USD_MICROS` in crates/troupekit-e2e/tests/e2e/harness.rs and
/// `cap_usd_micros` in .github/workflows/e2e.yml.
pub(crate) const SPEND_CAP_USD_MICROS: u64 = 5_000_000;

/// How far a call's real cost can pass its estimate. The library checks a
/// run cap against an estimate that counts input as JSON bytes / 4, and a
/// token is never shorter than one byte, so real input is at most four
/// times the estimate and a run ends at most four times over its cap.
const ESTIMATE_SLACK: u64 = 4;

/// Worst case of an example with a run cap. Input: the runs the example
/// starts and the cap of each in micro-dollars. Output: micro-dollars.
const fn capped(runs: u64, run_cap: u64) -> u64 {
    runs * run_cap * ESTIMATE_SLACK
}

/// Input tokens one call of an example without limits can send, 2^17: the
/// prompt and tool schemas (under 4 096), every earlier reply at the
/// default 4 096 tokens (7 x 4 096), and every earlier tool result, at
/// most the 11 273 bytes of support articles each (7 x 11 273), counting
/// one token per byte.
const UNCAPPED_INPUT_TOKENS: u64 = 131_072;

/// Worst case of an example with no limits: `DEFAULT_MAX_TURNS` (8) calls,
/// each sending `UNCAPPED_INPUT_TOKENS` and receiving the default 4 096
/// tokens. Input: the catalog prices in micro-dollars per million tokens
/// at that input size. Output: micro-dollars, rounded up.
const fn uncapped(input_per_mtok: u64, output_per_mtok: u64) -> u64 {
    let per_call = UNCAPPED_INPUT_TOKENS * input_per_mtok + 4096 * output_per_mtok;
    (8 * per_call).div_ceil(1_000_000)
}

/// `hello` and `tool_agent` on openai/gpt-6-luna: 0.10 and 0.50 USD per
/// million tokens, since 2^17 input tokens stay under its 272 000 step.
const UNCAPPED_OPENAI: u64 = uncapped(100_000, 500_000);

/// `support_agent` on anthropic/claude-haiku-5-5: 0.50 and 2.50 USD per
/// million tokens, its price above 100 000 input tokens.
const UNCAPPED_ANTHROPIC: u64 = uncapped(500_000, 2_500_000);

const TABLE: &[Row] = &[
    ("troupekit", "hello", "kit", "openai", "", UNCAPPED_OPENAI),
    (
        "troupekit",
        "tool_agent",
        "kit",
        "openai",
        "",
        UNCAPPED_OPENAI,
    ),
    ("troupekit", "kill_resume", "sqlite", "none", "", 0),
    (
        "troupekit",
        "support_agent",
        "knowledge",
        "anthropic",
        "How long do I have to return an item?",
        UNCAPPED_ANTHROPIC,
    ),
    (
        "troupekit",
        "hybrid_latency",
        "knowledge",
        "none",
        "2000 50",
        0,
    ),
    (
        "troupekit",
        "support_agent_offline",
        "llama,knowledge",
        "gguf",
        "",
        0,
    ),
    (
        "troupekit",
        "kill_model_call",
        "llama,sqlite",
        "gguf-test",
        "",
        0,
    ),
    (
        "troupekit",
        "course_hello",
        "kit",
        "anthropic",
        "",
        capped(1, 20_000),
    ),
    (
        "troupekit",
        "course_first_agent",
        "kit",
        "anthropic",
        "",
        capped(2, 20_000),
    ),
    (
        "troupekit",
        "course_tools",
        "kit",
        "anthropic",
        "",
        capped(3, 30_000),
    ),
    (
        "troupekit",
        "course_spend_cap",
        "kit",
        "anthropic",
        "",
        capped(2, 5_000),
    ),
    (
        "troupekit",
        "course_memory",
        "knowledge",
        "anthropic",
        "",
        capped(3, 30_000),
    ),
    (
        "troupekit",
        "course_knowledge",
        "knowledge",
        "anthropic",
        "",
        capped(3, 40_000),
    ),
    (
        "troupekit",
        "course_graph",
        "kit",
        "anthropic",
        "",
        capped(1, 20_000),
    ),
    (
        "troupekit",
        "course_tracing",
        "kit",
        "anthropic",
        "",
        capped(1, 20_000),
    ),
    ("troupekit", "course_resume", "sqlite", "none", "", 0),
    (
        "troupekit",
        "course_shared_budget",
        "sqlite",
        "anthropic",
        "",
        capped(12, 5_000),
    ),
    (
        "troupekit",
        "course_app_support",
        "knowledge",
        "anthropic",
        "",
        capped(2, 20_000),
    ),
    (
        "troupekit",
        "course_app_research",
        "sqlite",
        "anthropic",
        "",
        capped(1, 30_000),
    ),
    (
        "troupekit",
        "course_app_team",
        "sqlite",
        "anthropic",
        "",
        capped(4, 10_000),
    ),
    ("troupekit", "course_app_offline", "llama", "gguf", "", 0),
    ("troupekit-context", "embed_fixture", "onnx", "none", "", 0),
    ("troupekit-ffi", "overhead", "", "none", "", 0),
    ("troupekit-index", "latency", "", "none", "", 0),
    ("troupekit-index", "recall", "", "none", "5000", 0),
    ("troupekit-kit", "kit_loop", "", "none", "", 0),
    ("troupekit-kit", "kit_loop_traced", "", "none", "", 0),
    ("troupekit-kit", "kit_overhead", "", "none", "", 0),
    (
        "troupekit-local",
        "local_bench",
        "llama",
        "gguf",
        "--runs 1 --gen-tokens 8",
        0,
    ),
    (
        "troupekit-store-sqlite",
        "bench_checkpoint",
        "",
        "none",
        "normal",
        0,
    ),
    ("troupekit-trace", "point_cost", "", "none", "", 0),
    ("troupekit-cli", "ingest", "", "none", "", 0),
    ("troupekit-cli", "trace", "", "none", "", 0),
];

const SELF: &str = "xtask/src/ci/run_examples.rs";

/// Runs the command. Input: optional `--check`. Output: 0, or 1 when any
/// example failed or is missing from the table.
pub fn main(args: &[String]) -> Result<u8, String> {
    let root = repo_root();
    let mut failed = 0u8;
    for entry in missing(&on_disk(&root)) {
        eprintln!("FAIL example {entry} is on disk but not in {SELF}");
        failed = 1;
    }
    if args.first().map(String::as_str) == Some("--check") {
        if failed == 0 {
            println!("every example on disk is in the table");
        }
        return Ok(failed);
    }
    let results = std::env::var("E2E_RESULTS").unwrap_or_default();
    let ledger = match ledger_target() {
        Ok(ledger) => ledger,
        Err(why) => {
            eprintln!("FAIL {why}");
            return Ok(1);
        }
    };
    let mut spent = 0u64;
    let mut committed = 0u64;
    for &(krate, name, features, need, rest, bound) in TABLE {
        let mode = if matches!(need, "anthropic" | "openai") {
            "online"
        } else {
            "offline"
        };
        let state = ready(need);
        if state == Ready::Skip {
            record(&results, krate, name, mode, "skip", 0, 0);
            continue;
        }
        let started = state == Ready::Yes;
        let start = Instant::now();
        let outcome = attempt(ledger.as_ref(), &mut spent, started, bound, || {
            run_one(&root, krate, name, features, need, rest)
        });
        let (passed, bound) = match outcome {
            Outcome::Refused(why) => {
                failed = 1;
                eprintln!("FAIL example {krate}/{name}: {why}");
                record(&results, krate, name, mode, "fail", 0, 0);
                continue;
            }
            Outcome::Ran(passed) => (passed, if started { bound } else { 0 }),
        };
        committed += bound;
        let status = if passed { "pass" } else { "fail" };
        if !passed {
            failed = 1;
            eprintln!("FAIL example {krate}/{name}");
        }
        record(
            &results,
            krate,
            name,
            mode,
            status,
            start.elapsed().as_secs() * 1000,
            bound,
        );
        println!("{status} example {krate}/{name}");
    }
    println!(
        "examples bounded at {committed} micro-dollars, {}",
        ledger_total_line(ledger.as_ref(), spent)
    );
    Ok(failed)
}

/// The e2e ledger to read and write. Output: its path and `E2E_RUN_KEY`, or
/// None when both `E2E_SPEND_DB` and `E2E_RUN_KEY` are unset, or why the pair
/// is refused: only one set, an empty path or an empty or non-UTF-8 key.
fn ledger_target() -> Result<Option<Ledger>, String> {
    ledger_from(
        std::env::var_os("E2E_SPEND_DB"),
        std::env::var_os("E2E_RUN_KEY"),
    )
}

/// `ledger_target` over the given variable values.
fn ledger_from(
    path: Option<std::ffi::OsString>,
    key: Option<std::ffi::OsString>,
) -> Result<Option<Ledger>, String> {
    let target = super::e2e_ledger::env_target(path, key)?;
    if target.is_none() {
        println!("no E2E_SPEND_DB and E2E_RUN_KEY: the e2e ledger starts at 0 and is not written");
    }
    Ok(target)
}

const NONE_RAN: &str = "no paid example ran, the e2e ledger was not written";

/// The end-of-run ledger summary. Input: the ledger, if any, and the total
/// the run reserved itself. Output: the ledger's real total read back, or
/// that no paid example was reserved, or that the ledger is unreadable.
fn ledger_total_line(ledger: Option<&Ledger>, spent: u64) -> String {
    match ledger {
        Some((path, _)) if matches!(path.try_exists(), Ok(false)) && spent == 0 => {
            NONE_RAN.to_string()
        }
        Some((path, key)) => match super::e2e_ledger::total(path, key) {
            Ok(total) => format!("e2e ledger total {total}"),
            Err(_) => "e2e ledger total unreadable".to_string(),
        },
        None if spent == 0 => NONE_RAN.to_string(),
        None => format!("e2e ledger total {spent}"),
    }
}

/// Per-run cap in micro-dollars of the persona in both binding real-model
/// tests (`run_usd = 0.05`).
const BINDING_RUN_USD_MICROS: u64 = 50_000;

/// Worst case of the Python binding row: its two agent runs, `run` and
/// `stream`, in crates/troupekit-py/tests/test_real_model.py.
const PYTHON_BINDING_BOUND: u64 = capped(2, BINDING_RUN_USD_MICROS);

/// Worst case of the Kotlin binding row: its one agent run in
/// bindings/kotlin/.../RealModelTest.kt.
const KOTLIN_BINDING_BOUND: u64 = capped(1, BINDING_RUN_USD_MICROS);

/// The reserved worst case of a binding row. Input: `python` or `kotlin`.
/// Output: micro-dollars, None for another name.
pub(crate) fn binding_bound(name: &str) -> Option<u64> {
    match name {
        "python" => Some(PYTHON_BINDING_BOUND),
        "kotlin" => Some(KOTLIN_BINDING_BOUND),
        _ => None,
    }
}

/// Reserves a binding test row's worst case under the e2e cap. Input: the
/// ledger file, key and the bound in micro-dollars. Output: the new total,
/// or why the reservation was refused.
pub(crate) fn reserve_for_binding(path: &Path, key: &str, bound: u64) -> Result<u64, String> {
    super::e2e_ledger::reserve(path, key, bound, SPEND_CAP_USD_MICROS)
}

/// What became of one example.
#[derive(Debug, PartialEq)]
enum Outcome {
    Refused(String),
    Ran(bool),
}

type Ledger = (std::path::PathBuf, String);

/// Decides one example. Input: the e2e ledger, if any, the in-memory total
/// used when there is none, whether the example will start, its worst case
/// in micro-dollars and the runner. Output: Ran with the runner's result, or
/// Refused with the reason.
fn attempt(
    ledger: Option<&Ledger>,
    spent: &mut u64,
    started: bool,
    bound: u64,
    run: impl FnOnce() -> bool,
) -> Outcome {
    if !started {
        return Outcome::Ran(false);
    }
    match ledger {
        Some((path, key)) if bound > 0 => {
            match super::e2e_ledger::reserve(path, key, bound, SPEND_CAP_USD_MICROS) {
                Ok(total) => *spent = total,
                Err(why) => return Outcome::Refused(why),
            }
        }
        Some(_) => {}
        None => {
            if !fits(*spent, bound) {
                return Outcome::Refused(format!(
                    "its worst case of {bound} micro-dollars does not fit under the e2e cap of {SPEND_CAP_USD_MICROS} after {spent} already counted",
                    spent = *spent
                ));
            }
            *spent = charged(*spent, bound);
        }
    }
    Outcome::Ran(run())
}

/// The ledger total after one started example. Input: the total before and
/// the example's worst case in micro-dollars. Output: their sum, saturating.
fn charged(spent: u64, bound: u64) -> u64 {
    spent.saturating_add(bound)
}

/// Whether one more example fits under the e2e cap. Input: the e2e ledger
/// total and this example's worst case, in micro-dollars. Output: true for
/// an example that calls no paid model (bound 0), else true when the
/// remaining budget, `SPEND_CAP_USD_MICROS` less the total, covers the bound.
fn fits(spent: u64, bound: u64) -> bool {
    bound == 0 || SPEND_CAP_USD_MICROS.saturating_sub(spent) >= bound
}

/// Every example on disk as "crate|name". Input: the repository root.
fn on_disk(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(crates) = std::fs::read_dir(root.join("crates")) else {
        return found;
    };
    let mut crates: Vec<_> = crates.filter_map(Result::ok).map(|e| e.path()).collect();
    crates.sort();
    for dir in crates {
        let krate = dir
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let Ok(entries) = std::fs::read_dir(dir.join("examples")) else {
            continue;
        };
        let mut entries: Vec<_> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            let stem = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if path.is_file() && path.extension().is_some_and(|e| e == "rs") {
                found.push(format!("{krate}|{stem}"));
            } else if path.join("main.rs").is_file() {
                let folder = path.file_name().unwrap_or_default().to_string_lossy();
                found.push(format!("{krate}|{folder}"));
            }
        }
    }
    found
}

/// The examples on disk that the table lacks. Input: the "crate|name"
/// list. Output: the missing entries.
fn missing(disk: &[String]) -> Vec<String> {
    disk.iter()
        .filter(|e| !TABLE.iter().any(|(k, n, ..)| **e == format!("{k}|{n}")))
        .cloned()
        .collect()
}

#[derive(PartialEq)]
enum Ready {
    Yes,
    Skip,
    Fail,
}

/// Whether an example's need is met. Input: the need. Output: Yes, Skip
/// when unset and not required, or Fail when required but unset.
fn ready(need: &str) -> Ready {
    let (want, var) = match need {
        "none" => return Ready::Yes,
        "anthropic" => ("anthropic", "ANTHROPIC_API_KEY"),
        "openai" => ("openai", "OPENAI_API_KEY"),
        "gguf" | "gguf-test" => ("gguf", "TROUPEKIT_TEST_GGUF"),
        other => {
            fail(2, &format!("FAIL unknown need {other}"));
            return Ready::Fail;
        }
    };
    if std::env::var(var).is_ok_and(|v| !v.is_empty()) {
        return Ready::Yes;
    }
    let required = std::env::var("E2E_REQUIRE").unwrap_or_default();
    if required.split(',').any(|r| r == want) {
        fail(
            2,
            &format!("FAIL {want} is required by E2E_REQUIRE but {var} is not set"),
        );
        return Ready::Fail;
    }
    println!("SKIP {want}: set {var} to run this example");
    Ready::Skip
}

/// The source file of an example. Input: the root, crate and name.
fn source_of(root: &Path, krate: &str, name: &str) -> String {
    if krate == "troupekit-cli" {
        return SELF.to_string();
    }
    let single = format!("crates/{krate}/examples/{name}.rs");
    if root.join(&single).is_file() {
        single
    } else {
        format!("crates/{krate}/examples/{name}/main.rs")
    }
}

/// Appends one result row when $E2E_RESULTS is set. Input: the results
/// file, the example, its mode, status, duration and the worst case
/// counted for it against the e2e cap (0 when it did not run).
fn record(results: &str, krate: &str, name: &str, mode: &str, status: &str, ms: u64, bound: u64) {
    if results.is_empty() {
        return;
    }
    let prefix = if krate == "troupekit-cli" {
        "cli".to_string()
    } else {
        format!("example.{krate}")
    };
    let s = |v: &str| serde_json::to_string(v).expect("string to JSON");
    let line = format!(
        "{{\"feature\":{},\"test\":{},\"source\":{},\"mode\":{},\"status\":{},\"duration_ms\":{ms},\"cost_usd_micros\":null,\"bound_usd_micros\":{bound}}}\n",
        s(&format!("{prefix}.{name}")),
        s(&format!("cargo xtask run-examples {krate}/{name}")),
        s(&source_of(&repo_root(), krate, name)),
        s(mode),
        s(status),
    );
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(results)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    if let Err(e) = written {
        eprintln!("FAIL cannot write {results}: {e}");
    }
}

/// A fresh scratch folder kept for the rest of the run. Output: its path.
fn scratch() -> std::path::PathBuf {
    let dir = tempfile::tempdir().expect("scratch dir");
    dir.keep()
}

/// Runs a troupekit-cli check. Input: the root and the check name.
/// Output: true when the command passes and prints the expected text.
fn run_cli(root: &Path, name: &str) -> bool {
    let mut cmd = cargo();
    cmd.current_dir(root).args([
        "run",
        "--release",
        "--locked",
        "-q",
        "-p",
        "troupekit-cli",
        "--",
    ]);
    let want = match name {
        "ingest" => {
            cmd.args(["ingest", "crates/troupekit/examples/support/docs", "--db"])
                .arg(scratch().join("kb.db"))
                .args(["--embedder", "hashing:256"]);
            " added, 0 replaced, 0 unchanged, 0 failed"
        }
        "trace" => {
            cmd.args(["trace", "crates/troupekit-trace/tests/data/sample.jsonl"]);
            "tool.call"
        }
        _ => return false,
    };
    let Ok(out) = cmd.stderr(std::process::Stdio::inherit()).output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    out.status.success()
        && regex::Regex::new(want)
            .expect("grep pattern")
            .is_match(&text)
}

/// Runs one example. Input: the root and the table row. Output: true when
/// it passes.
fn run_one(root: &Path, krate: &str, name: &str, features: &str, need: &str, rest: &str) -> bool {
    if krate == "troupekit-cli" {
        return run_cli(root, name);
    }
    let mut base = vec!["--release", "--locked", "-q", "-p", krate];
    if !features.is_empty() {
        base.extend(["--features", features]);
    }
    let cargo_with = |verb: &str, extra: &[&str]| {
        let mut cmd = cargo();
        cmd.current_dir(root).arg(verb).args(&base).args(extra);
        cmd
    };
    if need == "gguf-test" {
        let test_filter = format!("{name}::");
        return run(&mut cargo_with("build", &["--example", name])).is_ok()
            && run(&mut cargo_with(
                "test",
                &["--test", "main", "--", &test_filter],
            ))
            .is_ok();
    }
    let mut cmd = cargo_with("run", &["--example", name, "--"]);
    let words: Vec<&str> = rest.split_whitespace().collect();
    match name {
        "support_agent" => {
            cmd.env("TROUPEKIT_MODEL", "anthropic/claude-haiku-5-5")
                .env(
                    "TROUPEKIT_API_KEY",
                    std::env::var("ANTHROPIC_API_KEY").unwrap_or_default(),
                )
                .env("TROUPEKIT_DB", scratch().join("support.db"))
                .arg(rest);
        }
        "course_shared_budget" => {
            cmd.env("COURSE_LEDGER_DB", scratch().join("course-ledger.db"));
        }
        "local_bench" => {
            cmd.arg(std::env::var("TROUPEKIT_TEST_GGUF").unwrap_or_default())
                .args(&words);
        }
        "embed_fixture" => {
            let ok = run(&mut cmd).is_ok();
            let _ = run(Command::new("git").current_dir(root).args([
                "checkout",
                "--",
                "crates/troupekit-context/tests/fixtures",
            ]));
            return ok;
        }
        _ => {
            cmd.args(&words);
        }
    }
    run(&mut cmd).is_ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_of_the_ledger_variables_alone_fails_the_run() {
        let os = |s: &str| Some(std::ffi::OsString::from(s));
        assert!(super::ledger_from(os("/x/spend.db"), None).is_err());
        assert!(super::ledger_from(None, os("run-1")).is_err());
        assert!(super::ledger_from(os(""), os("run-1")).is_err());
        assert!(matches!(super::ledger_from(None, None), Ok(None)));
        assert!(matches!(
            super::ledger_from(os("/x/spend.db"), os("run-1")),
            Ok(Some(_))
        ));
    }

    use super::*;

    #[cfg(feature = "ledger")]
    fn read_spend(path: &Path, key: &str) -> u64 {
        u64::try_from(super::super::e2e_ledger::total(path, key).unwrap_or(0)).unwrap()
    }

    const PYTHON_TEST: &[u8] =
        include_bytes!("../../../crates/troupekit-py/tests/test_real_model.py");
    const KOTLIN_TEST: &[u8] = include_bytes!(
        "../../../bindings/kotlin/troupekit/src/test/kotlin/dev/troupekit/contract/RealModelTest.kt"
    );
    const E2E_WORKFLOW: &str = include_str!("../../../.github/workflows/e2e.yml");

    const PYTHON_TEST_FILE: &str = "crates/troupekit-py/tests/test_real_model.py";
    const KOTLIN_TEST_FILE: &str =
        "bindings/kotlin/troupekit/src/test/kotlin/dev/troupekit/contract/RealModelTest.kt";

    const PYTHON_RUNS: u64 = 2;
    const PYTHON_RUN_USD_MICROS: u64 = 50_000;
    const PYTHON_FNV1A: u64 = 0xd65c_a53a_8bd6_070c;
    const PYTHON_COMMAND: &str = "\"$RUNNER_TEMP/py/bin/python\" -m pytest \"$GITHUB_WORKSPACE/crates/troupekit-py/tests/test_real_model.py\"";

    const KOTLIN_RUNS: u64 = 1;
    const KOTLIN_RUN_USD_MICROS: u64 = 50_000;
    const KOTLIN_FNV1A: u64 = 0xb458_2c06_f434_f466;
    const KOTLIN_COMMAND: &str = "./gradlew --no-daemon :troupekit:testDebugUnitTest --tests dev.troupekit.contract.RealModelTest";

    /// FNV-1a 64 over `bytes` with CRLF read as LF.
    fn fnv1a(bytes: &[u8]) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for (i, &byte) in bytes.iter().enumerate() {
            if byte == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                continue;
            }
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash
    }

    fn pin_check(file: &str, bytes: &[u8], pin: u64) -> Result<(), String> {
        if fnv1a(bytes) == pin {
            return Ok(());
        }
        Err(format!(
            "binding test {file} changed: recount its paid agent calls and run_usd, then update the bound and this pin together"
        ))
    }

    fn command_check(workflow: &str, needle: &str, pinned: &str) -> Result<(), String> {
        let lines: Vec<&str> = workflow
            .lines()
            .map(str::trim)
            .filter(|line| line.contains(needle))
            .collect();
        if lines == [pinned] {
            return Ok(());
        }
        Err(format!(
            "e2e.yml command for {needle} changed: expected exactly `{pinned}`, found {lines:?}; recount the paid agent calls, then update the bound and this pin together"
        ))
    }

    #[test]
    fn binding_bounds_match_the_pinned_runs_and_run_usd() {
        assert_eq!(
            binding_bound("python"),
            Some(capped(PYTHON_RUNS, PYTHON_RUN_USD_MICROS))
        );
        assert_eq!(
            binding_bound("kotlin"),
            Some(capped(KOTLIN_RUNS, KOTLIN_RUN_USD_MICROS))
        );
        assert_eq!(capped(PYTHON_RUNS, PYTHON_RUN_USD_MICROS), 400_000);
        assert_eq!(capped(KOTLIN_RUNS, KOTLIN_RUN_USD_MICROS), 200_000);
        assert_eq!(binding_bound("other"), None);
    }

    #[test]
    fn the_binding_test_files_are_the_ones_the_bounds_were_counted_for() {
        pin_check(PYTHON_TEST_FILE, PYTHON_TEST, PYTHON_FNV1A).unwrap();
        pin_check(KOTLIN_TEST_FILE, KOTLIN_TEST, KOTLIN_FNV1A).unwrap();
    }

    #[test]
    fn the_workflow_runs_each_binding_test_once_with_the_pinned_command() {
        command_check(E2E_WORKFLOW, "-m pytest", PYTHON_COMMAND).unwrap();
        command_check(E2E_WORKFLOW, "test_real_model.py", PYTHON_COMMAND).unwrap();
        command_check(E2E_WORKFLOW, "./gradlew", KOTLIN_COMMAND).unwrap();
        command_check(E2E_WORKFLOW, "RealModelTest", KOTLIN_COMMAND).unwrap();
    }

    #[test]
    fn a_one_byte_edit_of_a_binding_test_fails_the_pin() {
        for (file, real, pin) in [
            (PYTHON_TEST_FILE, PYTHON_TEST, PYTHON_FNV1A),
            (KOTLIN_TEST_FILE, KOTLIN_TEST, KOTLIN_FNV1A),
        ] {
            let mut edited = real.to_vec();
            edited[0] ^= 1;
            let why = pin_check(file, &edited, pin).unwrap_err();
            assert_eq!(
                why,
                format!(
                    "binding test {file} changed: recount its paid agent calls and run_usd, then update the bound and this pin together"
                )
            );
            let mut longer = real.to_vec();
            longer.push(b'\n');
            assert!(pin_check(file, &longer, pin).is_err());
        }
    }

    #[test]
    fn crlf_and_lf_checksum_alike() {
        assert_eq!(fnv1a(b"a\r\nb\r\n"), fnv1a(b"a\nb\n"));
        assert_ne!(fnv1a(b"a\rb"), fnv1a(b"a\nb"));
    }

    #[test]
    fn a_changed_workflow_command_fails_the_pin() {
        let repeated = E2E_WORKFLOW.replace("-m pytest ", "-m pytest --count=2 ");
        assert!(command_check(&repeated, "-m pytest", PYTHON_COMMAND).is_err());
        let extra_path = E2E_WORKFLOW.replace(
            "--tests dev.troupekit.contract.RealModelTest",
            "--tests dev.troupekit.contract.RealModelTest --tests dev.troupekit.Other",
        );
        assert!(command_check(&extra_path, "./gradlew", KOTLIN_COMMAND).is_err());
        let second = format!("{E2E_WORKFLOW}\n  {PYTHON_COMMAND}\n");
        assert!(command_check(&second, "-m pytest", PYTHON_COMMAND).is_err());
        let dropped = E2E_WORKFLOW.replace("RealModelTest", "Other");
        assert!(command_check(&dropped, "./gradlew", KOTLIN_COMMAND).is_err());
    }

    #[test]
    fn every_example_on_disk_is_in_the_table() {
        let root = repo_root();
        let disk = on_disk(&root);
        assert!(disk.iter().any(|e| e == "troupekit|hello"), "{disk:?}");
        assert_eq!(missing(&disk), Vec::<String>::new());
        assert_eq!(
            missing(&["troupekit|new_one".into()]),
            ["troupekit|new_one"]
        );
    }

    #[test]
    fn an_example_runs_only_when_its_worst_case_fits_under_the_cap() {
        assert!(fits(0, SPEND_CAP_USD_MICROS));
        assert!(!fits(1, SPEND_CAP_USD_MICROS));
        assert!(fits(4_500_000, 500_000));
        assert!(!fits(4_500_000, 500_001));
        assert!(!fits(u64::MAX, 1));
    }

    #[test]
    fn a_free_example_still_runs_after_the_suite_crossed_the_cap() {
        assert!(fits(SPEND_CAP_USD_MICROS + 1, 0));
        assert!(fits(u64::MAX, 0));
        assert!(!fits(SPEND_CAP_USD_MICROS + 1, 1));
        assert!(!fits(SPEND_CAP_USD_MICROS, 1));
    }

    #[test]
    fn charging_an_example_raises_the_total_and_can_refuse_the_next() {
        let first = charged(1_000_000, 2_000_000);
        assert_eq!(first, 3_000_000);
        assert!(fits(first, 2_000_000));
        let second = charged(first, 2_000_000);
        assert_eq!(second, 5_000_000);
        assert!(!fits(second, 1));
        assert_eq!(charged(u64::MAX, 1), u64::MAX);
    }

    #[cfg(feature = "ledger")]
    fn ledger_in(dir: &tempfile::TempDir) -> Ledger {
        (dir.path().join("spend.db"), "run-1".to_string())
    }

    #[cfg(feature = "ledger")]
    fn store_ledger(ledger: &Ledger) {
        rusqlite::Connection::open(&ledger.0)
            .unwrap()
            .execute_batch(
                "create table usage_total (ledger_key text not null primary key, input_tokens integer not null check (input_tokens >= 0), output_tokens integer not null check (output_tokens >= 0), cost_usd_micros integer not null check (cost_usd_micros >= 0)) strict;",
            )
            .unwrap();
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn a_ledger_at_the_cap_refuses_an_online_example_and_never_runs_it() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        store_ledger(&ledger);
        super::super::e2e_ledger::reserve(
            &ledger.0,
            &ledger.1,
            SPEND_CAP_USD_MICROS,
            SPEND_CAP_USD_MICROS,
        )
        .unwrap();
        let mut spent = 0;
        let mut ran = false;
        let out = attempt(Some(&ledger), &mut spent, true, 1, || {
            ran = true;
            true
        });
        assert!(matches!(out, Outcome::Refused(_)), "{out:?}");
        assert!(!ran);
        assert_eq!(read_spend(&ledger.0, &ledger.1), SPEND_CAP_USD_MICROS);
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn an_unreadable_ledger_counts_as_spent_and_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        std::fs::write(&ledger.0, b"not a database, not a database, not a database").unwrap();
        let mut spent = 0;
        let mut ran = false;
        let out = attempt(Some(&ledger), &mut spent, true, 10, || {
            ran = true;
            true
        });
        assert!(matches!(out, Outcome::Refused(_)), "{out:?}");
        assert!(!ran);
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn a_store_made_ledger_with_no_row_reads_as_zero_and_the_example_is_reserved_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        store_ledger(&ledger);
        assert_eq!(read_spend(&ledger.0, &ledger.1), 0);
        let mut spent = 0;
        let out = attempt(Some(&ledger), &mut spent, true, 700, || true);
        assert_eq!(out, Outcome::Ran(true));
        assert_eq!(read_spend(&ledger.0, &ledger.1), 700);
        assert_eq!(spent, 700);
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn the_summary_prints_the_real_ledger_total_when_every_example_was_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        store_ledger(&ledger);
        super::super::e2e_ledger::reserve(&ledger.0, &ledger.1, 450_000, SPEND_CAP_USD_MICROS)
            .unwrap();
        let line = ledger_total_line(Some(&ledger), 0);
        assert!(line.contains("450000"), "{line}");
        assert!(!line.contains("total 0"), "{line}");
    }

    #[test]
    fn an_unreadable_ledger_path_is_reported_unreadable_not_as_none_ran() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");
        std::fs::write(&file, b"x").unwrap();
        let blocked = (file.join("spend.db"), "run-1".to_string());
        let line = ledger_total_line(Some(&blocked), 0);
        assert!(line.contains("unreadable"), "{line}");
        assert!(!line.contains("no paid example"), "{line}");
    }

    #[test]
    fn the_summary_says_none_ran_instead_of_a_zero_total() {
        let line = ledger_total_line(None, 0);
        assert!(line.contains("no paid example"), "{line}");
        assert!(!line.contains("total 0"), "{line}");
        assert_eq!(ledger_total_line(None, 700), "e2e ledger total 700");
        let dir = tempfile::tempdir().unwrap();
        let missing = (dir.path().join("gone.db"), "run-1".to_string());
        let line = ledger_total_line(Some(&missing), 0);
        assert_eq!(line, ledger_total_line(None, 0));
        assert!(!line.contains("unreadable"), "{line}");
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn a_missing_ledger_file_refuses_the_example_and_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        let mut spent = 0;
        let out = attempt(Some(&ledger), &mut spent, true, 700, || {
            panic!("must not run")
        });
        assert!(matches!(out, Outcome::Refused(_)), "{out:?}");
        assert!(!ledger.0.exists());
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn the_reservation_is_in_the_ledger_before_the_runner_starts() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        store_ledger(&ledger);
        let mut spent = 0;
        let out = attempt(Some(&ledger), &mut spent, true, 900, || {
            assert_eq!(read_spend(&ledger.0, &ledger.1), 900);
            false
        });
        assert_eq!(out, Outcome::Ran(false));
        assert_eq!(read_spend(&ledger.0, &ledger.1), 900);
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn a_failed_reservation_refuses_the_example() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        let db = rusqlite::Connection::open(&ledger.0).unwrap();
        db.execute_batch(
            "create table usage_total (ledger_key text not null primary key, input_tokens integer not null, output_tokens integer not null, cost_usd_micros integer not null);
             insert into usage_total values ('run-1', 0, 0, 5);
             create trigger no_writes before update on usage_total begin select raise(abort, 'locked'); end;",
        )
        .unwrap();
        drop(db);
        let mut spent = 0;
        let mut ran = false;
        let out = attempt(Some(&ledger), &mut spent, true, 100, || {
            ran = true;
            true
        });
        assert!(matches!(out, Outcome::Refused(_)), "{out:?}");
        assert!(!ran);
        assert_eq!(read_spend(&ledger.0, &ledger.1), 5);
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn an_example_that_cannot_start_is_not_charged() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        let mut spent = 0;
        let mut ran = false;
        let out = attempt(Some(&ledger), &mut spent, false, 800, || {
            ran = true;
            true
        });
        assert_eq!(out, Outcome::Ran(false));
        assert!(!ran);
        assert_eq!(read_spend(&ledger.0, &ledger.1), 0);
        assert_eq!(spent, 0);
    }

    #[test]
    fn without_a_ledger_the_running_total_gates_and_charges() {
        let mut spent = 0;
        assert_eq!(
            attempt(None, &mut spent, true, 4_000_000, || true),
            Outcome::Ran(true)
        );
        assert_eq!(spent, 4_000_000);
        let out = attempt(None, &mut spent, true, 1_000_001, || panic!("must not run"));
        assert!(matches!(out, Outcome::Refused(_)));
        assert_eq!(
            attempt(None, &mut spent, false, 5, || true),
            Outcome::Ran(false)
        );
        assert_eq!(spent, 4_000_000);
    }

    #[test]
    fn the_spend_cap_is_the_same_in_the_harness_and_the_workflow() {
        let harness = include_str!("../../../crates/troupekit-e2e/tests/e2e/harness.rs");
        let workflow = include_str!("../../../.github/workflows/e2e.yml");
        let harness_cap: u64 = harness
            .lines()
            .find_map(|l| l.split("RUN_CAP_USD_MICROS: u64 =").nth(1))
            .expect("harness cap line")
            .trim()
            .trim_end_matches(';')
            .replace('_', "")
            .parse()
            .unwrap();
        let workflow_cap: u64 = workflow
            .split("--arg cap_usd_micros ")
            .nth(1)
            .expect("workflow cap arg")
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(harness_cap, SPEND_CAP_USD_MICROS);
        assert_eq!(workflow_cap, SPEND_CAP_USD_MICROS);
    }

    #[test]
    fn uncapped_bounds_use_the_catalog_prices_at_2_17_input_tokens() {
        assert_eq!(UNCAPPED_OPENAI, 121_242);
        assert_eq!(UNCAPPED_ANTHROPIC, 606_208);
        assert_eq!(capped(3, 30_000), 360_000);
    }

    #[test]
    fn every_online_example_declares_a_bound_and_no_offline_one_does() {
        let mut online = 0u64;
        for &(krate, name, _, need, _, bound) in TABLE {
            if matches!(need, "anthropic" | "openai") {
                assert!(bound > 0, "{krate}/{name} declares no worst case");
                online += bound;
            } else {
                assert_eq!(bound, 0, "{krate}/{name} calls no paid model");
            }
        }
        assert!(
            fits(0, online),
            "all online examples together must fit under the cap: {online}"
        );
    }

    #[test]
    fn declared_bounds_follow_each_example_run_cap() {
        let root = repo_root();
        for &(krate, name, _, need, _, bound) in TABLE {
            if !matches!(need, "anthropic" | "openai") {
                continue;
            }
            let text = std::fs::read_to_string(root.join(source_of(&root, krate, name)))
                .expect("example source");
            let caps: Vec<u64> = text
                .split("run: Some(")
                .skip(1)
                .map(|rest| {
                    let digits: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '_')
                        .filter(|c| *c != '_')
                        .collect();
                    digits.parse().expect("a literal run cap")
                })
                .collect();
            match caps.as_slice() {
                [] => assert!(
                    bound == UNCAPPED_OPENAI || bound == UNCAPPED_ANTHROPIC,
                    "{name} sets no run cap, so it needs an uncapped bound"
                ),
                [cap, rest @ ..] => {
                    assert!(rest.iter().all(|c| c == cap), "{name} has several run caps");
                    let per_run = cap * ESTIMATE_SLACK;
                    assert!(
                        bound >= per_run && bound % per_run == 0,
                        "{name}: bound {bound} is not whole runs of cap {cap}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_leaks_job_checks_the_binding_pins_on_every_pull_request() {
        let yml = include_str!("../../../.github/workflows/repo.yml");
        let jobs = yml.split("\n  commits:").next().expect("leaks job");
        let step = jobs
            .split("\n      - ")
            .find(|s| s.contains("cargo test -p xtask --locked ci::run_examples"))
            .expect("the leaks job runs the run_examples tests");
        assert!(
            step.contains("steps.build.outcome == 'success'"),
            "the step runs once xtask is built: {step}"
        );
    }

    fn job_block<'a>(workflow: &'a str, name: &str) -> &'a str {
        let head = format!("\n  {name}:\n");
        let start = workflow.find(&head).expect("job present") + 1;
        let rest = &workflow[start..];
        let mut len = rest.len();
        let mut at = 0;
        for line in rest.split_inclusive('\n') {
            if at > 0
                && line.starts_with("  ")
                && !line.starts_with("   ")
                && !line.trim().is_empty()
            {
                len = at;
                break;
            }
            at += line.len();
        }
        &rest[..len]
    }

    #[test]
    fn the_paid_e2e_job_waits_for_the_binding_pins_job() {
        let pins = job_block(E2E_WORKFLOW, "pins");
        assert!(
            pins.contains("cargo test -p xtask --locked ci::run_examples"),
            "the pins job runs the run_examples tests: {pins}"
        );
        let e2e = job_block(E2E_WORKFLOW, "e2e");
        let needs = e2e
            .lines()
            .find(|l| l.trim_start().starts_with("needs:"))
            .expect("the e2e job declares needs");
        assert!(needs.contains("pins"), "e2e needs pins: {needs}");
        assert!(
            !e2e.lines()
                .take_while(|l| !l.contains("steps:"))
                .any(|l| l.contains("always()")),
            "the e2e job itself never runs under always()"
        );
        let condition = e2e
            .lines()
            .take_while(|l| !l.contains("steps:"))
            .collect::<Vec<_>>()
            .join("\n");
        for status in ["always()", "cancelled()", "failure()"] {
            assert!(
                !condition.contains(status),
                "the e2e job condition uses {status}, so a failed pins job would not skip it"
            );
        }
    }

    #[test]
    fn the_paid_e2e_job_runs_only_for_release_pull_requests_into_main() {
        assert!(
            !E2E_WORKFLOW.contains("schedule:"),
            "the e2e workflow has a schedule trigger"
        );
        let on = E2E_WORKFLOW
            .split("\npermissions:")
            .next()
            .expect("workflow has triggers");
        let branches = on
            .lines()
            .find(|l| l.trim_start().starts_with("branches:"))
            .expect("pull_request lists branches");
        assert_eq!(branches.trim(), "branches: [main]");
        assert!(on.contains("workflow_dispatch:"), "manual runs stay");
    }

    #[test]
    fn the_paid_e2e_job_condition_pins_release_heads_into_main_from_this_repo() {
        let job = E2E_WORKFLOW
            .split("\n  e2e:\n")
            .nth(1)
            .expect("workflow has the e2e job");
        let condition = job
            .split("    if: >-\n")
            .nth(1)
            .expect("the job has a folded condition")
            .split("runs-on:")
            .next()
            .expect("the job has a condition before its runner")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            condition,
            "github.event_name == 'workflow_dispatch' || (github.event_name == 'pull_request' && github.base_ref == 'main' && startsWith(github.head_ref, 'release/') && github.event.pull_request.head.repo.full_name == github.repository)"
        );
    }
}
