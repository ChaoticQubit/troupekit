//! `cargo xtask check-commits <base> <head> [<trunk>]`: every non-merge
//! commit in base..head that is not already on trunk has a Conventional
//! Commit subject (or GitHub's `Revert "..."`), no message line credits a
//! coding tool, and no tool is author or committer. Exits 1 naming each
//! problem.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::{capture, code, fail, git};

const TOOLS: &str = r"(claude( code)?|anthropic|(github )?copilot|cursor( agent)?|codex|chatgpt|devin|aider|windsurf|gemini( code assist)?|tabnine|amazon q( developer)?)";
const BOTMAIL: &str = r"<(no-?reply|[^>@]*(claude|copilot|codex|cursor|gemini)[^>@]*)@(anthropic|openai|cursor|google)\.com>";
const BOT: &str = r"[^<]*(claude|copilot|codex|cursor|devin|gemini|jules)[^<]*\[bot\] <";

static SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^(feat|fix|docs|chore|ci|test|refactor|perf|build|style|revert)(\([a-z0-9][a-z0-9._/,-]*\))?!?: [^ ]|^Revert ".+"$"#,
    )
    .expect("subject pattern")
});

static CREDIT: LazyLock<Regex> = LazyLock::new(|| {
    let trailer = format!(
        r"^[[:space:]]*(co-authored-by|assisted-by|generated-by|co-developed-by):(([^<]*[^a-z])?{TOOLS}([^a-z]|$)|{BOT}|.*{BOTMAIL})"
    );
    let credit = format!(
        r"(generated|written|authored|coded|drafted|assisted) (with|by|using|via) (the help of )?\[?{TOOLS}([^a-z]|$)"
    );
    Regex::new(&format!("(?i){trailer}|{credit}")).expect("credit pattern")
});

static AUTHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)^{TOOLS}(\[bot\])? <|^{BOT}|{BOTMAIL}|<[^>]*copilot[^>]*@"
    ))
    .expect("author pattern")
});

/// Runs the command. Input: base and head refs, and optionally the trunk
/// ref whose commits were checked when they landed there. Output: the exit
/// code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let (base, head, trunk) = match args {
        [base, head] => (base, head, None),
        [base, head, trunk] => (base, head, Some(trunk.as_str())),
        _ => {
            return code(Err(fail(
                2,
                "usage: cargo xtask check-commits <base> <head> [<trunk>]",
            )));
        }
    };
    let result = check(Path::new("."), base, head, trunk).and_then(|problems| {
        for p in &problems {
            eprintln!("{p}");
        }
        if problems.is_empty() {
            println!("commits ok");
            Ok(())
        } else {
            Err(fail(1, &format!("{} problem(s): subjects must read type(scope)!: subject or Revert \"...\", and messages must not credit a coding tool, see CONTRIBUTING.md", problems.len())))
        }
    });
    code(result)
}

/// The problems in base..head, newest commit first, leaving out commits
/// already on trunk. Input: the repository, the range ends and the trunk
/// ref, if any. Output: one message per problem, or git's exit code.
fn check(dir: &Path, base: &str, head: &str, trunk: Option<&str>) -> Result<Vec<String>, u8> {
    let range = format!("{base}..{head}");
    let mut args = vec!["rev-list", "--no-merges", range.as_str()];
    let not_trunk = trunk.map(|t| format!("^{t}"));
    args.extend(not_trunk.as_deref());
    let shas = capture(&mut git(dir, &args))?;
    let mut problems = Vec::new();
    for sha in shas.lines().filter(|s| !s.is_empty()) {
        let record = capture(&mut git(
            dir,
            &[
                "log",
                "-1",
                "--format=%h%x00%s%x00%an <%ae>%n%cn <%ce>%x00%B",
                sha,
            ],
        ))?;
        let fields: Vec<&str> = record.splitn(4, '\0').collect();
        let [short, subject, people, body] = fields[..] else {
            return Err(fail(1, &format!("unreadable commit {sha}")));
        };
        problems.extend(commit_problems(short, subject, body, people));
    }
    Ok(problems)
}

