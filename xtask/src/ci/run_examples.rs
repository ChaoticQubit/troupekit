//! `cargo xtask run-examples [--check]`: runs every example in the table
//! below, skipping one whose key or model is not set (unless E2E_REQUIRE
//! names that need), and appends one JSON row per example to $E2E_RESULTS.
//! `--check` only fails when an example on disk is missing from the table.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use super::{cargo, fail, repo_root, run};

/// One table row: crate, example, features, need, arguments.
type Row = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

const TABLE: &[Row] = &[
    ("troupekit", "hello", "kit", "openai", ""),
    ("troupekit", "tool_agent", "kit", "openai", ""),
    ("troupekit", "kill_resume", "sqlite", "none", ""),
    ("troupekit", "parallel_kill", "sqlite", "none", ""),
    (
        "troupekit",
        "crew_report",
        "sqlite",
        "anthropic",
        "the history of the bicycle",
    ),
    (
        "troupekit",
        "team_triage",
        "sqlite",
        "anthropic",
        "My invoice shows a charge twice.",
    ),
    (
        "troupekit",
        "support_agent",
        "knowledge",
        "anthropic",
        "How long do I have to return an item?",
    ),
    (
        "troupekit",
        "hybrid_latency",
        "knowledge",
        "none",
        "2000 50",
    ),
    (
        "troupekit",
        "support_agent_offline",
        "llama,knowledge",
        "gguf",
        "",
    ),
    (
        "troupekit",
        "kill_model_call",
        "llama,sqlite",
        "gguf-test",
        "",
    ),
    ("troupekit", "course_hello", "kit", "anthropic", ""),
    ("troupekit", "course_first_agent", "kit", "anthropic", ""),
    ("troupekit", "course_tools", "kit", "anthropic", ""),
    ("troupekit", "course_spend_cap", "kit", "anthropic", ""),
    ("troupekit", "course_memory", "knowledge", "anthropic", ""),
    (
        "troupekit",
        "course_knowledge",
        "knowledge",
        "anthropic",
        "",
    ),
    ("troupekit", "course_graph", "kit", "anthropic", ""),
    ("troupekit", "course_tracing", "kit", "anthropic", ""),
    ("troupekit", "course_resume", "sqlite", "none", ""),
    (
        "troupekit",
        "course_shared_budget",
        "sqlite",
        "anthropic",
        "",
    ),
    (
        "troupekit",
        "course_app_support",
        "knowledge",
        "anthropic",
        "",
    ),
    (
        "troupekit",
        "course_app_research",
        "sqlite",
        "anthropic",
        "",
    ),
    ("troupekit", "course_app_team", "sqlite", "anthropic", ""),
    ("troupekit", "course_app_offline", "llama", "gguf", ""),
    ("troupekit-host", "map_fanout", "", "none", "1"),
    ("troupekit-ffi", "overhead", "", "none", ""),
    ("troupekit-index", "latency", "", "none", ""),
    ("troupekit-index", "recall", "", "none", "5000"),
    ("troupekit-kit", "kit_loop", "", "none", ""),
    ("troupekit-kit", "kit_loop_traced", "", "none", ""),
    ("troupekit-kit", "kit_overhead", "", "none", ""),
    (
        "troupekit-local",
        "embed_fixture",
        "llama,embed",
        "gguf-embed",
        "",
    ),
    (
        "troupekit-local",
        "local_bench",
        "llama",
        "gguf",
        "--runs 1 --gen-tokens 8",
    ),
    (
        "troupekit-store-sqlite",
        "bench_checkpoint",
        "",
        "none",
        "normal",
    ),
    ("troupekit-store-sqlite", "branch_writes", "", "none", "100"),
    ("troupekit-trace", "point_cost", "", "none", ""),
    ("troupekit-cli", "ingest", "", "none", ""),
    ("troupekit-cli", "trace", "", "none", ""),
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
    if let [flag, one] = args {
        if flag == "--one" {
            return run_single(&root, one);
        }
    }
    let results = std::env::var("E2E_RESULTS").unwrap_or_default();
    let record_dir = std::env::var_os("E2E_RECORD_DIR").map(std::path::PathBuf::from);
    for &(krate, name, features, need, rest) in TABLE {
        let mode = if matches!(need, "anthropic" | "openai") {
            "online"
        } else {
            "offline"
        };
        let state = ready(need);
        if state == Ready::Skip {
            record(&results, krate, name, mode, "skip", 0);
            continue;
        }
        let start = Instant::now();
        let passed = state == Ready::Yes
            && match &record_dir {
                Some(dir) => recorded(dir, krate, name)?,
                None => run_one(&root, krate, name, features, need, rest),
            };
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
        );
        println!("{status} example {krate}/{name}");
    }
    Ok(failed)
}

/// Runs `--one <crate>/<name>`: that table row alone, with no results
/// row. Input: the root and the row key. Output: 0 on pass, 1 on fail.
fn run_single(root: &Path, one: &str) -> Result<u8, String> {
    let (krate, name) = one
        .split_once('/')
        .ok_or_else(|| format!("run-examples --one <crate>/<name>, got {one}"))?;
    let &(krate, name, features, need, rest) = TABLE
        .iter()
        .find(|row| row.0 == krate && row.1 == name)
        .ok_or_else(|| format!("run-examples: {one} is not in the table"))?;
    Ok(if run_one(root, krate, name, features, need, rest) {
        0
    } else {
        1
    })
}

/// Runs one row inside a terminal recording in `dir`, by running this
/// program with `--one`. The video is named after the row's results test
/// name. Input: dir, crate, example. Output: whether the row passed.
fn recorded(dir: &Path, krate: &str, name: &str) -> Result<bool, String> {
    let me = std::env::current_exe().map_err(|e| format!("run-examples: own path: {e}"))?;
    let command = [
        me.to_string_lossy().into_owned(),
        "run-examples".into(),
        "--one".into(),
        format!("{krate}/{name}"),
    ];
    let test = format!("cargo xtask run-examples {krate}/{name}");
    Ok(super::record::record(dir, &test, &command)? == 0)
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
        "gguf-embed" => ("gguf", "TROUPEKIT_TEST_EMBED_GGUF"),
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
/// file, the example, its mode, status and duration.
fn record(results: &str, krate: &str, name: &str, mode: &str, status: &str, ms: u64) {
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
        "{{\"feature\":{},\"test\":{},\"source\":{},\"mode\":{},\"status\":{},\"duration_ms\":{ms},\"cost_usd_micros\":null}}\n",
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
        "support_agent" | "crew_report" | "team_triage" => {
            cmd.env("TROUPEKIT_MODEL", "anthropic/claude-haiku-5-5")
                .env(
                    "TROUPEKIT_API_KEY",
                    std::env::var("ANTHROPIC_API_KEY").unwrap_or_default(),
                )
                .env("TROUPEKIT_DB", scratch().join(format!("{name}.db")))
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
            cmd.arg(std::env::var("TROUPEKIT_TEST_EMBED_GGUF").unwrap_or_default());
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
}
