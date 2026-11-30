//! `cargo xtask release-push <bundle> <release-update/0.x.y> <base-sha>`:
//! the write-token step of the release-update workflow. Checks that the
//! bundle holds exactly one commit on the dispatched SHA, touching only
//! manifests, the lock file and the changelog, and that the branch is new
//! on origin, then pushes it. The workflow runs a prebuilt, hash-checked
//! binary of this command, so the job holding the token runs no toolchain.

use std::path::Path;

use super::{capture, code, fail, git, quiet_ok, release_file, run};

/// Runs the command. Input: bundle path, branch and base SHA. Output: the
/// exit code; the pushed branch goes to stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    let [bundle, branch, base] = args else {
        return code(Err(fail(
            2,
            "usage: cargo xtask release-push <bundle> <release-update/0.x.y> <base-sha>",
        )));
    };
    code(push(Path::new("."), bundle, branch, base).map(|()| println!("{branch}")))
}

/// Whether a branch is "release-update/0.N.N". Input: the branch name.
fn update_branch(branch: &str) -> bool {
    let Some(version) = branch.strip_prefix("release-update/0.") else {
        return false;
    };
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether a string is a full lowercase hex commit SHA. Input: the text.
fn full_sha(base: &str) -> bool {
    base.len() == 40
        && base
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Checks the bundle and pushes its commit. Input: the checkout, bundle,
/// branch and base SHA. Output: Ok, or the exit code.
fn push(dir: &Path, bundle: &str, branch: &str, base: &str) -> Result<(), u8> {
    if !update_branch(branch) {
        return Err(fail(1, &format!("refused branch '{branch}'")));
    }
    if !full_sha(base) {
        return Err(fail(1, &format!("refused base '{base}'")));
    }
    if !quiet_ok(&mut git(dir, &["bundle", "verify", "-q", bundle])) {
        return Err(fail(1, "bundle does not verify against this checkout"));
    }
    run(&mut git(
        dir,
        &[
            "fetch",
            "-q",
            "--no-tags",
            bundle,
            &format!("refs/heads/{branch}"),
        ],
    ))?;
    let tip = capture(&mut git(dir, &["rev-parse", "FETCH_HEAD"]))?;
    let count = capture(&mut git(
        dir,
        &["rev-list", "--count", &format!("{base}..{tip}")],
    ));
    if count.as_deref() != Ok("1") {
        return Err(fail(1, "the bundle must hold one commit"));
    }
    let parent = capture(&mut git(dir, &["rev-parse", &format!("{tip}^")]));
    if parent.as_deref() != Ok(base) {
        return Err(fail(1, &format!("the bundle commit is not on {base}")));
    }
    let names = capture(&mut git(
        dir,
        &["diff", "--name-only", "--no-renames", base, &tip],
    ))?;
    let outside: Vec<&str> = names.lines().filter(|p| !release_file(p)).collect();
    if !outside.is_empty() {
        return Err(fail(
            1,
            &format!(
                "the bundle changes files outside manifests and changelog:\n{}",
                outside.join("\n")
            ),
        ));
    }
    if quiet_ok(&mut git(
        dir,
        &["ls-remote", "--exit-code", "--heads", "origin", branch],
    )) {
        return Err(fail(
            1,
            &format!("{branch} already exists on origin; merge or delete it first"),
        ));
    }
    run(&mut git(
        dir,
        &[
            "push",
            "-q",
            "origin",
            &format!("{tip}:refs/heads/{branch}"),
        ],
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::repo_root;
    use super::super::testing::git as tgit;
    use super::*;

    struct Fixture {
        _work: tempfile::TempDir,
        dst: PathBuf,
        bundles: PathBuf,
        base: String,
        built: String,
    }

    fn write(dir: &Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
    }

    fn append(dir: &Path, file: &str, text: &str) {
        let old = std::fs::read_to_string(dir.join(file)).unwrap();
        write(dir, file, &format!("{old}{text}"));
    }

    fn good(src: &Path) {
        let toml = std::fs::read_to_string(src.join("Cargo.toml")).unwrap();
        write(src, "Cargo.toml", &toml.replace("0.3.0", "0.3.1"));
        append(src, "CHANGELOG.md", "## [0.3.1]\n");
        tgit(src, &["commit", "-qam", "chore(release): bump"]);
    }

    fn fixture() -> Fixture {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let origin = w.join("origin.git");
        let src = w.join("src");
        let bundles = w.join("release-update");
        std::fs::create_dir_all(&bundles).unwrap();
        tgit(w, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        tgit(
            w,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                src.to_str().unwrap(),
            ],
        );
        write(
            &src,
            "Cargo.toml",
            "[workspace.package]\nversion = \"0.3.0\"\n",
        );
        write(&src, "CHANGELOG.md", "# Changelog\n");
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "chore: seed"]);
        let seed = tgit(&src, &["rev-parse", "HEAD"]);
        append(&src, "CHANGELOG.md", "## [Unreleased]\n");
        tgit(&src, &["commit", "-qam", "docs: unreleased"]);
        tgit(
            &src,
            &["push", "-q", "origin", "HEAD:refs/heads/release/0.3"],
        );
        let base = tgit(&src, &["rev-parse", "HEAD"]);

        let bundle = |name: &str, from: &str, make: &dyn Fn(&Path)| {
            let branch = format!("release-update/{name}");
            tgit(&src, &["switch", "-q", "-c", &branch, from]);
            make(&src);
            let file = bundles.join(format!("{name}.bundle"));
            tgit(
                &src,
                &[
                    "bundle",
                    "create",
                    "-q",
                    file.to_str().unwrap(),
                    &format!("{from}..{branch}"),
                ],
            );
            tgit(&src, &["switch", "-q", "--detach", &base]);
        };
        bundle("0.3.1", &base, &good);
        bundle("0.3.2", &base, &|s: &Path| {
            good(s);
            write(s, "build.rs", "x\n");
            tgit(s, &["add", "build.rs"]);
            tgit(s, &["commit", "-q", "--amend", "--no-edit"]);
        });
        bundle("0.3.3", &base, &|s: &Path| {
            good(s);
            append(s, "CHANGELOG.md", "more\n");
            tgit(s, &["commit", "-qam", "chore: second"]);
        });
        bundle("0.3.4", &seed, &|s: &Path| {
            let toml = std::fs::read_to_string(s.join("Cargo.toml")).unwrap();
            write(s, "Cargo.toml", &toml.replace("0.3.0", "0.3.4"));
            tgit(s, &["commit", "-qam", "chore(release): stale bump"]);
        });
        let built = tgit(&src, &["rev-parse", "release-update/0.3.1"]);
        let dst = w.join("dst");
        tgit(
            w,
            &[
                "clone",
                "-q",
                "--branch",
                "release/0.3",
                origin.to_str().unwrap(),
                dst.to_str().unwrap(),
            ],
        );
        Fixture {
            _work: work,
            dst,
            bundles,
            base,
            built,
        }
    }

    #[test]
    fn only_a_one_commit_manifest_bundle_on_base_is_pushed_once() {
        let f = fixture();
        let b = |name: &str| {
            f.bundles
                .join(format!("{name}.bundle"))
                .to_string_lossy()
                .into_owned()
        };
        let p = |bundle: &str, branch: &str, base: &str| push(&f.dst, bundle, branch, base);
        assert!(
            p(&b("0.3.2"), "release-update/0.3.2", &f.base).is_err(),
            "bundle with a source file pushed"
        );
        assert!(
            p(&b("0.3.3"), "release-update/0.3.3", &f.base).is_err(),
            "bundle with two commits pushed"
        );
        assert!(
            p(&b("0.3.1"), "main", &f.base).is_err(),
            "branch main accepted"
        );
        assert!(
            p(&b("0.3.1"), "release/0.3", &f.base).is_err(),
            "branch release/0.3 accepted"
        );
        assert!(
            p(&b("0.3.4"), "release-update/0.3.4", &f.base).is_err(),
            "commit not on the dispatched SHA pushed"
        );
        assert!(
            p(&b("0.3.1"), "release-update/0.3.1", &f.built).is_err(),
            "wrong base accepted"
        );
        assert_eq!(
            tgit(
                &f.dst,
                &["ls-remote", "--heads", "origin", "release-update/*"]
            ),
            "",
            "a refused bundle reached origin"
        );

        assert_eq!(
            p(&b("0.3.1"), "release-update/0.3.1", &f.base),
            Ok(()),
            "good bundle refused"
        );
        let pushed = tgit(
            &f.dst,
            &["ls-remote", "--heads", "origin", "release-update/0.3.1"],
        );
        assert_eq!(
            pushed.split('\t').next(),
            Some(f.built.as_str()),
            "good bundle not pushed as built"
        );
        assert!(
            p(&b("0.3.1"), "release-update/0.3.1", &f.base).is_err(),
            "existing branch overwritten"
        );
    }

    /// The lines of one job in a workflow file. Input: the YAML text and job
    /// name. Output: the lines after "  name:" up to the next job.
    fn job(workflow: &str, name: &str) -> String {
        let head = format!("  {name}:");
        let mut lines = workflow.lines().skip_while(|l| *l != head);
        assert_eq!(lines.next(), Some(head.as_str()), "no job {name}");
        lines
            .take_while(|l| {
                !(l.starts_with("  ") && l.as_bytes().get(2).is_some_and(u8::is_ascii_lowercase))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn write_token_job_runs_only_the_hash_checked_binary() {
        let text =
            std::fs::read_to_string(repo_root().join(".github/workflows/release-update.yml"))
                .unwrap();
        let tools = job(&text, "tools");
        let update = job(&text, "update");
        let push = job(&text, "push");
        for (name, body) in [("tools", &tools), ("update", &update)] {
            assert!(
                body.contains("contents: read"),
                "{name} job is not read-only"
            );
            assert!(
                !body.contains("contents: write"),
                "{name} job has a write token"
            );
            assert!(
                body.contains("persist-credentials: false"),
                "{name} job keeps checkout credentials"
            );
        }
        assert!(
            tools.contains("cargo build --locked --release -p xtask"),
            "tools job does not build xtask"
        );
        assert!(
            tools.contains("sha256="),
            "tools job does not output the xtask hash"
        );
        assert!(
            !update.contains("-p xtask"),
            "update job builds xtask again instead of using the tools binary"
        );
        assert!(push.contains("contents: write"), "push job cannot push");
        assert!(
            push.contains("needs: [tools, update]"),
            "push job does not wait for the built binary"
        );
        for tool in ["cargo", "rustup", "release-plz"] {
            assert!(!push.contains(tool), "push job runs the toolchain: {tool}");
        }
        assert!(
            push.contains("needs.tools.outputs.sha256"),
            "push job does not take the hash from the tools job"
        );
        let check = push
            .find("sha256sum -c")
            .expect("push job does not check the xtask hash");
        let call = push
            .find("xtask\" release-push")
            .expect("push job does not run xtask release-push");
        assert!(check < call, "push job runs xtask before checking its hash");
    }
}