/// The problems in one commit. Input: its short SHA, subject, full message
/// and "name <mail>" lines for author and committer. Output: messages.
fn commit_problems(short: &str, subject: &str, body: &str, people: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if !SUBJECT.is_match(subject) {
        problems.push(format!("not a Conventional Commit: {short} {subject}"));
    }
    let lines: Vec<&str> = body.lines().filter(|l| CREDIT.is_match(l)).collect();
    if !lines.is_empty() {
        problems.push(format!("tool attribution in {short}: {}", lines.join("\n")));
    }
    let tools: Vec<&str> = people.lines().filter(|l| AUTHOR.is_match(l)).collect();
    if !tools.is_empty() {
        problems.push(format!(
            "tool as author or committer in {short}: {}",
            tools.join("\n")
        ));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::super::testing::git as tgit;
    use super::*;

    const GOOD_SUBJECTS: &[&str] = &[
        "feat: add a tool",
        "fix(store-sqlite): close the file",
        "fix(local,kit): two scopes",
        "docs(readme)!: drop the old API",
        "chore(0.3): bump",
        "ci: pin the runner",
        "test: cover the queue",
        "refactor(kit): split the builder",
        "perf: skip a copy",
        "build: cargo profile",
        "style: rustfmt",
        "revert: feat: add a tool",
        "Revert \"feat: add a tool\"",
        "Revert \"Revert \"fix(kit): x\"\"",
    ];

    const BAD_SUBJECTS: &[&str] = &[
        "Add a tool",
        "feat:no space",
        "feat add a tool",
        "feature: add",
        "Feat: add",
        "feat(): empty scope",
        "feat(kit) : space",
        "fixup! feat: add a tool",
        "wip",
        "feat:",
        "Revert feat: add a tool",
        "Revert \"\"",
        "revert \"feat: add a tool\"",
        "Revert \"feat: x\" now",
    ];

    const PRODUCT_MENTIONS: &[&str] = &[
        "Adds prompt caching for the Anthropic provider.",
        "Prices claude-opus-5-5 and claude-sonnet-5-5 in the catalog.",
        "Routes to Claude Opus or GPT by policy, and reads the Codex model row.",
        "Rows created by cursor iteration keep their order.",
        "Co-Authored-By: Ada Lovelace <ada@example.com>",
        "Generated with cargo xtask from the catalog.",
        "Signed-off-by: Ada Lovelace <ada@example.com>",
        "Co-Authored-By: Ada Lovelace <ada@anthropic.com>",
        "Co-Authored-By: Ada Lovelace <ada@openai.com>",
        "Co-Authored-By: Ada Lovelace <ada@cursor.com>",
        "Co-Authored-By: Ada Lovelace <ada@google.com>",
    ];

    const ATTRIBUTIONS: &[&str] = &[
        "Co-Authored-By: Claude <noreply@anthropic.com>",
        "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>",
        "co-authored-by: GitHub Copilot <copilot@github.com>",
        "Co-authored-by: Cursor Agent <cursoragent@cursor.com>",
        "Co-Authored-By: Codex <codex@openai.com>",
        "\u{1f916} Generated with [Claude Code](https://claude.com/claude-code)",
        "Generated with Claude Code",
        "Generated by Copilot",
        "Written with Cursor.",
        "Authored by Codex",
        "Assisted-by: Claude",
        "Co-Authored-By: Gemini <gemini@google.com>",
        "Co-authored-by: gemini-code-assist[bot] <176961590+gemini-code-assist[bot]@users.noreply.github.com>",
        "Co-authored-by: google-labs-jules[bot] <161369871+google-labs-jules[bot]@users.noreply.github.com>",
        "Generated with Gemini CLI",
        "Written with Tabnine.",
        "Generated by Amazon Q Developer",
    ];

    const TOOL_PEOPLE: &[&str] = &[
        "Claude <noreply@anthropic.com>",
        "Copilot <copilot@github.com>",
        "Claude Opus 5.5 <noreply@anthropic.com>",
        "Gemini <gemini@google.com>",
        "gemini-code-assist[bot] <176961590+gemini-code-assist[bot]@users.noreply.github.com>",
        "devin-ai-integration[bot] <158243242+devin-ai-integration[bot]@users.noreply.github.com>",
    ];

    const HUMANS: &[&str] = &[
        "Ada Lovelace <ada@anthropic.com>",
        "Ada Lovelace <ada@openai.com>",
        "Ada Lovelace <ada@cursor.com>",
        "Ada Lovelace <ada@google.com>",
        "dependabot[bot] <49699333+dependabot[bot]@users.noreply.github.com>",
        "github-actions[bot] <41898282+github-actions[bot]@users.noreply.github.com>",
    ];

    const PERSON: &str = "t <t@example.com>\nt <t@example.com>";

    #[test]
    fn subjects() {
        for s in GOOD_SUBJECTS {
            assert_eq!(
                commit_problems("abc", s, s, PERSON),
                Vec::<String>::new(),
                "{s}"
            );
        }
        for s in BAD_SUBJECTS {
            let p = commit_problems("abc", s, s, PERSON);
            assert_eq!(p.len(), 1, "bad subject passed: {s}");
            assert!(p[0].contains(s), "bad subject not named: {s}");
        }
    }

    #[test]
    fn product_mentions_pass() {
        for line in PRODUCT_MENTIONS {
            let body = format!("feat(providers): vendor work\n\n{line}\n");
            assert_eq!(
                commit_problems("abc", "feat(providers): vendor work", &body, PERSON),
                Vec::<String>::new(),
                "product mention rejected: {line}"
            );
        }
    }

    #[test]
    fn attributions_fail_and_are_named() {
        for line in ATTRIBUTIONS {
            let body = format!("fix(kit): a change\n\nBody text.\n\n{line}\n");
            let p = commit_problems("abc", "fix(kit): a change", &body, PERSON);
            assert_eq!(p.len(), 1, "attribution passed: {line}");
            assert!(p[0].contains(line), "attribution not named: {line}");
        }
    }

    #[test]
    fn tool_authors_fail_and_vendor_humans_pass() {
        for who in TOOL_PEOPLE {
            let people = format!("{who}\nt <t@example.com>");
            let p = commit_problems("abc", "fix(kit): by a tool", "fix(kit): by a tool", &people);
            assert_eq!(p.len(), 1, "tool author passed: {who}");
        }
        for who in HUMANS {
            let people = format!("{who}\n{who}");
            let p = commit_problems(
                "abc",
                "fix(kit): by a person",
                "fix(kit): by a person",
                &people,
            );
            assert_eq!(
                p,
                Vec::<String>::new(),
                "human author at a tool vendor rejected: {who}"
            );
        }
    }

    #[test]
    fn range_skips_merges_and_reads_git() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        tgit(repo, &["init", "-q", "-b", "main"]);
        let c = |m: &str| tgit(repo, &["commit", "-q", "--allow-empty", "-m", m]);
        c("chore: root");
        let base = tgit(repo, &["rev-parse", "HEAD"]);
        c("feat: add a tool");
        tgit(repo, &["checkout", "-q", "-b", "side"]);
        c("feat: on a side branch");
        tgit(repo, &["checkout", "-q", "main"]);
        tgit(
            repo,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "Merge pull request #1 from someone/side",
                "side",
            ],
        );
        assert_eq!(check(repo, &base, "HEAD", None), Ok(vec![]));

        c("wip");
        let bad = check(repo, &base, "HEAD", None).unwrap();
        assert_eq!(bad.len(), 1);
        assert!(bad[0].starts_with("not a Conventional Commit: ") && bad[0].ends_with(" wip"));

        tgit(
            repo,
            &[
                "-c",
                "user.name=Claude",
                "-c",
                "user.email=noreply@anthropic.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fix(kit): by a tool",
            ],
        );
        assert_eq!(check(repo, &base, "HEAD", None).unwrap().len(), 2);

        assert!(
            check(repo, &base, "no-such-ref", None).is_err(),
            "unknown ref passed"
        );
        assert_eq!(main(&[]), Ok(2), "missing arguments passed");
    }

    #[test]
    fn trunk_commits_merged_into_a_release_branch_pass() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        tgit(repo, &["init", "-q", "-b", "main"]);
        let c = |m: &str| tgit(repo, &["commit", "-q", "--allow-empty", "-m", m]);
        c("chore: root");
        tgit(repo, &["checkout", "-q", "-b", "release"]);
        c("fix(kit): on the release branch");
        let base = tgit(repo, &["rev-parse", "HEAD"]);
        tgit(repo, &["checkout", "-q", "main"]);
        c("Update Cargo.toml");
        tgit(repo, &["checkout", "-q", "release"]);
        tgit(
            repo,
            &[
                "merge",
                "-q",
                "--no-ff",
                "-m",
                "merge: main into release",
                "main",
            ],
        );
        let without = check(repo, &base, "HEAD", None).unwrap();
        assert_eq!(without.len(), 1);
        assert!(without[0].ends_with(" Update Cargo.toml"));
        assert_eq!(check(repo, &base, "HEAD", Some("main")), Ok(vec![]));

        c("wip");
        let bad = check(repo, &base, "HEAD", Some("main")).unwrap();
        assert_eq!(bad.len(), 1, "a new release commit is still checked");
        assert!(bad[0].ends_with(" wip"));
        assert!(
            check(repo, &base, "HEAD", Some("no-such-trunk")).is_err(),
            "unknown trunk passed"
        );
        assert_eq!(
            main(&["a".into(), "b".into(), "c".into(), "d".into()]),
            Ok(2),
            "extra arguments passed"
        );
    }
}
