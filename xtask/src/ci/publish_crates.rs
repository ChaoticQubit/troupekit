//! `cargo xtask publish-crates [--check] <version>`: the crates job of the
//! release workflow. With `--check` it publishes nothing: it looks every
//! publishable crate up on crates.io and prints `published=true` when all
//! are there at the version, `published=false` otherwise, for the docs
//! workflow to read.
//!
//! Without `--check` it runs `release-plz release` (or $RELEASE_PLZ) until every
//! publishable crate is on crates.io at the version. crates.io lets an
//! account publish five new crates in a burst, then one every ten minutes,
//! so a failed round waits WAIT and runs again; a re-run skips the crates
//! already published. A round after a full wait that publishes nothing
//! fails the job, as does running out of rounds. Each round first runs
//! release-plz once per publish phase of `check_dev_deps::levels`, with
//! the crates of later phases set to `release = false`, so a crate goes
//! up only after the crates its versioned dev-dependencies name.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::check_dev_deps::{levels, metadata};
use super::{cargo, code, fail, status_code};

/// One crates.io new-crate token refills in ten minutes; the extra thirty
/// seconds covers clock skew between the runner and crates.io.
const WAIT: Duration = Duration::from_secs(630);

/// Rounds at most: 24 waits take 4 h 12 min, inside the crates job's
/// 330-minute timeout with about 78 minutes left for the release-plz runs,
/// one per publish phase each round, that skip crates already published.
const ROUNDS_MAX: usize = 25;

/// Tries per crates.io lookup, so one transient answer does not end a
/// publish that has run for hours.
const LOOKUP_TRIES: usize = 3;

const USER_AGENT: &str = "troupekit-release (https://github.com/ChaoticQubit/troupekit)";

/// What the command was asked to do with a version.
#[derive(Debug, PartialEq)]
enum Mode {
    Publish(String),
    Check(String),
}

/// Reads the command line. Input: the arguments after the command name.
/// Output: the mode, or None for anything but `<version>` or
/// `--check <version>`.
fn parse_args(args: &[String]) -> Option<Mode> {
    match args {
        [version] if version != "--check" => Some(Mode::Publish(version.clone())),
        [flag, version] if flag == "--check" => Some(Mode::Check(version.clone())),
        _ => None,
    }
}

/// The one line `--check` prints. Input: the count of crates missing from
/// crates.io. Output: `published=true` for none, else `published=false`.
fn published_line(missing: usize) -> String {
    format!("published={}", missing == 0)
}

