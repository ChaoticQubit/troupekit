//! `cargo xtask release-update <release/0.x>`: runs `release-plz update`
//! (or $RELEASE_PLZ) with git_only and the v{{ version }} tag name added to
//! a copy of release-plz.toml, checks it changed only manifests, the lock
//! file and the changelog, raised the workspace version and wrote its
//! changelog section, then commits on release-update/<version> and prints
//! that branch. Prints nothing when there is nothing to release.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;

use super::{capture, code, fail, git, release_file, run, status_code};

static VERSION_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^version *= *"([^"]*)""#).expect("version pattern"));
static PRESET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[[:space:]]*(git_only|git_tag_name)[[:space:]]*=").expect("preset pattern")
});

/// Runs the command. Input: the release branch name. Output: the exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let [reference] = args else {
        return code(Err(fail(
            2,
            "usage: cargo xtask release-update <release/0.x>",
        )));
    };
    let release_plz = std::env::var("RELEASE_PLZ").unwrap_or_else(|_| "release-plz".into());
    code(
        update(
            Path::new("."),
            reference,
            &release_plz,
            &mut std::io::stderr(),
        )
        .map(|branch| {
            if let Some(b) = branch {
                println!("{b}");
            }
        }),
    )
}

/// The first `version` in the [workspace.package] table, like the sed
/// range the script used. Input: Cargo.toml text. Output: the version or "".
fn workspace_version(manifest: &str) -> String {
    let mut inside = false;
    for line in manifest.lines() {
        if !inside {
            inside = line.starts_with("[workspace.package]");
            continue;
        }
        if line.starts_with('[') {
            inside = line.starts_with("[workspace.package]");
            continue;
        }
        if let Some(c) = VERSION_LINE.captures(line) {
            return c[1].to_string();
        }
    }
    String::new()
}

