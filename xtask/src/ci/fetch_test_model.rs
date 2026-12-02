//! `cargo xtask fetch-test-model [chat|embed]`: downloads the pinned GGUF
//! test model into $TROUPEKIT_MODEL_DIR (default ~/.cache/troupekit/models),
//! checks its SHA-256 and prints its path. Each run stages into its own
//! uniquely named file, so a failed run never touches another run's file.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::{code, fail, run, sha256};

/// One pinned model file.
struct Model {
    id: &'static str,
    bytes: u64,
    sha256: &'static str,
    url: &'static str,
}

const CHAT: Model = Model {
    id: "qwen3-0.6b-q4-k-m",
    bytes: 396_705_472,
    sha256: "ac2d97712095a558e31573f62f466a3f9d93990898b0ec79d7c974c1780d524a",
    url: "https://huggingface.co/unsloth/Qwen3-0.6B-GGUF/resolve/50968a4468ef4233ed78cd7c3de230dd1d61a56b/Qwen3-0.6B-Q4_K_M.gguf",
};

const EMBED: Model = Model {
    id: "all-minilm-l6-v2-q8-0",
    bytes: 25_008_064,
    sha256: "263215c3cadd6e16740741a7624ab4cbb6c8e777688bd5331ecfbf5681c2f8ed",
    url: "https://huggingface.co/second-state/All-MiniLM-L6-v2-Embedding-GGUF/resolve/544f204f2eaa2d71361ffc74d6df7170285b286a/all-MiniLM-L6-v2-Q8_0.gguf",
};

/// Runs the command. Input: "chat" (default) or "embed". Output: the exit
/// code; the model path goes to stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    let model = match args.first().map_or("chat", String::as_str) {
        "chat" => &CHAT,
        "embed" => &EMBED,
        other => {
            return code(Err(fail(
                2,
                &format!("fetch-test-model: unknown model {other}, want chat or embed"),
            )));
        }
    };
    let dir = match (
        std::env::var_os("TROUPEKIT_MODEL_DIR"),
        std::env::var_os("HOME"),
    ) {
        (Some(d), _) if !d.is_empty() => PathBuf::from(d),
        (_, Some(h)) if !h.is_empty() => PathBuf::from(h).join(".cache/troupekit/models"),
        _ => {
            return code(Err(fail(
                1,
                "fetch-test-model: set TROUPEKIT_MODEL_DIR or HOME",
            )));
        }
    };
    code(fetch(model, &dir, &curl, &sha256).map(|path| println!("{}", path.display())))
}

/// Downloads a URL with curl. Input: the URL, the output file and the size
/// cap. Output: Ok, or curl's exit code.
fn curl(url: &str, out: &Path, max: u64) -> Result<(), u8> {
    run(Command::new("curl")
        .args(["--proto", "=https", "--tlsv1.2", "-fsSL", "--max-filesize"])
        .arg(max.to_string())
        .arg("-o")
        .arg(out)
        .arg(url))
}

/// Fetches one model unless a good copy is cached. Input: the model, the
/// cache folder, a downloader and a hasher. Output: the model's path.
fn fetch(
    model: &Model,
    dir: &Path,
    download: &dyn Fn(&str, &Path, u64) -> Result<(), u8>,
    hash: &dyn Fn(&Path) -> Result<String, u8>,
) -> Result<PathBuf, u8> {
    let name = format!("{}-{}.gguf", model.id, model.sha256);
    let dest = dir.join(&name);
    if dest.is_file() && hash(&dest)? == model.sha256 {
        return Ok(dest);
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(dir)
        .map_err(|e| fail(1, &format!("fetch-test-model: {}: {e}", dir.display())))?;
    let part = tempfile::Builder::new()
        .prefix(&format!("{name}."))
        .rand_bytes(6)
        .tempfile_in(dir)
        .map_err(|e| fail(1, &format!("fetch-test-model: staging file: {e}")))?;
    download(model.url, part.path(), model.bytes)?;
    let got = hash(part.path())?;
    if got != model.sha256 {
        return Err(fail(
            1,
            &format!(
                "fetch-test-model: SHA-256 mismatch for {}: got {got}, want {}",
                model.url, model.sha256
            ),
        ));
    }
    part.persist(&dest).map_err(|e| {
        fail(
            1,
            &format!("fetch-test-model: publish {}: {e}", dest.display()),
        )
    })?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        n.sort();
        n
    }

    #[test]
    fn staging_never_touches_another_runs_file() {
        let work = tempfile::tempdir().unwrap();
        let models = work.path().join("models");
        std::fs::create_dir_all(&models).unwrap();
        let final_name = format!("{}-{}.gguf", CHAT.id, CHAT.sha256);
        let foreign = models.join(format!("{final_name}.part"));
        std::fs::write(&foreign, "another run in progress").unwrap();
        let hash = |p: &Path| -> Result<String, u8> {
            let body = std::fs::read_to_string(p).unwrap();
            Ok(if body == "good" {
                CHAT.sha256.to_string()
            } else {
                "0000".to_string()
            })
        };
        let body = |text: &'static str| {
            move |_: &str, out: &Path, _: u64| -> Result<(), u8> {
                std::fs::write(out, text).unwrap();
                Ok(())
            }
        };

        assert!(
            fetch(&CHAT, &models, &body("junk"), &hash).is_err(),
            "a digest mismatch must fail"
        );
        assert_eq!(
            std::fs::read_to_string(&foreign).unwrap(),
            "another run in progress"
        );
        assert_eq!(
            names(&models),
            [format!("{final_name}.part")],
            "a failed run left files or published"
        );

        let got = fetch(&CHAT, &models, &body("good"), &hash).expect("a good download must pass");
        assert_eq!(got, models.join(&final_name));
        assert_eq!(std::fs::read_to_string(&got).unwrap(), "good");
        assert_eq!(
            std::fs::read_to_string(&foreign).unwrap(),
            "another run in progress"
        );
        assert_eq!(
            names(&models),
            [final_name.clone(), format!("{final_name}.part")]
        );

        let cached = fetch(&CHAT, &models, &|_: &str, _: &Path, _: u64| Err(9), &hash);
        assert_eq!(
            cached,
            Ok(models.join(&final_name)),
            "a good cached copy is reused"
        );
    }
}
