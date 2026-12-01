//! `cargo xtask check-asserts`: fails when library code under
//! `crates/*/src` uses `debug_assert`, so every assertion also runs in
//! release builds. Items under `#[cfg(test)]` and the files of test-only
//! modules are skipped. Prints each match as path:line:text.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::{code, fail, repo_root};

const NEEDLE: &str = "debug_assert";

/// Runs the command. Input: no arguments. Output: 0, or 1 on any match.
pub fn main(_args: &[String]) -> Result<u8, String> {
    let hits = matches(&repo_root().join("crates"));
    for hit in &hits {
        println!("{hit}");
    }
    if !hits.is_empty() {
        return code(Err(fail(
            1,
            "library code must use assert!, not debug_assert!",
        )));
    }
    println!("asserts ok");
    Ok(0)
}

/// Every `debug_assert` line in the `src` folders under `crates`, outside
/// test code. Input: the crates folder. Output: "path:line:text" rows.
fn matches(crates: &Path) -> Vec<String> {
    let files: Vec<PathBuf> = WalkDir::new(crates)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs") && in_src(crates, p))
        .collect();
    let mut texts = Vec::with_capacity(files.len());
    let mut test_files = HashSet::new();
    for path in &files {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        test_files.extend(test_modules(path, &text));
        texts.push(text);
    }
    let mut hits = Vec::new();
    for (path, text) in files.iter().zip(&texts) {
        if test_files.contains(path) {
            continue;
        }
        for (n, line) in library_lines(text) {
            if line.contains(NEEDLE) {
                hits.push(format!("{}:{}:{line}", path.display(), n + 1));
            }
        }
    }
    hits
}

/// Whether `path` sits in a crate's `src` folder: crates/<name>/src/...
/// Input: the crates folder and a file under it. Output: true or false.
fn in_src(crates: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(crates) else {
        return false;
    };
    rel.components()
        .nth(1)
        .is_some_and(|c| c.as_os_str() == "src")
}

/// The files of modules a `#[cfg(test)] mod name;` line in `path` declares.
/// Input: the file and its text. Output: name.rs and name/mod.rs paths.
fn test_modules(path: &Path, text: &str) -> Vec<PathBuf> {
    let dir = path.parent().expect("a file has a folder");
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let base = if matches!(stem, "lib" | "main" | "mod") {
        dir.to_path_buf()
    } else {
        dir.join(stem)
    };
    let mut out = Vec::new();
    let mut gated = false;
    for line in text.lines() {
        let t = line.trim();
        if t == "#[cfg(test)]" {
            gated = true;
            continue;
        }
        if gated && t.starts_with("#[") {
            continue;
        }
        if gated {
            if let Some(name) = declared_module(t) {
                out.push(base.join(format!("{name}.rs")));
                out.push(base.join(name).join("mod.rs"));
            }
        }
        gated = false;
    }
    out
}

/// The name in a `mod name;` declaration with any visibility.
/// Input: a trimmed line. Output: the name, or None.
fn declared_module(line: &str) -> Option<&str> {
    let rest = line.strip_suffix(';')?;
    let at = rest.find("mod ")?;
    let (vis, name) = (&rest[..at], rest[at + 4..].trim());
    let plain = vis.is_empty() || vis.trim_end().starts_with("pub");
    (plain && !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_'))
        .then_some(name)
}

/// The lines of `text` outside items gated by `#[cfg(test)]`. A gated
/// item ends at its own line when that ends with `;`, else at the first
/// later line that is `}` at the item's indent, as rustfmt writes it.
/// Input: a file's text. Output: (zero-based index, line) pairs.
fn library_lines(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut gated = false;
    let mut skip_until: Option<String> = None;
    for (n, line) in text.lines().enumerate() {
        if let Some(end) = &skip_until {
            if line.trim_end() == end {
                skip_until = None;
            }
            continue;
        }
        let t = line.trim();
        if t == "#[cfg(test)]" {
            gated = true;
            continue;
        }
        if gated {
            if t.starts_with("#[") {
                continue;
            }
            gated = false;
            if !t.ends_with(';') {
                let indent = &line[..line.len() - line.trim_start().len()];
                skip_until = Some(format!("{indent}}}"));
            }
            continue;
        }
        out.push((n, line));
    }
    assert!(
        out.len() <= text.lines().count(),
        "kept lines come from the text"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_lines_skip_gated_items_only() {
        let text = "fn a() {\n    debug_assert!(true);\n}\n#[cfg(test)]\nfn helper() {\n    debug_assert!(true);\n}\nfn b() {\n    debug_assert_eq!(1, 1);\n}\n#[cfg(test)]\nmod tests {\n    fn t() {\n        debug_assert!(true);\n    }\n}\n";
        let hits: Vec<usize> = library_lines(text)
            .into_iter()
            .filter(|(_, l)| l.contains(NEEDLE))
            .map(|(n, _)| n + 1)
            .collect();
        assert_eq!(hits, [2, 9]);
    }

    #[test]
    fn finds_library_uses_and_skips_test_files_and_other_folders() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("kit/src");
        std::fs::create_dir_all(src.join("store")).unwrap();
        std::fs::create_dir_all(dir.path().join("kit/tests")).unwrap();
        std::fs::write(
            src.join("lib.rs"),
            "mod store;\n#[cfg(test)]\nmod lib_tests;\npub fn f() {\n    debug_assert!(true);\n}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("lib_tests.rs"),
            "fn t() { debug_assert!(true); }\n",
        )
        .unwrap();
        std::fs::write(
            src.join("store.rs"),
            "#[cfg(test)]\npub(crate) mod fake;\nfn g() {}\n",
        )
        .unwrap();
        std::fs::write(
            src.join("store/fake.rs"),
            "fn t() { debug_assert!(true); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("kit/tests/it.rs"),
            "fn t() { debug_assert!(true); }\n",
        )
        .unwrap();
        let hits = matches(dir.path());
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(
            hits[0].ends_with("lib.rs:5:    debug_assert!(true);"),
            "{hits:?}"
        );
    }

    #[test]
    fn the_workspace_has_no_debug_assert_in_library_code() {
        let hits = matches(&repo_root().join("crates"));
        assert!(hits.is_empty(), "{hits:?}");
    }
}
