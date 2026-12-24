//! `cargo xtask build-xcframework [--check]`: builds troupekit-ffi for iOS,
//! the iOS simulator and macOS, generates the Swift bindings (with --check,
//! fails when the committed file is stale) and packs the static libraries
//! into bindings/swift/TroupekitFFI.xcframework, printing its path.

use std::path::Path;
use std::process::Command;

use super::{cargo, code, fail, need_file, repo_root, run};

const TARGETS: [&str; 3] = [
    "aarch64-apple-ios",
    "aarch64-apple-ios-sim",
    "aarch64-apple-darwin",
];
const OUT: &str = "bindings/swift/TroupekitFFI.xcframework";
const SOURCES: &str = "bindings/swift/Sources/Troupekit";
const LIB: &str = "libtroupekit_ffi.a";
const DEPLOY: [(&str, &str); 2] = [
    ("IPHONEOS_DEPLOYMENT_TARGET", "16.0"),
    ("MACOSX_DEPLOYMENT_TARGET", "13.0"),
];

/// Runs the command. Input: optional --check. Output: the exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let mut check = false;
    for arg in args {
        match arg.as_str() {
            "--check" => check = true,
            _ => {
                return code(Err(fail(
                    2,
                    "usage: cargo xtask build-xcframework [--check]",
                )));
            }
        }
    }
    code(build(&repo_root(), check))
}

/// Moves a file. Input: from and to. Output: Ok, or exit 1.
fn rename(from: &Path, to: &Path) -> Result<(), u8> {
    std::fs::rename(from, to)
        .map_err(|e| fail(1, &format!("{} -> {}: {e}", from.display(), to.display())))
}

/// Builds the libraries, bindings and XCFramework. Input: the root and the
/// check flag. Output: Ok, or the failing exit code.
fn build(root: &Path, check: bool) -> Result<(), u8> {
    let package = std::fs::read_to_string(root.join("Package.swift")).unwrap_or_default();
    if !package.contains(".iOS(.v16), .macOS(.v13)") {
        return Err(fail(
            1,
            "Package.swift does not pin .iOS(.v16), .macOS(.v13)",
        ));
    }
    for target in TARGETS {
        run(cargo().current_dir(root).envs(DEPLOY).args([
            "build",
            "-p",
            "troupekit-ffi",
            "--release",
            "--locked",
            "--target",
            target,
        ]))?;
        run(Command::new("strip")
            .current_dir(root)
            .arg("-S")
            .arg(format!("target/{target}/release/{LIB}")))?;
    }
    let work = root.join("target/xcframework");
    let _ = std::fs::remove_dir_all(&work);
    for dir in ["headers", "swift"] {
        std::fs::create_dir_all(work.join(dir))
            .map_err(|e| fail(1, &format!("{}: {e}", work.display())))?;
    }
    run(cargo()
        .current_dir(root)
        .envs(DEPLOY)
        .args([
            "run",
            "-p",
            "troupekit-ffi",
            "--features",
            "bindgen",
            "--release",
            "--locked",
            "--bin",
            "uniffi-bindgen",
            "--",
        ])
        .args(["generate", "--library"])
        .arg(format!("target/aarch64-apple-darwin/release/{LIB}"))
        .args([
            "--language",
            "swift",
            "--out-dir",
            "target/xcframework/swift",
        ]))?;
    let swift = work.join("swift");
    need_file(&swift.join("Troupekit.swift"))?;
    need_file(&swift.join("troupekitFFI.h"))?;
    rename(
        &swift.join("troupekitFFI.h"),
        &work.join("headers/troupekitFFI.h"),
    )?;
    rename(
        &swift.join("troupekitFFI.modulemap"),
        &work.join("headers/module.modulemap"),
    )?;
    let committed = root.join(SOURCES).join("Troupekit.swift");
    if check {
        if std::fs::read(swift.join("Troupekit.swift")).ok() != std::fs::read(&committed).ok() {
            return Err(fail(
                1,
                &format!("{SOURCES}/Troupekit.swift is stale: rerun cargo xtask build-xcframework"),
            ));
        }
    } else {
        std::fs::copy(swift.join("Troupekit.swift"), &committed)
            .map_err(|e| fail(1, &format!("{}: {e}", committed.display())))?;
    }
    let _ = std::fs::remove_dir_all(root.join(OUT));
    let mut xcode = Command::new("xcodebuild");
    xcode
        .current_dir(root)
        .envs(DEPLOY)
        .arg("-create-xcframework");
    for target in TARGETS {
        xcode
            .arg("-library")
            .arg(format!("target/{target}/release/{LIB}"));
        xcode.arg("-headers").arg("target/xcframework/headers");
    }
    run(xcode.args(["-output", OUT]))?;
    let count = count_libraries(&root.join(OUT))?;
    if count != TARGETS.len() {
        return Err(fail(
            1,
            &format!("expected 3 static libraries in {OUT}, found {count}"),
        ));
    }
    println!("{OUT}");
    Ok(())
}

/// Counts the static libraries under `dir`. Input: the xcframework
/// folder. Output: the count, or exit code 1 when the folder cannot be read.
fn count_libraries(dir: &Path) -> Result<usize, u8> {
    let files = crate::walk::files(dir, &|_| false).map_err(|e| fail(1, &e))?;
    Ok(files
        .iter()
        .filter(|p| p.file_name().is_some_and(|n| n == LIB))
        .count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_libraries_fails_on_an_unreadable_folder() {
        let missing = std::env::temp_dir().join("troupekit-278-no-such-xcframework-dir");
        assert_eq!(count_libraries(&missing), Err(1));
    }
}
