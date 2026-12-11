//! Test-only guards for the paid binding runs. Each binding's real-model
//! tests live in a closed directory pinned by a digest over every file in
//! it, and each directory's support helper must record every paid agent in
//! the shared e2e spend ledger and fail closed without it.

use std::path::{Path, PathBuf};

const PYTHON_DIR: &str = "crates/troupekit-py/tests/real";
const KOTLIN_DIR: &str = "bindings/kotlin/troupekit/src/realTest";

const PYTHON_PIN: u64 = 0x63dd8f847463dfdf;
const KOTLIN_PIN: u64 = 0x675ca3918216a045;

const WORKFLOW: &str = include_str!("../../../.github/workflows/e2e.yml");

const HARNESS: &str = include_str!("../../../crates/troupekit-e2e/tests/e2e/harness.rs");

type Files = Vec<(String, Vec<u8>)>;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits in the repo")
        .to_path_buf()
}

/// Reads every file under `dir`. Input: the directory relative to the repo.
/// Output: the files; panics when the tree is not closed, see `read_tree_at`.
fn read_tree(dir: &str) -> Files {
    read_tree_at(&repo().join(dir)).unwrap_or_else(|why| panic!("{dir}: {why}"))
}

/// Reads a closed tree: directories and regular files only, no link followed.
/// Input: the root. Output: the sorted relative paths and contents, or why the
/// tree is not closed: a symlink or other special file would let a loader
/// reach code the digest never read, and a `__pycache__` holds code Python
/// runs without a source.
fn read_tree_at(root: &Path) -> Result<Files, String> {
    let mut files: Files = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .follow_root_links(false)
    {
        let entry = entry.map_err(|e| format!("unreadable entry: {e}"))?;
        let kind = entry.file_type();
        let shown = entry.path().display();
        if kind.is_dir() {
            if entry.file_name() == "__pycache__" {
                return Err(format!("{shown} is bytecode the digest cannot pin"));
            }
            continue;
        }
        if !kind.is_file() {
            return Err(format!("{shown} is not a regular file or directory"));
        }
        if entry.file_name() == ".DS_Store" {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .map_err(|e| format!("{shown} is outside the root: {e}"))?
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(entry.path()).map_err(|e| format!("{shown}: {e}"))?;
        files.push((rel, bytes));
    }
    files.sort();
    if files.is_empty() {
        return Err("holds no files".to_string());
    }
    Ok(files)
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
            "pytest.fail(\"E2E_SPEND_DB",
            "github_identity_error(path, run_key)",
            "pytest.fail(why)",
            "return builder.spend_ledger(path.strip(), run_key.strip(), LEDGER_CAP_USD_MICROS)",
        ],
    )?;
    let identity = &text[text
        .find("def github_identity_error(")
        .ok_or("no identity check")?..];
    in_order(
        identity,
        &[
            "os.environ.get(\"GITHUB_ACTIONS\")",
            "return None",
            "\"GITHUB_RUN_ID\"",
            "\"GITHUB_RUN_ATTEMPT\"",
            "\"RUNNER_TEMP\"",
            "run_key != f\"{run_id}-{attempt}\"",
            "path != os.path.join(temp, \"e2e-spend.db\")",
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
            "check(path.isNotEmpty()",
            "githubIdentityError(System.getenv(), path, runKey)",
            "check(why == null)",
            "return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS)",
        ],
    )?;
    let identity = &text[text
        .find("fun githubIdentityError(")
        .ok_or("no identity check")?..];
    in_order(
        identity,
        &[
            "env[\"GITHUB_ACTIONS\"]",
            "return null",
            "env[\"GITHUB_RUN_ID\"]",
            "env[\"GITHUB_RUN_ATTEMPT\"]",
            "env[\"RUNNER_TEMP\"]",
            "runKey != \"$runId-$attempt\"",
            "java.io.File(temp, \"e2e-spend.db\").path",
            "path != own",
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
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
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

fn job_block<'a>(workflow: &'a str, name: &str, next: &str) -> &'a str {
    let start = workflow
        .find(&format!("\n  {name}:\n"))
        .unwrap_or_else(|| panic!("job {name}"))
        + 1;
    let rest = &workflow[start..];
    let end = rest.find(&format!("\n  {next}:\n")).unwrap_or(rest.len());
    &rest[..end]
}

fn header(job: &str) -> &str {
    job.split("\n    steps:\n").next().expect("a job header")
}

const RUN_KEY_LINE: &str = "      E2E_RUN_KEY: ${{ github.run_id }}-${{ github.run_attempt }}\n";
const SPEND_DB_LINE: &str =
    "          echo \"E2E_SPEND_DB=$RUNNER_TEMP/e2e-spend.db\" >> \"$GITHUB_ENV\"\n";
const GUARD_RUN: &str = "        run: cargo test -p xtask --locked -- ci::binding_guard\n";

