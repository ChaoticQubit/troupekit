//! `cargo xtask workflow-test [root]`: checks that .github/workflows/docs.yml
//! deploys the site after a successful release, and on a push to main only
//! once the version on that commit is published on crates.io, so a release
//! merge never shows docs before the publish; and that it runs the site steps in order. Prints
//! one line per failed rule and exits 1, or "docs workflow ok".

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::compat::{is_space, read, splitlines, strip};

static ON_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^  ([a-z_]+):").unwrap());
static RUN_WORKFLOWS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^    workflows: \[release\]$").unwrap());
static RUN_TYPES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^    types: \[completed\]$").unwrap());
static DEPLOY_IF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^    if: (.+)$").unwrap());

/// The lines under `key:` at an indent, up to the next key at that indent.
/// Input: YAML text, the key and its indent. Output: the lines joined by
/// newlines, empty when the key is absent.
fn block(text: &str, key: &str, indent: usize) -> String {
    let lines = splitlines(text);
    let head = format!("{}{key}:", " ".repeat(indent));
    let Some(start) = lines.iter().position(|l| *l == head) else {
        return String::new();
    };
    let mut out = Vec::new();
    for l in &lines[start + 1..] {
        let lead = l.chars().take_while(|&c| is_space(c)).count();
        if !strip(l).is_empty() && lead <= indent {
            break;
        }
        out.push(*l);
    }
    out.join("\n")
}

/// The offset of `needle` in `hay`, or -1. Input: text and needle. Output: offset.
fn at(hay: &str, needle: &str) -> i64 {
    hay.find(needle).map_or(-1, |i| i as i64)
}

