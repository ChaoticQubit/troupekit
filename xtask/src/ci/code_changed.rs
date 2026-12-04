//! `cargo xtask code-changed <base>`: prints `true` when a file outside the
//! docs-only set changed since the merge base with `base`, else `false`.
//! The docs-only set is `website/` and Markdown files at the repository
//! root. CI uses it to let heavy jobs end at once on docs-only PRs.

use std::path::Path;

use super::{capture, code, fail, git};

/// Folder whose files never change a build or a test.
const DOCS_DIR: &str = "website/";

/// Runs the command. Input: the base ref. Output: the exit code; the
/// answer goes to stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    let Some(base) = args.first() else {
        return code(Err(fail(2, "usage: cargo xtask code-changed <base>")));
    };
    code(changed_paths(Path::new("."), base).map(|paths| println!("{}", needs_code(&paths))))
}

/// The files changed since the merge base with `base`, with rename
/// detection off so a moved file lists both its old and new path. Input:
/// the repository directory and the base ref. Output: the paths.
fn changed_paths(dir: &Path, base: &str) -> Result<Vec<String>, u8> {
    let from = capture(&mut git(dir, &["merge-base", base, "HEAD"]))?;
    let diff = capture(&mut git(
        dir,
        &["diff", "--name-only", "--no-renames", from.trim(), "HEAD"],
    ))?;
    Ok(diff
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Whether the heavy jobs must run. Input: the changed paths. Output:
/// false only when there is at least one path and every path is docs-only,
/// so an empty or unreadable diff runs everything.
fn needs_code(paths: &[String]) -> bool {
    paths.is_empty() || paths.iter().any(|p| !docs_only(p))
}

/// Whether one path is docs-only: under `website/`, or a Markdown file at
/// the repository root. Markdown under `crates/` is test data and counts
/// as code. Input: a repository-relative path.
fn docs_only(path: &str) -> bool {
    let root_markdown = !path.contains('/') && path.ends_with(".md");
    path.starts_with(DOCS_DIR) || root_markdown
}

#[cfg(test)]
mod tests {
    use super::super::testing::git as tgit;
    use super::*;

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| (*p).to_string()).collect()
    }

    #[test]
    fn docs_only_changes_skip_the_heavy_jobs() {
        assert!(!needs_code(&paths(&["CHANGELOG.md"])));
        assert!(!needs_code(&paths(&[
            "website/content/course/index.md",
            "README.md"
        ])));
    }

    #[test]
    fn any_code_or_workflow_change_runs_everything() {
        assert!(needs_code(&paths(&[
            "CHANGELOG.md",
            "crates/troupekit-kit/src/lib.rs"
        ])));
        assert!(needs_code(&paths(&[".github/workflows/ci.yml"])));
        assert!(needs_code(&paths(&["Cargo.lock"])));
        assert!(needs_code(&paths(&[
            "crates/troupekit/examples/support/docs/returns-window.md"
        ])));
        assert!(needs_code(&paths(&["crates/troupekit/README.md"])));
    }

    #[test]
    fn moving_code_into_the_docs_folder_runs_everything() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        tgit(repo, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(repo.join("crates/a/src")).unwrap();
        std::fs::create_dir_all(repo.join("website")).unwrap();
        std::fs::write(
            repo.join("crates/a/src/lib.rs"),
            "pub fn a() -> u32 {\n    1\n}\n",
        )
        .unwrap();
        tgit(repo, &["add", "-A"]);
        tgit(repo, &["commit", "-q", "-m", "chore: root"]);
        tgit(repo, &["checkout", "-q", "-b", "side"]);
        tgit(repo, &["mv", "crates/a/src/lib.rs", "website/lib.rs"]);
        tgit(repo, &["commit", "-q", "-m", "docs: move"]);
        let paths = changed_paths(repo, "main").unwrap();
        assert!(
            paths.contains(&"crates/a/src/lib.rs".to_string()),
            "{paths:?}"
        );
        assert!(needs_code(&paths), "{paths:?}");
        tgit(repo, &["checkout", "-q", "-b", "docs", "main"]);
        std::fs::create_dir_all(repo.join("website")).unwrap();
        std::fs::write(repo.join("website/page.md"), "# page\n").unwrap();
        tgit(repo, &["add", "-A"]);
        tgit(repo, &["commit", "-q", "-m", "docs: page only"]);
        assert!(!needs_code(&changed_paths(repo, "main").unwrap()));
    }

    #[test]
    fn an_empty_diff_runs_everything() {
        assert!(needs_code(&[]));
    }
}
