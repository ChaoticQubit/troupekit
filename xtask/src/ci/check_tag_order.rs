//! `cargo xtask check-tag-order <tag>`: every `v*` tag with a lower version
//! than `<tag>` is an ancestor of `<tag>`'s commit, so a release never
//! skips a version that stores already hold. Exits 1 naming each lower tag
//! that is not an ancestor, each `v*` tag that is not `vMAJOR.MINOR.PATCH`,
//! and a malformed `<tag>`.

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
    let target = format!("{tag}^{{commit}}");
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
            .nth(0)
            .expect("step body");
        assert!(!step.contains("if:"), "{step}");
        assert!(
            step.contains(
                "git -c gpg.ssh.allowedSignersFile=.github/allowed_signers verify-tag \"$TAG\""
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
