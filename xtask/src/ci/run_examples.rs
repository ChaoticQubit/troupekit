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
const SPEND_CAP_USD_MICROS: u64 = 5_000_000;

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
    let ledger = ledger_target();
    let mut spent = read_spend(ledger.as_ref());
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
        spent = read_spend(ledger.as_ref()).max(spent);
        if !fits(spent, bound) {
            failed = 1;
            eprintln!(
                "FAIL example {krate}/{name}: its worst case of {bound} micro-dollars does not fit under the e2e cap of {SPEND_CAP_USD_MICROS} after {spent} already in the e2e ledger"
            );
            record(&results, krate, name, mode, "fail", 0, 0);
            continue;
        }
        committed += bound;
        let start = Instant::now();
        let passed = state == Ready::Yes && run_one(&root, krate, name, features, need, rest);
        spent = charged(spent, bound);
        if let (Some((path, key)), true) = (&ledger, bound > 0) {
            match super::e2e_ledger::add(path, key, bound) {
                Ok(total) => spent = spent.max(u64::try_from(total).unwrap_or(u64::MAX)),
                Err(_) => {
                    failed = 1;
                    eprintln!(
                        "FAIL example {krate}/{name}: its spend was not recorded in the e2e ledger"
                    );
                }
            }
        }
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
    println!("examples bounded at {committed} micro-dollars, e2e ledger total {spent}");
    Ok(failed)
}

/// The e2e ledger to read and write. Output: its path and `E2E_RUN_KEY`, or
/// None when either `E2E_SPEND_DB` or `E2E_RUN_KEY` is unset.
fn ledger_target() -> Option<(std::path::PathBuf, String)> {
    let (Some(path), Some(key)) = (
        std::env::var_os("E2E_SPEND_DB"),
        std::env::var_os("E2E_RUN_KEY"),
    ) else {
        println!("no E2E_SPEND_DB and E2E_RUN_KEY: the e2e ledger starts at 0 and is not written");
        return None;
    };
    Some((
        std::path::PathBuf::from(path),
        key.to_string_lossy().into_owned(),
    ))
}

/// What the e2e ledger holds for this run. Input: the ledger, if any.
/// Output: micro-dollars, 0 when there is no ledger or its file does not
/// exist yet, `SPEND_CAP_USD_MICROS` when it cannot be read, so no paid
/// example starts.
fn read_spend(ledger: Option<&(std::path::PathBuf, String)>) -> u64 {
    let Some((path, key)) = ledger else {
        return 0;
    };
    if !path.exists() {
        return 0;
    }
    match super::e2e_ledger::total(path, key) {
        Ok(micros) => u64::try_from(micros).expect("spend is never negative"),
        Err(_) => SPEND_CAP_USD_MICROS,
    }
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
    use super::*;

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
}
