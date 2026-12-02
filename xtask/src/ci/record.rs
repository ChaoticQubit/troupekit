//! `cargo xtask record <out dir> <name> -- <command...>`: runs one test
//! command inside an asciinema terminal recording, renders it to a GIF
//! with agg and, when ffmpeg is on PATH, to an MP4. Exits with the test
//! command's own exit code.
//!
//! `cargo xtask record-each <out dir> cargo|pytest -- <args...>`: lists
//! the tests of a cargo test target or a pytest file and records each one
//! alone, so one video shows one test. Exits 1 when any test failed.
//!
//! Every file is named `slug(test name)` plus its extension, the same key
//! `recordings-index` joins on.
//!
//! The cast header captures only TERM, a command that
//! dumps the environment is refused, and a cast is rendered to video only
//! after `scan-secrets` finds no secret in it; a cast that fails the scan
//! stays on disk unrendered, so the upload scan fails the job.

use std::path::{Path, PathBuf};
use std::process::Command;

const WINDOW: &str = "160x48";
const MAX_TESTS: usize = 2_000;
const ALWAYS_DUMPS: [&str; 3] = ["printenv", "compgen", "env"];
const BARE_DUMPS: [&str; 3] = ["export", "declare", "typeset"];
const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "ksh"];

/// Turns a test name into a file name: `::` becomes `--`, every other
/// character outside `A-Za-z0-9._-` becomes `_`. Input: the test name.
/// Output: the file stem.
pub fn slug(test: &str) -> String {
    let joined = test.replace("::", "--");
    let out: String = joined
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    assert!(!out.is_empty() || test.is_empty(), "a name maps to a stem");
    out
}

/// Quotes one argument for the POSIX shell asciinema starts the command
/// in. Input: the argument. Output: it in single quotes.
fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// Splits `args` at the first `--`. Output: the part before and after,
/// or an error naming `usage` when there is no `--`.
fn split<'a>(args: &'a [String], usage: &str) -> Result<(&'a [String], &'a [String]), String> {
    let at = args
        .iter()
        .position(|a| a == "--")
        .ok_or_else(|| usage.to_string())?;
    Ok((&args[..at], &args[at + 1..]))
}

/// Runs `record`. Input: out dir, name, `--`, command. Output: the
/// command's exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let usage = "usage: record <out dir> <name> -- <command...>";
    let (head, command) = split(args, usage)?;
    let [out, name] = head else {
        return Err(usage.to_string());
    };
    if command.is_empty() {
        return Err(usage.to_string());
    }
    record(Path::new(out), name, command)
}

/// Whether one command's words print the environment: printenv, compgen,
/// `env` with no program to run, bare set, or export, declare or typeset
/// with options only. Input: the words, program first. Output: the dumping word.
fn dumps(words: &[&str]) -> Option<String> {
    let [program, rest @ ..] = words else {
        return None;
    };
    let base = Path::new(program)
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let options_only = rest
        .iter()
        .all(|w| w.starts_with('-') || w.starts_with('+') || w.contains('='));
    let dumping = match base.as_str() {
        "env" => options_only,
        "set" => rest.is_empty(),
        b if ALWAYS_DUMPS.contains(&b) => true,
        b if BARE_DUMPS.contains(&b) => rest.iter().all(|w| w.starts_with('-')),
        _ => false,
    };
    dumping.then_some(base)
}

/// Whether a command would print the environment into the recording:
/// a dumping program, a shell script with a dumping command, or a read
/// of a process environ file. Input: the command. Output: what dumps it.
fn env_dump(command: &[String]) -> Option<String> {
    if let Some(arg) = command.iter().find(|a| a.contains("/environ")) {
        return Some(arg.clone());
    }
    let words: Vec<&str> = command.iter().map(String::as_str).collect();
    if let Some(found) = dumps(&words) {
        return Some(found);
    }
    let program = Path::new(command.first()?).file_name()?.to_string_lossy();
    if !SHELLS.contains(&program.as_ref()) {
        return None;
    }
    command[1..]
        .iter()
        .flat_map(|script| {
            script
                .split(|c: char| matches!(c, ';' | '|' | '&' | '(' | ')' | '`' | '\n' | '{' | '}'))
        })
        .find_map(|part| dumps(&part.split_whitespace().collect::<Vec<_>>()))
}

