//! `cargo xtask publish-crates <version>`: the crates job of the release
//! workflow. Runs `release-plz release` (or $RELEASE_PLZ) until every
//! publishable crate is on crates.io at the version. crates.io lets an
//! account publish five new crates in a burst, then one every ten minutes,
//! so a failed round waits WAIT and runs again; a re-run skips the crates
//! already published. A round after a full wait that publishes nothing
//! fails the job, as does running out of rounds.

use std::process::Command;
use std::time::Duration;

use super::{cargo, code, fail, status_code};

/// One crates.io new-crate token refills in ten minutes; the extra thirty
/// seconds covers clock skew between the runner and crates.io.
const WAIT: Duration = Duration::from_secs(630);

/// Rounds at most: 24 waits take 4 h 12 min, inside the crates job's
/// 330-minute timeout with room for the release-plz rounds themselves.
const ROUNDS_MAX: usize = 25;

/// Tries per crates.io lookup, so one transient answer does not end a
/// publish that has run for hours.
const LOOKUP_TRIES: usize = 3;

const USER_AGENT: &str = "troupekit-release (https://github.com/ChaoticQubit/troupekit)";

/// Runs the command. Input: the version, without the leading v. Output:
/// the exit code. Reads CRATES_IO_TOKEN (empty means trusted publishing)
/// and GITHUB_TOKEN from the environment.
pub fn main(args: &[String]) -> Result<u8, String> {
    let [version] = args else {
        return code(Err(fail(2, "usage: cargo xtask publish-crates <version>")));
    };
    let names = match publishable() {
        Ok(names) => names,
        Err(failed) => return code(Err(failed)),
    };
    let release_plz = std::env::var("RELEASE_PLZ").unwrap_or_else(|_| "release-plz".into());
    let token = std::env::var("CRATES_IO_TOKEN").unwrap_or_default();
    let git_token = std::env::var("GITHUB_TOKEN").unwrap_or_default();
    let rounds = (names.len() + 1).min(ROUNDS_MAX);
    code(publish(
        &mut || release(&release_plz, &token, &git_token),
        &mut || missing(&names, version),
        &mut || std::thread::sleep(WAIT),
        rounds,
    ))
}

/// Runs publish rounds until one succeeds. Input: one release round (true
/// on success), the count of crates not yet on crates.io, the wait between
/// rounds and the most rounds. Output: Ok, or the exit code after a round
/// that made no progress, or after the last round.
pub(crate) fn publish(
    attempt: &mut dyn FnMut() -> bool,
    missing: &mut dyn FnMut() -> Result<usize, u8>,
    wait: &mut dyn FnMut(),
    rounds: usize,
) -> Result<(), u8> {
    assert!(rounds > 0, "at least one round");
    let mut left = usize::MAX;
    for round in 1..=rounds {
        if attempt() {
            return Ok(());
        }
        let now = missing()?;
        if now == 0 {
            return Err(fail(1, "release-plz failed with every crate on crates.io"));
        }
        if now >= left {
            return Err(fail(
                1,
                &format!("{now} crates missing and round {round} published none after a full wait"),
            ));
        }
        left = now;
        if round < rounds {
            eprintln!(
                "round {round}: {now} crates missing, waiting {} s for the crates.io new-crate limit",
                WAIT.as_secs()
            );
            wait();
        }
    }
    Err(fail(
        1,
        &format!("{left} crates still missing after {rounds} rounds"),
    ))
}

/// Runs one `release-plz release`, its output shown in the job log. Input:
/// the binary, the crates.io token (empty for trusted publishing) and the
/// GitHub token. Output: true when it exits 0.
fn release(release_plz: &str, token: &str, git_token: &str) -> bool {
    let mut cmd = Command::new(release_plz);
    cmd.args(["release", "--git-token", git_token]);
    if !token.is_empty() {
        cmd.args(["--token", token]);
    }
    match cmd.status() {
        Ok(status) if status.success() => true,
        Ok(status) => {
            eprintln!("release-plz release exited {}", status_code(status));
            false
        }
        Err(error) => {
            eprintln!("{release_plz}: {error}");
            false
        }
    }
}

/// The workspace crates cargo may publish. Output: their names, or the
/// exit code when cargo metadata fails or lists none.
fn publishable() -> Result<Vec<String>, u8> {
    let out = cargo()
        .args(["metadata", "--no-deps", "--format-version", "1", "--locked"])
        .output()
        .map_err(|e| fail(127, &format!("cargo metadata: {e}")))?;
    if !out.status.success() {
        return Err(status_code(out.status));
    }
    let names = publishable_names(&out.stdout)
        .map_err(|e| fail(1, &format!("cargo metadata output: {e}")))?;
    if names.is_empty() {
        return Err(fail(1, "cargo metadata lists no publishable crate"));
    }
    Ok(names)
}

/// The packages whose `publish` is null, so any registry. Input: the
/// cargo metadata JSON. Output: their names, or the parse error.
fn publishable_names(json: &[u8]) -> Result<Vec<String>, String> {
    let value: serde_json::Value = serde_json::from_slice(json).map_err(|e| e.to_string())?;
    let packages = value["packages"].as_array().ok_or("no packages array")?;
    Ok(packages
        .iter()
        .filter(|p| p["publish"].is_null())
        .filter_map(|p| p["name"].as_str().map(String::from))
        .collect())
}

