//! `cargo xtask release-update <release/0.x>`: runs `release-plz update`
//! (or $RELEASE_PLZ) with git_only and the v{{ version }} tag name added to
//! a copy of release-plz.toml, checks it changed only manifests, the lock
//! file and the changelog, raised the workspace version and wrote its
//! changelog section (on a patch ref release/0.N.P, any other version is
//! replaced by 0.N.P through `set-version`), then commits on release-update/<version> and prints
//! that branch. Prints nothing when there is nothing to release.

use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use regex::Regex;

use super::{capture, code, fail, git, release_file, run, status_code};

static VERSION_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^version *= *"([^"]*)""#).expect("version pattern"));
static PACKAGE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^[[:space:]]*name[[:space:]]*=[[:space:]]*"([^"]+)""#).expect("name pattern")
});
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
pub(crate) fn workspace_version(manifest: &str) -> String {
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

/// Whether a ref is a release branch "release/0.N" or a patch branch
/// "release/0.N.P". Input: the ref. Output: true when every part is digits.
fn release_ref(reference: &str) -> bool {
    reference.strip_prefix("release/0.").is_some_and(|rest| {
        let parts: Vec<&str> = rest.split('.').collect();
        parts.len() <= 2
            && parts
                .iter()
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The version a patch ref names. Input: the ref. Output: "0.N.P" for
/// "release/0.N.P", None for a minor ref "release/0.N".
fn patch_target(reference: &str) -> Option<String> {
    let rest = reference.strip_prefix("release/")?;
    (rest.split('.').count() == 3).then(|| rest.to_string())
}

/// The update config: release-plz.toml with git_only and git_tag_name set
/// under [workspace], and git_only = false for every package with
/// release = false or named in `new`, so release-plz drops or releases
/// those packages from the registry instead of looking them up at the last
/// tag, where they do not exist. A `new` package without a [[package]]
/// table gets one at the end. Input: the file text and the new package
/// names. Output: the new text.
fn update_config(text: &str, new: &[String]) -> String {
    const FIRST_RELEASE: &str =
        "git_only = false\ngit_tag_name = \"{{ package }}-v{{ version }}\"\n";
    let mut sections: Vec<Vec<&str>> = vec![Vec::new()];
    for line in text.lines() {
        let bare: String = line.split_whitespace().collect();
        if bare.starts_with('[') {
            sections.push(Vec::new());
        }
        sections.last_mut().expect("one section").push(line);
    }
    let mut out = String::new();
    let mut tabled: Vec<String> = Vec::new();
    for section in &sections {
        let mut lines = section.iter();
        let Some(head) = lines.next() else {
            continue;
        };
        out.push_str(head);
        out.push('\n');
        if *head == "[workspace]" {
            out.push_str("git_only = true\ngit_tag_name = \"v{{ version }}\"\n");
        }
        let mut body = String::new();
        for line in lines {
            body.push_str(line);
            body.push('\n');
        }
        let bare_head: String = head.split_whitespace().collect();
        if bare_head == "[[package]]" {
            let name = section
                .iter()
                .find_map(|l| PACKAGE_NAME.captures(l).map(|c| c[1].to_string()));
            let unreleased = section
                .iter()
                .any(|l| l.split_whitespace().collect::<String>() == "release=false");
            let is_new = name.as_ref().is_some_and(|n| new.contains(n));
            if let Some(n) = name {
                tabled.push(n);
            }
            if is_new {
                out.push_str(FIRST_RELEASE);
            } else if unreleased {
                out.push_str("git_only = false\n");
            }
        }
        out.push_str(&body);
    }
    for name in new.iter().filter(|n| !tabled.contains(n)) {
        out.push_str(&format!(
            "\n[[package]]\nname = \"{name}\"\n{FIRST_RELEASE}"
        ));
    }
    out
}

/// The members whose manifest is absent at the last tag. Input: the
/// members as (package name, manifest path) and the paths in the tag's
/// tree. Output: the new package names, in member order.
fn new_since_tag(members: &[(String, String)], at_tag: &HashSet<String>) -> Vec<String> {
    members
        .iter()
        .filter(|(_, manifest)| !at_tag.contains(manifest))
        .map(|(name, _)| name.clone())
        .collect()
}

/// The workspace members at HEAD, read from the root manifest's
/// `members`, where each entry is a directory or `dir/*`. Input: the
/// repository. Output: (package name, manifest path) pairs, or the exit code.
fn members(dir: &Path) -> Result<Vec<(String, String)>, u8> {
    let root: toml::Table = capture(&mut git(dir, &["show", "HEAD:Cargo.toml"]))?
        .parse()
        .map_err(|e| fail(1, &format!("Cargo.toml at HEAD: {e}")))?;
    let Some(patterns) = root
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let files = capture(&mut git(dir, &["ls-tree", "-r", "--name-only", "HEAD"]))?;
    let mut manifests: Vec<&str> = Vec::new();
    for pattern in patterns.iter().filter_map(toml::Value::as_str) {
        match pattern.strip_suffix("/*") {
            Some(parent) => manifests.extend(files.lines().filter(|f| {
                f.strip_prefix(parent)
                    .and_then(|r| r.strip_prefix('/'))
                    .and_then(|r| r.strip_suffix("/Cargo.toml"))
                    .is_some_and(|d| !d.is_empty() && !d.contains('/'))
            })),
            None => {
                let manifest = format!("{pattern}/Cargo.toml");
                manifests.extend(files.lines().filter(|f| *f == manifest));
            }
        }
    }
    let mut out = Vec::new();
    for manifest in manifests {
        let table: toml::Table = capture(&mut git(dir, &["show", &format!("HEAD:{manifest}")]))?
            .parse()
            .map_err(|e| fail(1, &format!("{manifest}: {e}")))?;
        if let Some(name) = table
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        {
            out.push((name.to_string(), manifest.to_string()));
        }
    }
    Ok(out)
}

/// The latest v0.x.y tag merged into HEAD, the tag release-plz finds
/// with git_tag_name "v{{ version }}". Input: the repository. Output: the
/// tag, None when there is none, or the exit code.
fn last_tag(dir: &Path) -> Result<Option<String>, u8> {
    let tags = capture(&mut git(
        dir,
        &["tag", "-l", "v*", "--merged", "HEAD", "--sort=-v:refname"],
    ))?;
    Ok(tags
        .lines()
        .find(|t| t.strip_prefix('v').and_then(parse).is_some())
        .map(str::to_string))
}

/// The members new since the last tag. Input: the repository and that
/// tag. Output: the new package names, none without a tag.
fn new_members(dir: &Path, tag: Option<&str>) -> Result<Vec<String>, u8> {
    let Some(tag) = tag else {
        return Ok(Vec::new());
    };
    let at_tag: HashSet<String> = capture(&mut git(dir, &["ls-tree", "-r", "--name-only", tag]))?
        .lines()
        .map(str::to_string)
        .collect();
    Ok(new_since_tag(&members(dir)?, &at_tag))
}

/// Undoes release-plz's edits. Input: the repository; `clean` also removes
/// untracked files.
fn undo(dir: &Path, clean: bool) {
    let _ = run(&mut git(dir, &["reset", "-q", "--hard"]));
    if clean {
        let _ = run(&mut git(dir, &["clean", "-qfd"]));
    }
}

/// Checks the working tree holds only release files and a CHANGELOG.md
/// change, undoing the edits when it does not. Input: the repository.
/// Output: nothing, or the exit code.
fn check_files(dir: &Path) -> Result<(), u8> {
    let porcelain = capture(&mut git(dir, &["status", "--porcelain"]))?;
    let changed: Vec<&str> = porcelain
        .lines()
        .map(|l| l.get(3..).unwrap_or(""))
        .collect();
    let outside: Vec<&str> = changed
        .iter()
        .copied()
        .filter(|p| !release_file(p))
        .collect();
    if !outside.is_empty() {
        let message = format!(
            "release-plz changed files outside manifests and changelog:\n{}",
            outside.join("\n")
        );
        undo(dir, true);
        return Err(fail(1, &message));
    }
    if !changed.contains(&"CHANGELOG.md") {
        undo(dir, false);
        return Err(fail(1, "release-plz wrote no CHANGELOG.md section"));
    }
    Ok(())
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
            &format!("refused ref '{reference}': only release/0.x or release/0.x.y"),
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
    let tag = last_tag(dir)?;
    let head = workspace_version(&capture(&mut git(dir, &["show", "HEAD:Cargo.toml"]))?);
    let Some(head_num) = parse(&head) else {
        return Err(fail(
            1,
            &format!("unreadable workspace version '{head}' at HEAD"),
        ));
    };
    let (before, before_num) = match &tag {
        Some(t) => (
            t[1..].to_string(),
            parse(&t[1..]).expect("last_tag returns a parsed tag"),
        ),
        None => (head.clone(), head_num),
    };
    let target = patch_target(reference);
    if let Some(t) = &target {
        let t_num = parse(t).expect("release_ref accepts digits only");
        if t_num <= before_num {
            return Err(fail(
                1,
                &format!("{reference} is not above the last tag v{before}"),
            ));
        }
    }
    let mut config =
        tempfile::NamedTempFile::new().map_err(|e| fail(1, &format!("temp config: {e}")))?;
    config
        .write_all(update_config(&config_text, &new_members(dir, tag.as_deref())?).as_bytes())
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
    if porcelain.is_empty() {
        eprintln!("nothing to release on {reference}");
        return Ok(None);
    }
    check_files(dir)?;
    let read_version =
        || workspace_version(&std::fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default());
    let mut version = read_version();
    if let Some(t) = target.as_deref().filter(|t| *t != version) {
        let wrong = version.clone();
        let set = Command::new(release_plz)
            .current_dir(dir)
            .args(["set-version", t])
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .map_err(|e| {
                undo(dir, true);
                fail(127, &format!("{release_plz}: {e}"))
            })?;
        let _ = chatter.write_all(&set.stdout);
        if !set.status.success() {
            undo(dir, true);
            return Err(status_code(set.status));
        }
        check_files(dir)?;
        version = read_version();
        if version != t {
            undo(dir, true);
            return Err(fail(
                1,
                &format!(
                    "release-plz update gave {wrong} and set-version {t} left {version}; {reference} must ship {t}"
                ),
            ));
        }
    }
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
    if version_num < head_num {
        undo(dir, true);
        return Err(fail(
            1,
            &format!("workspace version {version} is below {head} at HEAD"),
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

    const PATCH_BUMP: &str = r#"sed -i.bak "s/0.4.4/0.4.5/" Cargo.toml && rm Cargo.toml.bak; printf "\n## [0.4.5] - 2026-12-01\n\n### Fixed\n\n- A fix\n" >> CHANGELOG.md"#;
    const SET_OK: &str = r#"sed -i.bak "s/0.4.5/$2/" Cargo.toml && rm Cargo.toml.bak; sed -i.bak "s/## \[0.4.5\]/## [$2]/" CHANGELOG.md && rm CHANGELOG.md.bak"#;

    fn patch_fake(w: &Work, name: &str, update_body: &str, set_body: &str) -> String {
        let path = w.path().join(format!("fake-{name}"));
        let args = w.path().join("set-args");
        script(
            &path,
            &format!(
                "#!/bin/sh\nset -eu\ncase \"$1\" in\nupdate) {update_body} ;;\nset-version) echo \"$*\" >> \"{}\"; {set_body} ;;\n*) exit 9 ;;\nesac\n",
                args.display()
            ),
        );
        path.to_string_lossy().into_owned()
    }

    fn tagged_patch_repo(w: &Work, name: &str) -> PathBuf {
        let dir = w.repo(name);
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace.package]\nversion = \"0.4.4\"\n",
        )
        .unwrap();
        tgit(&dir, &["commit", "-qam", "chore(release): 0.4.4"]);
        tgit(&dir, &["tag", "v0.4.4"]);
        dir
    }

    fn set_args(w: &Work) -> String {
        std::fs::read_to_string(w.path().join("set-args")).unwrap_or_default()
    }

    #[test]
    fn a_patch_ref_whose_update_lands_below_sets_its_own_version() {
        let w = Work::new();
        let fake = patch_fake(&w, "below", PATCH_BUMP, SET_OK);
        let dir = tagged_patch_repo(&w, "below");
        assert_eq!(
            update(&dir, "release/0.4.6", &fake, &mut Vec::new()),
            Ok(Some("release-update/0.4.6".into()))
        );
        assert_eq!(set_args(&w), "set-version 0.4.6\n");
        assert_eq!(
            workspace_version(&std::fs::read_to_string(dir.join("Cargo.toml")).unwrap()),
            "0.4.6"
        );
        let log = std::fs::read_to_string(dir.join("CHANGELOG.md")).unwrap();
        assert!(
            log.contains("## [0.4.6]") && !log.contains("## [0.4.5]"),
            "{log}"
        );
        assert_eq!(
            tgit(&dir, &["log", "-1", "--format=%s"]),
            "chore(release): set the workspace version to 0.4.6 and update the changelog"
        );
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
    }

    #[test]
    fn a_patch_ref_whose_update_is_right_skips_set_version() {
        let w = Work::new();
        let body = PATCH_BUMP.replace("0.4.5", "0.4.6");
        let fake = patch_fake(&w, "right", &body, "exit 7");
        let dir = tagged_patch_repo(&w, "right");
        assert_eq!(
            update(&dir, "release/0.4.6", &fake, &mut Vec::new()),
            Ok(Some("release-update/0.4.6".into()))
        );
        assert_eq!(set_args(&w), "");
    }

    #[test]
    fn a_set_version_that_misses_the_target_is_undone() {
        let w = Work::new();
        let fake = patch_fake(&w, "miss", PATCH_BUMP, ":");
        let dir = tagged_patch_repo(&w, "miss");
        let before = commits(&dir);
        assert_eq!(
            update(&dir, "release/0.4.6", &fake, &mut Vec::new()),
            Err(1)
        );
        assert_eq!(set_args(&w), "set-version 0.4.6\n");
        assert_eq!(commits(&dir), before);
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
    }

    #[test]
    fn a_patch_ref_not_above_the_last_tag_is_refused_before_release_plz() {
        let w = Work::new();
        let dir = tagged_patch_repo(&w, "stale");
        for reference in ["release/0.4.4", "release/0.4.3"] {
            assert_eq!(
                update(&dir, reference, &w.spy(), &mut Vec::new()),
                Err(1),
                "{reference} accepted"
            );
        }
        assert!(
            !w.called().exists(),
            "release-plz ran for a stale patch ref"
        );
    }

    #[test]
    fn unreleased_packages_skip_the_git_only_tag_lookup() {
        let text = "[workspace]\nrelease_always = true\n\n[[package]]\nname = \"troupekit\"\nchangelog_update = true\n\n[[package]]\nname = \"xtask\"\nrelease = false\n\n[[package]]\nname = \"troupekit-e2e\"\nrelease = false\n\n[changelog]\nheader = \"h\"\n";
        let config: toml::Table = update_config(text, &[]).parse().unwrap();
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
    fn first_releases_do_not_inherit_the_workspace_tag() {
        let text = r#"[workspace]
[[package]]
name = "existing"
[[package]]
name = "declared"
"#;
        let new = ["declared".to_owned(), "implicit".to_owned()];
        let config: toml::Table = update_config(text, &new).parse().unwrap();
        assert_eq!(
            config["workspace"]["git_tag_name"].as_str(),
            Some("v{{ version }}")
        );
        let packages = config["package"].as_array().unwrap();
        assert_eq!(packages.len(), 3);
        for package in packages {
            let tag = package.get("git_tag_name").and_then(toml::Value::as_str);
            match package["name"].as_str().unwrap() {
                "existing" => assert_eq!(tag, None),
                "declared" | "implicit" => assert_eq!(tag, Some("{{ package }}-v{{ version }}")),
                other => panic!("unexpected package {other}"),
            }
        }
    }

    #[test]
    fn crates_new_since_the_last_tag_take_the_registry_path() {
        let member = |n: &str| (n.to_string(), format!("crates/{n}/Cargo.toml"));
        let members = [
            member("troupekit"),
            member("troupekit-ffi"),
            member("troupekit-ffi-core"),
            member("troupekit-py"),
            member("troupekit-e2e"),
            ("xtask".to_string(), "xtask/Cargo.toml".to_string()),
        ];
        let at_tag: HashSet<String> = [
            "Cargo.toml",
            "crates/troupekit/Cargo.toml",
            "xtask/Cargo.toml",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let new = new_since_tag(&members, &at_tag);
        assert_eq!(
            new,
            [
                "troupekit-ffi",
                "troupekit-ffi-core",
                "troupekit-py",
                "troupekit-e2e"
            ]
        );
        let text = "[workspace]\nrelease_always = true\n\n[[package]]\nname = \"troupekit\"\n\n[[package]]\nname = \"xtask\"\nrelease = false\n\n[[package]]\nname = \"troupekit-e2e\"\nrelease = false\n\n[changelog]\nheader = \"h\"\n";
        let config: toml::Table = update_config(text, &new).parse().unwrap();
        let packages = config["package"].as_array().unwrap();
        let git_only = |name: &str| {
            let found: Vec<_> = packages
                .iter()
                .filter(|p| p["name"].as_str() == Some(name))
                .collect();
            assert_eq!(found.len(), 1, "{name} has {} tables", found.len());
            found[0].get("git_only").and_then(toml::Value::as_bool)
        };
        for name in [
            "troupekit-ffi",
            "troupekit-ffi-core",
            "troupekit-py",
            "troupekit-e2e",
            "xtask",
        ] {
            assert_eq!(git_only(name), Some(false), "{name}");
        }
        assert_eq!(git_only("troupekit"), None);
        assert_eq!(config["workspace"]["git_only"].as_bool(), Some(true));
        assert_eq!(config["changelog"]["header"].as_str(), Some("h"));
    }

    /// A repository tagged `tag` whose HEAD workspace version is `head`,
    /// updated by a fake release-plz that sets `out` and writes its
    /// changelog section. Output: the update's result.
    fn bounded(name: &str, tag: &str, head: &str, out: &str) -> Result<Option<String>, u8> {
        let w = Work::new();
        let fake = w.fake(
            name,
            &format!(
                r#"sed -i.bak "s/{head}/{out}/" Cargo.toml && rm Cargo.toml.bak; printf "\n## [{out}] - 2026-12-01\n\n### Added\n\n- A feature\n" >> CHANGELOG.md"#
            ),
        );
        let dir = w.repo(name);
        tgit(&dir, &["tag", tag]);
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[workspace.package]\nversion = \"{head}\"\n"),
        )
        .unwrap();
        tgit(&dir, &["commit", "-qam", "chore(release): set the version"]);
        update(&dir, "release/0.4", &fake, &mut Vec::new())
    }

    #[test]
    fn a_version_below_head_is_refused_even_above_the_tag() {
        assert_eq!(bounded("below", "v0.3.2", "0.4.0", "0.3.3"), Err(1));
    }

    #[test]
    fn a_version_equal_to_head_above_the_tag_is_allowed() {
        assert_eq!(
            bounded("equal", "v0.3.2", "0.4.0", "0.4.0"),
            Ok(Some("release-update/0.4.0".into()))
        );
    }

    #[test]
    fn a_version_equal_to_the_tag_is_refused() {
        assert_eq!(bounded("tagged", "v0.4.0", "0.4.0", "0.4.0"), Err(1));
    }

    #[test]
    fn a_hand_set_version_counts_against_the_last_tag() {
        let w = Work::new();
        let keep = w.fake(
            "keep",
            r#"printf "\n## [0.4.0] - 2026-11-29\n\n### Added\n\n- A feature\n" >> CHANGELOG.md"#,
        );
        let dir = w.repo("hand");
        tgit(&dir, &["tag", "v0.3.2"]);
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace.package]\nversion = \"0.4.0\"\n",
        )
        .unwrap();
        tgit(
            &dir,
            &[
                "commit",
                "-qam",
                "chore(release): set the workspace version to 0.4.0",
            ],
        );
        assert_eq!(
            update(&dir, "release/0.4", &keep, &mut Vec::new()),
            Ok(Some("release-update/0.4.0".into()))
        );
        let dir = w.repo("released");
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace.package]\nversion = \"0.4.0\"\n",
        )
        .unwrap();
        tgit(&dir, &["commit", "-qam", "chore(release): 0.4.0"]);
        tgit(&dir, &["tag", "v0.4.0"]);
        assert_eq!(
            update(&dir, "release/0.4", &keep, &mut Vec::new()),
            Err(1),
            "a version already tagged was released again"
        );
    }

    #[test]
    fn new_members_reads_the_tag_tree() {
        let w = Work::new();
        let dir = w.repo("tagged");
        let crate_at = |n: &str| {
            std::fs::create_dir_all(dir.join(format!("crates/{n}"))).unwrap();
            std::fs::write(
                dir.join(format!("crates/{n}/Cargo.toml")),
                format!("[package]\nname = \"{n}\"\n"),
            )
            .unwrap();
        };
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.package]\nversion = \"0.3.0\"\n",
        )
        .unwrap();
        crate_at("old");
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-qm", "chore: old"]);
        tgit(&dir, &["tag", "v0.3.2"]);
        crate_at("fresh");
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-qm", "feat: fresh"]);
        tgit(&dir, &["tag", "not-a-release"]);
        let tag = last_tag(&dir).unwrap();
        assert_eq!(tag.as_deref(), Some("v0.3.2"));
        assert_eq!(
            new_members(&dir, tag.as_deref()),
            Ok(vec!["fresh".to_string()])
        );
        assert_eq!(last_tag(&w.repo("untagged")), Ok(None));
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
            "release/0.4.",
            "release/0.4.1.2",
            "release/0.4.x",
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
    fn minor_and_patch_release_branches_are_release_refs() {
        for reference in ["release/0.4", "release/0.4.1", "release/0.12.30"] {
            assert!(release_ref(reference), "ref '{reference}' refused");
        }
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
        let text = "[package]\nversion = \"9.9.9\"\n[workspace.package]\nedition = \"2024\"\nversion = \"0.3.2\"\n[x]\nversion = \"1.0.0\"\n";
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
