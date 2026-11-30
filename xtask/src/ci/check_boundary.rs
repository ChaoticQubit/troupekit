//! `cargo xtask check-boundary`: fails when any text file in the repository
//! (target and .git folders skipped) names the host app, case-insensitive.
//! Prints each match as path:line:text, like `grep -rniI`.

use std::path::Path;

use walkdir::WalkDir;

use super::{code, fail, repo_root};

/// The host app's name, built from pieces so this file does not match it.
fn needle() -> String {
    ["a", "r", "o", "h"].concat()
}

/// Runs the command. Input: no arguments. Output: 0, or 1 on any match.
pub fn main(_args: &[String]) -> Result<u8, String> {
    let hits = matches(&repo_root(), &needle());
    for hit in &hits {
        println!("{hit}");
    }
    if !hits.is_empty() {
        return code(Err(fail(1, "troupekit must not reference its host app")));
    }
    println!("boundary ok");
    Ok(0)
}

/// Every line under `root` holding `needle`, ignoring ASCII case. Input:
/// the folder and a lowercase needle. Output: "path:line:text" rows.
fn matches(root: &Path, needle: &str) -> Vec<String> {
    assert!(!needle.is_empty() && needle == needle.to_ascii_lowercase());
    let walk = WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            !(e.file_type().is_dir()
                && e.depth() > 0
                && matches!(e.file_name().to_str(), Some("target" | ".git")))
        });
    let mut hits = Vec::new();
    for entry in walk.filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        if bytes.iter().take(32 * 1024).any(|&b| b == 0) {
            continue;
        }
        for (n, line) in bytes.split(|&b| b == b'\n').enumerate() {
            let lower = line.to_ascii_lowercase();
            if lower.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                let text = String::from_utf8_lossy(line);
                hits.push(format!("{}:{}:{text}", entry.path().display(), n + 1));
            }
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_any_case_and_skips_target_git_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        let name = needle();
        let upper = name.to_ascii_uppercase();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join("src/a.rs"),
            format!("ok\nuses {upper} here\n"),
        )
        .unwrap();
        std::fs::write(dir.path().join("target/b.rs"), &name).unwrap();
        std::fs::write(dir.path().join(".git/c"), &name).unwrap();
        std::fs::write(dir.path().join("src/d.bin"), format!("\0{name}")).unwrap();
        let hits = matches(dir.path(), &name);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(
            hits[0].ends_with(&format!("a.rs:2:uses {upper} here")),
            "{hits:?}"
        );
    }
}
