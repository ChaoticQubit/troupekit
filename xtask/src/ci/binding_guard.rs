//! Test-only guards for the paid binding runs. Each binding's real-model
//! tests live in a closed directory pinned by a digest over every file in
//! it, and each directory's support helper must record every paid agent in
//! the shared e2e spend ledger and fail closed without it.

use std::path::{Path, PathBuf};

const PYTHON_DIR: &str = "crates/troupekit-py/tests/real";
const KOTLIN_DIR: &str = "bindings/kotlin/troupekit/src/realTest";

const PYTHON_PIN: u64 = 0xc7938e4b13662cd0;
const KOTLIN_PIN: u64 = 0x69a4641ad308f579;

const HARNESS: &str = include_str!("../../../crates/troupekit-e2e/tests/e2e/harness.rs");

type Files = Vec<(String, Vec<u8>)>;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repo")
        .to_path_buf()
}

fn read_tree(dir: &str) -> Files {
    let root = repo().join(dir);
    let mut files: Files = walkdir::WalkDir::new(&root)
        .into_iter()
        .map(|entry| entry.expect("a readable tree"))
        .filter(|entry| entry.file_type().is_file() && entry.file_name() != ".DS_Store")
        .filter(|entry| {
            !entry
                .path()
                .components()
                .any(|c| c.as_os_str() == "__pycache__")
        })
        .map(|entry| {
            let rel = entry
                .path()
                .strip_prefix(&root)
                .expect("under the root")
                .to_string_lossy()
                .replace('\\', "/");
            (rel, std::fs::read(entry.path()).expect("a readable file"))
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "{dir} holds the real-model tests");
    files
}

fn feed(hash: &mut u64, bytes: &[u8]) {
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            continue;
        }
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
}

/// FNV-1a 64 over the sorted relative paths and contents of `files`, CRLF
/// read as LF, so an added, removed, renamed or edited file changes it.
fn digest(files: &Files) -> u64 {
    let mut sorted: Vec<&(String, Vec<u8>)> = files.iter().collect();
    sorted.sort();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (path, bytes) in sorted {
        feed(&mut hash, path.as_bytes());
        feed(&mut hash, &[0]);
        feed(&mut hash, bytes);
        feed(&mut hash, &[0xff]);
    }
    hash
}

fn tree_check(name: &str, files: &Files, pin: u64) -> Result<(), String> {
    let got = digest(files);
    if got == pin {
        return Ok(());
    }
    let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    Err(format!(
        "{name} real-model tests changed (digest {got:#x}, pinned {pin:#x}, files {paths:?}): recount the paid runs and check every agent still goes through the ledger helper, then update this pin"
    ))
}

fn text_of(files: &Files) -> String {
    files
        .iter()
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn file<'a>(files: &'a Files, path: &str) -> &'a str {
    let (_, bytes) = files
        .iter()
        .find(|(p, _)| p == path)
        .unwrap_or_else(|| panic!("{path} is in the tree"));
    std::str::from_utf8(bytes).expect("utf-8 source")
}

fn harness_cap() -> u64 {
    let line = HARNESS
        .lines()
        .find(|l| l.contains("pub const RUN_CAP_USD_MICROS"))
        .expect("the harness declares the run cap");
    line.split('=')
        .nth(1)
        .expect("a value")
        .trim()
        .trim_end_matches(';')
        .replace('_', "")
        .parse()
        .expect("a number")
}

fn in_order(text: &str, parts: &[&str]) -> Result<(), String> {
    let mut at = 0;
    for part in parts {
        match text[at..].find(part) {
            Some(i) => at += i + part.len(),
            None => return Err(format!("`{part}` is missing or out of order")),
        }
    }
    Ok(())
}

fn every_builder_is_wrapped(
    name: &str,
    text: &str,
    start: &str,
    wrapped: &[&str],
    banned: &[&str],
) -> Result<(), String> {
    for ban in banned {
        if text.contains(ban) {
            return Err(format!(
                "{name} builds an agent with `{ban}` outside the ledger helper"
            ));
        }
    }
    let built = text.matches(start).count();
    let guarded: usize = wrapped.iter().map(|w| text.matches(w).count()).sum();
    if built == 0 || built != guarded {
        return Err(format!(
            "{name} starts {built} agents with `{start}` and wraps {guarded} in the ledger helper"
        ));
    }
    Ok(())
}