/// The file `<out>/<stem>.<ext>`. The stem may hold dots, so the
/// extension is appended, never swapped in. Output: the path.
fn file(out: &Path, stem: &str, ext: &str) -> PathBuf {
    out.join(format!("{stem}.{ext}"))
}

/// Builds the command that runs one listed test. Input: the test name.
/// Output: the program and its arguments.
type Runner<'a> = Box<dyn Fn(&str) -> Vec<String> + 'a>;

/// Records `command` as `<out>/<slug(name)>.cast`, renders the GIF and,
/// with ffmpeg, the MP4. When the recorder itself fails the command runs
/// once more without it, so a broken recorder never hides a test result;
/// the video is then missing from the index. Input: out dir, test name,
/// command. Output: the command's exit code.
pub fn record(out: &Path, name: &str, command: &[String]) -> Result<u8, String> {
    if let Some(dump) = env_dump(command) {
        return Err(format!(
            "record: {name} runs {dump}, which prints the environment; the recorder never records an environment dump"
        ));
    }
    std::fs::create_dir_all(out).map_err(|e| format!("record: {}: {e}", out.display()))?;
    let stem = slug(name);
    let cast = file(out, &stem, "cast");
    let status_file = file(out, &stem, "status");
    let _ = std::fs::remove_file(&status_file);
    let me = std::env::current_exe().map_err(|e| format!("record: own path: {e}"))?;
    let inner: Vec<String> = [
        me.to_string_lossy().into_owned(),
        "exit-code".into(),
        status_file.to_string_lossy().into_owned(),
        "--".into(),
    ]
    .into_iter()
    .chain(command.iter().cloned())
    .map(|a| quote(&a))
    .collect();
    let ran = Command::new("asciinema")
        .args(["rec", "--headless", "--overwrite", "--capture-env=TERM"])
        .args(["--window-size", WINDOW])
        .args(["--title", name, "--command", &inner.join(" ")])
        .arg(&cast)
        .status();
    let code = std::fs::read_to_string(&status_file)
        .ok()
        .and_then(|t| t.trim().parse::<u8>().ok());
    let (Ok(ran), Some(code)) = (ran, code) else {
        eprintln!("record: the recorder failed for {name}; running it unrecorded");
        let _ = std::fs::remove_file(&cast);
        return unrecorded(command);
    };
    if !ran.success() {
        eprintln!("record: asciinema exited {ran} for {name}; the test exited {code}");
    }
    match scanned(&cast) {
        Ok(()) => {
            if let Err(e) = render(out, &stem) {
                eprintln!("{e}");
            }
        }
        Err(e) => eprintln!("{e}; {name} gets no GIF or MP4 and the upload scan fails the job"),
    }
    Ok(code)
}

/// Scans a finished cast for the job's secrets and key patterns before
/// any frame is rendered from it. Input: the cast. Output: Ok when clean,
/// else every finding, named without the matched text.
fn scanned(cast: &Path) -> Result<(), String> {
    let rules = super::scan_secrets::rules_from_env()?;
    let bytes = std::fs::read(cast).map_err(|e| format!("record: {}: {e}", cast.display()))?;
    let findings = super::scan_secrets::scan_bytes(&rules, cast, &bytes);
    if findings.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = findings.iter().map(|f| format!("::error::{f}")).collect();
    Err(list.join("\n"))
}

/// Runs `command` with no recorder. Output: its exit code.
fn unrecorded(command: &[String]) -> Result<u8, String> {
    let [program, rest @ ..] = command else {
        return Err("record: empty command".into());
    };
    let status = Command::new(program)
        .args(rest)
        .status()
        .map_err(|e| format!("record: {program}: {e}"))?;
    Ok(status.code().map_or(1, |c| u8::try_from(c).unwrap_or(1)))
}

/// Renders `<stem>.cast` to a GIF with agg, then to an MP4 when ffmpeg is
/// on PATH. Input: out dir and stem. Output: Ok, or the failing tool.
fn render(out: &Path, stem: &str) -> Result<(), String> {
    let cast = file(out, stem, "cast");
    let gif = file(out, stem, "gif");
    let agg = Command::new("agg")
        .arg(&cast)
        .arg(&gif)
        .status()
        .map_err(|e| format!("record: agg: {e}"))?;
    if !agg.success() {
        return Err(format!("record: agg failed on {}", cast.display()));
    }
    let found = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|probe| probe.status.success());
    if !found {
        eprintln!("record: ffmpeg is not on PATH, {stem} gets a GIF and no MP4");
        return Ok(());
    }
    let made = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&gif)
        .args(["-movflags", "faststart", "-pix_fmt", "yuv420p"])
        .args(["-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2"])
        .arg(file(out, stem, "mp4"))
        .status()
        .map_err(|e| format!("record: ffmpeg: {e}"))?;
    if made.success() {
        Ok(())
    } else {
        Err(format!("record: ffmpeg failed on {}", gif.display()))
    }
}

