//! `cargo xtask fetch-llama`: downloads the pinned llama.cpp source archive,
//! checks its SHA-256 and unpacks it to crates/troupekit-local/llama.cpp,
//! with a .troupekit-pin file so a second run is a no-op.

use std::process::Command;

use super::{code, fail, repo_root, run, sha256};

const TAG: &str = "v1.1.0";
const COMMIT: &str = "171527522610996f5f0acf12334e185156ca8f44";
const SHA256: &str = "00fe7d900aac2906edb7fee0a11c7255709f72c022ac1ba54a58984562eaf60c";

/// Runs the command. Input: no arguments. Output: the exit code.
pub fn main(_args: &[String]) -> Result<u8, String> {
    code(fetch())
}

/// Fetches and unpacks the pinned source unless it is already in place.
/// Output: Ok, or the failing step's exit code.
fn fetch() -> Result<(), u8> {
    let url = format!("https://github.com/ggml-org/llama.cpp/archive/{COMMIT}.tar.gz");
    let parent = repo_root().join("crates/troupekit-local");
    let dest = parent.join("llama.cpp");
    let pin = format!("{TAG} {COMMIT} {SHA256}");
    let pin_file = dest.join(".troupekit-pin");
    if std::fs::read_to_string(&pin_file).is_ok_and(|p| p.trim_end_matches('\n') == pin) {
        println!(
            "fetch-llama: llama.cpp {TAG} ({COMMIT}) already at {}",
            dest.display()
        );
        return Ok(());
    }
    let tmp = tempfile::Builder::new()
        .prefix(".fetch-llama.")
        .tempdir_in(&parent)
        .map_err(|e| fail(1, &format!("fetch-llama: temp dir: {e}")))?;
    let archive = tmp.path().join("src.tar.gz");
    run(Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "-fsSL",
            "--max-filesize",
            "104857600",
            "-o",
        ])
        .arg(&archive)
        .arg(&url))?;
    let got = sha256(&archive)?;
    if got != SHA256 {
        return Err(fail(
            1,
            &format!("fetch-llama: SHA-256 mismatch for {url}: got {got}, want {SHA256}"),
        ));
    }
    let out = tmp.path().join("out");
    std::fs::create_dir(&out).map_err(|e| fail(1, &format!("fetch-llama: {e}")))?;
    run(Command::new("tar")
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&out))?;
    let unpacked = out.join(format!("llama.cpp-{COMMIT}"));
    if !unpacked.join("include/llama.h").is_file() {
        return Err(fail(
            1,
            &format!("fetch-llama: {url} did not unpack to llama.cpp-{COMMIT}/"),
        ));
    }
    if dest.exists() {
        std::fs::remove_dir_all(&dest)
            .map_err(|e| fail(1, &format!("fetch-llama: remove {}: {e}", dest.display())))?;
    }
    std::fs::rename(&unpacked, &dest)
        .map_err(|e| fail(1, &format!("fetch-llama: move to {}: {e}", dest.display())))?;
    std::fs::write(&pin_file, format!("{pin}\n"))
        .map_err(|e| fail(1, &format!("fetch-llama: {e}")))?;
    println!(
        "fetch-llama: llama.cpp {TAG} ({COMMIT}) unpacked to {}",
        dest.display()
    );
    Ok(())
}
