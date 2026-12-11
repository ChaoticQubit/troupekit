//! `cargo xtask build-aar [--check] [--emulator]`: builds troupekit-ffi for
//! Android (arm64-v8a, plus x86_64 with --emulator) with the NDK in
//! $ANDROID_NDK_HOME, strips it into the Kotlin module's jniLibs, generates
//! the Kotlin bindings (with --check, fails when the committed file is
//! stale) and assembles the AAR with Gradle, printing its path.

use std::path::Path;
use std::process::Command;

use super::{cargo, code, fail, ndk_host, need_executable, need_file, repo_root, run};

const API: u32 = 26;
const MODULE: &str = "bindings/kotlin/troupekit";
const LIB: &str = "libtroupekit_ffi.so";

/// Runs the command. Input: optional --check and --emulator. Output: the
/// exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let mut check = false;
    let mut abis = vec!["arm64-v8a"];
    for arg in args {
        match arg.as_str() {
            "--check" => check = true,
            "--emulator" => abis = vec!["arm64-v8a", "x86_64"],
            _ => {
                return code(Err(fail(
                    2,
                    "usage: cargo xtask build-aar [--check] [--emulator]",
                )));
            }
        }
    }
    let Some(ndk) = std::env::var_os("ANDROID_NDK_HOME").filter(|v| !v.is_empty()) else {
        return code(Err(fail(
            2,
            "ANDROID_NDK_HOME: set ANDROID_NDK_HOME to the Android NDK",
        )));
    };
    code(build(&repo_root(), Path::new(&ndk), &abis, check))
}

/// The Rust target of an Android ABI. Input: the ABI. Output: the triple.
fn triple_of(abi: &str) -> &'static str {
    match abi {
        "arm64-v8a" => "aarch64-linux-android",
        "x86_64" => "x86_64-linux-android",
        other => panic!("unknown ABI {other}"),
    }
}

/// Builds the libraries, bindings and AAR. Input: the root, the NDK, the
/// ABIs and the check flag. Output: Ok, or the failing exit code.
fn build(root: &Path, ndk: &Path, abis: &[&str], check: bool) -> Result<(), u8> {
    assert!(!abis.is_empty());
    let bin = ndk
        .join("toolchains/llvm/prebuilt")
        .join(ndk_host())
        .join("bin");
    let strip = bin.join("llvm-strip");
    need_executable(&strip)?;
    let kotlin = format!("{MODULE}/src/main/kotlin");
    for abi in abis {
        let triple = triple_of(abi);
        let upper = triple.to_uppercase().replace('-', "_");
        let lower = triple.replace('-', "_");
        let clang = bin.join(format!("{triple}{API}-clang"));
        need_executable(&clang)?;
        run(cargo()
            .current_dir(root)
            .env(format!("CARGO_TARGET_{upper}_LINKER"), &clang)
            .env(format!("CC_{lower}"), &clang)
            .env(format!("AR_{lower}"), bin.join("llvm-ar"))
            .args([
                "build",
                "-p",
                "troupekit-ffi",
                "--release",
                "--locked",
                "--target",
                triple,
            ]))?;
        let jni = root.join(MODULE).join("src/main/jniLibs").join(abi);
        std::fs::create_dir_all(&jni).map_err(|e| fail(1, &format!("{}: {e}", jni.display())))?;
        let built = root.join("target").join(triple).join("release").join(LIB);
        std::fs::copy(&built, jni.join(LIB))
            .map_err(|e| fail(1, &format!("{}: {e}", built.display())))?;
        run(Command::new(&strip).arg(jni.join(LIB)))?;
    }
    let work = root.join("target/aar-bindings");
    let _ = std::fs::remove_dir_all(&work);
    let first = triple_of(abis[0]);
    run(cargo()
        .current_dir(root)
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
        .arg(format!("target/{first}/release/{LIB}"))
        .args(["--language", "kotlin", "--out-dir", "target/aar-bindings"]))?;
    let generated = work.join("dev/troupekit/troupekit_ffi.kt");
    need_file(&generated)?;
    let committed = root.join(&kotlin).join("dev/troupekit/troupekit_ffi.kt");
    if check {
        if std::fs::read(&generated).ok() != std::fs::read(&committed).ok() {
            return Err(fail(
                1,
                &format!(
                    "{kotlin}/dev/troupekit/troupekit_ffi.kt is stale: rerun cargo xtask build-aar"
                ),
            ));
        }
    } else {
        std::fs::create_dir_all(committed.parent().expect("file has a folder"))
            .and_then(|()| std::fs::copy(&generated, &committed).map(drop))
            .map_err(|e| fail(1, &format!("{}: {e}", committed.display())))?;
    }
    run(Command::new("./gradlew")
        .current_dir(root.join("bindings/kotlin"))
        .args(["--no-daemon", ":troupekit:assembleRelease"]))?;
    for path in find_aars(&root.join(MODULE).join("build/outputs/aar"))? {
        println!("{}", path.strip_prefix(root).unwrap_or(&path).display());
    }
    Ok(())
}

/// Lists the `.aar` files under `dir`. Input: the AAR output folder.
/// Output: the paths, or exit code 1 when the folder cannot be read.
fn find_aars(dir: &Path) -> Result<Vec<std::path::PathBuf>, u8> {
    let files = crate::walk::files(dir, &|_| false).map_err(|e| fail(1, &e))?;
    Ok(files
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "aar"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_aars_fails_on_an_unreadable_folder() {
        let missing = std::env::temp_dir().join("troupekit-278-no-such-aar-dir");
        assert_eq!(find_aars(&missing), Err(1));
    }
}
