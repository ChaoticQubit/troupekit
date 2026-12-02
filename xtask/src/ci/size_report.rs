//! `cargo xtask size-report [--dry-run] [--label=quiet|loaded]`: builds
//! troupekit-ffi for iOS and Android in three feature rows (default, sqlite,
//! sqlite and llama), strips each library and prints a Markdown table of
//! stripped bytes and build seconds. --dry-run prints the six build lines.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use super::{cargo, code, fail, ndk_host, repo_root, run};

const ROWS: [(&str, &[&str]); 3] = [
    ("a", &[]),
    ("b", &["--no-default-features", "--features", "sqlite"]),
    (
        "c",
        &["--no-default-features", "--features", "sqlite,llama"],
    ),
];
const TARGETS: [&str; 2] = ["aarch64-apple-ios", "aarch64-linux-android"];

/// Runs the command. Input: optional --dry-run and --label=. Output: the
/// exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let mut dry = false;
    let mut label = std::env::var("SIZE_LABEL").unwrap_or_else(|_| "unlabelled".into());
    for arg in args {
        if arg == "--dry-run" {
            dry = true;
        } else if let Some(l) = arg.strip_prefix("--label=") {
            label = l.to_string();
        } else {
            return code(Err(fail(
                2,
                "usage: cargo xtask size-report [--dry-run] [--label=quiet|loaded]",
            )));
        }
    }
    code(report(&repo_root(), dry, &label))
}

/// The library file a target builds. Input: the target.
fn artifact(target: &str) -> &'static str {
    match target {
        "aarch64-apple-ios" => "libtroupekit_ffi.a",
        "aarch64-linux-android" => "libtroupekit_ffi.so",
        other => panic!("unknown target {other}"),
    }
}

/// Strips a library copy. Input: the target and file. Output: Ok, or the
/// exit code.
fn strip(target: &str, file: &Path) -> Result<(), u8> {
    if target == "aarch64-apple-ios" {
        return run(Command::new("xcrun").args(["strip", "-S"]).arg(file));
    }
    let Some(ndk) = std::env::var_os("ANDROID_NDK_HOME").filter(|v| !v.is_empty()) else {
        return Err(fail(2, "ANDROID_NDK_HOME: ANDROID_NDK_HOME unset"));
    };
    let tool = Path::new(&ndk)
        .join("toolchains/llvm/prebuilt")
        .join(ndk_host())
        .join("bin/llvm-strip");
    run(Command::new(tool).arg(file))
}

/// Builds every row and prints the table. Input: the root, the dry-run
/// flag and the condition label. Output: Ok, or the failing exit code.
fn report(root: &Path, dry: bool, label: &str) -> Result<(), u8> {
    let package = std::fs::read_to_string(root.join("Package.swift")).unwrap_or_default();
    if !package.contains(".iOS(.v16)") {
        return Err(fail(1, "Package.swift does not pin .iOS(.v16)"));
    }
    let ffi =
        std::fs::read_to_string(root.join("crates/troupekit-ffi/Cargo.toml")).unwrap_or_default();
    let has_llama = ffi.lines().any(|l| l.starts_with("llama"));
    let mut builds = 0;
    println!("| Target | Row | Stripped bytes | Build seconds | Condition |");
    println!("|---|---|---|---|---|");
    for target in TARGETS {
        for (name, flags) in ROWS {
            let dir = format!("target/size/{target}-{name}");
            let mut words = vec![
                "build",
                "-p",
                "troupekit-ffi",
                "--release",
                "--locked",
                "--target",
                target,
            ];
            words.extend(flags);
            builds += 1;
            if dry {
                println!(
                    "build {target} {name}: CARGO_TARGET_DIR={dir} cargo {} {}",
                    words[..7].join(" "),
                    flags.join(" ")
                );
                continue;
            }
            if name == "c" && !has_llama {
                println!(
                    "| {target} | ({name}) | missing: feature llama not in troupekit-ffi (0.3) | | {label} |"
                );
                continue;
            }
            if target == "aarch64-linux-android"
                && std::env::var_os("CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER")
                    .is_none_or(|v| v.is_empty())
            {
                return Err(fail(
                    2,
                    "set CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER to the NDK clang (API 26) first",
                ));
            }
            let start = Instant::now();
            run(cargo()
                .current_dir(root)
                .env("IPHONEOS_DEPLOYMENT_TARGET", "16.0")
                .env("RUSTC_WRAPPER", "")
                .env("CARGO_TARGET_DIR", &dir)
                .args(&words))?;
            let seconds = start.elapsed().as_secs();
            let file = root
                .join(&dir)
                .join(target)
                .join("release")
                .join(artifact(target));
            let stripped = file.with_extension(format!(
                "{}.stripped",
                file.extension().unwrap_or_default().to_string_lossy()
            ));
            std::fs::copy(&file, &stripped)
                .map_err(|e| fail(1, &format!("{}: {e}", file.display())))?;
            strip(target, &stripped)?;
            let bytes = std::fs::metadata(&stripped).map(|m| m.len()).unwrap_or(0);
            println!("| {target} | ({name}) | {bytes} | {seconds} | {label} |");
        }
    }
    if builds != 6 {
        return Err(fail(
            1,
            &format!("size-report covered {builds} builds, expected 6"),
        ));
    }
    Ok(())
}