/// Parses "0.x.y". Input: a version. Output: its three numbers, if valid.
fn parse(version: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = version.split('.').collect();
    let [major, minor, patch] = parts[..] else {
        return None;
    };
    let num = |p: &str| {
        (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            .then(|| p.parse().ok())
            .flatten()
    };
    if major != "0" {
        return None;
    }
    Some((0, num(minor)?, num(patch)?))
}

/// Whether a ref is a release branch "release/0.N". Input: the ref.
fn release_ref(reference: &str) -> bool {
    reference
        .strip_prefix("release/0.")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The update config: release-plz.toml with git_only and git_tag_name set
/// under [workspace], and git_only = false in every [[package]] table with
/// release = false, so release-plz drops those packages instead of looking
/// them up at the last tag, where a new one does not exist.
/// Input: the file text. Output: the new text.
fn update_config(text: &str) -> String {
    let mut out = String::new();
    let mut in_package = false;
    for line in text.lines() {
        out.push_str(line);
        out.push('\n');
        let bare: String = line.split_whitespace().collect();
        if bare.starts_with('[') {
            in_package = bare == "[[package]]";
        }
        if line == "[workspace]" {
            out.push_str("git_only = true\ngit_tag_name = \"v{{ version }}\"\n");
        }
        if in_package && bare == "release=false" {
            out.push_str("git_only = false\n");
        }
    }
    out
}

/// Undoes release-plz's edits. Input: the repository; `clean` also removes
/// untracked files.
fn undo(dir: &Path, clean: bool) {
    let _ = run(&mut git(dir, &["reset", "-q", "--hard"]));
    if clean {
        let _ = run(&mut git(dir, &["clean", "-qfd"]));
    }
}

/// Runs the update. Input: the repository, the release branch and the
/// release-plz program, and where its stdout goes (stderr, so stdout carries
/// only the branch). Output: the new branch, None when nothing changed, or
/// the exit code.
fn update(
    dir: &Path,
    reference: &str,
    release_plz: &str,
    chatter: &mut dyn Write,
) -> Result<Option<String>, u8> {
    if !release_ref(reference) {
        return Err(fail(
            2,
            &format!("refused ref '{reference}': only release/0.x"),
        ));
    }
    if !capture(&mut git(dir, &["status", "--porcelain"]))?.is_empty() {
        return Err(fail(1, "working tree not clean"));
    }
    let Ok(config_text) = std::fs::read_to_string(dir.join("release-plz.toml")) else {
        return Err(fail(1, "release-plz.toml not found"));
    };
    if !config_text.lines().any(|l| l == "[workspace]") {
        return Err(fail(1, "release-plz.toml has no [workspace] table"));
    }
    if config_text.lines().any(|l| PRESET.is_match(l)) {
        return Err(fail(
            1,
            "release-plz.toml must not set git_only or git_tag_name; the update config adds them",
        ));
    }
    let before = workspace_version(&capture(&mut git(dir, &["show", "HEAD:Cargo.toml"]))?);
    let Some(before_num) = parse(&before) else {
        return Err(fail(
            1,
            &format!("unreadable workspace version '{before}' at HEAD"),
        ));
    };
    let mut config =
        tempfile::NamedTempFile::new().map_err(|e| fail(1, &format!("temp config: {e}")))?;
    config
        .write_all(update_config(&config_text).as_bytes())
        .map_err(|e| fail(1, &format!("temp config: {e}")))?;

    let out = Command::new(release_plz)
        .current_dir(dir)
        .args(["update", "--config"])
        .arg(config.path())
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| fail(127, &format!("{release_plz}: {e}")))?;
    let _ = chatter.write_all(&out.stdout);
    if !out.status.success() {
        return Err(status_code(out.status));
    }

    let porcelain = capture(&mut git(dir, &["status", "--porcelain"]))?;
    let changed: Vec<&str> = porcelain
        .lines()
        .map(|l| l.get(3..).unwrap_or(""))
        .collect();
    if changed.is_empty() {
        eprintln!("nothing to release on {reference}");
        return Ok(None);
    }
    let outside: Vec<&str> = changed
        .iter()
        .copied()
        .filter(|p| !release_file(p))
        .collect();
    if !outside.is_empty() {
        let message = format!(
            "release-plz update changed files outside manifests and changelog:\n{}",
            outside.join("\n")
        );
        undo(dir, true);
        return Err(fail(1, &message));
    }
    if !changed.contains(&"CHANGELOG.md") {
        undo(dir, false);
        return Err(fail(1, "release-plz update wrote no CHANGELOG.md section"));
    }
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
    let version = workspace_version(&manifest);
    let Some(version_num) = parse(&version) else {
        undo(dir, false);
        return Err(fail(
            1,
            &format!("unreadable workspace version '{version}'"),
        ));
    };
    if version_num <= before_num {
        undo(dir, true);
        return Err(fail(
            1,
            &format!("workspace version {before} -> {version} does not increase"),
        ));
    }
    let changelog = std::fs::read_to_string(dir.join("CHANGELOG.md")).unwrap_or_default();
    if !changelog.contains(&format!("## [{version}]")) {
        undo(dir, false);
        return Err(fail(
            1,
            &format!("CHANGELOG.md has no section for {version}"),
        ));
    }
    let branch = format!("release-update/{version}");
    run(&mut git(dir, &["switch", "-q", "-c", &branch]))?;
    run(&mut git(dir, &["add", "-A"]))?;
    let message =
        format!("chore(release): set the workspace version to {version} and update the changelog");
    run(&mut git(dir, &["commit", "-q", "-m", &message]))?;
    Ok(Some(branch))
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use super::super::testing::{git as tgit, script};
    use super::*;

    const BUMP: &str = r#"sed -i.bak "s/0.3.0/0.3.1/" Cargo.toml && rm Cargo.toml.bak"#;
    const LOG: &str =
        r#"printf "\n## [0.3.1] - 2026-11-28\n\n### Fixed\n\n- A fix\n" >> CHANGELOG.md"#;

    struct Work {
        root: tempfile::TempDir,
    }

    impl Work {
        fn new() -> Self {
            Work {
                root: tempfile::tempdir().unwrap(),
            }
        }

        fn path(&self) -> &Path {
            self.root.path()
        }

        fn fake(&self, name: &str, body: &str) -> String {
            let path = self.path().join(format!("fake-{name}"));
            let seen = self.path().join("seen-config");
            script(
                &path,
                &format!(
                    "#!/bin/sh\nset -eu\n[ \"$1\" = update ] || exit 9\n[ \"$2\" = --config ] || exit 8\ncp \"$3\" \"{}\"\n{body}\n",
                    seen.display()
                ),
            );
            path.to_string_lossy().into_owned()
        }

        fn spy(&self) -> String {
            self.fake("spy", &format!("touch \"{}\"", self.called().display()))
        }

        fn called(&self) -> PathBuf {
            self.path().join("called")
        }

        fn repo(&self, name: &str) -> PathBuf {
            let dir = self.path().join(format!("repo-{name}"));
            std::fs::create_dir_all(dir.join("src")).unwrap();
            tgit(&dir, &["init", "-q", "-b", "main"]);
            tgit(&dir, &["config", "user.name", "test"]);
            tgit(&dir, &["config", "user.email", "test@example.invalid"]);
            std::fs::write(
                dir.join("Cargo.toml"),
                "[workspace.package]\nversion = \"0.3.0\"\n",
            )
            .unwrap();
            std::fs::write(dir.join("CHANGELOG.md"), "# Changelog\n\n## [Unreleased]\n").unwrap();
            std::fs::write(
                dir.join("release-plz.toml"),
                "[workspace]\ngit_tag_enable = false\n\n[changelog]\nheader = \"h\"\n",
            )
            .unwrap();
            std::fs::write(dir.join("src/lib.rs"), "fn main() {}\n").unwrap();
            tgit(&dir, &["add", "-A"]);
            tgit(&dir, &["commit", "-q", "-m", "chore: seed"]);
            dir
        }
    }

    fn commits(dir: &Path) -> String {
        tgit(dir, &["rev-list", "--count", "HEAD"])
    }

    #[test]
    fn good_update_commits_on_a_new_branch() {
        let w = Work::new();
        let ok = w.fake("ok", &format!("{BUMP}; {LOG}"));
        let dir = w.repo("ok");
        assert_eq!(
            update(&dir, "release/0.3", &ok, &mut Vec::new()),
            Ok(Some("release-update/0.3.1".into()))
        );
        assert_eq!(
            tgit(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "release-update/0.3.1"
        );
        assert_eq!(
            tgit(&dir, &["log", "-1", "--format=%s"]),
            "chore(release): set the workspace version to 0.3.1 and update the changelog"
        );
        assert_eq!(
            tgit(&dir, &["diff", "--name-only", "HEAD~1", "HEAD"]),
            "CHANGELOG.md\nCargo.toml"
        );
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
        let seen = std::fs::read_to_string(w.path().join("seen-config")).unwrap();
        assert!(
            seen.starts_with("[workspace]\ngit_only = true\ngit_tag_name = \"v{{ version }}\"\n"),
            "{seen}"
        );
        assert_eq!(
            seen.lines()
                .filter(|l| l.starts_with("git_only = ") || l.starts_with("git_tag_name = "))
                .count(),
            2
        );
        assert!(
            seen.lines().any(|l| l == "header = \"h\""),
            "update config dropped the changelog section"
        );
        let own = std::fs::read_to_string(dir.join("release-plz.toml")).unwrap();
        assert!(
            !own.contains("git_only") && !own.contains("git_tag_name"),
            "release-plz.toml itself was changed"
        );
    }

    #[test]
    fn unreleased_packages_skip_the_git_only_tag_lookup() {
        let text = "[workspace]\nrelease_always = true\n\n[[package]]\nname = \"troupekit\"\nchangelog_update = true\n\n[[package]]\nname = \"xtask\"\nrelease = false\n\n[[package]]\nname = \"troupekit-e2e\"\nrelease = false\n\n[changelog]\nheader = \"h\"\n";
        let config: toml::Table = update_config(text).parse().unwrap();
        assert_eq!(config["workspace"]["git_only"].as_bool(), Some(true));
        let packages = config["package"].as_array().unwrap();
        let git_only = |name: &str| {
            packages
                .iter()
                .find(|p| p["name"].as_str() == Some(name))
                .unwrap()
                .get("git_only")
                .and_then(toml::Value::as_bool)
        };
        assert_eq!(git_only("xtask"), Some(false));
        assert_eq!(git_only("troupekit-e2e"), Some(false));
        assert_eq!(git_only("troupekit"), None);
        assert!(config["changelog"].get("git_only").is_none());
    }

    #[test]
    fn preset_keys_and_missing_config_are_refused_before_release_plz() {
        let w = Work::new();
        for (n, key) in ["git_only = false", "git_tag_name = \"x-{{ version }}\""]
            .iter()
            .enumerate()
        {
            let dir = w.repo(&format!("preset{n}"));
            std::fs::write(
                dir.join("release-plz.toml"),
                format!("[workspace]\n{key}\n"),
            )
            .unwrap();
            tgit(&dir, &["commit", "-qam", "chore: preset"]);
            assert!(
                update(&dir, "release/0.3", &w.spy(), &mut Vec::new()).is_err(),
                "preset '{key}' accepted"
            );
        }
        let dir = w.repo("noconfig");
        tgit(&dir, &["rm", "-q", "release-plz.toml"]);
        tgit(&dir, &["commit", "-qm", "chore: drop config"]);
        assert!(
            update(&dir, "release/0.3", &w.spy(), &mut Vec::new()).is_err(),
            "missing release-plz.toml accepted"
        );
        assert!(!w.called().exists(), "release-plz ran on a refused config");
    }

    #[test]
    fn release_plz_chatter_stays_off_stdout() {
        let w = Work::new();
        let chatty = w.fake(
            "chatty",
            &format!("{BUMP}; {LOG}; printf '* `troupekit-trace`: 0.3.0 -> 0.3.1\\n'"),
        );
        let dir = w.repo("chatty");
        let mut chatter = Vec::new();
        assert_eq!(
            update(&dir, "release/0.3", &chatty, &mut chatter),
            Ok(Some("release-update/0.3.1".into()))
        );
        assert!(
            String::from_utf8_lossy(&chatter).contains("troupekit-trace"),
            "release-plz stdout was not kept off stdout"
        );
    }

    #[test]
    fn only_release_refs_are_accepted() {
        let w = Work::new();
        let dir = w.repo("ref");
        for reference in [
            "main",
            "release/1.0",
            "release/0.3/x",
            "feat/release/0.3",
            "release/0.3 ",
            "release/0.",
        ] {
            assert_eq!(
                update(&dir, reference, &w.spy(), &mut Vec::new()),
                Err(2),
                "ref '{reference}' accepted"
            );
        }
        assert!(!w.called().exists(), "release-plz ran for a refused ref");
    }

    #[test]
    fn bad_updates_are_undone_and_not_committed() {
        let w = Work::new();
        let cases = [
            ("wide", format!("{BUMP}; {LOG}; echo x >> src/lib.rs")),
            ("nolog", BUMP.to_string()),
            ("same", r#"printf "\n## [0.3.0] - 2026-11-28\n\n### Fixed\n\n- A fix\n" >> CHANGELOG.md"#.to_string()),
            ("down", r#"sed -i.bak "s/0.3.0/0.2.9/" Cargo.toml && rm Cargo.toml.bak; printf "\n## [0.2.9] - 2026-11-28\n" >> CHANGELOG.md"#.to_string()),
            ("untracked", format!("{BUMP}; {LOG}; echo x > build.rs")),
        ];
        for (name, body) in cases {
            let fake = w.fake(name, &body);
            let dir = w.repo(name);
            assert_eq!(
                update(&dir, "release/0.3", &fake, &mut Vec::new()),
                Err(1),
                "{name} accepted"
            );
            assert_eq!(commits(&dir), "1", "{name} was committed");
            assert_eq!(
                tgit(&dir, &["status", "--porcelain"]),
                "",
                "{name} left a dirty tree"
            );
        }
    }

    #[test]
    fn no_op_prints_nothing_and_dirty_tree_is_refused() {
        let w = Work::new();
        let noop = w.fake("noop", ":");
        let dir = w.repo("noop");
        assert_eq!(
            update(&dir, "release/0.3", &noop, &mut Vec::new()),
            Ok(None)
        );
        assert_eq!(commits(&dir), "1");

        let dir = w.repo("dirty");
        std::fs::write(dir.join("src/lib.rs"), "y\n").unwrap();
        assert_eq!(
            update(&dir, "release/0.3", &w.spy(), &mut Vec::new()),
            Err(1),
            "dirty tree accepted"
        );
        assert!(!w.called().exists(), "release-plz ran on a dirty tree");
    }

    #[test]
    fn workspace_version_reads_only_the_package_table() {
        let text = "[package]\nversion = \"9.9.9\"\n[workspace.package]\nedition = \"2021\"\nversion = \"0.3.2\"\n[x]\nversion = \"1.0.0\"\n";
        assert_eq!(workspace_version(text), "0.3.2");
        assert_eq!(
            workspace_version("[workspace.package]\n[x]\nversion = \"1\"\n"),
            ""
        );
        assert_eq!(parse("0.3.10"), Some((0, 3, 10)));
        assert!(parse("1.0.0").is_none() && parse("0.3").is_none() && parse("0.3.x").is_none());
        assert!(parse("0.3.10") > parse("0.3.9"), "numeric, not text, order");
    }
}
