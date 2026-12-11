//! `cargo xtask check-tag-order <tag>`: every `v*` tag with a lower version
//! than `<tag>` is an ancestor of `<tag>`'s commit, so a release never
//! skips a version that stores already hold. Exits 1 naming each lower tag
//! that is not an ancestor, each `v*` tag that is not `vMAJOR.MINOR.PATCH`,
//! a malformed `<tag>` and a `<tag>` that does not resolve to a commit.

use std::path::Path;

use super::{capture, code, fail, git, quiet_ok};

type Version = (u64, u64, u64);

/// Parses `vMAJOR.MINOR.PATCH`. Input: a tag name. Output: the three
/// numbers, or None when the name has another shape or a number that is
/// empty, signed, padded with zeros or too large.
fn parse(tag: &str) -> Option<Version> {
    let mut parts = tag.strip_prefix('v')?.split('.');
    let mut next = || {
        let part = parts.next()?;
        let plain = !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'));
        if plain {
            part.parse::<u64>().ok()
        } else {
            None
        }
    };
    let version = (next()?, next()?, next()?);
    if parts.next().is_some() {
        return None;
    }
    Some(version)
}

/// Picks the tags to compare. Input: the target tag and every `v*` tag.
/// Output: the tags with a lower version, lowest first, or one message
/// naming every tag that does not parse.
fn lower_tags(target: &str, all: &[String]) -> Result<Vec<String>, String> {
    let want = parse(target).ok_or_else(|| format!("not a vMAJOR.MINOR.PATCH tag: {target}"))?;
    let mut lower = Vec::new();
    let mut bad = Vec::new();
    for tag in all {
        match parse(tag) {
            Some(v) if v < want => lower.push((v, tag.clone())),
            Some(_) => {}
            None => bad.push(format!("not a vMAJOR.MINOR.PATCH tag: {tag}")),
        }
    }
    if !bad.is_empty() {
        return Err(bad.join("\n"));
    }
    lower.sort();
    Ok(lower.into_iter().map(|(_, tag)| tag).collect())
}

/// Runs the command. Input: the tag being released. Output: the exit code.
///
/// # Errors
///
/// Never returns Err; failures are exit codes after a message on stderr.
pub fn main(args: &[String]) -> Result<u8, String> {
    let [tag] = args else {
        return code(Err(fail(2, "usage: cargo xtask check-tag-order <tag>")));
    };
    code(check(Path::new("."), tag).and_then(|missing| {
        if missing.is_empty() {
            println!("tag order ok");
            return Ok(());
        }
        for m in &missing {
            eprintln!("{m} is not an ancestor of {tag}");
        }
        Err(fail(
            1,
            &format!(
                "{} earlier tag(s) missing from the history of {tag}",
                missing.len()
            ),
        ))
    }))
}

/// Resolves the tag to its commit. Input: the repository and the tag.
/// Output: the commit id, or one message naming a tag that does not resolve.
fn resolve_target(dir: &Path, tag: &str) -> Result<String, String> {
    let spec = format!("{tag}^{{commit}}");
    let out = git(dir, &["rev-parse", "--verify", "--quiet", &spec])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && !id.is_empty() {
        Ok(id)
    } else {
        Err(format!("tag {tag} does not resolve to a commit"))
    }
}