/// The ledger identity the helpers and the reserve check against: the e2e job
/// sets the run key and the ledger path exactly once, to the values the
/// runner's own variables give, and nothing else assigns them.
fn identity_workflow(workflow: &str) -> Result<(), String> {
    let e2e = job_block(workflow, "e2e", "swift");
    if !header(e2e).contains(RUN_KEY_LINE) {
        return Err("the e2e job must set E2E_RUN_KEY to run_id-run_attempt".into());
    }
    if !e2e.contains(SPEND_DB_LINE) {
        return Err("the e2e job must set E2E_SPEND_DB to $RUNNER_TEMP/e2e-spend.db".into());
    }
    ledger_is_job_local(e2e)?;
    for (name, assigns) in [
        ("E2E_RUN_KEY", ["E2E_RUN_KEY:", "E2E_RUN_KEY="]),
        ("E2E_SPEND_DB", ["E2E_SPEND_DB:", "E2E_SPEND_DB="]),
    ] {
        let count: usize = assigns.iter().map(|a| workflow.matches(a).count()).sum();
        if count != 1 {
            return Err(format!(
                "{name} is assigned {count} times; it must be assigned once"
            ));
        }
    }
    Ok(())
}

/// The store's sweep drops a hold 30 days after it ends, and the ledger total
/// counts every unreleased hold, so the total is exact only while the ledger
/// file is born and dies inside one job: a hosted runner, a job timeout far
/// under the retention, and no cache or artifact that could restore the file.
fn ledger_is_job_local(e2e: &str) -> Result<(), String> {
    if !header(e2e).contains("\n    runs-on: ubuntu-latest\n") {
        return Err("the e2e job must run on a fresh hosted runner: ubuntu-latest".into());
    }
    let minutes = header(e2e)
        .lines()
        .find_map(|l| l.trim().strip_prefix("timeout-minutes: "))
        .and_then(|m| m.trim().parse::<u32>().ok())
        .ok_or("the e2e job must set timeout-minutes")?;
    if minutes > 360 {
        return Err(
            "the e2e job must time out within 6 hours, far under the 30 day hold sweep".into(),
        );
    }
    if e2e.contains("download-artifact") {
        return Err("the e2e job must not download artifacts: they could carry the ledger".into());
    }
    let mut cache_paths = e2e.split("actions/cache@").skip(1);
    if cache_paths.any(|c| {
        let block = c.split("\n      - ").next().unwrap_or(c);
        block.contains("temp") || block.contains("TEMP") || block.contains("e2e-spend")
    }) {
        return Err("the e2e job must not cache the runner temp or the ledger file".into());
    }
    Ok(())
}