/// Counts the crates not on crates.io at `version`, one request a second
/// as the crates.io crawler policy asks. Input: the names and version.
/// Output: the count, or the exit code when a lookup answers other than
/// 200 or 404 LOOKUP_TRIES times.
fn missing(names: &[String], version: &str) -> Result<usize, u8> {
    let mut count = 0;
    for name in names {
        let url = format!("https://crates.io/api/v1/crates/{name}/{version}");
        let mut answer = String::new();
        for _ in 0..LOOKUP_TRIES {
            std::thread::sleep(Duration::from_secs(1));
            answer = lookup(&url)?;
            if answer == "200" || answer == "404" {
                break;
            }
        }
        match answer.as_str() {
            "200" => {}
            "404" => count += 1,
            other => {
                return Err(fail(
                    1,
                    &format!("crates.io answered {other} for {name} {version}"),
                ))
            }
        }
    }
    Ok(count)
}

/// Asks crates.io for one URL. Input: the URL. Output: the HTTP status
/// text curl prints, "000" when the request failed, or 127 without curl.
fn lookup(url: &str) -> Result<String, u8> {
    let out = Command::new("curl")
        .args(["--proto", "=https", "--tlsv1.2", "-s", "-o", "/dev/null"])
        .args(["-w", "%{http_code}", "-A", USER_AGENT, url])
        .output()
        .map_err(|e| fail(127, &format!("curl: {e}")))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::repo_root;
    use std::cell::Cell;

    const BURST: usize = 5;

    /// Runs `publish` against a model of the crates.io new-crate limit.
    /// Input: new crates to publish, the most rounds, and whether a round
    /// fails for another reason. Output: the result and the waits taken.
    fn against_limit(new: usize, rounds: usize, broken: bool) -> (Result<(), u8>, usize) {
        let left = Cell::new(new);
        let tokens = Cell::new(BURST);
        let waits = Cell::new(0);
        let result = publish(
            &mut || {
                if broken {
                    return false;
                }
                let sent = tokens.get().min(left.get());
                tokens.set(tokens.get() - sent);
                left.set(left.get() - sent);
                left.get() == 0
            },
            &mut || Ok(left.get()),
            &mut || {
                tokens.set(tokens.get() + 1);
                waits.set(waits.get() + 1);
            },
            rounds,
        );
        (result, waits.get())
    }

    #[test]
    fn eight_new_crates_finish_after_three_waits() {
        let (result, waits) = against_limit(8, 9, false);
        assert_eq!(result, Ok(()));
        assert_eq!(waits, 3);
    }

    #[test]
    fn five_new_crates_need_no_wait() {
        assert_eq!(against_limit(5, 6, false), (Ok(()), 0));
    }

    #[test]
    fn a_round_with_no_progress_fails_after_one_wait() {
        let (result, waits) = against_limit(8, 9, true);
        assert!(result.is_err());
        assert_eq!(waits, 1);
    }

    #[test]
    fn running_out_of_rounds_fails() {
        let (result, waits) = against_limit(8, 3, false);
        assert!(result.is_err());
        assert_eq!(waits, 2);
    }

    #[test]
    fn only_crates_without_a_publish_list_are_published() {
        let json = br#"{"packages":[
            {"name":"troupekit","publish":null},
            {"name":"xtask","publish":[]},
            {"name":"troupekit-core","publish":null}]}"#;
        assert_eq!(
            publishable_names(json).unwrap(),
            ["troupekit", "troupekit-core"]
        );
    }

    #[test]
    fn release_crates_job_publishes_through_the_rate_limited_loop() {
        let text =
            std::fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
        let mut lines = text.lines().skip_while(|l| *l != "  crates:");
        assert_eq!(lines.next(), Some("  crates:"), "no crates job");
        let job = lines
            .take_while(|l| {
                !(l.starts_with("  ") && l.as_bytes().get(2).is_some_and(u8::is_ascii_lowercase))
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            job.contains("xtask publish-crates"),
            "crates job skips the loop"
        );
        assert!(
            !job.contains("release-plz/action@"),
            "crates job publishes in one shot"
        );
        assert!(job.contains("CRATES_IO_TOKEN: ${{ secrets.CRATES_IO_TOKEN }}"));
        let timeout: u64 = job
            .lines()
            .find_map(|l| l.trim().strip_prefix("timeout-minutes: "))
            .expect("crates job has no timeout")
            .parse()
            .unwrap();
        let waits = WAIT.as_secs() * (ROUNDS_MAX as u64 - 1) / 60;
        assert!(
            waits < timeout && timeout <= 360,
            "{waits} min of waits, {timeout} min timeout"
        );
    }

    /// The maven and swift publish jobs check, in their first step, that
    /// every secret the job reads is set, so a missing environment or
    /// secret fails before anything is signed, staged or pushed.
    /// Input: release.yml. Output: passes when each secret is checked first.
    #[test]
    fn release_publish_jobs_refuse_a_missing_secret_first() {
        let text =
            std::fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
        for name in ["maven", "swift"] {
            let header = format!("  {name}:");
            let job = text
                .lines()
                .skip_while(|l| *l != header)
                .skip(1)
                .take_while(|l| {
                    !(l.starts_with("  ")
                        && l.as_bytes().get(2).is_some_and(u8::is_ascii_lowercase))
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!job.is_empty(), "no {name} job");
            let mut steps = job.split("\n      - ").skip(1);
            let first = steps.next().expect("job has steps");
            let secrets: Vec<&str> = job
                .split("secrets.")
                .skip(1)
                .map(|s| {
                    s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .next()
                        .unwrap()
                })
                .collect();
            assert!(!secrets.is_empty(), "{name} reads no secret");
            for secret in secrets {
                assert!(
                    first.contains(&format!("${{{{ secrets.{secret} }}}}"))
                        && first.contains("exit 1"),
                    "{name}: first step does not refuse a missing {secret}"
                );
            }
        }
    }
}
