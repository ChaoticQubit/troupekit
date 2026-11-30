//! `cargo xtask check-leaks [dir]`: fails when the repository at `dir`
//! (default ".") tracks an internal agent file: CLAUDE.md, AGENTS.md, a
//! .claude/ folder, docs/ or graphify-out/. Reads `git ls-files -z`, so a
//! non-ASCII path is matched as written, not as git's quoted form.

use std::path::Path;
use std::sync::LazyLock;

use regex::bytes::Regex;

use super::{capture_bytes, code, fail, git};

static LEAK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|/)(claude|agents)\.md$|(^|/)\.claude/|^docs/|^graphify-out/")
        .expect("leak pattern")
});

/// Runs the command. Input: the optional repository folder. Output: 0, 1
/// on a tracked internal file, or git's exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let dir = Path::new(args.first().map_or(".", String::as_str));
    code(check(dir).and_then(|leaks| {
        if leaks.is_empty() {
            println!("leaks ok");
            return Ok(());
        }
        Err(fail(
            1,
            &format!(
                "internal agent files are tracked; untrack them and keep them in .gitignore:\n{}",
                leaks.join("\n")
            ),
        ))
    }))
}

/// The tracked internal files. Input: the repository folder. Output: their
/// paths, or git's exit code when git fails.
fn check(dir: &Path) -> Result<Vec<String>, u8> {
    let list = capture_bytes(&mut git(dir, &["ls-files", "-z"]))?;
    Ok(list
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty() && LEAK.is_match(p))
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::repo_root;
    use super::super::testing::git as tgit;
    use super::*;

    fn repo(root: &Path, name: &str, paths: &[&str]) -> std::path::PathBuf {
        let dir = root.join(name);
        tgit(root, &["init", "-q", name]);
        for path in paths {
            let file = dir.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "x\n").unwrap();
            tgit(&dir, &["add", "-f", path]);
        }
        dir
    }

    #[test]
    fn clean_tree_passes() {
        let work = tempfile::tempdir().unwrap();
        let clean = repo(
            work.path(),
            "clean",
            &[
                "README.md",
                "crates/troupekit/examples/support/docs/account-delete.md",
                "crates/troupekit-graph/src/patterns/handoff.rs",
                "crates/troupekit-context/tests/fixtures/load/notes.txt",
                "website/docs/intro.md",
                "xtask/src/claude-free.rs",
            ],
        );
        assert_eq!(check(&clean), Ok(vec![]));
    }

    #[test]
    fn every_leak_fails_and_is_named() {
        let work = tempfile::tempdir().unwrap();
        let leaks = [
            ".claude/settings.json",
            "CLAUDE.md",
            "AGENTS.md",
            "crates/troupekit-core/CLAUDE.md",
            "crates/troupekit-core/.claude/settings.local.json",
            "docs/agent-decisions.md",
            "docs/tasks/oss/brief-oss-01.md",
            "graphify-out/graph.json",
            "crates/x/Claude.md",
            "docs/\u{65e5}\u{672c}.md",
        ];
        for (n, leak) in leaks.iter().enumerate() {
            let dir = repo(work.path(), &format!("leak{n}"), &["README.md", leak]);
            assert_eq!(
                check(&dir),
                Ok(vec![leak.to_string()]),
                "leak passed: {leak}"
            );
        }
    }

    #[test]
    fn git_failure_fails() {
        let work = tempfile::tempdir().unwrap();
        assert!(
            check(&work.path().join("no-such-repo")).is_err(),
            "a git failure passed"
        );
    }

    #[test]
    fn this_repository_tracks_no_internal_file() {
        assert_eq!(check(&repo_root()), Ok(vec![]));
    }
}