/// The guard job runs the guard tests with no secrets, and the paid e2e job
/// needs its success.
fn gate_workflow(workflow: &str) -> Result<(), String> {
    let gate = job_block(workflow, "binding-guard", "e2e");
    if !gate.contains(GUARD_RUN) {
        return Err(
            "the binding-guard job must run `cargo test -p xtask --locked -- ci::binding_guard`"
                .into(),
        );
    }
    for banned in [
        "secrets.",
        "environment:",
        "if:",
        "continue-on-error",
        "needs:",
    ] {
        if gate.contains(banned) {
            return Err(format!("the binding-guard job must not use `{banned}`"));
        }
    }
    let head = header(job_block(workflow, "e2e", "swift"));
    if !head.contains("\n    needs: [changes, binding-guard]\n") {
        return Err("the e2e job must need the binding-guard job".into());
    }
    if !head.contains("needs.binding-guard.result == 'success'") {
        return Err("the e2e job must run only when the binding-guard job succeeded".into());
    }
    Ok(())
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
            "return builder.spend_ledger(path.strip(), run_key.strip(), LEDGER_CAP_USD_MICROS)",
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
            "no identity check",
            "    why = github_identity_error(path, run_key)\n    if why:\n        pytest.fail(why)\n",
            "",
        ),
        (
            "an identity mismatch that skips",
            "pytest.fail(why)",
            "pytest.skip(why)",
        ),
        (
            "a key that ignores the attempt",
            "run_key != f\"{run_id}-{attempt}\"",
            "run_key != run_id",
        ),
        (
            "a path outside the runner temp",
            "path != os.path.join(temp, \"e2e-spend.db\")",
            "path != path",
        ),
        (
            "an identity check outside actions only by name",
            "os.environ.get(\"GITHUB_ACTIONS\")",
            "os.environ.get(\"CI_ACTIONS\")",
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
            "no identity check",
            KT_FILE,
            "    check(why == null) { why.orEmpty() }\n",
            "",
        ),
        (
            "a key that ignores the attempt",
            KT_FILE,
            "runKey != \"$runId-$attempt\"",
            "runKey != runId",
        ),
        (
            "a path outside the runner temp",
            KT_FILE,
            "if (path != own)",
            "if (path != path)",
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

#[test]
fn the_workflow_pins_the_ledger_identity_and_gates_the_paid_job_on_the_guard() {
    identity_workflow(WORKFLOW).unwrap();
    gate_workflow(WORKFLOW).unwrap();
    for (what, from, to) in [
        (
            "a run key without the attempt",
            "E2E_RUN_KEY: ${{ github.run_id }}-${{ github.run_attempt }}",
            "E2E_RUN_KEY: ${{ github.run_id }}",
        ),
        (
            "a ledger outside the runner temp",
            "echo \"E2E_SPEND_DB=$RUNNER_TEMP/e2e-spend.db\"",
            "echo \"E2E_SPEND_DB=/tmp/e2e-spend.db\"",
        ),
    ] {
        assert!(WORKFLOW.contains(from), "{what}: `{from}`");
        assert!(
            identity_workflow(&WORKFLOW.replacen(from, to, 1)).is_err(),
            "{what}"
        );
    }
    let reassigned = WORKFLOW.replacen(
        "      - name: strace for the private egress row",
        "      - name: late\n        run: echo \"E2E_RUN_KEY=x\" >> \"$GITHUB_ENV\"\n      - name: strace for the private egress row",
        1,
    );
    assert!(
        identity_workflow(&reassigned).is_err(),
        "a second assignment"
    );
    for (what, from, to) in [
        (
            "a guard job that runs no tests",
            "cargo test -p xtask --locked -- ci::binding_guard",
            "cargo test -p xtask --locked -- nothing",
        ),
        (
            "a paid job that does not need the guard",
            "needs: [changes, binding-guard]",
            "needs: changes",
        ),
        (
            "a paid job that ignores the guard result",
            "needs.binding-guard.result == 'success' &&",
            "",
        ),
    ] {
        assert!(WORKFLOW.contains(from), "{what}: `{from}`");
        assert!(
            gate_workflow(&WORKFLOW.replacen(from, to, 1)).is_err(),
            "{what}"
        );
    }
    let secret = WORKFLOW.replacen(
        "        run: cargo test -p xtask --locked -- ci::binding_guard\n",
        "        env:\n          K: ${{ secrets.ANTHROPIC_API_KEY }}\n        run: cargo test -p xtask --locked -- ci::binding_guard\n",
        1,
    );
    assert!(gate_workflow(&secret).is_err(), "a secret in the guard job");
}

#[test]
fn the_ledger_never_outlives_its_job() {
    identity_workflow(WORKFLOW).unwrap();
    for (what, from, to) in [
        (
            "a self-hosted runner that keeps the ledger file",
            "    runs-on: ubuntu-latest\n    environment: e2e\n",
            "    runs-on: self-hosted\n    environment: e2e\n",
        ),
        (
            "a job timeout past the hold window",
            "    environment: e2e\n    timeout-minutes: 120\n",
            "    environment: e2e\n    timeout-minutes: 4000\n",
        ),
        (
            "a restore of the ledger",
            "      - name: strace for the private egress row",
            "      - uses: actions/cache@55cc8345863c7cc4c66a329aec7e433d2d1c52a9\n        with:\n          path: ${{ runner.temp }}/e2e-spend.db\n          key: ledger\n      - name: strace for the private egress row",
        ),
        (
            "an artifact download in the paid job",
            "      - name: strace for the private egress row",
            "      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333\n      - name: strace for the private egress row",
        ),
    ] {
        assert!(WORKFLOW.contains(from), "{what}: `{from}`");
        assert!(
            identity_workflow(&WORKFLOW.replacen(from, to, 1)).is_err(),
            "{what}"
        );
    }
}

#[test]
fn a_tree_that_is_not_closed_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("a.py"), b"x").unwrap();
    assert!(read_tree_at(root).is_ok());
    assert!(read_tree_at(&root.join("missing")).is_err());

    let empty = tempfile::tempdir().unwrap();
    assert!(read_tree_at(empty.path()).is_err());

    std::fs::create_dir(root.join("__pycache__")).unwrap();
    assert!(read_tree_at(root).is_err(), "an empty __pycache__");
    std::fs::write(root.join("__pycache__").join("a.pyc"), b"x").unwrap();
    assert!(read_tree_at(root).is_err(), "a __pycache__ with bytecode");
}

#[cfg(unix)]
#[test]
fn a_symlink_in_a_tree_is_refused_whatever_it_points_at() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("loader.py"), b"x").unwrap();
    let root = dir.path().join("tree");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a.py"), b"x").unwrap();
    assert!(read_tree_at(&root).is_ok());
    for target in [
        outside.path().join("loader.py"),
        root.join("a.py"),
        outside.path().join("gone"),
    ] {
        let link = root.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_tree_at(&root).is_err(), "link to {}", target.display());
        std::fs::remove_file(&link).unwrap();
    }
    std::os::unix::fs::symlink(outside.path(), root.join("dirlink")).unwrap();
    assert!(read_tree_at(&root).is_err(), "a link to a directory");
    let via_root = dir.path().join("rootlink");
    std::os::unix::fs::symlink(&root, &via_root).unwrap();
    assert!(read_tree_at(&via_root).is_err(), "a root that is a link");
}