/// Runs `exit-code <file> -- <command...>` inside the recording: runs the
/// command and writes its exit code to the file. Output: that code.
pub fn exit_code(args: &[String]) -> Result<u8, String> {
    let usage = "usage: exit-code <file> -- <command...>";
    let (head, command) = split(args, usage)?;
    let ([file], [program, rest @ ..]) = (head, command) else {
        return Err(usage.to_string());
    };
    let status = Command::new(program)
        .args(rest)
        .status()
        .map_err(|e| format!("exit-code: {program}: {e}"))?;
    let code = status.code().map_or(1, |c| u8::try_from(c).unwrap_or(1));
    std::fs::write(file, code.to_string()).map_err(|e| format!("exit-code: {file}: {e}"))?;
    Ok(code)
}

/// Runs `record-each`. Input: out dir, kind, `--`, the kind's args.
/// Output: 0 when every test passed, else 1.
pub fn each(args: &[String]) -> Result<u8, String> {
    let usage = "usage: record-each <out dir> cargo|pytest -- <args...>";
    let (head, rest) = split(args, usage)?;
    let [out, kind] = head else {
        return Err(usage.to_string());
    };
    let out = PathBuf::from(out);
    let (tests, runner): (Vec<String>, Runner<'_>) = match kind.as_str() {
        "cargo" => (cargo_tests(rest)?, Box::new(|t: &str| cargo_one(rest, t))),
        "pytest" => {
            let [python, file] = rest else {
                return Err("record-each pytest -- <python> <test file>".into());
            };
            let tests = pytest_tests(python, file)?;
            (tests, Box::new(move |t: &str| pytest_one(python, file, t)))
        }
        _ => return Err(usage.to_string()),
    };
    assert!(tests.len() <= MAX_TESTS, "test list is bounded");
    if tests.is_empty() {
        return Err("record-each: no tests listed".into());
    }
    let mut failed = Vec::new();
    for test in &tests {
        let name = test
            .rsplit("::")
            .next()
            .filter(|_| kind == "pytest")
            .unwrap_or(test);
        if record(&out, name, &runner(test))? != 0 {
            failed.push(test.clone());
        }
    }
    if failed.is_empty() {
        return Ok(0);
    }
    eprintln!(
        "record-each: {} failed: {}",
        failed.len(),
        failed.join(", ")
    );
    Ok(1)
}

/// Lists the tests a `cargo test <args>` target runs by default: every
/// listed test minus the ignored worker tests. Output: the names.
fn cargo_tests(args: &[String]) -> Result<Vec<String>, String> {
    let list = |ignored: bool| -> Result<Vec<String>, String> {
        let mut cmd = Command::new("cargo");
        cmd.arg("test")
            .args(args)
            .args(["--", "--list", "--format", "terse"]);
        if ignored {
            cmd.arg("--ignored");
        }
        let out = cmd
            .output()
            .map_err(|e| format!("record-each: cargo: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "record-each: cargo test --list failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.strip_suffix(": test"))
            .map(str::to_string)
            .collect())
    };
    let ignored = list(true)?;
    Ok(list(false)?
        .into_iter()
        .filter(|t| !ignored.contains(t))
        .collect())
}

/// The command that runs one cargo test alone. Output: its argv.
fn cargo_one(args: &[String], test: &str) -> Vec<String> {
    ["cargo".to_string(), "test".to_string()]
        .into_iter()
        .chain(args.iter().cloned())
        .chain([
            "--".into(),
            "--exact".into(),
            test.into(),
            "--nocapture".into(),
        ])
        .collect()
}

/// The command that runs one pytest node of `file` alone. `node` is the
/// id `--collect-only` printed, relative to pytest's rootdir, so the rerun
/// names `file` itself plus the id's `::` part and works from any folder.
/// Output: its argv.
fn pytest_one(python: &str, file: &str, node: &str) -> Vec<String> {
    let (_, test) = node
        .split_once("::")
        .expect("a collected pytest node id holds ::");
    let target = format!("{file}::{test}");
    assert!(target.starts_with(file), "the rerun names the given file");
    vec![python.into(), "-m".into(), "pytest".into(), target]
}