fn python_helper(files: &Files) -> Result<(), String> {
    let text = file(files, "test_real_model.py");
    let cap = harness_cap();
    if !text.contains(&format!("LEDGER_CAP_USD_MICROS = {}", group(cap, '_'))) {
        return Err(format!("the python ledger cap is not the e2e cap of {cap}"));
    }
    let body = &text[text.find("def capped(").ok_or("no `capped` helper")?..];
    in_order(
        body,
        &[
            "os.environ.get(KEY_ENV",
            "return builder",
            "\"E2E_SPEND_DB\"",
            "\"E2E_RUN_KEY\"",
            "pytest.fail(",
            "return builder.spend_ledger(path, run_key, LEDGER_CAP_USD_MICROS)",
        ],
    )?;
    every_builder_is_wrapped(
        "python",
        &text_of(files),
        "AgentBuilder.from_toml(",
        &[
            "capped(troupekit.AgentBuilder.from_toml(",
            "capped(aio.AgentBuilder.from_toml(",
        ],
        &["AgentBuilder(", "from_toml_file("],
    )
}

fn kotlin_helper(files: &Files) -> Result<(), String> {
    let text = file(files, "kotlin/dev/troupekit/real/RealSupport.kt");
    let cap = harness_cap();
    if !text.contains(&format!("LEDGER_CAP_USD_MICROS = {}uL", group(cap, '_'))) {
        return Err(format!("the kotlin ledger cap is not the e2e cap of {cap}"));
    }
    let body = &text[text.find("fun capped(").ok_or("no `capped` helper")?..];
    in_order(
        body,
        &[
            "System.getenv(MODEL_KEY_ENV)",
            "return builder",
            "\"E2E_SPEND_DB\"",
            "\"E2E_RUN_KEY\"",
            "check(",
            "return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS)",
        ],
    )?;
    every_builder_is_wrapped(
        "kotlin",
        &text_of(files),
        "AgentBuilder.fromToml(",
        &["capped(AgentBuilder.fromToml("],
        &["AgentBuilder(", "fromTomlFile("],
    )
}

fn group(n: u64, sep: char) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

fn with_replaced(files: &Files, path: &str, from: &str, to: &str) -> Files {
    files
        .iter()
        .map(|(p, bytes)| {
            if p == path {
                let text = String::from_utf8_lossy(bytes);
                assert!(text.contains(from), "{path} holds `{from}`");
                (p.clone(), text.replacen(from, to, 1).into_bytes())
            } else {
                (p.clone(), bytes.clone())
            }
        })
        .collect()
}

const PY_FILE: &str = "test_real_model.py";
const KT_FILE: &str = "kotlin/dev/troupekit/real/RealSupport.kt";

#[test]
fn the_real_model_trees_are_the_ones_the_ledger_guard_was_written_for() {
    tree_check("python", &read_tree(PYTHON_DIR), PYTHON_PIN).unwrap();
    tree_check("kotlin", &read_tree(KOTLIN_DIR), KOTLIN_PIN).unwrap();
}

#[test]
fn a_new_or_edited_file_changes_a_tree_digest() {
    let tree = read_tree(PYTHON_DIR);
    assert!(tree_check("python", &tree, digest(&tree)).is_ok());
    let mut added = tree.clone();
    added.push(("extra_loader.py".into(), b"x".to_vec()));
    assert!(tree_check("python", &added, digest(&tree)).is_err());
    let edited = with_replaced(&tree, PY_FILE, "KEY_ENV =", "KEY_ENV  =");
    assert!(tree_check("python", &edited, digest(&tree)).is_err());
    let crlf: Files = tree
        .iter()
        .map(|(p, b)| {
            (
                p.clone(),
                String::from_utf8_lossy(b)
                    .replace('\n', "\r\n")
                    .into_bytes(),
            )
        })
        .collect();
    assert_eq!(digest(&crlf), digest(&tree));
}

