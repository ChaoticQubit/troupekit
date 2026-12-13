//! Repository and CI commands, ported from the former scripts/*.sh files.
//! Each command returns its exit code; a failed step prints its own message
//! and returns the code the shell script exited with.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

#[cfg(test)]
mod binding_guard;
pub mod build_aar;
pub mod build_wheel;
pub mod build_xcframework;
pub mod changed_crates;
pub mod check_asserts;
pub mod check_boundary;
pub mod check_commits;
pub mod check_dev_deps;
pub mod check_leaks;
pub mod check_tag_order;
pub mod code_changed;
pub mod dep_budget;
pub mod e2e_ledger;
pub mod fetch_llama;
pub mod fetch_test_model;
pub mod kiri;
pub mod no_warnings;
pub mod publish_crates;
pub mod record;
pub mod record_device;
pub mod recordings_index;
pub mod release_push;
pub mod release_update;
pub mod run_examples;
pub mod scan_secrets;
pub mod size_report;

pub const USAGE: &str = "repository and CI commands:
  changed-crates [base]             -p flags for crates changed since base
  check-asserts                     no debug_assert in library code
  code-changed <base>               true unless only docs changed since base
  check-boundary                    no reference to the host app
  check-commits <base> <head>       Conventional Commits, no tool credit
  check-dev-deps [dir]              versioned path dev-deps, publish phases
  check-leaks [dir]                 no internal agent files tracked
  check-tag-order <tag>             every earlier version's tag is an ancestor
  dep-budget [--record]             external packages the published crates use
  fetch-llama                       pinned llama.cpp source
  fetch-test-model [chat|embed]     pinned test model, prints its path
  no-warnings <command> [args...]   runs a command, fails on warning: lines
  release-update <release/0.x>      release-plz update on a new branch
  release-push <bundle> <branch> <base-sha>   pushes a checked bundle
  publish-crates <version>          release-plz release within the crates.io limit
  run-examples [--check]            runs every example in the table
  e2e-ledger                        e2e spend ledger total (feature ledger)
  kiri <command> [args...]          runs a command in the test container
  record <out> <name> -- <cmd...>   one test in a terminal recording
  record-each <out> cargo|pytest -- <args...>   each test in its own recording
  record-device <out> ios <udid>|android <adb> <test...>   each device test on screen video
  recordings-index <claims> <videos> <out.json> <results...>   video to test to claim index
  scan-secrets <path...>            no secret value or key pattern in files to upload
  build-aar [--check] [--emulator]  Android AAR
  build-xcframework [--check]       Swift XCFramework
  build-wheel [out dir]             Python abi3 wheel
  size-report [--dry-run] [--label=quiet|loaded]   stripped library sizes";

/// Dispatches one repository command. Input: the command name and its
/// arguments. Output: None for an unknown name, else the command's result.
pub fn main(cmd: &str, args: &[String]) -> Option<Result<u8, String>> {
    let result = match cmd {
        "changed-crates" => changed_crates::main(args),
        "check-asserts" => check_asserts::main(args),
        "code-changed" => code_changed::main(args),
        "check-boundary" => check_boundary::main(args),
        "check-commits" => check_commits::main(args),
        "check-dev-deps" => check_dev_deps::main(args),
        "check-leaks" => check_leaks::main(args),
        "check-tag-order" => check_tag_order::main(args),
        "dep-budget" => dep_budget::main(args),
        "fetch-llama" => fetch_llama::main(args),
        "fetch-test-model" => fetch_test_model::main(args),
        "no-warnings" => no_warnings::main(args),
        "release-update" => release_update::main(args),
        "release-push" => release_push::main(args),
        "publish-crates" => publish_crates::main(args),
        "run-examples" => run_examples::main(args),
        "e2e-ledger" => e2e_ledger::main(args),
        "kiri" => kiri::main(args),
        "record" => record::main(args),
        "record-each" => record::each(args),
        "record-device" => record_device::main(args),
        "exit-code" => record::exit_code(args),
        "recordings-index" => recordings_index::main(args),
        "scan-secrets" => scan_secrets::main(args),
        "build-aar" => build_aar::main(args),
        "build-xcframework" => build_xcframework::main(args),
        "build-wheel" => build_wheel::main(args),
        "size-report" => size_report::main(args),
        _ => return None,
    };
    Some(result)
}

/// Turns a step result into an exit code. Input: Ok or the failing code.
/// Output: 0 or that code, for `main` to exit with.
pub(crate) fn code(result: Result<(), u8>) -> Result<u8, String> {
    Ok(result.err().unwrap_or(0))
}

/// Prints a message to stderr. Input: the code and message. Output: the
/// code, so a caller can write `return Err(fail(1, "..."))`.
pub(crate) fn fail(code: u8, message: &str) -> u8 {
    assert!(code != 0, "a failure exits non-zero");
    eprintln!("{message}");
    code
}

/// The exit code a POSIX shell reports for a finished child. Input: its
/// status. Output: its code, 128 + signal for a killed child, 1 otherwise.
pub(crate) fn status_code(status: ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return u8::try_from(code & 0xff).unwrap_or(1);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return u8::try_from((128 + signal) & 0xff).unwrap_or(1);
        }
    }
    1
}

