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
    let ledger = ledger_target();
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
    println!("examples bounded at {committed} micro-dollars, e2e ledger total {spent}");
    Ok(failed)
}

/// The e2e ledger to read and write. Output: its path and `E2E_RUN_KEY`, or
/// None when either `E2E_SPEND_DB` or `E2E_RUN_KEY` is unset.
fn ledger_target() -> Option<Ledger> {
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
    use super::*;

    #[cfg(feature = "ledger")]
    fn read_spend(path: &Path, key: &str) -> u64 {
        u64::try_from(super::super::e2e_ledger::total(path, key).unwrap_or(0)).unwrap()
    }

    const PYTHON_TEST: &str = include_str!("../../../crates/troupekit-py/tests/test_real_model.py");
    const KOTLIN_TEST: &str = include_str!(
        "../../../bindings/kotlin/troupekit/src/test/kotlin/dev/troupekit/contract/RealModelTest.kt"
    );

    #[derive(Clone, Copy)]
    enum Lang {
        Python,
        Kotlin,
    }

    const PAID: [&str; 2] = [".run(", ".stream("];

    const REFUSED: [&str; 8] = [
        "run_outcome",
        "runoutcome",
        ".start(",
        "parametrize",
        "parameterized",
        "graph",
        "stream{",
        ".run{",
    ];

    fn strip(source: &str, lang: Lang) -> String {
        let mut text = String::new();
        let mut rest = source;
        while let Some(i) = rest.find("\"\"\"") {
            text.push_str(&rest[..i]);
            let tail = &rest[i + 3..];
            match tail.find("\"\"\"") {
                Some(j) => rest = &tail[j + 3..],
                None => {
                    rest = "";
                    text.push_str(" unterminated_triple_quote ");
                }
            }
        }
        text.push_str(rest);
        if matches!(lang, Lang::Kotlin) {
            while let Some(i) = text.find("/*") {
                let end = text[i + 2..]
                    .find("*/")
                    .map_or(text.len(), |j| i + 2 + j + 2);
                text.replace_range(i..end, " ");
            }
        }
        let marker = if matches!(lang, Lang::Python) {
            "#"
        } else {
            "//"
        };
        text.lines()
            .map(|l| l.find(marker).map_or(l, |i| &l[..i]))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn compact(text: &str) -> String {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_lowercase()
    }

    fn paid(text: &str) -> u64 {
        let c = compact(text);
        PAID.iter().map(|p| c.matches(p).count() as u64).sum()
    }

    fn words(text: &str, word: &str) -> Vec<usize> {
        let ident = |c: char| c.is_alphanumeric() || c == '_';
        text.match_indices(word)
            .map(|(i, _)| i)
            .filter(|&i| {
                !text[..i].chars().next_back().is_some_and(ident)
                    && !text[i + word.len()..].chars().next().is_some_and(ident)
            })
            .collect()
    }

    fn block_after(text: &str, from: usize) -> &str {
        let Some(open) = text[from..].find('{').map(|i| from + i) else {
            return &text[from..];
        };
        let mut depth = 0usize;
        for (i, c) in text[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &text[from..open + i + 1];
                    }
                }
                _ => {}
            }
        }
        &text[from..]
    }

    fn indented_body(lines: &[&str], at: usize) -> String {
        let indent = |l: &str| l.len() - l.trim_start().len();
        let base = indent(lines[at]);
        lines[at + 1..]
            .iter()
            .take_while(|l| l.trim().is_empty() || indent(l) > base)
            .copied()
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Counts the paid agent calls (`.run(`, `.stream(`) of a binding
    /// real-model test file, ignoring comments and docstrings. Fails when
    /// the file has a shape the count cannot bound: a loop, comprehension or
    /// helper around a paid call, a parametrized test, `.start(`, a stream
    /// block, `run_outcome` or a graph.
    fn scan_calls(source: &str, lang: Lang) -> Result<u64, String> {
        let code = strip(source, lang);
        let flat = compact(&code);
        for token in REFUSED {
            if flat.contains(token) {
                return Err(format!("uncountable call shape `{token}`"));
            }
        }
        if flat.contains("lambda") || flat.contains(".map(") {
            return Err("uncountable call shape `lambda` or `map`".into());
        }
        match lang {
            Lang::Python => {
                let lines: Vec<&str> = code.lines().collect();
                for (i, line) in lines.iter().enumerate() {
                    let t = line.trim_start();
                    let loops = t.starts_with("for ") || t.starts_with("while ");
                    let inline_for = !loops && !words(t, "for").is_empty();
                    if (loops || inline_for) && paid(line) > 0 {
                        return Err(format!("paid call in a loop header: {t}"));
                    }
                    if loops && paid(&indented_body(&lines, i)) > 0 {
                        return Err(format!("paid call in a loop: {t}"));
                    }
                    let def = t
                        .strip_prefix("async def ")
                        .or_else(|| t.strip_prefix("def "));
                    if let Some(name) = def {
                        let body = format!("{line}\n{}", indented_body(&lines, i));
                        if !name.starts_with("test_") && paid(&body) > 0 {
                            return Err(format!("paid call in a helper: {name}"));
                        }
                    }
                }
            }
            Lang::Kotlin => {
                for kw in [
                    "for",
                    "while",
                    "repeat",
                    "forEach",
                    "forEachIndexed",
                    "map",
                    "flatMap",
                    "onEach",
                ] {
                    for at in words(&code, kw) {
                        if paid(block_after(&code, at)) > 0 {
                            return Err(format!("paid call in a `{kw}` block"));
                        }
                    }
                }
                for at in words(&code, "fun") {
                    let tested = code[..at]
                        .trim_end()
                        .trim_end_matches("suspend")
                        .trim_end()
                        .ends_with("@Test");
                    if !tested && paid(block_after(&code, at)) > 0 {
                        return Err("paid call in a function that is not a @Test".into());
                    }
                }
            }
        }
        Ok(paid(&code))
    }

    /// The largest `run_usd` over every persona in a test file, in
    /// micro-dollars. Fails when a persona has no `run_usd`, or a value does
    /// not parse.
    fn max_run_usd_micros(source: &str) -> Result<u64, String> {
        let mut caps = Vec::new();
        let mut personas = 0;
        for line in source.lines().map(str::trim_start) {
            if line.starts_with("model = ") {
                personas += 1;
            }
            let Some(rest) = line.strip_prefix("run_usd") else {
                continue;
            };
            let usd = rest
                .trim_start()
                .strip_prefix('=')
                .ok_or_else(|| format!("unreadable run_usd line: {line}"))?
                .trim();
            let (whole, frac) = usd.split_once('.').unwrap_or((usd, ""));
            if frac.len() > 6 {
                return Err(format!("run_usd {usd} has more than 6 decimals"));
            }
            let frac = format!("{frac:0<6}");
            let parse = |t: &str| t.parse::<u64>().map_err(|_| format!("run_usd {usd}"));
            caps.push(parse(whole)? * 1_000_000 + parse(&frac)?);
        }
        if caps.is_empty() || caps.len() != personas {
            return Err(format!(
                "{personas} personas but {} run_usd lines",
                caps.len()
            ));
        }
        Ok(caps.into_iter().max().unwrap())
    }

    #[test]
    fn binding_bounds_cover_the_runs_their_tests_make() {
        for (name, source, lang) in [
            ("python", PYTHON_TEST, Lang::Python),
            ("kotlin", KOTLIN_TEST, Lang::Kotlin),
        ] {
            let runs = scan_calls(source, lang).unwrap_or_else(|why| panic!("{name}: {why}"));
            assert!(runs > 0, "{name} test starts no agent run");
            let need = capped(runs, max_run_usd_micros(source).unwrap());
            let bound = binding_bound(name).unwrap();
            assert!(
                bound >= need,
                "{name}: bound {bound} < {runs} runs = {need}"
            );
        }
        assert_eq!(binding_bound("other"), None);
    }

    #[test]
    fn the_scanner_counts_real_calls_and_ignores_comments_and_docstrings() {
        let py = "PERSONA = \"\"\"\nmodel = \"m\"\nrun_usd = 0.05\n\"\"\"\n\
                  def test_a():\n    \"\"\"Calls agent.run(x) and .stream(y).\"\"\"\n    # agent.run(z) run_outcome\n    agent.run(\"hi\")\n";
        assert_eq!(scan_calls(py, Lang::Python), Ok(1));
        let kt = "/** agent.run(x) parametrize */\nclass T {\n    @Test\n    fun a() {\n        // agent.stream(q)\n        agent.run(\"hi\")\n        /* agent.run(1) */\n    }\n}\n";
        assert_eq!(scan_calls(kt, Lang::Kotlin), Ok(1));
    }

    #[test]
    fn the_scanner_fails_closed_on_shapes_it_cannot_count() {
        let py_loop = "def test_a():\n    for _ in range(3):\n        agent.run(\"hi\")\n";
        let py_comp = "def test_a():\n    xs = [agent.run(q) for q in qs]\n";
        let py_helper = "def helper():\n    return agent.run(\"hi\")\n\ndef test_a():\n    helper()\n    helper()\n";
        let py_while = "def test_a():\n    while go:\n        agent.stream(\"hi\")\n";
        let py_param =
            "@pytest.mark.parametrize(\"q\", [1, 2])\ndef test_a(q):\n    agent.run(q)\n";
        let py_outcome = "def test_a():\n    agent.run_outcome(\"hi\")\n";
        let py_start = "def test_a():\n    agent.start(\"hi\")\n    agent.run(\"hi\")\n";
        let py_graph = "def test_a():\n    wf = Graph()\n    agent.run(\"hi\")\n";
        for (name, src) in [
            ("loop", py_loop),
            ("comprehension", py_comp),
            ("helper", py_helper),
            ("while", py_while),
            ("parametrize", py_param),
            ("run_outcome", py_outcome),
            ("start", py_start),
            ("graph", py_graph),
        ] {
            assert!(scan_calls(src, Lang::Python).is_err(), "python {name}");
        }
        let kt =
            |body: &str| format!("class T {{\n    @Test\n    fun a() {{\n{body}\n    }}\n}}\n");
        for (name, body) in [
            ("repeat", "repeat(3) {\n agent.run(\"hi\")\n}"),
            ("for", "for (i in 1..3) {\n agent.run(\"hi\")\n}"),
            ("while", "while (go) {\n agent.run(\"hi\")\n}"),
            ("forEach", "qs.forEach {\n agent.run(it)\n}"),
            ("stream block", "agent.stream {\n }\n agent.run(\"x\")"),
            ("start", "agent.start(\"hi\")\n agent.run(\"x\")"),
            ("run_outcome", "agent.runOutcome(\"hi\")"),
            ("graph", "val g = GraphBuilder()\n agent.run(\"x\")"),
            ("parametrized", "@ParameterizedTest\n agent.run(\"x\")"),
        ] {
            assert!(
                scan_calls(&kt(body), Lang::Kotlin).is_err(),
                "kotlin {name}"
            );
        }
        let kt_helper = "class T {\n    private suspend fun ask() = agent.run(\"hi\")\n\n    @Test\n    fun a() {\n        ask()\n        ask()\n    }\n}\n";
        assert!(
            scan_calls(kt_helper, Lang::Kotlin).is_err(),
            "kotlin helper"
        );
    }

    #[test]
    fn a_loop_without_paid_calls_is_allowed() {
        let py =
            "def test_a():\n    agent.run(\"hi\")\n    for _ in range(3):\n        stream.next()\n";
        assert_eq!(scan_calls(py, Lang::Python), Ok(1));
    }

    #[test]
    fn the_run_cap_is_the_maximum_over_every_persona() {
        let two = "run_usd = 0.05\nmodel = \"a\"\nrun_usd = 0.20\nmodel = \"b\"\n";
        assert_eq!(max_run_usd_micros(two), Ok(200_000));
        let swapped = "run_usd = 0.20\nmodel = \"a\"\nrun_usd = 0.05\nmodel = \"b\"\n";
        assert_eq!(max_run_usd_micros(swapped), Ok(200_000));
        let capless = "run_usd = 0.05\nmodel = \"a\"\nmodel = \"b\"\n";
        assert!(max_run_usd_micros(capless).is_err());
        assert!(max_run_usd_micros("model = \"a\"\n").is_err());
        assert_eq!(max_run_usd_micros(PYTHON_TEST), Ok(BINDING_RUN_USD_MICROS));
        assert_eq!(max_run_usd_micros(KOTLIN_TEST), Ok(BINDING_RUN_USD_MICROS));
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
    #[test]
    fn a_ledger_at_the_cap_refuses_an_online_example_and_never_runs_it() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        super::super::e2e_ledger::add(&ledger.0, &ledger.1, SPEND_CAP_USD_MICROS).unwrap();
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
    fn a_missing_ledger_file_reads_as_zero_and_the_example_is_reserved_and_runs() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
        assert_eq!(read_spend(&ledger.0, &ledger.1), 0);
        let mut spent = 0;
        let out = attempt(Some(&ledger), &mut spent, true, 700, || true);
        assert_eq!(out, Outcome::Ran(true));
        assert_eq!(read_spend(&ledger.0, &ledger.1), 700);
        assert_eq!(spent, 700);
    }

    #[cfg(feature = "ledger")]
    #[test]
    fn the_reservation_is_in_the_ledger_before_the_runner_starts() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = ledger_in(&dir);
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
}
