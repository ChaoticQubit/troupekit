//! `cargo xtask build-wheel [out dir]`: builds the troupekit abi3 wheel with
//! a pinned maturin in a throwaway virtualenv ($PYTHON, default python3,
//! 3.11 or newer; $WHEEL_COMPAT passes --compatibility) and copies the one
//! wheel into the out dir (default dist), printing its path.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{capture, code, fail, repo_root, run};

const MATURIN: &str = "1.16.0";

/// Runs the command. Input: the optional out dir. Output: the exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let out = PathBuf::from(args.first().map_or("dist", String::as_str));
    let python = std::env::var("PYTHON").unwrap_or_else(|_| "python3".into());
    let compat = std::env::var("WHEEL_COMPAT").unwrap_or_default();
    code(build(&out, &python, &compat))
}

/// Whether a file name matches `troupekit-*-abi3-*.whl`. Input: the name.
fn abi3_wheel(name: &str) -> bool {
    let Some(middle) = name
        .strip_prefix("troupekit-")
        .and_then(|n| n.strip_suffix(".whl"))
    else {
        return false;
    };
    middle.contains("-abi3-")
}

/// Builds and copies the wheel. Input: the out dir, the Python and the
/// compatibility tag. Output: Ok, or the failing exit code.
fn build(out: &Path, python: &str, compat: &str) -> Result<(), u8> {
    let new_enough = Command::new(python)
        .args([
            "-c",
            "import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)",
        ])
        .status()
        .is_ok_and(|s| s.success());
    if !new_enough {
        let version = capture(Command::new(python).arg("--version")).unwrap_or_default();
        return Err(fail(
            2,
            &format!("build-wheel needs Python 3.11 or newer, got {version}"),
        ));
    }
    let work = tempfile::tempdir().map_err(|e| fail(1, &format!("temp dir: {e}")))?;
    let venv = work.path().join("build-venv");
    let built = work.path().join("wheel");
    run(Command::new(python).args(["-m", "venv"]).arg(&venv))?;
    let unix = venv.join("bin/python");
    let vpy = if super::executable(&unix) {
        unix
    } else {
        venv.join("Scripts/python.exe")
    };
    run(Command::new(&vpy).args([
        "-m",
        "pip",
        "install",
        "--quiet",
        &format!("maturin=={MATURIN}"),
    ]))?;
    let mut maturin = Command::new(&vpy);
    maturin
        .current_dir(repo_root())
        .args(["-m", "maturin", "build", "--release", "--strip", "--locked"])
        .args([
            "--manifest-path",
            "crates/troupekit-py/Cargo.toml",
            "--interpreter",
        ])
        .arg(&vpy)
        .arg("--out")
        .arg(&built);
    if !compat.is_empty() {
        maturin.args(["--compatibility", compat]);
    }
    run(&mut maturin)?;
    let wheels: Vec<PathBuf> = std::fs::read_dir(&built)
        .map(|d| {
            d.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| abi3_wheel(&n.to_string_lossy()))
                })
                .collect()
        })
        .unwrap_or_default();
    let [wheel] = &wheels[..] else {
        return Err(fail(
            1,
            &format!(
                "expected exactly one abi3 wheel from this build, found {}",
                wheels.len()
            ),
        ));
    };
    std::fs::create_dir_all(out).map_err(|e| fail(1, &format!("{}: {e}", out.display())))?;
    let dest = out.join(wheel.file_name().expect("wheel has a name"));
    std::fs::copy(wheel, &dest).map_err(|e| fail(1, &format!("{}: {e}", dest.display())))?;
    println!("{}", dest.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_name_matches_the_glob() {
        assert!(abi3_wheel(
            "troupekit-0.4.0-cp311-abi3-manylinux_2_17_x86_64.whl"
        ));
        assert!(abi3_wheel("troupekit--abi3-.whl"));
        assert!(!abi3_wheel("troupekit-0.4.0-cp311-cp311-linux_x86_64.whl"));
        assert!(!abi3_wheel("troupekit-abi3-.whl"));
        assert!(!abi3_wheel("other-0.4.0-cp311-abi3-any.whl"));
        assert!(!abi3_wheel("troupekit-0.4.0-cp311-abi3-any.tar.gz"));
    }
}
