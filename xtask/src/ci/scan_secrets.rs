//! `cargo xtask scan-secrets <path>...`: reads every file under the paths
//! a job is about to upload or publish (terminal casts, logs, result
//! files, the job summary) and fails when one holds the value of a secret
//! the job holds or a key-shaped string. The secret names come from
//! $E2E_SECRET_ENV, a comma-separated list; each set value is read from
//! the environment and never printed. Exits 1 on any finding, naming the
//! file, the rule and the byte offset, never the matched text.

use regex::Regex;
use std::fmt;
use std::path::{Path, PathBuf};

/// The variable that lists the names of the secrets a job holds.
pub const SECRET_ENV: &str = "E2E_SECRET_ENV";

/// One match: the file, which reading of it, the byte offset in that
/// reading and the rule that fired. Never holds the matched text.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub file: PathBuf,
    pub view: &'static str,
    pub offset: usize,
    pub rule: String,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} at byte {} of the {} text",
            self.file.display(),
            self.rule,
            self.offset,
            self.view
        )
    }
}

/// The secret values and key patterns a scan looks for.
pub struct Rules {
    secrets: Vec<(String, String)>,
    patterns: Vec<(&'static str, Regex)>,
}

impl Rules {
    /// Builds the rules. Input: (name, value) pairs of the job's secrets.
    /// Output: the rules, or an error naming a value too short to scan for.
    pub fn new(secrets: Vec<(String, String)>) -> Result<Self, String> {
        Ok(Self {
            secrets,
            patterns: Vec::new(),
        })
    }
}

/// Reads the secrets a list names. Input: the comma-separated names and a
/// lookup. Output: (name, trimmed value) pairs for the set, non-empty ones.
pub fn secrets_from(list: &str, lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let _ = (list, lookup);
    Vec::new()
}

/// Scans one file's bytes. Input: the rules, the file path and its bytes.
/// Output: one finding per rule, from the first reading that shows it.
pub fn scan_bytes(rules: &Rules, file: &Path, bytes: &[u8]) -> Vec<Finding> {
    let _ = (rules, file, bytes);
    Vec::new()
}

/// Scans every file under the paths. Input: the rules and the paths.
/// Output: files read, video or image files skipped, and the findings.
pub fn scan_paths(
    rules: &Rules,
    paths: &[PathBuf],
) -> Result<(usize, usize, Vec<Finding>), String> {
    let _ = (rules, paths);
    Ok((0, 0, Vec::new()))
}

/// Runs the command. Input: the paths. Output: 0 when clean, else 1.
pub fn main(args: &[String]) -> Result<u8, String> {
    let _ = args;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-ant-api03-Zq7XwP2mR9tLk4VbN8cJ1hF6dS3aG0eY5uI";

    fn rules() -> Rules {
        Rules::new(vec![("ANTHROPIC_API_KEY".into(), KEY.into())]).expect("rules")
    }

    fn rules_of(findings: &[Finding]) -> Vec<String> {
        findings.iter().map(|f| f.rule.clone()).collect()
    }

    #[test]
    fn finds_a_secret_split_across_cast_events() {
        let (a, b) = KEY.split_at(10);
        let cast = format!(
            "{{\"version\":3,\"term\":{{\"cols\":160,\"rows\":48}}}}\n[0.1,\"o\",\"key: {a}\"]\n[0.2,\"o\",\"{b}\\r\\n\"]\n"
        );
        let found = scan_bytes(&rules(), Path::new("r/t.cast"), cast.as_bytes());
        let names = rules_of(&found);
        assert!(
            names.contains(&"the value of ANTHROPIC_API_KEY".to_string()),
            "{names:?}"
        );
        assert!(names.contains(&"sk- key".to_string()), "{names:?}");
        assert!(found.iter().all(|f| f.view.contains("cast output")));
    }

    #[test]
    fn finds_a_secret_with_escape_codes_inside() {
        let (a, b) = KEY.split_at(12);
        let log = format!("token \x1b[1;31m{a}\x1b[0m{b} sent");
        let found = scan_bytes(&rules(), Path::new("r/run.log"), log.as_bytes());
        assert!(
            rules_of(&found).contains(&"the value of ANTHROPIC_API_KEY".to_string()),
            "{found:?}"
        );
        assert!(found.iter().any(|f| f.view == "escape-free"));
    }

    #[test]
    fn every_key_pattern_fires() {
        let none = Rules::new(Vec::new()).expect("rules");
        let google = format!("key AIza{}", "x".repeat(35));
        let github = format!("token ghp_{}", "A".repeat(36));
        let samples = [
            (
                "sk- key",
                "OPENAI sk-proj-AbCdEfGhIjKlMnOpQrStUv".to_string(),
            ),
            ("Google API key", google),
            ("GitHub token", github),
            (
                "Bearer token",
                "Authorization: Bearer abcdefghijklmnop12".to_string(),
            ),
            ("password=", "postgres?password=hunter22&ssl=1".to_string()),
        ];
        for (rule, text) in samples {
            let found = scan_bytes(&none, Path::new("s.log"), text.as_bytes());
            assert_eq!(rules_of(&found), [rule], "{text}");
        }
    }

    #[test]
    fn ordinary_test_output_is_clean() {
        let text = "test features::wrong_api_key_is_a_clear_error_without_the_key ... ok\n\
                    How do I reset my password?\nthe Bearer scheme\nrisk-free task-list sk-short AIza\n\
                    disk-backed-store-and-more-words agent--ask--answers_from_the_real_model\n";
        let found = scan_bytes(&rules(), Path::new("t.log"), text.as_bytes());
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_cast_header_env_names_the_variable_not_the_value() {
        let cast = format!(
            "{{\"version\":3,\"env\":{{\"SHELL\":\"/bin/bash\",\"ANTHROPIC_API_KEY\":\"{KEY}\"}}}}\n"
        );
        let found = scan_bytes(&rules(), Path::new("t.cast"), cast.as_bytes());
        let names = rules_of(&found);
        assert!(
            names.contains(
                &"environment variable ANTHROPIC_API_KEY captured in the cast header".to_string()
            ),
            "{names:?}"
        );
        assert!(!names.iter().any(|r| r.contains("SHELL")), "{names:?}");
        assert!(found.iter().all(|f| !f.to_string().contains(KEY)));
    }

    #[test]
    fn secrets_come_from_the_named_variables_and_short_ones_are_refused() {
        let env = |n: &str| match n {
            "A" => Some(format!("  {KEY}\n")),
            "B" => Some(String::new()),
            "C" => Some("abc".to_string()),
            _ => None,
        };
        assert_eq!(
            secrets_from("A, B,,D", env),
            [("A".to_string(), KEY.to_string())]
        );
        assert!(Rules::new(secrets_from("C", env)).is_err());
    }

    #[test]
    fn walks_paths_skips_video_and_refuses_a_missing_path() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("a.gif"), KEY).expect("gif");
        std::fs::create_dir(dir.path().join("e2e")).expect("dir");
        std::fs::write(
            dir.path().join("e2e/index.md"),
            format!("| t | pass | {KEY} |"),
        )
        .expect("index");
        std::fs::write(
            dir.path().join("e2e/clean.jsonl"),
            "{\"status\":\"pass\"}\n",
        )
        .expect("rows");
        let (read, skipped, found) =
            scan_paths(&rules(), &[dir.path().to_path_buf()]).expect("scan");
        assert_eq!((read, skipped), (2, 1));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|f| f.file.ends_with("e2e/index.md")));
        assert!(scan_paths(&rules(), &[dir.path().join("missing")]).is_err());
    }

    #[test]
    fn the_e2e_workflow_lists_every_secret_its_jobs_hold() {
        let root = super::super::repo_root();
        let e2e = std::fs::read_to_string(root.join(".github/workflows/e2e.yml")).expect("e2e.yml");
        let listed: Vec<&str> = Regex::new(r"(?m)^\s*E2E_SECRET_ENV:\s*(\S+)\s*$")
            .expect("regex")
            .captures_iter(&e2e)
            .filter_map(|c| c.get(1).map(|m| m.as_str()))
            .collect();
        assert_eq!(listed.len(), 1, "one E2E_SECRET_ENV, at the workflow level");
        let names: Vec<&str> = listed[0].split(',').collect();
        let held: Vec<&str> = Regex::new(
            r"(?m)^\s*([A-Z][A-Z0-9_]*):\s*\$\{\{\s*(?:secrets\.[A-Za-z0-9_]+|github\.token)\s*\}\}",
        )
        .expect("regex")
        .captures_iter(&e2e)
        .filter_map(|c| c.get(1).map(|m| m.as_str()))
        .collect();
        assert!(!held.is_empty(), "e2e.yml holds the provider keys");
        for name in held {
            assert!(
                names.contains(&name),
                "{name} is held by a job in e2e.yml but missing from E2E_SECRET_ENV"
            );
        }
        assert!(
            !e2e.contains("secrets: inherit"),
            "the device jobs get no secret"
        );
        let mobile =
            std::fs::read_to_string(root.join(".github/workflows/mobile.yml")).expect("mobile.yml");
        assert!(
            !mobile.contains("secrets.") && !mobile.contains("github.token"),
            "the recorded device jobs hold no secret, so their scan is patterns only"
        );
    }
}