/// Lists the pytest node ids of one file. Output: the ids.
fn pytest_tests(python: &str, file: &str) -> Result<Vec<String>, String> {
    let out = Command::new(python)
        .args(["-m", "pytest", "--collect-only", "-q", file])
        .output()
        .map_err(|e| format!("record-each: pytest: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "record-each: pytest --collect-only failed: {}",
            String::from_utf8_lossy(&out.stdout)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("::"))
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_keeps_safe_characters_and_maps_the_rest() {
        assert_eq!(
            slug("spend::run_limit_stops_before_the_call"),
            "spend--run_limit_stops_before_the_call"
        );
        assert_eq!(
            slug("cargo xtask run-examples troupekit/kill_resume"),
            "cargo_xtask_run-examples_troupekit_kill_resume"
        );
        assert_eq!(
            slug("dev.troupekit.demo.e2e.KillResumeTest#android_stream_shows_deltas"),
            "dev.troupekit.demo.e2e.KillResumeTest_android_stream_shows_deltas"
        );
    }

    #[test]
    fn dotted_names_keep_their_own_file() {
        let out = Path::new("/r");
        assert_eq!(
            file(
                out,
                &slug("RealModelTest.kotlinAgentAnswersFromTheRealModel"),
                "cast"
            ),
            Path::new("/r/RealModelTest.kotlinAgentAnswersFromTheRealModel.cast")
        );
        assert_ne!(
            file(out, &slug("RealModelTest.a"), "cast"),
            file(out, &slug("RealModelTest.b"), "cast")
        );
    }

    #[test]
    fn env_dumps_are_found_and_test_runners_pass() {
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        for dump in [
            &["env"][..],
            &["/usr/bin/env", "-0"],
            &["printenv", "HOME"],
            &["bash", "-c", "cargo test; env"],
            &["sh", "-c", "set"],
            &["bash", "-c", "export -p | sort"],
            &["cat", "/proc/self/environ"],
        ] {
            assert!(env_dump(&argv(dump)).is_some(), "{dump:?}");
        }
        for runner in [
            &["cargo", "test", "-p", "troupekit-e2e"][..],
            &["env", "RUST_LOG=info", "cargo", "test"],
            &["bash", "-c", "set -euo pipefail; export X=1; cargo test"],
            &["sh", "-c", "set -e; cargo test"],
            &["./gradlew", "--no-daemon", ":troupekit:testDebugUnitTest"],
            &[
                "swift",
                "test",
                "--filter",
                "RealModelTests/testSwiftAgentAnswersFromTheRealModel",
            ],
        ] {
            assert_eq!(env_dump(&argv(runner)), None, "{runner:?}");
        }
    }

    #[test]
    fn record_refuses_an_env_dump_before_recording() {
        let dir = tempfile::tempdir().expect("temp dir");
        let refused = record(dir.path(), "dump", &["printenv".to_string()]);
        assert!(refused.is_err_and(|e| e.contains("environment dump")));
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 0);
    }

    #[test]
    fn quote_survives_a_single_quote() {
        assert_eq!(quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn pytest_one_reruns_the_node_by_the_absolute_file() {
        let file = "/w/crates/troupekit-py/tests/test_real_model.py";
        assert_eq!(
            pytest_one(
                "/t/py/bin/python",
                file,
                "tests/test_real_model.py::test_a[x::y]"
            ),
            [
                "/t/py/bin/python",
                "-m",
                "pytest",
                "/w/crates/troupekit-py/tests/test_real_model.py::test_a[x::y]"
            ]
        );
        assert_eq!(
            pytest_one("python", file, "test_real_model.py::Rows::test_b")[3],
            "/w/crates/troupekit-py/tests/test_real_model.py::Rows::test_b"
        );
    }

    #[test]
    fn cargo_one_runs_the_test_alone() {
        let args = vec!["-p".to_string(), "troupekit-e2e".to_string()];
        assert_eq!(
            cargo_one(&args, "spend::x"),
            [
                "cargo",
                "test",
                "-p",
                "troupekit-e2e",
                "--",
                "--exact",
                "spend::x",
                "--nocapture"
            ]
        );
    }
}