/// Names a command for an error message. Input: the command. Output: its
/// program name.
fn program(cmd: &Command) -> String {
    cmd.get_program().to_string_lossy().into_owned()
}

/// Runs a command with stdout captured and stderr shown. Input: the
/// command. Output: its stdout bytes, or its exit code (127 if it is
/// missing) after a failure.
pub(crate) fn capture_bytes(cmd: &mut Command) -> Result<Vec<u8>, u8> {
    cmd.stdin(Stdio::null()).stderr(Stdio::inherit());
    let out = cmd
        .output()
        .map_err(|e| fail(127, &format!("{}: {e}", program(cmd))))?;
    if !out.status.success() {
        return Err(status_code(out.status));
    }
    Ok(out.stdout)
}

/// Same as `capture_bytes`, as text. Input: the command. Output: its stdout
/// with one trailing newline removed, like shell `$(...)`.
pub(crate) fn capture(cmd: &mut Command) -> Result<String, u8> {
    let bytes = capture_bytes(cmd)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.trim_end_matches('\n').to_string())
}

/// Runs a command with the terminal's stdin, stdout and stderr. Input: the
/// command. Output: Ok, or its exit code (127 if it is missing).
pub(crate) fn run(cmd: &mut Command) -> Result<(), u8> {
    let status = cmd
        .status()
        .map_err(|e| fail(127, &format!("{}: {e}", program(cmd))))?;
    if status.success() {
        Ok(())
    } else {
        Err(status_code(status))
    }
}

/// Runs a command for its exit status alone, all output dropped. Input:
/// the command. Output: true when it exits 0.
pub(crate) fn quiet_ok(cmd: &mut Command) -> bool {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A git command run in a directory. Input: the directory and arguments.
/// Output: the command, ready to run.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    cmd
}

/// The cargo that runs this command, or cargo on PATH. Output: a command.
pub(crate) fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

/// The repository root: the parent of the xtask crate. Output: its path.
pub(crate) fn repo_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits inside the repository")
        .to_path_buf();
    assert!(
        root.join("Cargo.toml").is_file(),
        "root holds the workspace"
    );
    root
}

/// The SHA-256 of a file, from sha256sum or else shasum -a 256 as the
/// shell scripts did. Input: the file. Output: the lowercase hex digest.
pub(crate) fn sha256(path: &Path) -> Result<String, u8> {
    let mut cmd = Command::new("sha256sum");
    cmd.arg(path);
    let text = match cmd.stdin(Stdio::null()).stderr(Stdio::inherit()).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        Ok(out) => return Err(status_code(out.status)),
        Err(_) => capture(Command::new("shasum").args(["-a", "256"]).arg(path))?,
    };
    let digest = text.split(' ').next().unwrap_or("").trim().to_string();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(fail(
            1,
            &format!("no SHA-256 for {}: {text}", path.display()),
        ));
    }
    Ok(digest)
}

/// Whether a path is an executable file, like shell `test -x`. Input: the
/// path. Output: true when it is a file with an execute bit.
pub(crate) fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Requires an executable file. Input: the path. Output: Ok, or exit 1
/// with a message naming it.
pub(crate) fn need_executable(path: &Path) -> Result<(), u8> {
    if executable(path) {
        Ok(())
    } else {
        Err(fail(
            1,
            &format!("not an executable file: {}", path.display()),
        ))
    }
}

/// Requires a file. Input: the path. Output: Ok, or exit 1 naming it.
pub(crate) fn need_file(path: &Path) -> Result<(), u8> {
    if path.is_file() {
        Ok(())
    } else {
        Err(fail(1, &format!("missing file: {}", path.display())))
    }
}

/// Whether a changed path is one a release commit may touch. Input: a
/// repository-relative path. Output: true for Cargo.lock, CHANGELOG.md and
/// any Cargo.toml.
pub(crate) fn release_file(path: &str) -> bool {
    path == "Cargo.lock"
        || path == "CHANGELOG.md"
        || path == "Cargo.toml"
        || path
            .strip_suffix("/Cargo.toml")
            .is_some_and(|p| !p.is_empty())
}

/// The NDK prebuilt host folder name. Output: "linux-x86_64" or
/// "darwin-x86_64", matching `uname -s | tr A-Z a-z`-x86_64.
pub(crate) fn ndk_host() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{os}-x86_64")
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;
    use std::process::Command;

    /// Runs git in a test repository and panics on failure. Input: the
    /// directory and arguments. Output: trimmed stdout.
    pub fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Writes an executable shell script. Input: its path and body.
    #[cfg(unix)]
    pub fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).expect("write script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_files_are_manifests_lock_and_changelog() {
        for ok in [
            "Cargo.lock",
            "CHANGELOG.md",
            "Cargo.toml",
            "crates/a/Cargo.toml",
        ] {
            assert!(release_file(ok), "{ok}");
        }
        for bad in [
            "build.rs",
            "src/lib.rs",
            "/Cargo.toml",
            "Cargo.toml.bak",
            "x/CHANGELOG.md",
        ] {
            assert!(!release_file(bad), "{bad}");
        }
    }
}
