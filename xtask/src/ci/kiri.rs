//! `cargo xtask kiri <command> [args...]`: runs a command in the test
//! container built from Dockerfile.test (tagged by the file's hash, built
//! once), with the repository at /src, a shared cargo registry volume and a
//! per-checkout target volume, at three build jobs.

use std::process::{Command, Stdio};

use super::{code, quiet_ok, repo_root, run, sha256};

/// Runs the command. Input: the command for the container. Output: the
/// container's exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    code(kiri(args))
}

/// Builds the image if needed and runs the command in it. Input: the
/// command line. Output: Ok, or the failing exit code.
fn kiri(args: &[String]) -> Result<(), u8> {
    let root = repo_root();
    let base = root.file_name().unwrap_or_default().to_string_lossy();
    let target = format!("troupekit-target-{base}");
    let dockerfile = root.join("Dockerfile.test");
    let digest = sha256(&dockerfile)?;
    let tag = format!("troupekit-test:{}", &digest[..12]);
    if !quiet_ok(Command::new("kiri").args(["image", "inspect", &tag])) {
        run(Command::new("kiri")
            .args(["build", "-q", "-f"])
            .arg(&dockerfile)
            .args(["-t", &tag])
            .arg(&root)
            .stdout(Stdio::null()))?;
    }
    let mut cmd = Command::new("kiri");
    cmd.args(["run", "--rm", "-e", "CARGO_BUILD_JOBS=3", "-v"])
        .arg(format!("{}:/src", root.display()))
        .args([
            "-v",
            "troupekit-cargo-registry:/usr/local/cargo/registry",
            "-v",
        ])
        .arg(format!("{target}:/target"))
        .arg(&tag)
        .args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        Err(super::fail(127, &format!("kiri: {e}")))
    }
    #[cfg(not(unix))]
    run(&mut cmd)
}