/// Checks every rule docs.yml must keep. Input: its text. Output: (ok, message) per rule.
fn rules(text: &str) -> Vec<(bool, &'static str)> {
    let on = block(text, "on", 0);
    let keys: Vec<&str> = ON_KEY
        .captures_iter(&on)
        .filter_map(|m| m.get(1))
        .map(|m| m.as_str())
        .collect();
    let count = |k: &str| keys.iter().filter(|x| **x == k).count();
    let run = block(&on, "workflow_run", 2);
    let push = block(&on, "push", 2);
    let pull = block(&on, "pull_request", 2);
    let paths = |b: &str| -> Vec<String> {
        splitlines(b)
            .iter()
            .filter_map(|l| strip(l).strip_prefix("- ").map(String::from))
            .collect()
    };
    let jobs = block(text, "jobs", 0);
    let deploy = block(&jobs, "deploy", 2);
    let cond = DEPLOY_IF
        .captures(&deploy)
        .and_then(|m| m.get(1))
        .map_or("", |m| m.as_str());
    let build = block(&jobs, "build", 2);
    let seo = at(&build, "run: cargo xtask seo .\n");
    let seo_check = at(&build, "run: cargo xtask seo . --check");
    let links = at(&build, "uses: lycheeverse/lychee-action@");
    let upload = at(&build, "uses: actions/upload-pages-artifact@");
    let up = if upload < 0 {
        ""
    } else {
        &build[upload as usize..]
    };
    let up = up.find("\n      - ").map_or(up, |end| &up[..end]);
    let steps = block(&build, "steps", 4);
    let order: Vec<i64> = [
        "cargo xtask pdf-front",
        "--print-to-pdf",
        "cargo xtask pdf-check",
    ]
    .iter()
    .map(|k| at(&steps, k))
    .collect();
    let conc = block(text, "concurrency", 0);
    vec![
        (
            count("push") == 1 && push.contains("    branches: [main]"),
            "push trigger on main redeploys merged docs",
        ),
        (
            paths(&push) == paths(&pull) && paths(&push).contains(&"'website/**'".to_string()),
            "push watches the pull_request paths, website/** among them",
        ),
        (
            cond.contains("github.event_name == 'push' && needs.build.outputs.published == 'true'")
                && !cond.contains("tagged"),
            "a push deploys only once its version is published on crates.io",
        ),
        (
            cond.contains("github.event.workflow_run.event == 'push' && needs.build.outputs.published == 'true')"),
            "a release run deploys only once main's version is published on crates.io",
        ),
        (
            build.contains("published: ${{ steps.published.outputs.published }}")
                && build.contains("id: published")
                && steps.contains(
                    "cargo xtask publish-crates --check \"$version\" >> \"$GITHUB_OUTPUT\"",
                ),
            "build reports whether the version on its commit is published on crates.io",
        ),
        (
            steps.contains(
                "id: published\n        if: github.event_name != 'pull_request'\n        shell: bash",
            ),
            "a pull request skips the crates.io published check",
        ),
        (
            !text.contains("git ls-remote"),
            "no tag lookup stands in for the publish",
        ),
        (
            count("pull_request") == 1,
            "pull_request trigger kept for build and checks",
        ),
        (
            count("workflow_dispatch") == 1,
            "workflow_dispatch trigger kept",
        ),
        (
            RUN_WORKFLOWS.is_match(&run),
            "workflow_run on the release workflow",
        ),
        (RUN_TYPES.is_match(&run), "workflow_run on completed runs"),
        (
            cond.contains("github.ref == 'refs/heads/main'"),
            "deploy only from main",
        ),
        (
            cond.contains("github.event.workflow_run.conclusion == 'success'"),
            "deploy only after a successful release",
        ),
        (
            !cond.contains("pull_request"),
            "deploy names the events it accepts; pull_request is not one",
        ),
        (
            cond.contains("github.event_name == 'workflow_run'"),
            "deploy accepts workflow_run",
        ),
        (
            cond.contains("github.event_name == 'workflow_dispatch'"),
            "deploy accepts workflow_dispatch",
        ),
        (
            build.contains("ref: ${{ github.event_name == 'workflow_run' && 'main' || '' }}"),
            "build checks out main on workflow_run, not the tag",
        ),
        (
            build.contains("github.event.workflow_run.conclusion == 'success'"),
            "build skips a failed release",
        ),
        (
            -1 < links && links < seo && seo < seo_check && seo_check < upload,
            "sitemap and canonical step, then its check, after the link check and before the upload",
        ),
        (
            steps.contains("cargo xtask pdf-front ."),
            "the PDF gets its cover and contents page",
        ),
        (
            steps.contains("--generate-pdf-document-outline"),
            "the PDF gets bookmarks",
        ),
        (
            steps.contains("cargo xtask pdf-check ."),
            "the built PDF is checked",
        ),
        (
            !order.contains(&-1) && order.windows(2).all(|w| w[0] <= w[1]),
            "cover, then PDF, then the PDF check",
        ),
        (
            conc.contains("cancel-in-progress: ${{ github.event_name == 'pull_request' }}"),
            "only pull_request runs cancel each other",
        ),
        (
            !text.to_lowercase().contains("python"),
            "the docs workflow runs no Python",
        ),
        (
            steps.contains("cargo test -p xtask --locked"),
            "the xtask tests run",
        ),
        (
            up.contains("\n          include-hidden-files: true"),
            "the Pages artifact keeps .well-known/",
        ),
        (
            up.contains("\n          path: website/build/html\n")
                || up.ends_with("\n          path: website/build/html"),
            "the Pages artifact holds only website/build/html",
        ),
    ]
}

