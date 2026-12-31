//! Test-only guards for the paid binding runs. Each binding's real-model
//! tests live in a closed directory pinned by a digest over every file in
//! it, and each directory's support helper must record every paid agent in
//! the shared e2e spend ledger and fail closed without it.
//!
//! The workflow and the helper trees are pinned by digest: any edit to
//! `.github/workflows/e2e.yml` or a helper must bump a pin in this file,
//! and that bump is reviewed. The pins are the control against deliberate
//! edits (disguised side effects, computed names, lexing tricks). The text
//! checks on timeouts, holds, the job-local ledger, relative ledger paths and
//! cancelled runs catch honest mistakes in a reviewed change.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

const PYTHON_DIR: &str = "crates/troupekit-py/tests/real";
const KOTLIN_DIR: &str = "bindings/kotlin/troupekit/src/realTest";
const SWIFT_DIR: &str = "bindings/swift/TestsReal/TroupekitRealTests";

const PYTHON_PIN: &str = "d9806deed8ae8339c1873a13d953c9909c4d0cb43d72e5e1b9961af3c273777d";
const KOTLIN_PIN: &str = "c62c88eb6e135f28abd2b54c645c77d44604529a0121b14ce93402fe67ce81bf";

const SWIFT_PIN: &str = "d1ce9a7982c27aa292d2e8026ec8d32b95b578470d39eea6122af84c932e4046";

const WORKFLOW_PIN: &str = "ed3493759a2e73f9410e08d853fdc323eb0ac60010608e15fa22ad24f96f7a77";

const WORKFLOW: &str = include_str!("../../../.github/workflows/e2e.yml");

const KOTLIN_BUILD_PATH: &str = "bindings/kotlin/troupekit/build.gradle.kts";
const KOTLIN_BUILD: &str = include_str!("../../../bindings/kotlin/troupekit/build.gradle.kts");
const KOTLIN_BUILD_PIN: &str = "88dd401b1b5a5df5237f5bb2d4b5130263e7f853e9d540f3fc2a835ab1f326f4";

const GRADLE_BUILD_FILES: [(&str, &str); 5] = [
    (
        "bindings/kotlin/settings.gradle.kts",
        include_str!("../../../bindings/kotlin/settings.gradle.kts"),
    ),
    (
        "bindings/kotlin/build.gradle.kts",
        include_str!("../../../bindings/kotlin/build.gradle.kts"),
    ),
    (
        "bindings/kotlin/gradle.properties",
        include_str!("../../../bindings/kotlin/gradle.properties"),
    ),
    (
        "bindings/kotlin/gradle/verification-metadata.xml",
        include_str!("../../../bindings/kotlin/gradle/verification-metadata.xml"),
    ),
    (
        "bindings/kotlin/gradle/wrapper/gradle-wrapper.properties",
        include_str!("../../../bindings/kotlin/gradle/wrapper/gradle-wrapper.properties"),
    ),
];
const GRADLE_BUILD_PIN: &str = "b15c3315ba7d546c6daf896713d2ca920c31e3fd8f41c96d043de280837d059c";

const SWIFT_PACKAGE_PATH: &str = "Package.swift";
const SWIFT_PACKAGE: &str = include_str!("../../../Package.swift");
const SWIFT_PACKAGE_PIN: &str = "1a3335462ffcb0805498fb3b3ac57ed475e2b174876f3a5766bd5ff246628419";

const SWIFT_RESERVE_STEP: &str = r####"      - name: swift binding rows reserve
        id: swift_reserve
        if: ${{ !cancelled() }}
        run: |
          target/debug/xtask e2e-ledger reserve-binding swift && echo "run_key=$E2E_RUN_KEY" >> "$GITHUB_OUTPUT"
"####;

const SWIFT_FIRST_STEP: &str = r####"      - name: the swift spend was reserved in this run attempt
        env:
          RESERVED: ${{ needs.e2e.outputs.swift_reserved }}
          EXPECTED: ${{ github.run_id }}-${{ github.run_attempt }}
        run: |
          set -eu
          test -n "$RESERVED"
          test "$RESERVED" = "$EXPECTED"
"####;

const E2E_OUTPUT: &str =
    "    outputs:\n      swift_reserved: ${{ steps.swift_reserve.outputs.run_key }}\n";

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

fn feed(hash: &mut Sha256, bytes: &[u8]) {
    let kept: Vec<u8> = bytes
        .iter()
        .enumerate()
        .filter(|&(i, &byte)| !(byte == b'\r' && bytes.get(i + 1) == Some(&b'\n')))
        .map(|(_, &byte)| byte)
        .collect();
    hash.update(&kept);
}