/// Compares a tag with every lower tag. Input: the repository and the tag.
/// Output: the lower tags that are not its ancestors, or the exit code.
fn check(dir: &Path, tag: &str) -> Result<Vec<String>, u8> {
    let listed = capture(&mut git(dir, &["tag", "--list", "v*"]))?;
    let all: Vec<String> = listed
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let lower = lower_tags(tag, &all).map_err(|m| fail(1, &m))?;
    let target = resolve_target(dir, tag).map_err(|m| fail(1, &m))?;
    let mut missing = Vec::new();
    for earlier in lower {
        println!("comparing {earlier}");
        let from = format!("{earlier}^{{commit}}");
        if !quiet_ok(&mut git(
            dir,
            &["merge-base", "--is-ancestor", &from, &target],
        )) {
            missing.push(earlier);
        }
    }
    Ok(missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::testing::git as run_git;

    fn tags(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn numeric_order_not_text_order() {
        let all = tags(&["v0.4.9", "v0.4.10", "v0.4.2"]);
        assert_eq!(
            lower_tags("v0.4.10", &all).unwrap(),
            tags(&["v0.4.2", "v0.4.9"])
        );
        assert!(parse("v0.4.10") > parse("v0.4.9"));
    }

    #[test]
    fn next_minor_needs_every_patch_of_the_last() {
        let all = tags(&["v0.4.0", "v0.4.1", "v0.4.4", "v0.5.0", "v0.5.1"]);
        assert_eq!(
            lower_tags("v0.5.0", &all).unwrap(),
            tags(&["v0.4.0", "v0.4.1", "v0.4.4"])
        );
    }

    #[test]
    fn first_tag_has_nothing_to_compare() {
        assert!(lower_tags("v0.1.0", &tags(&["v0.1.0"])).unwrap().is_empty());
    }

    #[test]
    fn malformed_input_fails() {
        for bad in [
            "0.4.1",
            "v0.4",
            "v0.4.1.2",
            "v0.4.x",
            "v0.4.01",
            "v-1.0.0",
            "v0.4.1-rc1",
            "",
        ] {
            assert!(parse(bad).is_none(), "{bad}");
            assert!(lower_tags(bad, &tags(&["v0.1.0"])).is_err(), "{bad}");
        }
        let err = lower_tags("v0.4.0", &tags(&["v0.3.0", "v0.4.0-rc1"])).unwrap_err();
        assert!(err.contains("v0.4.0-rc1"), "{err}");
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        dir
    }

    fn commit_tagged(dir: &Path, name: &str, tag: &str) {
        std::fs::write(dir.join(name), name).expect("write");
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "-q", "-m", name]);
        run_git(dir, &["tag", tag]);
    }

    #[test]
    fn linear_history_passes() {
        let dir = repo();
        commit_tagged(dir.path(), "a", "v0.4.0");
        commit_tagged(dir.path(), "b", "v0.4.1");
        commit_tagged(dir.path(), "c", "v0.4.2");
        assert_eq!(check(dir.path(), "v0.4.2"), Ok(vec![]));
        assert_eq!(check(dir.path(), "v0.4.0"), Ok(vec![]));
    }

    #[test]
    fn tag_lacking_an_earlier_tag_fails_naming_it() {
        let dir = repo();
        commit_tagged(dir.path(), "a", "v0.4.0");
        run_git(dir.path(), &["switch", "-q", "-c", "side"]);
        commit_tagged(dir.path(), "b", "v0.4.1");
        run_git(dir.path(), &["switch", "-q", "main"]);
        commit_tagged(dir.path(), "c", "v0.4.4");
        assert_eq!(check(dir.path(), "v0.4.4"), Ok(vec!["v0.4.1".to_string()]));
    }

    #[test]
    fn unparsable_listed_tag_fails() {
        let dir = repo();
        commit_tagged(dir.path(), "a", "v0.4.0");
        commit_tagged(dir.path(), "b", "v0.4.1");
        run_git(dir.path(), &["tag", "vnext"]);
        assert_eq!(check(dir.path(), "v0.4.1"), Err(1));
    }

    #[test]
    fn unknown_target_tag_fails_once_naming_it() {
        let dir = repo();
        commit_tagged(dir.path(), "a", "v0.4.0");
        commit_tagged(dir.path(), "b", "v0.4.1");
        commit_tagged(dir.path(), "c", "v0.4.2");
        let msg = resolve_target(dir.path(), "v9.9.9").unwrap_err();
        assert!(msg.contains("v9.9.9"), "{msg}");
        assert!(!msg.contains("ancestor"), "{msg}");
        assert_eq!(check(dir.path(), "v9.9.9"), Err(1));
    }

    #[test]
    fn known_target_tag_resolves_to_its_commit() {
        let dir = repo();
        commit_tagged(dir.path(), "a", "v0.4.0");
        let head = run_git(dir.path(), &["rev-parse", "HEAD"]);
        assert_eq!(resolve_target(dir.path(), "v0.4.0").unwrap(), head.trim());
    }

    #[test]
    fn release_workflow_reads_only_the_tag_header() {
        let yml = include_str!("../../../.github/workflows/release.yml");
        let start = yml.find("- name: tag object").expect("tag object step");
        let step = yml[start..].split("\n      - ").next().expect("step body");
        let kind = step
            .find("git cat-file -t \"$TAGOBJ\"")
            .expect("object type checked");
        assert!(step.contains("not an annotated tag"), "{step}");
        let header = step
            .find("sed -n '/^$/,$d;s/^tag //p'")
            .expect("header-only read");
        assert!(step.contains("shell: bash"), "{step}");
        assert!(!step.contains("grep -Fqx"), "{step}");
        assert!(kind < header, "{step}");
    }

    #[test]
    fn release_workflow_binds_tag_object_to_commit() {
        let yml = include_str!("../../../.github/workflows/release.yml");
        let start = yml.find("- name: tag object").expect("tag object step");
        let step = yml[start..].split("\n      - ").next().expect("step body");
        let save = step
            .find("TAGOBJ=$(git rev-parse \"$TAG\")")
            .expect("tag object saved");
        assert!(step.contains(">> \"$GITHUB_ENV\""), "{step}");
        let sha = step
            .find("git rev-parse \"$TAG^{commit}\"")
            .expect("peeled commit read");
        assert!(step.contains("\"$GITHUB_SHA\""), "{step}");
        assert!(step.contains("exit 1"), "{step}");
        let name = step
            .find("git cat-file tag \"$TAGOBJ\"")
            .expect("tag body read");
        assert!(step.contains("tag $TAG"), "{step}");
        assert!(save < sha && sha < name, "{step}");
    }

    #[test]
    fn tag_name_check_survives_a_large_tag_object_under_pipefail() {
        let yml = include_str!("../../../.github/workflows/release.yml");
        let start = yml.find("- name: tag object").expect("tag object step");
        let step = yml[start..].split("\n      - ").next().expect("step body");
        assert!(step.contains("shell: bash"), "{step}");
        let lines: Vec<&str> = step.lines().map(str::trim).collect();
        let first = lines
            .iter()
            .position(|l| l.contains("git cat-file tag \"$TAGOBJ\""))
            .expect("tag body read");
        let last = first
            + lines[first..]
                .iter()
                .position(|l| *l == "fi")
                .expect("name check closes");
        let script = format!(
            "set -eo pipefail\n{}\necho ok",
            lines[first..=last].join("\n")
        );
        let dir = repo();
        commit_tagged(dir.path(), "a", "v0.4.0");
        let body = "x".repeat(200_000);
        assert!(
            body.len() > 131_072,
            "old -m argument exceeded MAX_ARG_STRLEN"
        );
        let msg_file = dir.path().join(".git").join("TAGMSG_LARGE");
        std::fs::write(&msg_file, &body).expect("write tag message");
        let msg_path = msg_file.to_str().expect("utf8 path");
        run_git(dir.path(), &["tag", "-a", "-F", msg_path, "v0.4.1"]);
        let obj = run_git(dir.path(), &["rev-parse", "v0.4.1"]);
        let size: usize = run_git(dir.path(), &["cat-file", "-s", obj.trim()])
            .trim()
            .parse()
            .expect("object size");
        assert!(
            size > 65_536,
            "tag object must exceed a pipe buffer: {size}"
        );
        let run = |tag: &str| {
            std::process::Command::new("bash")
                .args(["-c", &script])
                .current_dir(dir.path())
                .env("TAGOBJ", obj.trim())
                .env("TAG", tag)
                .output()
                .expect("bash")
        };
        for _ in 0..5 {
            let out = run("v0.4.1");
            assert!(out.status.success(), "{script}");
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
        }
        assert!(!run("v0.4.2").status.success());
        run_git(
            dir.path(),
            &["tag", "-a", "-m", "subject\n\ntag v0.4.3", "v0.4.4"],
        );
        let obj = run_git(dir.path(), &["rev-parse", "v0.4.4"]);
        let spoof = std::process::Command::new("bash")
            .args(["-c", &script])
            .current_dir(dir.path())
            .env("TAGOBJ", obj.trim())
            .env("TAG", "v0.4.3")
            .output()
            .expect("bash");
        assert!(
            !spoof.status.success(),
            "message line must not name the tag"
        );
    }

    #[test]
    fn release_workflow_rechecks_tag_object_after_fetch() {
        let yml = include_str!("../../../.github/workflows/release.yml");
        let start = yml
            .find("- name: earlier version tags are ancestors")
            .expect("ancestor step");
        let step = yml[start..].split("\n      - ").next().expect("step body");
        let fetch = step.find("git fetch --force --tags origin").expect("fetch");
        let recheck = step.find("\"$TAGOBJ\"").expect("tag object recheck");
        let check = step
            .find("cargo xtask check-tag-order \"$TAG\"")
            .expect("order check");
        assert!(step.contains("git rev-parse \"$TAG\""), "{step}");
        assert!(fetch < recheck && recheck < check, "{step}");
    }

    #[test]
    fn release_workflow_checks_order_after_main_check() {
        let yml = include_str!("../../../.github/workflows/release.yml");
        let main_at = yml
            .find("name: tag is on main")
            .expect("tag is on main step");
        let fetch_at = yml
            .find("git fetch --force --tags origin")
            .expect("fetch all tags");
        let check_at = yml
            .find("cargo xtask check-tag-order \"$TAG\"")
            .expect("tag order check");
        assert!(main_at < fetch_at, "fetch runs after the main check");
        assert!(fetch_at < check_at, "check runs after the fetch");
    }

    #[test]
    fn release_workflow_requires_signed_tag_unconditionally() {
        let yml = include_str!("../../../.github/workflows/release.yml");
        let anc_at = yml
            .find("earlier version tags are ancestors")
            .expect("ancestor step");
        let step_at = yml.find("- name: signed tag").expect("signed tag step");
        assert!(anc_at < step_at, "signed tag runs after the ancestor step");
        let step = yml[step_at..]
            .split("\n      - ")
            .next()
            .expect("step body");
        assert!(!step.contains("if:"), "{step}");
        assert!(
            step.contains(
                "git -c gpg.ssh.allowedSignersFile=.github/allowed_signers verify-tag \"$TAGOBJ\""
            ),
            "{step}"
        );
    }

    #[test]
    fn allowed_signers_lists_ssh_ed25519_keys() {
        let signers = include_str!("../../../.github/allowed_signers");
        let lines: Vec<&str> = signers.lines().filter(|l| !l.trim().is_empty()).collect();
        assert!(!lines.is_empty());
        for line in lines {
            let f: Vec<&str> = line.split(' ').collect();
            assert_eq!(f.len(), 4, "{line}");
            assert!(!f[0].is_empty(), "{line}");
            assert_eq!(f[1], "namespaces=\"git\"", "{line}");
            assert_eq!(f[2], "ssh-ed25519", "{line}");
            assert!(
                !f[3].is_empty()
                    && f[3]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='),
                "{line}"
            );
        }
    }
}