/// Runs every rule. Input: the repo root (default "."). Output: "FAIL:"
/// lines and exit 1, or "docs workflow ok" and exit 0.
pub fn main(args: &[String]) -> Result<u8, String> {
    let root = Path::new(args.first().map_or(".", String::as_str));
    let text = read(&root.join(".github/workflows/docs.yml"))?;
    let bad: Vec<&str> = rules(&text)
        .into_iter()
        .filter(|(ok, _)| !ok)
        .map(|(_, m)| m)
        .collect();
    for m in &bad {
        println!("FAIL: {m}");
    }
    if !bad.is_empty() {
        return Ok(1);
    }
    println!("docs workflow ok");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCS_YML: &str = include_str!("../../../.github/workflows/docs.yml");

    fn failures(text: &str) -> Vec<&'static str> {
        rules(text)
            .into_iter()
            .filter(|(ok, _)| !ok)
            .map(|(_, m)| m)
            .collect()
    }

    #[test]
    fn docs_yml_keeps_every_rule() {
        assert_eq!(failures(DOCS_YML), Vec::<&str>::new());
    }

    #[test]
    fn each_broken_rule_is_reported() {
        let unpublished = DOCS_YML.replacen(
            "(github.event_name == 'push' && needs.build.outputs.published == 'true')",
            "github.event_name == 'push'",
            1,
        );
        assert_eq!(
            failures(&unpublished),
            vec!["a push deploys only once its version is published on crates.io"]
        );
        let run_unpublished = DOCS_YML.replacen(
            "github.event.workflow_run.event == 'push' && needs.build.outputs.published == 'true')",
            "github.event.workflow_run.event == 'push')",
            1,
        );
        assert_eq!(
            failures(&run_unpublished),
            vec!["a release run deploys only once main's version is published on crates.io"]
        );
        let tagged = DOCS_YML.replacen(
            "needs.build.outputs.published == 'true'",
            "needs.build.outputs.tagged == 'true'",
            1,
        );
        assert_eq!(
            failures(&tagged),
            vec!["a push deploys only once its version is published on crates.io"]
        );
        let no_output = DOCS_YML.replacen("      published: ${{", "      other: ${{", 1);
        assert_eq!(
            failures(&no_output),
            vec!["build reports whether the version on its commit is published on crates.io"]
        );
        let no_check = DOCS_YML.replacen("publish-crates --check", "publish-crates", 1);
        assert_eq!(
            failures(&no_check),
            vec!["build reports whether the version on its commit is published on crates.io"]
        );
        let pr_checked = DOCS_YML.replacen(
            "        if: github.event_name != 'pull_request'\n        shell: bash",
            "        shell: bash",
            1,
        );
        assert_eq!(
            failures(&pr_checked),
            vec!["a pull request skips the crates.io published check"]
        );
        let ls_remote = DOCS_YML.replacen(
            "      - name: Test the site tooling",
            "      - run: git ls-remote --tags origin\n      - name: Test the site tooling",
            1,
        );
        assert_eq!(
            failures(&ls_remote),
            vec!["no tag lookup stands in for the publish"]
        );
        let no_push = DOCS_YML.replacen("  push:\n    branches: [main]\n", "  later:\n", 1);
        assert!(failures(&no_push).contains(&"push trigger on main redeploys merged docs"));
        let python = DOCS_YML.replacen("cargo xtask samples", "python3 check_samples.py", 1);
        assert_eq!(failures(&python), vec!["the docs workflow runs no Python"]);
        let unordered = DOCS_YML.replacen("cargo xtask pdf-front .", "true", 1);
        assert_eq!(
            failures(&unordered),
            vec![
                "the PDF gets its cover and contents page",
                "cover, then PDF, then the PDF check"
            ]
        );
        let hidden = DOCS_YML.replacen("          include-hidden-files: true\n", "", 1);
        assert_eq!(
            failures(&hidden),
            vec!["the Pages artifact keeps .well-known/"]
        );
        for wide in ["path: .\n", "path: website/build\n"] {
            let widened = DOCS_YML.replacen("path: website/build/html\n", wide, 1);
            assert_eq!(
                failures(&widened),
                vec!["the Pages artifact holds only website/build/html"]
            );
        }
        assert!(failures("").len() > 10);
    }

    #[test]
    fn block_stops_at_the_next_key() {
        let yml = "a:\n  b: 1\n\n  c: 2\nd:\n  e: 3\n";
        assert_eq!(block(yml, "a", 0), "  b: 1\n\n  c: 2");
        assert_eq!(block(yml, "x", 0), "");
    }
}