/// SHA-256 over the sorted relative paths and contents of `files`, CRLF read
/// as LF, so an added, removed, renamed or edited file changes it. Output: 64
/// lowercase hex digits.
fn digest(files: &Files) -> String {
    let mut sorted: Vec<&(String, Vec<u8>)> = files.iter().collect();
    sorted.sort();
    let mut hash = Sha256::new();
    for (path, bytes) in sorted {
        feed(&mut hash, path.as_bytes());
        feed(&mut hash, &[0]);
        feed(&mut hash, bytes);
        feed(&mut hash, &[0xff]);
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn tree_check(name: &str, files: &Files, pin: &str) -> Result<(), String> {
    let got = digest(files);
    if got == pin {
        return Ok(());
    }
    let paths: Vec<&str> = files.iter().map(|(p, _)| p.as_str()).collect();
    Err(format!(
        "{name} real-model tests changed (digest {got}, pinned {pin}, files {paths:?}): recount the paid runs and check every agent still goes through the ledger helper, then update this pin"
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

/// The job's `timeout-minutes`. Input: the workflow and the job. Output: the minutes, or why the job has no single job-level key.
fn job_timeout(workflow: &str, name: &str) -> Result<u32, String> {
    block_timeout(job_block(workflow, name)?, name)
}

/// The one `timeout-minutes` at the job's own key indent. Input: the job block,
/// header line first, and its name. Output: the minutes; a missing key, two
/// job-level keys, or any other `timeout-minutes` line deeper in the job (an
/// `env` value or a step) is refused, so a decoy cannot stand for the key.
fn block_timeout(block: &str, name: &str) -> Result<u32, String> {
    let mut lines = block.lines().skip(1).filter(|l| !l.trim().is_empty());
    let indent = |l: &str| l.len() - l.trim_start().len();
    let key_indent = lines
        .by_ref()
        .find(|l| !l.trim_start().starts_with('#'))
        .map(indent)
        .ok_or_else(|| format!("the {name} job is empty"))?;
    let mut found: Vec<&str> = Vec::new();
    for line in block.lines().skip(1) {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("timeout-minutes") {
            continue;
        }
        if indent(line) != key_indent {
            return Err(format!(
                "the {name} job has a `timeout-minutes` below its own keys: `{}`",
                line.trim()
            ));
        }
        found.push(trimmed);
    }
    let [only] = found.as_slice() else {
        return Err(format!(
            "the {name} job must set timeout-minutes exactly once at its own indent, found {}",
            found.len()
        ));
    };
    only.strip_prefix("timeout-minutes:")
        .map(|m| m.split('#').next().unwrap_or("").trim())
        .and_then(|m| m.parse::<u32>().ok())
        .ok_or_else(|| format!("the {name} job timeout-minutes is not a number"))
}

#[derive(Clone, Copy)]
enum Lang {
    Python,
    Kotlin,
    Swift,
}

impl Lang {
    fn extension(self) -> &'static str {
        match self {
            Lang::Python => ".py",
            Lang::Kotlin => ".kt",
            Lang::Swift => ".swift",
        }
    }

    fn ledger_call(self) -> &'static str {
        match self {
            Lang::Python => "spend_ledger",
            Lang::Kotlin | Lang::Swift => "spendLedger",
        }
    }
}

/// Blanks the comments and the docstrings of `src`, keeping every other byte
/// and every newline, so a decoy declaration or call in either is not code.
/// A best-effort lexer for honest mistakes, not a defence against disguised
/// edits, which the tree digest pins stop. Kotlin triple quotes are raw, with
/// no backslash escape. Input: the source and its language. Output: the code,
/// or why the source does not lex (an unterminated comment or string).
fn code_only(src: &str, lang: Lang) -> Result<String, String> {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        out.extend(
            bytes[from..to]
                .iter()
                .map(|&b| if b == b'\n' { b'\n' } else { b' ' }),
        );
    };
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let triple = |q: &[u8]| rest.starts_with(q);
        let line_comment = match lang {
            Lang::Python => rest[0] == b'#',
            _ => triple(b"//"),
        };
        if line_comment {
            let end = rest
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |n| i + n);
            blank(&mut out, i, end);
            i = end;
        } else if !matches!(lang, Lang::Python) && triple(b"/*") {
            let mut depth = 0;
            let mut j = i;
            loop {
                if bytes[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
                if j >= bytes.len() {
                    return Err("an unterminated block comment".to_string());
                }
            }
            blank(&mut out, i, j);
            i = j;
        } else if triple(b"\"\"\"") || (matches!(lang, Lang::Python) && triple(b"'''")) {
            let q = &rest[..3];
            let mut j = i + 3;
            let escapes = !matches!(lang, Lang::Kotlin);
            loop {
                if j >= bytes.len() {
                    return Err("an unterminated triple-quoted string".to_string());
                }
                if bytes[j..].starts_with(q) {
                    break;
                }
                j += if escapes && bytes[j] == b'\\' { 2 } else { 1 };
            }
            blank(&mut out, i, j + 3);
            i = j + 3;
        } else if rest[0] == b'"' || (rest[0] == b'\'' && !matches!(lang, Lang::Swift)) {
            let q = rest[0];
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != q && bytes[j] != b'\n' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(bytes.len());
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else {
            out.push(rest[0]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}

fn tree_code(files: &Files, lang: Lang) -> Result<String, String> {
    let mut parts = Vec::new();
    for (path, bytes) in files {
        if path.ends_with(lang.extension()) {
            parts.push(code_only(&String::from_utf8_lossy(bytes), lang)?);
        }
    }
    Ok(parts.join("\n"))
}

fn ident_count(code: &str, name: &str) -> usize {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = code.as_bytes();
    code.match_indices(name)
        .filter(|(at, _)| {
            let before = *at == 0 || !word(bytes[at - 1]);
            let after = bytes.get(at + name.len()).is_none_or(|&b| !word(b));
            before && after
        })
        .count()
}

fn declared_name(decl: &str) -> &str {
    decl.split([':', '='])
        .next()
        .unwrap_or("")
        .split_whitespace()
        .last()
        .unwrap_or("")
}

/// The one place `needle` starts in `code`, and the code from it on. A second
/// start is refused: a later definition could replace the checked one.
fn section<'a>(code: &'a str, needle: &str) -> Result<&'a str, String> {
    let mut at = code.match_indices(needle);
    match (at.next(), at.next()) {
        (Some((i, _)), None) => Ok(&code[i..]),
        (None, _) => Err(format!("no `{needle}`")),
        _ => Err(format!("`{needle}` is defined more than once")),
    }
}

/// Pins a helper's spend hold to its job. A text check for honest mistakes;
/// disguised edits are stopped by the tree digest pins. Input: the helper code, the tree's
/// code, the line that declares its minutes (up to the `=`), the line that
/// turns them into the hold, and the job's timeout. Output: an error when the
/// minutes and the hold are not each declared once at column 0 and used once,
/// when the declared minutes are below the timeout, or when the hold is not
/// those minutes in milliseconds.
fn hold_pinned(
    name: &str,
    code: &str,
    tree: &str,
    minutes_decl: &str,
    hold_decl: &str,
    job_minutes: u32,
) -> Result<(), String> {
    let mut decls = code.lines().filter(|l| l.starts_with(minutes_decl));
    let line = decls
        .next()
        .ok_or_else(|| format!("{name} declares no job timeout for its spend hold"))?;
    if decls.next().is_some() || ident_count(tree, declared_name(minutes_decl)) != 2 {
        return Err(format!(
            "the {name} job timeout minutes must be declared once and used once, by the hold"
        ));
    }
    let minutes: u32 = line
        .rsplit('=')
        .next()
        .expect("a value")
        .trim()
        .trim_end_matches("uL")
        .parse()
        .map_err(|_| format!("the {name} hold minutes are not a number"))?;
    if minutes < job_minutes {
        return Err(format!(
            "the {name} spend hold is {minutes} minutes but its e2e job runs up to {job_minutes}"
        ));
    }
    if code.lines().filter(|l| l.trim_end() == hold_decl).count() != 1 {
        return Err(format!(
            "the {name} hold must be `{hold_decl}` once at column 0: its minutes in milliseconds"
        ));
    }
    if ident_count(tree, declared_name(hold_decl)) != 2 {
        return Err(format!(
            "the {name} hold must be declared once and used once, by the ledger call"
        ));
    }
    Ok(())
}

/// The helper's code and the tree's code with the hold checked, and the ledger
/// call counted once. Output: the helper's code.
fn checked_helper(
    name: &str,
    files: &Files,
    path: &str,
    lang: Lang,
    decls: (&str, &str),
    job_minutes: u32,
) -> Result<String, String> {
    let code = code_only(file(files, path), lang)?;
    let tree = tree_code(files, lang)?;
    hold_pinned(name, &code, &tree, decls.0, decls.1, job_minutes)?;
    if ident_count(&tree, lang.ledger_call()) != 1 {
        return Err(format!(
            "the {name} helper must call the ledger exactly once"
        ));
    }
    Ok(code)
}

fn python_helper(files: &Files, job_minutes: u32) -> Result<(), String> {
    let text = &checked_helper(
        "python",
        files,
        "test_real_model.py",
        Lang::Python,
        (
            "E2E_JOB_TIMEOUT_MINUTES =",
            "LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000",
        ),
        job_minutes,
    )?;
    let cap = harness_cap();
    if !text.contains(&format!("LEDGER_CAP_USD_MICROS = {}", group(cap, '_'))) {
        return Err(format!("the python ledger cap is not the e2e cap of {cap}"));
    }
    let body = section(text, "def capped(")?;
    in_order(
        body,
        &[
            "os.environ.get(KEY_ENV",
            "return builder",
            "\"E2E_SPEND_DB\"",
            "\"E2E_RUN_KEY\"",
            "pytest.fail(\"E2E_SPEND_DB",
            "if path != path.strip():",
            "pytest.fail(f\"E2E_SPEND_DB must not start or end with whitespace",
            "if not os.path.isabs(path.strip()):",
            "pytest.fail(f\"E2E_SPEND_DB must be an absolute path",
            "if run_key != run_key.strip():",
            "pytest.fail(f\"E2E_RUN_KEY must not start or end with whitespace",
            "github_identity_error(path, run_key)",
            "pytest.fail(why)",
            "return builder.spend_ledger(path.strip(), run_key.strip(), LEDGER_CAP_USD_MICROS, hold_ms=LEDGER_HOLD_MS)",
        ],
    )?;
    let identity = section(text, "def github_identity_error(")?;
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

fn kotlin_helper(files: &Files, job_minutes: u32) -> Result<(), String> {
    let text = &checked_helper(
        "kotlin",
        files,
        "kotlin/dev/troupekit/real/RealSupport.kt",
        Lang::Kotlin,
        (
            "private const val E2E_JOB_TIMEOUT_MINUTES =",
            "internal const val LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000uL",
        ),
        job_minutes,
    )?;
    let cap = harness_cap();
    if !text.contains(&format!("LEDGER_CAP_USD_MICROS = {}uL", group(cap, '_'))) {
        return Err(format!("the kotlin ledger cap is not the e2e cap of {cap}"));
    }
    let body = section(text, "fun capped(")?;
    in_order(
        body,
        &[
            "System.getenv(MODEL_KEY_ENV)",
            "return builder",
            "\"E2E_SPEND_DB\"",
            "val runKey = System.getenv(\"E2E_RUN_KEY\").orEmpty()\n",
            "check(path.isNotEmpty()",
            "val relative = spendPathError(path)",
            "check(relative == null)",
            "val padded = runKeyError(runKey)",
            "check(padded == null)",
            "githubIdentityError(System.getenv(), path, runKey)",
            "check(why == null)",
            "return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS, LEDGER_HOLD_MS)",
        ],
    )?;
    let absolute = section(text, "fun spendPathError(")?;
    in_order(
        absolute,
        &[
            "if (path != path.trim()) return",
            "if (java.io.File(path).isAbsolute) return null",
        ],
    )?;
    let key = section(text, "fun runKeyError(")?;
    in_order(key, &["if (runKey != runKey.trim()) return"])?;
    let identity = section(text, "fun githubIdentityError(")?;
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

fn declared_minutes(files: &Files, path: &str, decl: &str) -> u32 {
    let text = file(files, path);
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with(decl))
        .expect("the helper declares its minutes");
    line.trim_start()[decl.len()..]
        .trim()
        .trim_end_matches("uL")
        .parse()
        .expect("a number")
}

fn with_minutes(files: &Files, path: &str, decl: &str, suffix: &str, minutes: u32) -> Files {
    let held = declared_minutes(files, path, decl);
    with_replaced(
        files,
        path,
        &format!("{decl}{held}{suffix}"),
        &format!("{decl}{minutes}{suffix}"),
    )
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

fn swift_helper(files: &Files, job_minutes: u32) -> Result<(), String> {
    let text = &checked_helper(
        "swift",
        files,
        "RealSupport.swift",
        Lang::Swift,
        (
            "let swiftJobTimeoutMinutes: UInt64 =",
            "let swiftSpendHoldMs: UInt64 = swiftJobTimeoutMinutes * 60_000",
        ),
        job_minutes,
    )?;
    let line = text
        .lines()
        .find(|l| l.starts_with("let swiftSpendCapMicros: UInt64 = "))
        .ok_or("no swiftSpendCapMicros")?;
    let cap: u64 = line
        .rsplit('=')
        .next()
        .expect("a value")
        .trim()
        .replace('_', "")
        .parse()
        .map_err(|_| "swiftSpendCapMicros is not a number".to_string())?;
    let bound = super::e2e_ledger::SWIFT_BOUND_USD_MICROS;
    if cap != bound {
        return Err(format!(
            "swift caps its ledger at {cap} but the e2e job reserves {bound}"
        ));
    }
    let body = section(text, "func capped(")?;
    in_order(
        body,
        &[
            "env[realKeyEnv]",
            "try swiftRunIdentity(env)",
            "guard env[\"E2E_SWIFT_RESERVED\"] == want else",
            "throw SpendLedgerRefused(",
            "builder.spendLedger(path: path, key: swiftSpendKey, maxUsdMicros: swiftSpendCapMicros, holdMs: swiftSpendHoldMs)",
        ],
    )?;
    let identity = section(text, "func swiftRunIdentity(")?;
    in_order(
        identity,
        &[
            "env[\"GITHUB_RUN_ID\"]",
            "env[\"GITHUB_RUN_ATTEMPT\"]",
            "throw SpendLedgerRefused(",
            "return \"\\(run)-\\(attempt)\"",
        ],
    )?;
    let all = text_of(files);
    if all.matches("try needRealKey(").count() != 3 {
        return Err("the swift rows are not the three paid tests the bound counts".to_string());
    }
    every_builder_is_wrapped(
        "swift",
        &all,
        "AgentBuilder.fromToml(",
        &["capped(AgentBuilder.fromToml("],
        &["AgentBuilder(", "fromTomlFile("],
    )
}

/// The job's text, from its `  <name>:` key under `jobs:` to the next job key
/// or top-level key. Input: the workflow and the job name. Output: the block,
/// header line first; a workflow whose `jobs:` section has a second `jobs:`
/// key, a repeated job id, or any line at indent 2 or less that is not a job
/// key or a top-level key (a flow mapping closed at a low indent) is refused,
/// so every check reads the same bounded block.
fn job_block<'a>(workflow: &'a str, name: &str) -> Result<&'a str, String> {
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut jobs_keys = 0;
    let mut in_jobs = false;
    let mut at = 0;
    let mut ids: Vec<&str> = Vec::new();
    let mut found: Option<(usize, usize)> = None;
    for line in workflow.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let trimmed = body.trim();
        let skip = trimmed.is_empty() || trimmed.starts_with('#');
        if !skip && indent(body) == 0 {
            if let Some(from) = found.as_mut().filter(|f| f.1 == usize::MAX) {
                from.1 = at;
            }
            in_jobs = body.starts_with("jobs:") && {
                jobs_keys += 1;
                true
            };
            if !body.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '"') {
                return Err(format!("a stray top-level line: `{trimmed}`"));
            }
        } else if in_jobs && !skip && indent(body) <= 2 {
            let id = body
                .strip_prefix("  ")
                .and_then(|r| r.split_once(':'))
                .filter(|(id, rest)| {
                    !id.is_empty()
                        && id
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                        && (rest.trim().is_empty() || rest.trim_start().starts_with('#'))
                })
                .map(|(id, _)| id)
                .ok_or_else(|| format!("a stray line in the jobs section: `{trimmed}`"))?;
            if ids.contains(&id) {
                return Err(format!("the job `{id}` is declared twice"));
            }
            ids.push(id);
            if let Some(from) = found.as_mut().filter(|f| f.1 == usize::MAX) {
                from.1 = at;
            }
            if id == name {
                found = Some((at, usize::MAX));
            }
        }
        at += line.len();
    }
    if jobs_keys != 1 {
        return Err(format!(
            "the workflow must have one jobs key, found {jobs_keys}"
        ));
    }
    match found {
        Some((from, to)) => Ok(&workflow[from..to.min(workflow.len())]),
        None => Err(format!("the workflow has no job {name}")),
    }
}

fn steps_of(job: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = job
        .match_indices("\n      - ")
        .map(|(i, _)| i + 1)
        .collect();
    starts.push(job.len());
    starts.windows(2).map(|w| &job[w[0]..w[1]]).collect()
}

fn step_name(step: &str) -> &str {
    step.lines()
        .next()
        .and_then(|l| l.trim().strip_prefix("- name: "))
        .unwrap_or("")
}

fn header(job: &str) -> &str {
    job.split("\n    steps:\n").next().expect("a job header")
}

fn swift_workflow(workflow: &str) -> Result<(), String> {
    let e2e = job_block(workflow, "e2e")?;
    let swift = job_block(workflow, "swift")?;
    let e2e_steps = steps_of(e2e);
    let at = |name: &str| e2e_steps.iter().position(|s| step_name(s) == name);
    let reserve = at("swift binding rows reserve").ok_or("the e2e job has no swift reserve")?;
    if e2e_steps[reserve] != SWIFT_RESERVE_STEP {
        return Err("the swift reserve step changed: it must run, chained, `reserve-binding swift && echo run_key`".into());
    }
    if e2e_steps
        .iter()
        .filter(|s| s.contains("reserve-binding"))
        .count()
        != 1
    {
        return Err("exactly one step reserves the swift spend".into());
    }
    let suite = at("e2e suite").ok_or("no e2e suite step")?;
    let python = at("python binding rows").ok_or("no python step")?;
    if !(suite < reserve && reserve < python) {
        return Err("the swift reserve must follow the suite, which makes the ledger file, and precede the python and kotlin rows".into());
    }
    if !header(e2e).contains(E2E_OUTPUT) {
        return Err("the e2e job must expose the swift reserve's run key".into());
    }
    let head = header(swift);
    if !head.contains("\n    needs: e2e\n") {
        return Err("the swift job must need exactly the e2e job".into());
    }
    let condition = head.split_whitespace().collect::<Vec<_>>().join(" ");
    for status in ["always()", "failure()", "cancelled()", "swift_reserved"] {
        if condition.contains(status) {
            return Err(format!("the swift job condition must not use {status}"));
        }
    }
    let swift_steps = steps_of(swift);
    if swift_steps.first().copied() != Some(SWIFT_FIRST_STEP) {
        return Err("the swift job's first step must be the run-key check, unchanged".into());
    }
    let secrets_at = swift.find("secrets.").ok_or("the swift job uses the key")?;
    if secrets_at < swift.find(SWIFT_FIRST_STEP).unwrap() + SWIFT_FIRST_STEP.len() {
        return Err("a secret is used before the run-key check".into());
    }
    Ok(())
}

/// The only `if:` lines a paid job's step may carry.
const STEP_IFS: [&str; 2] = ["${{ !cancelled() }}", "env.E2E_RECORD == 'true'"];

const E2E_IF: &str = r####"    if: >-
      !cancelled() && needs.binding-guard.result == 'success' && needs.changes.outputs.code != 'false' &&
      (github.event_name != 'workflow_dispatch' || !inputs.responses_only) &&
      (github.event_name != 'pull_request' ||
       (startsWith(github.head_ref, 'release/') &&
        github.event.pull_request.head.repo.full_name == github.repository))
"####;

const RESPONSES_IF: &str =
    "    if: github.event_name == 'workflow_dispatch' && inputs.responses_only\n";

const SWIFT_IF: &str = r####"    if: >-
      (github.event_name != 'pull_request' ||
       (startsWith(github.head_ref, 'release/') &&
        !startsWith(github.base_ref, 'release/') &&
        github.event.pull_request.head.repo.full_name == github.repository))
"####;

/// With the three below, the only steps besides the uploads that may run after
/// a cancel, by exact text: each scan starts only the secret scanner.
const E2E_SCAN_STEP: &str = r####"      - name: scan results, recordings and summary for secrets
        id: scan
        if: always()
        env:
          ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
          OPENAI_API_KEY: ${{ secrets.OPENAI_API_KEY }}
          GEMINI_API_KEY: ${{ secrets.GEMINI_API_KEY }}
        run: |
          set -euo pipefail
          paths=(e2e-results.json "$RUNNER_TEMP/summary.md")
          if [ "$E2E_RECORD" = true ] && [ -d "${E2E_RECORD_DIR:-}" ]; then paths+=("$E2E_RECORD_DIR"); fi
          target/debug/xtask scan-secrets "${paths[@]}"
          cat "$RUNNER_TEMP/summary.md" >> "$GITHUB_STEP_SUMMARY"
"####;
const SWIFT_SCAN_STEP: &str = r####"      - name: scan results and recordings for secrets
        id: scan
        if: always()
        env:
          ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
        run: |
          set -euo pipefail
          paths=("$RUNNER_TEMP/e2e-results-swift.jsonl")
          if [ "$E2E_RECORD" = true ]; then paths+=("$RUNNER_TEMP/recordings/swift"); fi
          cargo xtask scan-secrets "${paths[@]}"
"####;

const LEDGER_READER_STEP: &str = r####"      - name: ledger reader test
        if: always()
        run: cargo test -p xtask --locked --features ledger ci::e2e_ledger
"####;
const RELEASE_ROW_STEP: &str = r####"      - name: release assertions row
        if: always()
        run: |
          started=$(date +%s)
          status=fail
          if [ "$E2E_RECORD" = true ]; then
            target/debug/xtask record "$E2E_RECORD_DIR/checks" "cargo xtask check-asserts" -- target/debug/xtask check-asserts && status=pass
          else
            target/debug/xtask check-asserts && status=pass
          fi
          jq -nc --arg status "$status" --argjson ms "$(( ($(date +%s) - started) * 1000 ))" \
            '{feature: "assertions.release", test: "cargo xtask check-asserts", source: "xtask/src/ci/check_asserts.rs", mode: "offline", status: $status, duration_ms: $ms, cost_usd_micros: null}' \
            >> "$E2E_RESULTS"
          [ "$status" = pass ]
"####;
const RESULTS_STEP: &str = r####"      - name: results file
        if: always()
        env:
          RUN_URL: ${{ github.server_url }}/${{ github.repository }}/actions/runs/${{ github.run_id }}
          COMMIT: ${{ github.sha }}
          REF: ${{ github.head_ref || github.ref_name }}
          EVENT: ${{ github.event_name }}
        run: |
          touch "$E2E_RESULTS"
          ledger="$(target/debug/xtask e2e-ledger)"
          jq -s --argjson ledger "$ledger" --arg run_url "$RUN_URL" --arg commit "$COMMIT" --arg ref "$REF" --arg event "$EVENT" \
            --arg cap_usd_micros 5000000 \
            '{run_url: $run_url, commit: $commit, ref: $ref, event: $event, spend_cap_usd_micros: ($cap_usd_micros | tonumber), ledger_cost_usd_micros: $ledger, examples_bound_usd_micros: (map(.bound_usd_micros // 0) | add // 0), ledger_covers: "the Rust suite rows and the Python and Kotlin binding rows, which record every paid call in this ledger at runtime under the 5 USD cap, plus the declared worst case of the Swift binding rows, reserved here before the Swift job starts; the Swift rows then cap their own ledger at that bound; the examples are not counted in this ledger but bounded: run-examples starts an online example only when the ledger total plus the declared worst case of every started example stays under the cap, and examples_bound_usd_micros is that bound", results: .}' \
            "$E2E_RESULTS" > e2e-results.json
          {
            jq -r '.results | group_by(.status) | map("\(.[0].status): \(length)") | .[]' e2e-results.json
            echo "run: $RUN_URL"
          } > "$RUNNER_TEMP/summary.md"
"####;

const TRAPPED_RUN: &str = "\n        run: |\n          trap 'exit 130' INT TERM\n";

fn has_allowed_conditions(step: &str) -> bool {
    let lines: Vec<&str> = step.lines().filter(|l| !l.trim().is_empty()).collect();
    lines.iter().enumerate().all(|(at, line)| {
        let keys = ["        if:", "      - if:"];
        let Some(value) = keys.iter().find_map(|key| line.strip_prefix(key)) else {
            return true;
        };
        let folded = lines
            .get(at + 1)
            .is_some_and(|next| next.starts_with("         "));
        !folded && STEP_IFS.contains(&value.trim())
    })
}

fn job_condition(header: &str) -> String {
    let mut lines = header.lines().skip_while(|l| !l.starts_with("    if:"));
    let first = lines.next();
    let rest = lines.take_while(|l| l.trim().is_empty() || l.starts_with("     "));
    first
        .into_iter()
        .chain(rest)
        .map(|l| format!("{l}\n"))
        .collect()
}

/// The action a step `uses:`, when it runs one.
fn action(step: &str) -> Option<&str> {
    let keys = ["      - uses:", "        uses:"];
    let mut lines = step.lines();
    let value = lines.find_map(|line| keys.iter().find_map(|key| line.strip_prefix(key)));
    value.map(str::trim)
}

/// Whether the word `secrets`, in any case, stands outside a step title, a
/// `- name:` line at the depth of a step, or `secrets.` stands anywhere. `-`
/// is part of a word, so `scan-secrets` does not count.
fn reads_secrets(text: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    text.lines()
        .filter(|line| !line.starts_with("      - name:"))
        .flat_map(|line| line.split(|c| !word(c)))
        .any(|w| w.eq_ignore_ascii_case("secrets"))
        || text.to_ascii_lowercase().contains("secrets.")
}

/// Whether the line's value is a YAML anchor or alias, which copies a key to
/// a place where no check can read it.
fn anchors_or_aliases(line: &str) -> bool {
    let line = line.trim_start();
    let line = line.strip_prefix("- ").unwrap_or(line);
    let value = line.split_once(": ").map_or(line, |(_, value)| value);
    let name = value.trim_start().strip_prefix(['&', '*']);
    name.is_some_and(|n| n.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

fn names_secrets_key(line: &str) -> bool {
    let key = line.split_once(':').map(|(key, _)| key.trim());
    line.contains("secrets:") || key.is_some_and(|k| k.trim_matches(['"', '\'']) == "secrets")
}

fn paid_job(name: &str, job: &str) -> Result<(), String> {
    let (condition, pins): (_, &[(&str, &str)]) = match name {
        "e2e" => (
            E2E_IF,
            &[
                ("E2E_SCAN_STEP", E2E_SCAN_STEP),
                ("LEDGER_READER_STEP", LEDGER_READER_STEP),
                ("RELEASE_ROW_STEP", RELEASE_ROW_STEP),
                ("RESULTS_STEP", RESULTS_STEP),
            ],
        ),
        "swift" => (SWIFT_IF, &[("SWIFT_SCAN_STEP", SWIFT_SCAN_STEP)]),
        "responses" => (RESPONSES_IF, &[]),
        _ => return Err(format!("unexpected paid job {name}")),
    };
    if job_condition(header(job)) != condition {
        return Err(format!(
            "the {name} job condition changed: another one may start it after a cancel"
        ));
    }
    if reads_secrets(header(job)) {
        return Err(format!("the {name} job gives every step a key"));
    }
    let unpinned = |step: &&str| !pins.iter().any(|(_, text)| text == step);
    for step in steps_of(job).into_iter().filter(unpinned) {
        let title = step.trim().lines().next().unwrap_or("");
        step_check(step, pins).map_err(|why| format!("{name} step `{title}`: {why}"))?;
    }
    Ok(())
}

/// The rules for a step that equals no pinned one.
fn step_check(step: &str, pins: &[(&str, &str)]) -> Result<(), String> {
    let first = step.lines().next();
    if let Some((pin, _)) = pins.iter().find(|(_, text)| text.lines().next() == first) {
        return Err(format!(
            "it differs from its pinned text: compare with `{pin}`"
        ));
    }
    let used = action(step);
    let upload = used.is_some_and(|a| a.starts_with("actions/upload-artifact@"));
    if !upload && !has_allowed_conditions(step) {
        let names: Vec<&str> = pins.iter().map(|(name, _)| *name).collect();
        return Err(format!(
            "its `if:` is not on the allow list, `STEP_IFS`, and it is not word for word a pinned step, `{}`",
            names.join("`, `")
        ));
    }
    if !reads_secrets(step) {
        return Ok(());
    }
    let later = ["GITHUB_ENV", "GITHUB_OUTPUT"];
    if let Some(file) = later.iter().find(|file| step.contains(**file)) {
        return Err(format!(
            "it holds a key and writes `{file}`, which later steps read"
        ));
    }
    if used.is_some() {
        return Err("it gives an action a key, and an action cannot open with the trap".into());
    }
    if !step.contains(TRAPPED_RUN) {
        return Err("a `run:` block with a key must open with `trap 'exit 130' INT TERM`".into());
    }
    Ok(())
}

/// A cancelled run starts no new step that may spend: the paid jobs keep their
/// exact conditions, each step but the pinned ones and the uploads has no `if:`
/// outside `STEP_IFS`, a keyed one has the trap and exports nothing, the
/// workflow has no anchor or alias, and no text outside those jobs names an
/// environment or a secret. The error says why, with the step or line if one.
/// `WORKFLOW_PIN` catches every other edit.
fn cancel_workflow(workflow: &str) -> Result<(), String> {
    if let Some(line) = workflow.lines().find(|line| anchors_or_aliases(line)) {
        return Err(format!("`{}` is a YAML anchor or alias", line.trim()));
    }
    let (e2e, swift) = (job_block(workflow, "e2e")?, job_block(workflow, "swift")?);
    paid_job("e2e", e2e)?;
    paid_job("swift", swift)?;
    let responses = job_block(workflow, "responses")?;
    paid_job("responses", responses)?;
    let rest = workflow
        .replacen(e2e, "", 1)
        .replacen(swift, "", 1)
        .replacen(responses, "", 1);
    let held = |line: &&str| line.contains("environment:") || names_secrets_key(line);
    if let Some(line) = rest.lines().find(held) {
        return Err(format!(
            "`{}` is outside the checked jobs, so it may spend",
            line.trim()
        ));
    }
    if reads_secrets(&rest) {
        return Err(
            "an expression outside the checked jobs reads `secrets`, so it may spend".into(),
        );
    }
    Ok(())
}

const RUN_KEY_LINE: &str = "      E2E_RUN_KEY: ${{ github.run_id }}-${{ github.run_attempt }}\n";
const SPEND_DB_LINE: &str =
    "          echo \"E2E_SPEND_DB=$RUNNER_TEMP/e2e-spend.db\" >> \"$GITHUB_ENV\"\n";
const GUARD_RUN: &str = "        run: cargo test -p xtask --locked -- ci::binding_guard\n";

/// Each independent run uses a fresh ledger and the current attempt's key.
/// The full suite also shares its identity with the binding helpers.
/// Refuse missing assignments and overrides anywhere in the workflow.
fn identity_workflow(workflow: &str) -> Result<(), String> {
    let jobs = ["e2e", "responses"];
    for name in jobs {
        let job = job_block(workflow, name)?;
        if !header(job).contains(RUN_KEY_LINE) || !job.contains(SPEND_DB_LINE) {
            return Err(format!(
                "the {name} job must use its run attempt and runner temp ledger"
            ));
        }
        ledger_is_job_local(job)?;
    }
    for (name, assigns) in [
        ("E2E_RUN_KEY", ["E2E_RUN_KEY:", "E2E_RUN_KEY="]),
        ("E2E_SPEND_DB", ["E2E_SPEND_DB:", "E2E_SPEND_DB="]),
    ] {
        let count: usize = assigns.iter().map(|a| workflow.matches(a).count()).sum();
        if count != jobs.len() {
            return Err(format!(
                "{name} is assigned {count} times; it must be assigned once per ledger job"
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
    let minutes = block_timeout(e2e, "e2e")?;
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
    let gate = job_block(workflow, "binding-guard")?;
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
    let head = header(job_block(workflow, "e2e")?);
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
fn responses_only_is_manual_capped_and_excludes_the_full_suite() {
    let job = job_block(WORKFLOW, "responses").unwrap();
    let head = header(job);
    assert!(head.contains("    environment: e2e\n"));
    assert!(head.contains("    needs: binding-guard\n"));
    assert!(head.contains("github.event_name == 'workflow_dispatch' && inputs.responses_only"));
    assert!(head.contains("    runs-on: ubuntu-latest\n"));
    assert!(
        header(job_block(WORKFLOW, "e2e").unwrap())
            .contains("(github.event_name != 'workflow_dispatch' || !inputs.responses_only)")
    );
    assert!(WORKFLOW.contains("      responses_only:"));
    assert!(WORKFLOW.contains("        type: boolean\n        default: false"));
    assert_eq!(
        job.matches("--exact agents::tool_call_openai_responses")
            .count(),
        2
    );
    assert!(HARNESS.contains("pub const AGENT_RUN_CAP_USD_MICROS: u64 = 200_000;"));
    assert_eq!(job.matches("secrets.").count(), 1);
    assert!(job.contains("E2E_REQUIRE: openai"));
    assert!(job.contains("secrets.OPENAI_API_KEY"));
    assert!(job.contains("length == 1"));
    assert!(job.contains(r#".[0].status == "pass""#));
    assert!(job.contains(".[0].cost_usd_micros <= 200000"));
}

#[test]
fn the_e2e_workflow_is_the_one_the_ledger_guard_was_written_for() {
    let files: Files = vec![(
        "e2e.yml".to_string(),
        WORKFLOW.replace("\r\n", "\n").into_bytes(),
    )];
    let got = digest(&files);
    assert_eq!(
        got, WORKFLOW_PIN,
        ".github/workflows/e2e.yml changed (digest {got}, pinned {WORKFLOW_PIN}): review the workflow change (paid runs, timeouts, holds, ledger steps), then update WORKFLOW_PIN"
    );
}

fn one_file_digest(path: &str, text: &str) -> String {
    digest(&vec![(
        path.to_string(),
        text.replace("\r\n", "\n").into_bytes(),
    )])
}

#[test]
fn the_kotlin_and_swift_build_files_select_only_the_pinned_real_model_tests() {
    for (path, text, pin) in [
        (KOTLIN_BUILD_PATH, KOTLIN_BUILD, KOTLIN_BUILD_PIN),
        (SWIFT_PACKAGE_PATH, SWIFT_PACKAGE, SWIFT_PACKAGE_PIN),
    ] {
        let got = one_file_digest(path, text);
        assert_eq!(
            got, pin,
            "{path} changed (digest {got}, pinned {pin}): check that the real-model tests still compile only from the pinned folder (Kotlin src/realTest, Swift TestsReal/TroupekitRealTests) and that no other real-model test is selected, then update the pin"
        );
    }
}

fn swift_manifest_variants(names: &[String]) -> Vec<String> {
    let mut found: Vec<String> = names
        .iter()
        .filter(|name| name.starts_with("Package@swift") && name.ends_with(".swift"))
        .cloned()
        .collect();
    found.sort();
    found
}

#[test]
fn the_gradle_build_that_runs_the_paid_kotlin_tests_is_the_pinned_one() {
    let files: Files = GRADLE_BUILD_FILES
        .iter()
        .map(|(path, text)| (path.to_string(), text.replace("\r\n", "\n").into_bytes()))
        .collect();
    let got = digest(&files);
    assert_eq!(
        got, GRADLE_BUILD_PIN,
        "the Kotlin Gradle build files changed (digest {got}, pinned {GRADLE_BUILD_PIN}): review the change so that only dev.troupekit.real.RealModelTest is selected by the paid step and no other test or subproject picks up a paid run, then bump the pin"
    );
}

#[test]
fn a_swift_manifest_variant_is_found_by_name() {
    let names = vec![
        "Package.swift".to_string(),
        "Package@swift-5.9.swift".to_string(),
        "Package@swift-6.swift".to_string(),
        "README.md".to_string(),
    ];
    assert_eq!(
        swift_manifest_variants(&names),
        vec!["Package@swift-5.9.swift", "Package@swift-6.swift"]
    );
    assert!(swift_manifest_variants(&["Package.swift".to_string()]).is_empty());
}

#[test]
fn the_repo_root_has_no_swift_manifest_variant() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let names: Vec<String> = std::fs::read_dir(&root)
        .expect("read the repo root")
        .map(|entry| {
            entry
                .expect("read a root entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let found = swift_manifest_variants(&names);
    assert!(
        found.is_empty(),
        "SwiftPM prefers a Package@swift-<version>.swift over Package.swift, so {found:?} would replace the pinned manifest for the paid Swift tests: review the change, remove the variant or pin it like Package.swift, then bump the pin"
    );
}

#[test]
fn the_digest_of_a_known_tree_is_its_known_sha_256() {
    let files: Files = vec![("a.txt".to_string(), b"x\r\ny".to_vec())];
    assert_eq!(
        digest(&files),
        "ac73e1dfe486062fbc64a5c4d1c393dda1dd559afd34f36f5fba918e04e6a34b"
    );
}

#[test]
fn a_new_or_edited_file_changes_a_tree_digest() {
    let tree = read_tree(PYTHON_DIR);
    assert!(tree_check("python", &tree, &digest(&tree)).is_ok());
    let mut added = tree.clone();
    added.push(("extra_loader.py".into(), b"x".to_vec()));
    assert!(tree_check("python", &added, &digest(&tree)).is_err());
    let edited = with_replaced(&tree, PY_FILE, "KEY_ENV =", "KEY_ENV  =");
    assert!(tree_check("python", &edited, &digest(&tree)).is_err());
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
    let minutes = job_timeout(WORKFLOW, "e2e").unwrap();
    python_helper(&tree, minutes).unwrap();
    for (what, from, to) in [
        (
            "no hold",
            ", LEDGER_CAP_USD_MICROS, hold_ms=LEDGER_HOLD_MS)",
            ", LEDGER_CAP_USD_MICROS)",
        ),
        (
            "a hold that is not the minutes",
            "LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000",
            "LEDGER_HOLD_MS = 1",
        ),
        (
            "no ledger call",
            "return builder.spend_ledger(path.strip(), run_key.strip(), LEDGER_CAP_USD_MICROS, hold_ms=LEDGER_HOLD_MS)",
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
            python_helper(&with_replaced(&tree, PY_FILE, from, to), minutes).is_err(),
            "{what}"
        );
    }
    let decl = "E2E_JOB_TIMEOUT_MINUTES = ";
    let held = declared_minutes(&tree, PY_FILE, decl);
    assert!(
        python_helper(&tree, held + 1).is_err(),
        "a job timeout raised past the hold"
    );
    assert!(
        python_helper(&tree, held - 1).is_ok(),
        "a hold longer than the job timeout"
    );
    assert!(
        python_helper(
            &with_minutes(&tree, PY_FILE, decl, "", minutes - 1),
            minutes
        )
        .is_err(),
        "a hold below the job timeout"
    );
}

#[test]
fn the_kotlin_helper_records_every_agent_in_the_ledger_and_fails_closed() {
    let tree = read_tree(KOTLIN_DIR);
    let minutes = job_timeout(WORKFLOW, "e2e").unwrap();
    kotlin_helper(&tree, minutes).unwrap();
    let model = "kotlin/dev/troupekit/real/RealModelTest.kt";
    let worker = "kotlin/dev/troupekit/real/KillWorker.kt";
    for (what, path, from, to) in [
        (
            "no hold",
            KT_FILE,
            ", LEDGER_CAP_USD_MICROS, LEDGER_HOLD_MS)",
            ", LEDGER_CAP_USD_MICROS)",
        ),
        (
            "a hold that is not the minutes",
            KT_FILE,
            "LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000uL",
            "LEDGER_HOLD_MS = 1uL",
        ),
        (
            "no ledger call",
            KT_FILE,
            "return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS, LEDGER_HOLD_MS)",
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
            kotlin_helper(&with_replaced(&tree, path, from, to), minutes).is_err(),
            "{what}"
        );
    }
    let decl = "private const val E2E_JOB_TIMEOUT_MINUTES = ";
    let held = declared_minutes(&tree, KT_FILE, decl);
    assert!(
        kotlin_helper(&tree, held + 1).is_err(),
        "a job timeout raised past the hold"
    );
    assert!(
        kotlin_helper(&tree, held - 1).is_ok(),
        "a hold longer than the job timeout"
    );
    assert!(
        kotlin_helper(
            &with_minutes(&tree, KT_FILE, decl, "uL", minutes - 1),
            minutes
        )
        .is_err(),
        "a hold below the job timeout"
    );
}

#[test]
fn the_ledger_cap_is_the_rust_harness_cap() {
    assert_eq!(harness_cap(), 5_000_000);
    assert_eq!(group(5_000_000, '_'), "5_000_000");
}

#[test]
fn the_swift_tree_is_the_one_the_ledger_guard_was_written_for() {
    tree_check("swift", &read_tree(SWIFT_DIR), SWIFT_PIN).unwrap();
}

#[test]
fn the_swift_helper_caps_its_ledger_at_the_bound_the_e2e_job_reserves() {
    let tree = read_tree(SWIFT_DIR);
    let minutes = job_timeout(WORKFLOW, "swift").unwrap();
    swift_helper(&tree, minutes).unwrap();
    let model = "RealModelTests.swift";
    for (what, path, from, to) in [
        (
            "a cap off the bound",
            "RealSupport.swift",
            "= 405_200",
            "= 405_201",
        ),
        (
            "no hold",
            "RealSupport.swift",
            ", maxUsdMicros: swiftSpendCapMicros, holdMs: swiftSpendHoldMs)",
            ", maxUsdMicros: swiftSpendCapMicros)",
        ),
        (
            "a hold that is not the minutes",
            "RealSupport.swift",
            "let swiftSpendHoldMs: UInt64 = swiftJobTimeoutMinutes * 60_000",
            "let swiftSpendHoldMs: UInt64 = 1",
        ),
        (
            "no ledger call",
            "RealSupport.swift",
            "builder.spendLedger(path: path, key: swiftSpendKey, maxUsdMicros: swiftSpendCapMicros, holdMs: swiftSpendHoldMs)",
            "builder",
        ),
        (
            "no reserve check",
            "RealSupport.swift",
            "guard env[\"E2E_SWIFT_RESERVED\"] == want else",
            "guard true else",
        ),
        (
            "a reserve check that only wants some value",
            "RealSupport.swift",
            "guard env[\"E2E_SWIFT_RESERVED\"] == want else",
            "guard env[\"E2E_SWIFT_RESERVED\"] != nil else",
        ),
        (
            "a run identity without the attempt",
            "RealSupport.swift",
            "return \"\\(run)-\\(attempt)\"",
            "return run",
        ),
        (
            "an unwrapped greeter",
            model,
            "capped(AgentBuilder.fromToml(text: greeterPersona)",
            "(AgentBuilder.fromToml(text: greeterPersona)",
        ),
        (
            "an unwrapped keeper",
            "KillResumeRealTests.swift",
            "capped(AgentBuilder.fromToml(text: keeperPersona)",
            "(AgentBuilder.fromToml(text: keeperPersona)",
        ),
        (
            "a fourth paid test",
            model,
            "func testSwiftAgentAnswersFromTheRealModel",
            "func testSwiftAgentAnswersFromTheRealModel2",
        ),
    ] {
        let edited = if what == "a fourth paid test" {
            let mut t = tree.clone();
            t.push(("Extra.swift".into(), b"try needRealKey(a, b, c)".to_vec()));
            t
        } else {
            with_replaced(&tree, path, from, to)
        };
        assert!(swift_helper(&edited, minutes).is_err(), "{what}");
    }
    let decl = "let swiftJobTimeoutMinutes: UInt64 = ";
    let held = declared_minutes(&tree, "RealSupport.swift", decl);
    assert!(
        swift_helper(&tree, held + 1).is_err(),
        "a job timeout raised past the hold"
    );
    assert!(
        swift_helper(&tree, held - 1).is_ok(),
        "a hold longer than the job timeout"
    );
    assert!(
        swift_helper(
            &with_minutes(&tree, "RealSupport.swift", decl, "", minutes - 1),
            minutes
        )
        .is_err(),
        "a hold below the job timeout"
    );
}

#[test]
fn the_workflow_reserves_the_swift_spend_and_gates_the_swift_job_as_pinned() {
    swift_workflow(WORKFLOW).unwrap();
    for (what, from, to) in [
        (
            "an unchained reserve",
            "reserve-binding swift && echo",
            "reserve-binding swift; echo",
        ),
        (
            "a reserve of another binding",
            "reserve-binding swift &&",
            "reserve-binding python &&",
        ),
        (
            "a reserve that never fails the job",
            "target/debug/xtask e2e-ledger reserve-binding swift",
            "target/debug/xtask e2e-ledger reserve-binding swift || true",
        ),
        (
            "no key output",
            "swift_reserved: ${{ steps.swift_reserve.outputs.run_key }}",
            "swift_reserved: x",
        ),
        (
            "a swift job without needs",
            "    needs: e2e\n    if: >-\n      (github.event_name",
            "    if: >-\n      (github.event_name",
        ),
        (
            "a swift job that always runs",
            "      (github.event_name != 'pull_request' ||\n       (startsWith(github.head_ref, 'release/') &&\n        !startsWith",
            "      always() && (github.event_name != 'pull_request' ||\n       (startsWith(github.head_ref, 'release/') &&\n        !startsWith",
        ),
        (
            "a weakened key check",
            "test \"$RESERVED\" = \"$EXPECTED\"",
            "test -n \"$RESERVED\"",
        ),
        (
            "a key check that no longer needs this attempt",
            "EXPECTED: ${{ github.run_id }}-${{ github.run_attempt }}",
            "EXPECTED: ${{ github.run_id }}",
        ),
    ] {
        assert!(WORKFLOW.contains(from), "{what}: `{from}`");
        assert!(
            swift_workflow(&WORKFLOW.replacen(from, to, 1)).is_err(),
            "{what}"
        );
    }
    let moved = WORKFLOW.replacen(
        "      - name: swift binding rows reserve",
        "      - name: renamed reserve",
        1,
    );
    assert!(swift_workflow(&moved).is_err(), "a renamed reserve step");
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

const NOT_ON_THE_ALLOW_LIST: [&str; 17] = [
    "always()",
    "Always()",
    "always ()",
    "${{ always( ) }}",
    "${{ cancelled() }}",
    "${{ !failure() }}",
    "${{ !success() }}",
    "${{ success() || !success() }}",
    "${{ success() || true }}",
    "${{ !cancelled() || true }}",
    "${{ !cancelled() || steps.suite.outcome == 'failure' }}",
    "${{ !cancelled() || env.E2E_RECORD == 'true' }}",
    "${{ !!cancelled() }}",
    "${{ !(!cancelled()) }}",
    "${{ failure() || steps.suite.outcome == 'cancelled' }}",
    ">-\n          always()",
    "env.E2E_RECORD == 'true'\n\n          || always()",
];

const BEFORE_READER: &str = "      - name: ledger reader test\n";
const BEFORE_SWIFT_ROWS: &str = "      - name: swift real-model rows\n";

const KEY_ENV: &str = "        env:\n          K: ${{ secrets.ANTHROPIC_API_KEY }}\n";

/// A new step that holds a provider key, with the given lines after the key.
fn keyed(lines: &str) -> String {
    format!("      - name: one more\n{KEY_ENV}{lines}")
}

fn stops(what: &str, from: &str, to: &str, reason: &str) {
    stops_all(what, &[(from, to)], reason);
}

fn stops_all(what: &str, edits: &[(&str, &str)], reason: &str) {
    let mut edited = WORKFLOW.to_string();
    for (from, to) in edits {
        assert!(edited.contains(from), "{what}: `{from}`");
        edited = edited.replacen(from, to, 1);
    }
    let why = cancel_workflow(&edited).expect_err(what);
    assert!(why.contains(reason), "{what}: {why}");
}

const SUITE_ENV: &str = "        id: suite\n        env:\n";
const SUITE_TRAP: &str = "          trap 'exit 130' INT TERM\n          if [ \"$E2E_RECORD\" = true ]; then\n            target/debug/xtask record-each";
const MASK_ECHO: &str = "            if [ -n \"$value\" ]; then echo \"::add-mask::$value\"; fi\n";
const PAY: &str = "        run: cargo test -p troupekit-e2e --test e2e\n";

/// A new step with the given body, put before the ledger reader test.
fn late(body: &str) -> String {
    format!("      - name: one more\n{body}{BEFORE_READER}")
}

#[test]
fn a_step_without_a_key_still_may_not_start_after_a_cancel() {
    let paid = late(&format!("        if: always()\n{PAY}"));
    stops("an unkeyed paid step", BEFORE_READER, &paid, "allow list");
    for (pin, command) in [
        ("LEDGER_READER_STEP", "--features ledger ci::e2e_ledger"),
        ("RELEASE_ROW_STEP", "started=$(date +%s)"),
        ("RESULTS_STEP", "touch \"$E2E_RESULTS\""),
    ] {
        let to = format!("{command}; cargo run --example chat");
        stops(pin, command, &to, pin);
    }
}

#[test]
fn a_spelled_out_expression_still_reads_a_key() {
    for key in [
        "${{ toJSON( secrets ) }}",
        "${{ toJSON(\n            secrets) }}",
        "${{ secrets ['ANTHROPIC_API_KEY'] }}",
        "${{ secrets .ANTHROPIC_API_KEY }}",
        "${{secrets}}",
    ] {
        let step = late(&format!("        env:\n          K: {key}\n{PAY}"));
        stops(key, BEFORE_READER, &step, "trap");
        let outside = format!("env:\n  K: {key}\n");
        stops(key, "env:\n", &outside, "outside");
    }
}

#[test]
fn a_late_step_that_reads_a_spaced_secrets_context_is_refused() {
    let body = format!(
        "        if: always()\n        env:\n          K: ${{{{ toJSON( secrets ) }}}}\n{PAY}"
    );
    stops("probe 10", BEFORE_READER, &late(&body), "allow list");
}

#[test]
fn a_late_step_that_takes_the_key_by_alias_is_refused() {
    let anchor = (SUITE_ENV, "        id: suite\n        env: &keys\n");
    let step = late(&format!("        env: *keys\n        if: always()\n{PAY}"));
    stops_all(
        "probe 21",
        &[anchor, (BEFORE_READER, step.as_str())],
        "anchor",
    );
}

#[test]
fn an_unconditional_step_that_takes_the_key_by_alias_is_refused() {
    let anchor = (SUITE_ENV, "        id: suite\n        env: &keys\n");
    let step = late(&format!("        env: *keys\n{PAY}"));
    stops_all(
        "probe 22",
        &[anchor, (BEFORE_READER, step.as_str())],
        "anchor",
    );
}

/// The suite step with a line that writes the key to `file`, as an edit.
fn exporting(name: &str, file: &str) -> String {
    let line = format!("INT TERM\n          echo \"{name}=$ANTHROPIC_API_KEY\" >> \"${file}\"\n");
    SUITE_TRAP.replacen("INT TERM\n", &line, 1)
}

#[test]
fn a_key_exported_to_the_environment_of_a_late_step_is_refused() {
    let suite = exporting("ANTHROPIC_API_KEY", "GITHUB_ENV");
    let step = late(&format!("        if: always()\n{PAY}"));
    let edits = [(SUITE_TRAP, suite.as_str()), (BEFORE_READER, step.as_str())];
    stops_all("probe 28", &edits, "GITHUB_ENV");
}

#[test]
fn a_key_passed_to_a_late_step_as_an_output_is_refused() {
    let suite = exporting("k", "GITHUB_OUTPUT");
    let step = late(&format!(
        "        if: always()\n        env:\n          K: ${{{{ steps.suite.outputs.k }}}}\n{PAY}"
    ));
    let edits = [(SUITE_TRAP, suite.as_str()), (BEFORE_READER, step.as_str())];
    stops_all("probe 31", &edits, "GITHUB_OUTPUT");
}

#[test]
fn a_keyed_step_hands_no_key_to_a_later_step() {
    let export = format!("{MASK_ECHO}            echo \"$name=$value\" >> \"$GITHUB_ENV\"\n");
    stops("the mask step exports", MASK_ECHO, &export, "GITHUB_ENV");
    for file in ["GITHUB_ENV", "GITHUB_OUTPUT"] {
        stops(file, SUITE_TRAP, &exporting("k", file), file);
    }
}

#[test]
fn an_anchor_or_an_alias_is_refused() {
    let anchor = (SUITE_ENV, "        id: suite\n        env: &keys\n");
    stops("an anchor", anchor.0, anchor.1, "anchor");
    for alias in [
        format!("        env: *keys\n        if: always()\n{PAY}"),
        format!("        env: *keys\n{PAY}"),
        format!("        env:\n          <<: *keys\n{PAY}"),
    ] {
        let step = late(&alias);
        stops(&alias, BEFORE_READER, &step, "alias");
        stops_all(&alias, &[anchor, (BEFORE_READER, step.as_str())], "anchor");
    }
}

#[test]
fn a_secrets_key_is_refused_in_any_spelling() {
    let mobile = "    uses: ./.github/workflows/mobile.yml\n";
    for key in [
        "secrets : inherit",
        "\"secrets\": inherit",
        "'secrets': inherit",
    ] {
        let to = format!("{mobile}    {key}\n");
        stops(key, mobile, &to, "outside");
    }
}

#[test]
fn a_refusal_names_its_real_cause() {
    let edited = "cargo xtask scan-secrets results ";
    stops(
        "an edited scan",
        "cargo xtask scan-secrets ",
        edited,
        "SWIFT_SCAN_STEP",
    );
    let name = "- name: scan results and recordings for secrets";
    stops("a renamed scan", name, "- name: scan", "`SWIFT_SCAN_STEP`");
    let action = format!("{}{BEFORE_READER}", keyed("        uses: a/b@v1\n"));
    stops("a keyed action", BEFORE_READER, &action, "an action");
}

#[test]
fn a_condition_outside_the_allow_list_is_refused() {
    cancel_workflow(WORKFLOW).unwrap();
    for bad in NOT_ON_THE_ALLOW_LIST {
        let step = keyed(&format!("        if: {bad}\n        run: echo\n"));
        let suite = format!("        id: suite\n        if: {bad}\n");
        let swift = format!("{BEFORE_SWIFT_ROWS}        if: {bad}\n");
        for (from, to) in [
            (BEFORE_READER, format!("{step}{BEFORE_READER}")),
            ("        id: suite\n", suite),
            (BEFORE_SWIFT_ROWS, swift),
        ] {
            stops(bad, from, &to, "allow list");
        }
    }
    let first_key = format!("      - if: always()\n{KEY_ENV}        run: echo\n{BEFORE_READER}");
    stops("`if:` first", BEFORE_READER, &first_key, "allow list");
    for bad in [
        "always()",
        "Always()",
        "!failure()",
        "(!cancelled() || true)",
    ] {
        let to = format!("{bad} && needs.binding-guard");
        stops(
            bad,
            "!cancelled() && needs.binding-guard",
            &to,
            "job condition",
        );
    }
    for bad in ["!success() ||", "always() ||", "Always() ||"] {
        let from = "    needs: e2e\n    if: >-\n      (";
        stops(
            bad,
            from,
            &format!("    needs: e2e\n    if: >-\n      {bad} ("),
            "job condition",
        );
    }
}

#[test]
fn a_step_with_a_key_needs_the_trap_whatever_it_runs() {
    for (what, lines) in [
        (
            "an unlisted command",
            "        run: cargo test --workspace\n",
        ),
        (
            "an example",
            "        run: cargo run -p troupekit --example chat\n",
        ),
        ("an action", "        uses: ./.github/actions/paid\n"),
        (
            "a late trap",
            "        run: |\n          node a.js\n          trap 'exit 130' INT TERM\n",
        ),
    ] {
        let to = format!("{}{BEFORE_READER}", keyed(lines));
        stops(what, BEFORE_READER, &to, "trap");
    }
}

#[test]
fn every_way_to_read_a_secret_counts_as_a_key() {
    for key in [
        "${{ secrets['ANTHROPIC_API_KEY'] }}",
        "${{ SECRETS.ANTHROPIC_API_KEY }}",
        "${{ toJSON(secrets) }}",
        "${{ secrets }}",
        r#"${{ format('{{"k":"{0}"}}', secrets.ANTHROPIC_API_KEY) }}"#,
        r#""\u0024{{ secrets.ANTHROPIC_API_KEY }}""#,
        r#"${{ format('{{"k":"{0}"}}', secrets['ANTHROPIC_API_KEY']) }}"#,
        r#"${{ format('{{"k":{0}}}', toJSON(secrets)) }}"#,
        r#""\u0024{{ secrets['ANTHROPIC_API_KEY'] }}""#,
        r#""\u0024{{ toJSON(secrets) }}""#,
    ] {
        let step = format!(
            "      - name: one more\n        if: always()\n        env:\n          K: {key}\n        run: echo\n"
        );
        stops(
            key,
            BEFORE_READER,
            &format!("{step}{BEFORE_READER}"),
            "allow list",
        );
        let outside = format!("env:\n  K: {key}\n");
        stops(key, "env:\n", &outside, "outside");
    }
    let unkeyed = "      - name: scan for secrets\n        run: cargo xtask scan-secrets\n";
    assert!(!reads_secrets(unkeyed), "a name is not a key");
    let named = "        env:\n          name: ${{ secrets.ANTHROPIC_API_KEY }}\n";
    assert!(
        reads_secrets(named),
        "a variable called name can hold a key"
    );
    let script = "          - name: ${{ secrets.ANTHROPIC_API_KEY }}\n";
    assert!(reads_secrets(script), "a script line is not a step title");
    let tab = r#"          K: "\t${{\tsecrets.ANTHROPIC_API_KEY }}""#;
    assert!(reads_secrets(tab), "an escaped tab does not hide the word");
}

#[test]
fn only_the_pinned_scans_hold_a_key_and_run_after_a_cancel() {
    let extra = "cargo run -p troupekit --example chat; ";
    for (scan, pin) in [
        ("target/debug/xtask scan-secrets", "E2E_SCAN_STEP"),
        ("cargo xtask scan-secrets", "SWIFT_SCAN_STEP"),
    ] {
        stops(scan, scan, &format!("{extra}{scan}"), pin);
    }
    let late = "      - name: release assertions row\n        if: always()\n";
    let held = format!("{late}{KEY_ENV}");
    stops("a late key", late, &held, "RELEASE_ROW_STEP");
}

#[test]
fn a_key_for_a_whole_job_is_refused() {
    let key = "      K: ${{ secrets.ANTHROPIC_API_KEY }}\n";
    let e2e = format!("{key}{E2E_ENV_FIRST}");
    stops("the e2e env", E2E_ENV_FIRST, &e2e, "every step");
    let swift = format!("    needs: e2e\n    env:\n{key}");
    stops("the swift env", "    needs: e2e\n", &swift, "every step");
}

#[test]
fn spend_outside_the_checked_steps_is_refused() {
    let mobile = "    uses: ./.github/workflows/mobile.yml\n";
    let inherit = format!("{mobile}    secrets: inherit\n");
    stops("inherited secrets", mobile, &inherit, "outside");
    let key = "  K: ${{ secrets.ANTHROPIC_API_KEY }}\n";
    let workflow_env = format!("env:\n{key}");
    stops("a workflow key", "env:\n", &workflow_env, "outside");
    for held in [
        "    environment: e2e\n".to_string(),
        format!("    env:\n    {key}"),
    ] {
        let job =
            format!("  extra:\n    if: always()\n{held}    runs-on: ubuntu-latest\n  mobile:\n");
        stops("a new job", "  mobile:\n", &job, "outside");
    }
}

#[test]
fn every_keyed_block_opens_with_the_trap() {
    const TRAP: &str = "          trap 'exit 130' INT TERM\n";
    let traps: Vec<usize> = WORKFLOW.match_indices(TRAP).map(|(at, _)| at).collect();
    assert_eq!(traps.len(), 9, "one per keyed block");
    for at in traps {
        let edited = format!("{}{}", &WORKFLOW[..at], &WORKFLOW[at + TRAP.len()..]);
        let why = cancel_workflow(&edited).unwrap_err();
        assert!(why.contains("trap"), "{why}");
    }
}

#[test]
fn edits_that_start_nothing_after_a_cancel_pass() {
    let step =
        |lines: &str| format!("      - name: one more\n{lines}        run: echo\n{BEFORE_READER}");
    let (unconditional, held) = (step(""), step("        if: ${{ !cancelled() }}\n"));
    let recording = step("        if: env.E2E_RECORD == 'true'\n");
    for (from, to) in [
        (BEFORE_READER, unconditional.as_str()),
        (BEFORE_READER, held.as_str()),
        (BEFORE_READER, recording.as_str()),
        (
            "- uses: actions/upload-artifact@",
            "- name: keep\n        uses: actions/upload-artifact@",
        ),
        (
            "          if [ \"$E2E_RECORD\" = true ]; then\n",
            "          # always()\n          if [ \"$E2E_RECORD\" = true ]; then\n",
        ),
        (
            "      - name: examples\n        id: examples\n",
            "      - id: examples\n        name: examples\n",
        ),
        (
            "    needs: e2e\n",
            "    needs: e2e\n    continue-on-error: ${{ always() }}\n",
        ),
        (
            "      - name: encrypted store rows\n        if: ${{ !cancelled() }}\n",
            "      - name: encrypted store rows\n",
        ),
    ] {
        assert!(WORKFLOW.contains(from), "`{from}`");
        cancel_workflow(&WORKFLOW.replacen(from, to, 1))
            .unwrap_or_else(|why| panic!("`{to}`: {why}"));
    }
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

const JOB_KEY: &str = "    environment: e2e\n    timeout-minutes: 120\n";
const E2E_ENV_FIRST: &str = "      E2E_REQUIRE: anthropic,gguf,ollama,strace\n";

#[test]
fn a_stray_low_indent_line_or_a_duplicate_key_in_the_jobs_section_is_refused() {
    let no_key = WORKFLOW.replacen(JOB_KEY, "    environment: e2e\n", 1);
    let probe = no_key.replacen(
        "\n  swift:\n",
        "\n      - run: \"true\"\n        env: {A: x,\n    timeout-minutes: 120 # c\n  }\n    timeout-minutes: 360\n      - uses: actions/download-artifact@x\n\n  swift:\n",
        1,
    );
    assert_ne!(probe, no_key, "the probe landed");
    let twin_job = WORKFLOW.replacen(
        "\n  swift:\n",
        "\n  e2e:\n    runs-on: ubuntu-latest\n    steps: []\n\n  swift:\n",
        1,
    );
    let twin_jobs = format!("{WORKFLOW}\njobs:\n  extra:\n    runs-on: ubuntu-latest\n");
    let stray_top = format!("{WORKFLOW}\n}}\n");
    for (what, workflow) in [
        ("a dedented brace that ends the job early", probe),
        ("a duplicate e2e job key", twin_job),
        ("a second jobs key", twin_jobs),
        ("a stray top-level line", stray_top),
    ] {
        assert!(job_timeout(&workflow, "e2e").is_err(), "{what}");
        assert!(identity_workflow(&workflow).is_err(), "{what}");
        assert!(swift_workflow(&workflow).is_err(), "{what}");
        assert!(gate_workflow(&workflow).is_err(), "{what}");
    }
    assert_eq!(job_timeout(WORKFLOW, "e2e"), Ok(120));
}

#[test]
fn a_decoy_or_missing_job_timeout_is_refused() {
    assert!(WORKFLOW.contains(JOB_KEY));
    assert_eq!(WORKFLOW.matches(E2E_ENV_FIRST).count(), 1);
    assert_eq!(job_timeout(WORKFLOW, "e2e"), Ok(120));
    let decoy = format!("      timeout-minutes: 120\n{E2E_ENV_FIRST}");
    let no_key = WORKFLOW.replacen(JOB_KEY, "    environment: e2e\n", 1);
    let raised = WORKFLOW.replacen(
        JOB_KEY,
        "    environment: e2e\n    timeout-minutes: 300\n",
        1,
    );
    let step_decoy = WORKFLOW.replacen(
        "      - name: strace for the private egress row",
        "      - name: late\n        timeout-minutes: 120\n      - name: strace for the private egress row",
        1,
    );
    let twice = WORKFLOW.replacen(JOB_KEY, &format!("{JOB_KEY}    timeout-minutes: 30\n"), 1);
    for (what, workflow) in [
        ("a dropped job key", no_key.clone()),
        (
            "a dropped job key with a decoy under env",
            no_key.replacen(E2E_ENV_FIRST, &decoy, 1),
        ),
        (
            "a raised job key with a decoy under env",
            raised.replacen(E2E_ENV_FIRST, &decoy, 1),
        ),
        ("a decoy in a step", step_decoy),
        ("two job-level keys", twice),
    ] {
        assert!(job_timeout(&workflow, "e2e").is_err(), "{what}");
        assert!(identity_workflow(&workflow).is_err(), "{what}");
    }
    assert_eq!(job_timeout(&raised, "e2e"), Ok(300));
}

#[test]
fn a_sibling_job_before_swift_cannot_stand_for_the_e2e_key() {
    let no_key = WORKFLOW.replacen(JOB_KEY, "    environment: e2e\n", 1);
    let sibling = no_key.replacen(
        "\n  swift:\n",
        "\n  extra:\n    runs-on: ubuntu-latest\n    timeout-minutes: 120\n\n  swift:\n",
        1,
    );
    assert!(job_timeout(&sibling, "e2e").is_err());
    assert!(identity_workflow(&sibling).is_err());
    assert_eq!(job_timeout(WORKFLOW, "e2e"), Ok(120));
}

#[test]
fn an_unterminated_triple_quote_at_the_end_is_an_error_not_a_panic() {
    for (src, lang) in [
        ("x = \"\"\"", Lang::Python),
        ("x = \'\'\'", Lang::Python),
        ("val x = \"\"\"", Lang::Kotlin),
        ("let x = \"\"\"", Lang::Swift),
        ("x = \"\"\"ab\\", Lang::Python),
    ] {
        assert_eq!(
            code_only(src, lang),
            Err("an unterminated triple-quoted string".to_string()),
            "{src}"
        );
    }
}

#[test]
fn a_kotlin_raw_string_keeps_its_backslash_literal() {
    let src = "val pathHint = \"\"\"C:\\tmp\\\"\"\"\nval after = 1\n";
    let code = code_only(src, Lang::Kotlin).unwrap();
    assert!(code.contains("val after = 1"));
    assert!(!code.contains("tmp"));
    let swift = "let s = \"\"\"a\\\"\"\"b\"\"\"\nlet after = 1\n";
    assert!(
        code_only(swift, Lang::Swift)
            .unwrap()
            .contains("let after = 1")
    );
}

type Edit = (&'static str, &'static str, &'static str, String);

fn refused(
    what: &str,
    tree: &Files,
    minutes: u32,
    check: fn(&Files, u32) -> Result<(), String>,
    edits: &[Edit],
) {
    for (label, path, from, to) in edits {
        let edited = with_replaced(tree, path, from, to);
        assert!(check(&edited, minutes).is_err(), "{what}: {label}");
    }
}

#[test]
fn the_python_helper_refuses_decoy_holds_and_calls() {
    let tree = read_tree(PYTHON_DIR);
    let minutes = job_timeout(WORKFLOW, "e2e").unwrap();
    let minutes_decl = "E2E_JOB_TIMEOUT_MINUTES = 120";
    let hold = "LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000";
    let call = "return builder.spend_ledger(path.strip(), run_key.strip(), LEDGER_CAP_USD_MICROS, hold_ms=LEDGER_HOLD_MS)";
    let weak = "return builder.spend_ledger(path.strip(), run_key.strip(), LEDGER_CAP_USD_MICROS, hold_ms=1)";
    let edits: Vec<Edit> = vec![
        (
            "a second hold assignment",
            PY_FILE,
            hold,
            format!("{hold}\nLEDGER_HOLD_MS = 1"),
        ),
        (
            "a second minutes assignment",
            PY_FILE,
            minutes_decl,
            format!("{minutes_decl}\nE2E_JOB_TIMEOUT_MINUTES = 1"),
        ),
        (
            "a hold decoy in a comment",
            PY_FILE,
            hold,
            format!("# {hold}\nLEDGER_HOLD_MS = 1"),
        ),
        (
            "a hold decoy in a docstring",
            PY_FILE,
            hold,
            format!("\"\"\"\n{hold}\n\"\"\"\nLEDGER_HOLD_MS = 1"),
        ),
        (
            "a local shadow of the hold",
            PY_FILE,
            "return builder.spend_ledger(",
            "LEDGER_HOLD_MS = 1\n    return builder.spend_ledger(".to_string(),
        ),
        (
            "a commented call and a real call with hold 1",
            PY_FILE,
            call,
            format!("# {call}\n    {weak}"),
        ),
        (
            "a docstring call and a real call with hold 1",
            PY_FILE,
            call,
            format!("\"\"\"{call}\"\"\"\n    {weak}"),
        ),
        (
            "two ledger calls",
            PY_FILE,
            call,
            format!("{call}\n    {weak}"),
        ),
    ];
    refused("python", &tree, minutes, python_helper, &edits);
}

#[test]
fn the_python_helper_refuses_a_ledger_path_that_may_be_relative() {
    let tree = read_tree(PYTHON_DIR);
    let minutes = job_timeout(WORKFLOW, "e2e").unwrap();
    python_helper(&tree, minutes).unwrap();
    let check = "if not os.path.isabs(path.strip()):";
    let fail = "pytest.fail(f\"E2E_SPEND_DB must be an absolute path";
    let edits: Vec<Edit> = vec![
        ("no check", PY_FILE, check, "if False:".to_string()),
        (
            "padding",
            PY_FILE,
            "if path != path.strip():",
            "if False:".to_string(),
        ),
        (
            "key padding",
            PY_FILE,
            "if run_key != run_key.strip():",
            "if False:".to_string(),
        ),
        (
            "a skip",
            PY_FILE,
            fail,
            fail.replace("pytest.fail", "pytest.skip"),
        ),
    ];
    refused("python", &tree, minutes, python_helper, &edits);
}

#[test]
fn the_kotlin_helper_refuses_a_ledger_path_that_may_be_relative() {
    let tree = read_tree(KOTLIN_DIR);
    let minutes = job_timeout(WORKFLOW, "e2e").unwrap();
    kotlin_helper(&tree, minutes).unwrap();
    let edits: Vec<Edit> = vec![
        (
            "no check",
            KT_FILE,
            "    check(relative == null) { relative.orEmpty() }\n",
            String::new(),
        ),
        (
            "padding",
            KT_FILE,
            "if (path != path.trim())",
            "if (false)".to_string(),
        ),
        (
            "a rule that accepts every path",
            KT_FILE,
            "if (java.io.File(path).isAbsolute) return null",
            "return null".to_string(),
        ),
        (
            "key padding",
            KT_FILE,
            "if (runKey != runKey.trim())",
            "if (false)".to_string(),
        ),
        (
            "no key check",
            KT_FILE,
            "    check(padded == null) { padded.orEmpty() }\n",
            String::new(),
        ),
        (
            "a trimmed key",
            KT_FILE,
            "System.getenv(\"E2E_RUN_KEY\").orEmpty()\n",
            "System.getenv(\"E2E_RUN_KEY\").orEmpty().trim()\n".to_string(),
        ),
    ];
    refused("kotlin", &tree, minutes, kotlin_helper, &edits);
}

#[test]
fn the_kotlin_helper_refuses_decoy_holds_and_calls() {
    let tree = read_tree(KOTLIN_DIR);
    let minutes = job_timeout(WORKFLOW, "e2e").unwrap();
    let minutes_decl = "private const val E2E_JOB_TIMEOUT_MINUTES = 120uL";
    let hold = "internal const val LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000uL";
    let call = "return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS, LEDGER_HOLD_MS)";
    let weak = "return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS, 1uL)";
    let edits: Vec<Edit> = vec![
        (
            "a second hold assignment",
            KT_FILE,
            hold,
            format!("{hold}\ninternal const val LEDGER_HOLD_MS = 1uL"),
        ),
        (
            "a second minutes assignment",
            KT_FILE,
            minutes_decl,
            format!("{minutes_decl}\nprivate const val E2E_JOB_TIMEOUT_MINUTES = 1uL"),
        ),
        (
            "a hold decoy in a line comment",
            KT_FILE,
            hold,
            format!("// {hold}\ninternal const val LEDGER_HOLD_MS = 1uL"),
        ),
        (
            "a hold decoy in a block comment",
            KT_FILE,
            hold,
            format!("/*\n{hold}\n*/\ninternal const val LEDGER_HOLD_MS = 1uL"),
        ),
        (
            "a local shadow of the hold",
            KT_FILE,
            "return builder.spendLedger(",
            "val LEDGER_HOLD_MS = 1uL\n    return builder.spendLedger(".to_string(),
        ),
        (
            "a commented call and a real call with hold 1",
            KT_FILE,
            call,
            format!("// {call}\n    {weak}"),
        ),
        (
            "a block-commented call and a real call with hold 1",
            KT_FILE,
            call,
            format!("/* {call} */\n    {weak}"),
        ),
        (
            "two ledger calls",
            KT_FILE,
            call,
            format!("{call}\n    {weak}"),
        ),
    ];
    refused("kotlin", &tree, minutes, kotlin_helper, &edits);
}

#[test]
fn the_swift_helper_refuses_decoy_holds_and_calls() {
    let tree = read_tree(SWIFT_DIR);
    let minutes = job_timeout(WORKFLOW, "swift").unwrap();
    let file = "RealSupport.swift";
    let minutes_decl = "let swiftJobTimeoutMinutes: UInt64 = 60";
    let hold = "let swiftSpendHoldMs: UInt64 = swiftJobTimeoutMinutes * 60_000";
    let call = "builder.spendLedger(path: path, key: swiftSpendKey, maxUsdMicros: swiftSpendCapMicros, holdMs: swiftSpendHoldMs)";
    let weak = "builder.spendLedger(path: path, key: swiftSpendKey, maxUsdMicros: swiftSpendCapMicros, holdMs: 1)";
    let edits: Vec<Edit> = vec![
        (
            "a second hold assignment",
            file,
            hold,
            format!("{hold}\nlet swiftSpendHoldMs: UInt64 = 1"),
        ),
        (
            "a second minutes assignment",
            file,
            minutes_decl,
            format!("{minutes_decl}\nlet swiftJobTimeoutMinutes: UInt64 = 1"),
        ),
        (
            "a hold decoy in a line comment",
            file,
            hold,
            format!("// {hold}\nlet swiftSpendHoldMs: UInt64 = 1"),
        ),
        (
            "a hold decoy in a block comment",
            file,
            hold,
            format!("/*\n{hold}\n*/\nlet swiftSpendHoldMs: UInt64 = 1"),
        ),
        (
            "a local shadow of the hold",
            file,
            "return builder.spendLedger(",
            "let swiftSpendHoldMs: UInt64 = 1\n    return builder.spendLedger(".to_string(),
        ),
        (
            "a commented call and a real call with hold 1",
            file,
            call,
            format!("// {call}\n    return {weak}"),
        ),
        (
            "a block-commented call and a real call with hold 1",
            file,
            call,
            format!("/* {call} */\n    return {weak}"),
        ),
        (
            "two ledger calls",
            file,
            call,
            format!("{call}\n    return {weak}"),
        ),
    ];
    refused("swift", &tree, minutes, swift_helper, &edits);
}