#[test]
fn the_python_helper_records_every_agent_in_the_ledger_and_fails_closed() {
    let tree = read_tree(PYTHON_DIR);
    python_helper(&tree).unwrap();
    for (what, from, to) in [
        (
            "no ledger call",
            "return builder.spend_ledger(path, run_key, LEDGER_CAP_USD_MICROS)",
            "return builder",
        ),
        (
            "wrong cap",
            "LEDGER_CAP_USD_MICROS = 5_000_000",
            "LEDGER_CAP_USD_MICROS = 6_000_000",
        ),
        (
            "skip instead of fail",
            "pytest.fail(\"E2E_SPEND_DB",
            "pytest.skip(\"E2E_SPEND_DB",
        ),
        (
            "an unwrapped greeter",
            "capped(troupekit.AgentBuilder.from_toml(PERSONA).api_key_env(KEY_ENV)).build()",
            "troupekit.AgentBuilder.from_toml(PERSONA).api_key_env(KEY_ENV).build()",
        ),
        (
            "an unwrapped keeper",
            "capped(troupekit.AgentBuilder.from_toml(KEEPER).api_key_env(KEY_ENV))",
            "troupekit.AgentBuilder.from_toml(KEEPER).api_key_env(KEY_ENV)",
        ),
        (
            "an unwrapped async agent",
            "capped(aio.AgentBuilder.from_toml(ROAMER).api_key_env(KEY_ENV))",
            "aio.AgentBuilder.from_toml(ROAMER).api_key_env(KEY_ENV)",
        ),
        (
            "a file builder",
            "AgentBuilder.from_toml(HUNTER)",
            "AgentBuilder.from_toml_file(HUNTER)",
        ),
    ] {
        assert!(
            python_helper(&with_replaced(&tree, PY_FILE, from, to)).is_err(),
            "{what}"
        );
    }
}

#[test]
fn the_kotlin_helper_records_every_agent_in_the_ledger_and_fails_closed() {
    let tree = read_tree(KOTLIN_DIR);
    kotlin_helper(&tree).unwrap();
    let model = "kotlin/dev/troupekit/real/RealModelTest.kt";
    let worker = "kotlin/dev/troupekit/real/KillWorker.kt";
    for (what, path, from, to) in [
        (
            "no ledger call",
            KT_FILE,
            "return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS)",
            "return builder",
        ),
        (
            "wrong cap",
            KT_FILE,
            "LEDGER_CAP_USD_MICROS = 5_000_000uL",
            "LEDGER_CAP_USD_MICROS = 6_000_000uL",
        ),
        (
            "no failure on missing env",
            KT_FILE,
            "check(path.isNotEmpty()",
            "println(path.isNotEmpty()",
        ),
        (
            "an unwrapped greeter",
            model,
            "capped(AgentBuilder.fromToml(PERSONA).apiKeyEnv(KEY_ENV)).build()",
            "AgentBuilder.fromToml(PERSONA).apiKeyEnv(KEY_ENV).build()",
        ),
        (
            "an unwrapped hunter",
            model,
            "capped(AgentBuilder.fromToml(HUNTER).apiKeyEnv(KEY_ENV))",
            "AgentBuilder.fromToml(HUNTER).apiKeyEnv(KEY_ENV)",
        ),
        (
            "an unwrapped keeper",
            worker,
            "capped(AgentBuilder.fromToml(KEEPER.trimIndent()).apiKeyEnv(\"ANTHROPIC_API_KEY\"))",
            "AgentBuilder.fromToml(KEEPER.trimIndent()).apiKeyEnv(\"ANTHROPIC_API_KEY\")",
        ),
    ] {
        assert!(
            kotlin_helper(&with_replaced(&tree, path, from, to)).is_err(),
            "{what}"
        );
    }
}

#[test]
fn the_ledger_cap_is_the_rust_harness_cap() {
    assert_eq!(harness_cap(), 5_000_000);
    assert_eq!(group(5_000_000, '_'), "5_000_000");
}