/// Runs the command. Input: the version, without the leading v, after an
/// optional `--check`. Output: the exit code. Reads CRATES_IO_TOKEN (empty
/// means trusted publishing) and GITHUB_TOKEN from the environment.
pub fn main(args: &[String]) -> Result<u8, String> {
    let Some(mode) = parse_args(args) else {
        return code(Err(fail(
            2,
            "usage: cargo xtask publish-crates [--check] <version>",
        )));
    };
    let names = match publishable() {
        Ok(names) => names,
        Err(failed) => return code(Err(failed)),
    };
    let version = match mode {
        Mode::Check(version) => {
            return code(missing(&names, &version).map(|n| println!("{}", published_line(n))));
        }
        Mode::Publish(version) => version,
    };
    let version = version.as_str();
    let release_plz = std::env::var("RELEASE_PLZ").unwrap_or_else(|_| "release-plz".into());
    let token = std::env::var("CRATES_IO_TOKEN").unwrap_or_default();
    let git_token = std::env::var("GITHUB_TOKEN").unwrap_or_default();
    let phases = match phase_files() {
        Ok(phases) => phases,
        Err(failed) => return code(Err(failed)),
    };
    let rounds = (names.len() + 1).min(ROUNDS_MAX);
    code(publish(
        &mut || {
            phases
                .1
                .iter()
                .map(|config| Some(config.as_path()))
                .chain([None])
                .all(|config| release(&release_plz, config, &token, &git_token))
        },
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
/// the binary, a phase config (None for release-plz.toml), the crates.io
/// token (empty for trusted publishing) and the GitHub token. Output: true
/// when it exits 0.
fn release(release_plz: &str, config: Option<&Path>, token: &str, git_token: &str) -> bool {
    let mut cmd = Command::new(release_plz);
    cmd.args(["release", "--git-token", git_token]);
    if let Some(config) = config {
        cmd.arg("--config").arg(config);
    }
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

/// Writes the phase configs of this workspace to a temporary folder.
/// Output: the folder, kept alive while the paths are used, and one
/// config path per phase before the last, or the exit code.
fn phase_files() -> Result<(tempfile::TempDir, Vec<PathBuf>), u8> {
    let level = levels(&metadata(Path::new("."))?).map_err(|e| fail(1, &e))?;
    let config = std::fs::read_to_string("release-plz.toml")
        .map_err(|e| fail(1, &format!("release-plz.toml: {e}")))?;
    let texts = phase_configs(&config, &level).map_err(|e| fail(1, &e))?;
    let dir = tempfile::tempdir().map_err(|e| fail(1, &format!("temp folder: {e}")))?;
    let mut paths = Vec::with_capacity(texts.len());
    for (phase, text) in texts.iter().enumerate() {
        let path = dir.path().join(format!("release-plz-phase-{phase}.toml"));
        std::fs::write(&path, text).map_err(|e| fail(1, &format!("{}: {e}", path.display())))?;
        paths.push(path);
    }
    Ok((dir, paths))
}

/// The release-plz config of each publish phase before the last: phase k
/// sets `release = false` on every crate above level k, in its existing
/// `[[package]]` table or a new one. Input: release-plz.toml text and the
/// crate levels. Output: one TOML text per phase, or the parse error.
pub(crate) fn phase_configs(
    config: &str,
    level: &BTreeMap<String, usize>,
) -> Result<Vec<String>, String> {
    let top = level.values().copied().max().unwrap_or(0);
    let mut texts = Vec::with_capacity(top);
    for phase in 0..top {
        let mut table: toml::Table = config
            .parse()
            .map_err(|e| format!("release-plz.toml: {e}"))?;
        let packages = table
            .entry("package")
            .or_insert_with(|| toml::Value::Array(Vec::new()))
            .as_array_mut()
            .ok_or("release-plz.toml: package is not an array of tables")?;
        for name in level.iter().filter(|(_, l)| **l > phase).map(|(n, _)| n) {
            let found = packages
                .iter_mut()
                .filter_map(toml::Value::as_table_mut)
                .find(|p| p.get("name").and_then(toml::Value::as_str) == Some(name.as_str()));
            match found {
                Some(package) => {
                    package.insert("release".into(), toml::Value::Boolean(false));
                }
                None => {
                    let mut package = toml::Table::new();
                    package.insert("name".into(), toml::Value::String(name.clone()));
                    package.insert("release".into(), toml::Value::Boolean(false));
                    packages.push(toml::Value::Table(package));
                }
            }
        }
        texts.push(table.to_string());
    }
    assert_eq!(texts.len(), top);
    Ok(texts)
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
                ));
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

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn one_version_publishes() {
        assert_eq!(
            parse_args(&strings(&["0.4.3"])),
            Some(Mode::Publish("0.4.3".into()))
        );
    }

    #[test]
    fn check_flag_with_a_version_only_looks() {
        assert_eq!(
            parse_args(&strings(&["--check", "0.4.3"])),
            Some(Mode::Check("0.4.3".into()))
        );
    }

    #[test]
    fn bad_usage_is_refused() {
        for args in [
            &[][..],
            &["--check"],
            &["0.4.3", "--check"],
            &["--check", "0.4.3", "x"],
            &["a", "b"],
        ] {
            assert_eq!(parse_args(&strings(args)), None, "{args:?}");
        }
    }

    #[test]
    fn the_check_line_is_published_only_with_nothing_missing() {
        assert_eq!(published_line(0), "published=true");
        assert_eq!(published_line(1), "published=false");
        assert_eq!(published_line(17), "published=false");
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

    fn unpublished(text: &str) -> Vec<String> {
        let table: toml::Table = text.parse().unwrap();
        let mut names: Vec<String> = table["package"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p.get("release").and_then(toml::Value::as_bool) == Some(false))
            .map(|p| p["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn each_phase_holds_back_the_crates_of_later_phases() {
        let level: BTreeMap<String, usize> =
            [("core", 0), ("store", 0), ("context", 1), ("host", 2)]
                .into_iter()
                .map(|(n, l)| (n.to_string(), l))
                .collect();
        let config = "[workspace]\nsemver_check = false\n\n[[package]]\nname = \"host\"\nchangelog_update = true\n";
        let phases = phase_configs(config, &level).unwrap();
        assert_eq!(phases.len(), 2);
        assert_eq!(unpublished(&phases[0]), ["context", "host"]);
        assert_eq!(unpublished(&phases[1]), ["host"]);
        let first: toml::Table = phases[0].parse().unwrap();
        let hosts = first["package"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"].as_str() == Some("host"))
            .count();
        assert_eq!(hosts, 1, "the existing host table is reused");
        assert_eq!(first["workspace"]["semver_check"].as_bool(), Some(false));
    }

    #[test]
    fn this_workspace_publishes_store_sqlite_before_context() {
        let level = levels(&metadata(&repo_root()).unwrap()).unwrap();
        let config = std::fs::read_to_string(repo_root().join("release-plz.toml")).unwrap();
        let phases = phase_configs(&config, &level).unwrap();
        let held = unpublished(&phases[0]);
        assert!(held.contains(&"troupekit-context".to_string()));
        assert!(!held.contains(&"troupekit-store-sqlite".to_string()));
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

    /// Returns the body of job `name` in workflow `text`: the lines after
    /// its `  name:` header up to the next job. Input: the workflow text
    /// and the job name. Output: the body, empty when there is no such job.
    fn job_body(text: &str, name: &str) -> String {
        let header = format!("  {name}:");
        text.lines()
            .skip_while(|l| *l != header)
            .skip(1)
            .take_while(|l| {
                !(l.starts_with("  ") && l.as_bytes().get(2).is_some_and(u8::is_ascii_lowercase))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Returns the job-level value of `key` in job body `job`, or the
    /// `name:` under it when the value is a block, as for `environment`.
    /// Input: the body and the key. Output: the value, or None.
    fn job_value(job: &str, key: &str) -> Option<String> {
        let prefix = format!("    {key}:");
        let mut lines = job.lines().skip_while(|l| !l.starts_with(&prefix));
        let value = lines.next()?[prefix.len()..].trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
        lines
            .next()
            .and_then(|l| l.trim().strip_prefix("name: "))
            .map(str::to_string)
    }

    /// Returns the jobs `job` lists under `needs`. Input: a job body.
    /// Output: the job names, empty when it needs none.
    fn job_needs(job: &str) -> Vec<String> {
        job_value(job, "needs")
            .unwrap_or_default()
            .trim_matches(|c| c == '[' || c == ']')
            .split(',')
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect()
    }

    /// Every publish job has a preflight that crates and the job itself
    /// need, so a missing setup fails before crates.io: maven and swift on
    /// the publish job's environment refusing a missing secret, pypi with
    /// no environment (one would be auto-created) reading its settings.
    /// Input: release.yml. Output: passes when every gate is in place.
    #[test]
    fn release_preflights_gate_crates_and_every_publish_job() {
        let text =
            std::fs::read_to_string(repo_root().join(".github/workflows/release.yml")).unwrap();
        let crates = job_needs(&job_body(&text, "crates"));
        for publish in ["pypi", "maven", "swift"] {
            let preflight = format!("preflight-{publish}");
            let pre = job_body(&text, &preflight);
            let job = job_body(&text, publish);
            assert!(!pre.is_empty(), "no {preflight} job");
            assert!(!job.is_empty(), "no {publish} job");
            let environment = job_value(&pre, "environment");
            if publish == "pypi" {
                assert_eq!(
                    environment, None,
                    "{preflight} would create its environment"
                );
                assert!(
                    pre.contains("/environments/pypi")
                        && pre.contains("deployment_branch_policy")
                        && pre.contains("exit 1"),
                    "{preflight} does not refuse a missing pypi environment"
                );
            } else {
                assert!(environment.is_some(), "{preflight} names no environment");
                assert_eq!(environment, job_value(&job, "environment"), "{preflight}");
                assert!(
                    !environment.unwrap().contains("release"),
                    "{preflight} would ask for the release approval"
                );
            }
            assert!(job_needs(&pre).is_empty(), "{preflight} waits on a job");
            assert_eq!(job_value(&pre, "runs-on").as_deref(), Some("ubuntu-latest"));
            assert!(crates.contains(&preflight), "crates skips {preflight}");
            assert!(
                job_needs(&job).contains(&preflight),
                "{publish} skips {preflight}"
            );
            if let Some(condition) = job_value(&job, "if") {
                assert!(
                    condition.contains(&format!("needs.{preflight}.result == 'success'")),
                    "{publish} can start without {preflight}"
                );
            }
            for secret in job.split("secrets.").skip(1).map(|s| {
                s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .next()
                    .unwrap()
            }) {
                assert!(
                    pre.contains(&format!("${{{{ secrets.{secret} }}}}")) && pre.contains("exit 1"),
                    "{preflight} does not refuse a missing {secret}"
                );
            }
        }
    }
}
