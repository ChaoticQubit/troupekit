//! `cargo xtask no-warnings <command> [args...]`: runs a command, passes its
//! stdout and stderr through to stdout, and fails when any line (colour
//! codes removed) starts with "warning:". Exits with the command's own code
//! when it failed, else 1 on a warning, else 0.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use super::{code, fail, status_code};

/// Runs the command. Input: the command and its arguments. Output: the
/// exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    if args.is_empty() {
        return code(Err(fail(
            2,
            "usage: cargo xtask no-warnings <command> [args...]",
        )));
    }
    let mut out = std::io::stdout();
    Ok(check(args, &mut out))
}

/// Runs a command and checks its output. Input: the command line and the
/// sink its output is copied to. Output: the exit code.
fn check(args: &[String], sink: &mut (dyn Write + Send)) -> u8 {
    assert!(!args.is_empty());
    let (rc, log) = match tee(args, sink) {
        Ok(done) => done,
        Err(e) => return fail(127, &format!("{}: {e}", args[0])),
    };
    let found = warnings(&log);
    if found.is_empty() {
        return rc;
    }
    eprintln!(
        "warnings are errors; the command printed:\n{}",
        found.join("\n")
    );
    if rc != 0 { rc } else { 1 }
}

/// Runs a command, copying whole lines of its stdout and stderr to `sink`.
/// Input: the command line and sink. Output: its exit code and all output.
fn tee(args: &[String], sink: &mut (dyn Write + Send)) -> std::io::Result<(u8, Vec<u8>)> {
    let mut child = Command::new(&args[0])
        .args(&args[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Mutex::new(sink);
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    std::thread::scope(|s| {
        let copy = |stream: Box<dyn Read + Send>| {
            let log = Arc::clone(&log);
            let sink = &sink;
            move || {
                let mut reader = BufReader::new(stream);
                let mut line = Vec::new();
                while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                    let mut out = sink.lock().expect("sink lock");
                    let _ = out.write_all(&line);
                    let _ = out.flush();
                    log.lock().expect("log lock").extend_from_slice(&line);
                    line.clear();
                }
            }
        };
        s.spawn(copy(Box::new(stdout)));
        s.spawn(copy(Box::new(stderr)));
    });
    let status = child.wait()?;
    let log = std::mem::take(&mut *log.lock().expect("log lock"));
    Ok((status_code(status), log))
}

/// The warning lines in a log, numbered like `grep -n`. Input: the raw
/// output. Output: "N:warning: ..." rows, colour codes removed.
fn warnings(log: &[u8]) -> Vec<String> {
    let plain: Vec<u8> = log.iter().copied().filter(|&b| b != 0x1b).collect();
    let text = String::from_utf8_lossy(&plain);
    let colour = regex::Regex::new(r"\[[0-9;]*[mK]").expect("colour pattern");
    text.split('\n')
        .enumerate()
        .filter_map(|(n, line)| {
            let line = colour.replace_all(line, "");
            line.starts_with("warning:")
                .then(|| format!("{}:{line}", n + 1))
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run(script: &str) -> (u8, String) {
        let mut out = Vec::new();
        let args = ["sh", "-c", script].map(String::from);
        let rc = check(&args, &mut out);
        (rc, String::from_utf8(out).unwrap())
    }

    #[test]
    fn clean_output_passes_through() {
        let (rc, out) = run(r#"echo "   Compiling a"; echo "    Finished dev""#);
        assert_eq!(rc, 0);
        assert!(out.contains("Finished dev"));
    }

    #[test]
    fn warning_on_stderr_fails_and_passes_through() {
        let (rc, out) = run(
            r#"echo "warning: \`package.homepage\` is redundant with \`package.repository\`" >&2"#,
        );
        assert_eq!(rc, 1, "plain warning on stderr");
        assert!(
            out.contains("is redundant"),
            "warning text was not passed through"
        );
    }

    #[test]
    fn coloured_warning_fails() {
        let (rc, _) = run(
            r#"printf "\033[1m\033[33mwarning\033[0m\033[1m: unused variable: \`x\`\033[0m\n""#,
        );
        assert_eq!(rc, 1);
    }

    #[test]
    fn failing_command_keeps_its_own_code() {
        assert_eq!(run(r#"echo "warning: x"; exit 3"#).0, 3);
        assert_eq!(run("exit 4").0, 4);
    }

    #[test]
    fn warning_not_at_line_start_passes() {
        assert_eq!(
            run(r#"echo "  = note: warning: inside a note"; echo "test warning::a ... ok""#).0,
            0
        );
    }

    #[test]
    fn no_command_is_a_usage_error() {
        assert_eq!(main(&[]), Ok(2));
    }

    #[test]
    fn the_clippy_job_checks_formatting_first() {
        let text = std::fs::read_to_string(crate::ci::repo_root().join(".github/workflows/ci.yml"))
            .unwrap();
        let mut lines = text.lines().skip_while(|l| *l != "  clippy:");
        assert_eq!(lines.next(), Some("  clippy:"), "no clippy job");
        let job = lines
            .take_while(|l| {
                !(l.starts_with("  ") && l.as_bytes().get(2).is_some_and(u8::is_ascii_lowercase))
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            job.contains("rustup component add clippy rustfmt"),
            "the clippy job has no rustfmt"
        );
        let fmt = job.find("run: cargo fmt --all --check");
        let clippy = job.find("cargo clippy");
        assert!(fmt.is_some(), "the clippy job does not check formatting");
        assert!(fmt < clippy, "formatting is checked after clippy");
    }

    #[test]
    fn the_test_job_skips_a_release_head_only_into_main() {
        let text = std::fs::read_to_string(crate::ci::repo_root().join(".github/workflows/ci.yml"))
            .unwrap();
        let mut lines = text.lines().skip_while(|l| *l != "  test:");
        assert_eq!(lines.next(), Some("  test:"), "no test job");
        let cond = lines
            .find(|l| l.starts_with("    if:"))
            .expect("the test job has no condition");
        assert!(
            cond.contains(
                "!(startsWith(github.head_ref, 'release/') && github.base_ref == 'main')"
            ),
            "the test job skips a release head into a release branch: {cond}"
        );
    }

    fn ci_yml() -> String {
        std::fs::read_to_string(crate::ci::repo_root().join(".github/workflows/ci.yml")).unwrap()
    }

    #[test]
    fn the_test_and_full_jobs_run_the_dependency_budget() {
        let text = ci_yml();
        let test = text
            .split("\n  test:\n")
            .nth(1)
            .and_then(|r| r.split("\n  ci-ok:").next())
            .expect("test job");
        let full = text
            .split("\n  full:\n")
            .nth(1)
            .and_then(|r| r.split("\n  publish-dry-run:").next())
            .expect("full job");
        for (name, job) in [("test", test), ("full", full)] {
            assert!(
                job.contains("run: cargo xtask dep-budget"),
                "the {name} job does not run the dependency budget"
            );
        }
    }

    #[test]
    fn the_test_and_release_jobs_run_local_kit_tests() {
        let text = ci_yml();
        let test = text
            .split_once("\n  test:\n")
            .and_then(|(_, rest)| rest.split_once("\n  ci-ok:"))
            .expect("test job")
            .0;
        let full = text
            .split_once("\n  full:\n")
            .and_then(|(_, rest)| rest.split_once("\n  publish-dry-run:"))
            .expect("full job")
            .0;
        let (_, run) = test
            .split_once("run: &local-kit |")
            .expect("local kit tests");
        let mut commands = run.lines().filter(|line| !line.is_empty());
        let main = commands.next().expect("local test module");
        let bins = commands.next().expect("local test binaries");
        for command in [main, bins] {
            assert!(
                command.contains("cargo test --locked -p troupekit-kit --features local,knowledge")
            );
        }
        assert!(main.ends_with("--test main -- local::"));
        assert!(
            bins.ends_with("--test local_cache --test local_model_dir --test local_toml_cache")
        );
        assert!(full.contains("run: *local-kit"), "missing release coverage");
    }

    #[test]
    fn the_test_job_runs_the_ledger_feature_xtask_tests() {
        let text = ci_yml();
        let job = text
            .split("\n  test:\n")
            .nth(1)
            .and_then(|r| r.split("\n  ci-ok:").next())
            .expect("test job");
        assert!(
            job.contains("cargo test -p xtask --locked --features ledger"),
            "the PR test job skips the ledger-feature xtask tests"
        );
    }

    fn declares_class(dir: &std::path::Path, package: &str, class: &str) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                return declares_class(&path, package, class);
            }
            std::fs::read_to_string(&path).is_ok_and(|text| {
                path.extension().is_some_and(|e| e == "kt")
                    && text
                        .lines()
                        .any(|l| l.trim() == format!("package {package}"))
                    && text.contains(&format!("class {class}"))
            })
        })
    }

    #[test]
    fn the_gradle_unit_run_excludes_the_paid_real_model_test() {
        let text = ci_yml();
        let line = text
            .lines()
            .find(|l| l.contains("testDebugUnitTest") && !l.contains("--tests"))
            .expect("a plain gradle unit run");
        assert!(
            line.contains("-PskipRealModel"),
            "the gradle unit run can reach RealModelTest: {line}"
        );
        let build = include_str!("../../../bindings/kotlin/troupekit/build.gradle.kts");
        let fqcn = build
            .split("excludeTestsMatching(\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("the build file does not honor skipRealModel");
        assert!(build.contains("skipRealModel"), "skipRealModel is not read");
        let (package, class) = fqcn.rsplit_once('.').expect("a qualified test class");
        let root = crate::ci::repo_root().join("bindings/kotlin/troupekit/src");
        assert!(
            declares_class(&root, package, class),
            "no Kotlin file under {} declares {fqcn}; the exclusion filters nothing",
            root.display()
        );
    }
}
