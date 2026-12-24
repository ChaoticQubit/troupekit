//! `cargo xtask scan-secrets <path>...`: reads every file under the paths
//! a job is about to upload or publish (terminal casts, logs, result
//! files, the job summary) and fails when one holds the value of a secret
//! the job holds or a key-shaped string. The secret names come from
//! $E2E_SECRET_ENV, a comma-separated list; each set value is read from
//! the environment and never printed. A cast is also read as its decoded
//! output stream, so a secret split across events is found, and every
//! text is read again with terminal escape codes removed. Video and image
//! files are skipped: GIF and MP4 frames are rendered from casts this scan
//! covers. Exits 1 on any finding, naming the file, the rule and the byte
//! offset, never the matched text.

use regex::Regex;
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

/// The variable that lists the names of the secrets a job holds.
pub const SECRET_ENV: &str = "E2E_SECRET_ENV";

const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FILES: usize = 200_000;
const MIN_SECRET_CHARS: usize = 8;
const MEDIA: [&str; 7] = ["gif", "mp4", "mov", "webm", "png", "jpg", "jpeg"];
const CAST_ENV_ALLOWED: [&str; 2] = ["SHELL", "TERM"];
const PATTERNS: [(&str, &str); 6] = [
    ("sk- key", r"\bsk-[A-Za-z0-9_\-]{20,}"),
    ("Google API key", r"AIza[0-9A-Za-z_\-]{35}"),
    ("GitHub token", r"\bgh[pousr]_[A-Za-z0-9]{36,}"),
    ("GitHub token", r"\bgithub_pat_[A-Za-z0-9_]{22,}"),
    ("Bearer token", r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]{12,}"),
    ("password=", r#"(?i)password=[^\s&;,'"]+"#),
];
const KEYBOARD_FLAG: &str = "enable_number_row_in_password=";
const ESCAPES: &str = r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[@-_])";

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
    escapes: Regex,
}

impl Rules {
    /// Builds the rules. Input: (name, value) pairs of the job's secrets.
    /// Output: the rules, or an error naming a value too short to scan for.
    pub fn new(secrets: Vec<(String, String)>) -> Result<Self, String> {
        for (name, value) in &secrets {
            if value.chars().count() < MIN_SECRET_CHARS {
                return Err(format!(
                    "scan-secrets: {name} holds a value under {MIN_SECRET_CHARS} characters, too short to scan for"
                ));
            }
        }
        let patterns = PATTERNS
            .iter()
            .map(|(rule, re)| {
                Regex::new(re)
                    .map(|r| (*rule, r))
                    .map_err(|e| format!("scan-secrets: {rule}: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(patterns.len(), PATTERNS.len(), "every pattern compiles");
        let escapes = Regex::new(ESCAPES).map_err(|e| format!("scan-secrets: escapes: {e}"))?;
        Ok(Self {
            secrets,
            patterns,
            escapes,
        })
    }

    /// The first hit of each rule in one text. Input: the text. Output:
    /// (rule, byte offset) pairs.
    fn hits(&self, text: &str) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        for (name, value) in &self.secrets {
            if let Some(at) = text.find(value.as_str()) {
                out.push((format!("the value of {name}"), at));
            }
        }
        for (rule, re) in &self.patterns {
            if let Some(at) = first_match(re, text) {
                out.push(((*rule).to_string(), at));
            }
        }
        out
    }

    /// Removes terminal escape sequences. Input: text. Output: the text
    /// without CSI, OSC and two-byte escapes.
    fn plain(&self, text: &str) -> String {
        self.escapes.replace_all(text, "").into_owned()
    }
}

/// The first match of one pattern that is not the Android keyboard's
/// on-or-off setting `KEYBOARD_FLAG`, which every emulator log holds. The
/// search goes on right behind that setting. Output: the byte offset.
fn first_match(re: &Regex, text: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(m) = re.find_at(text, from) {
        let Some(end) = keyboard_flag_end(text, m.start()) else {
            return Some(m.start());
        };
        assert!(end > from, "the search moves on");
        from = end;
    }
    None
}

/// Where the keyboard setting whose `password=` starts at `at` ends.
/// Output: the byte offset behind its `true` or `false`, or `None` when
/// the text there is anything else.
fn keyboard_flag_end(text: &str, at: usize) -> Option<usize> {
    let name = KEYBOARD_FLAG.len() - "password=".len();
    let rest = text.get(at.checked_sub(name)?..)?;
    let value = rest.strip_prefix(KEYBOARD_FLAG)?;
    let on_off = ["true", "false"]
        .into_iter()
        .find(|v| value.starts_with(v))?;
    Some(at + "password=".len() + on_off.len())
}

/// Reads the secrets a list names. Input: the comma-separated names, a
/// lookup, and `unset`, called with each name that is unset or empty, by
/// name only. Not a failure: the workflow guard gives every scan step each
/// secret its job reads, so an unset one is not held and cannot be in the
/// files. Output: (name, trimmed value) pairs for the set, non-empty ones.
pub fn secrets_from(
    list: &str,
    lookup: impl Fn(&str) -> Option<String>,
    mut unset: impl FnMut(&str),
) -> Vec<(String, String)> {
    list.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter_map(|name| {
            let value = lookup(name).unwrap_or_default().trim().to_string();
            if value.is_empty() {
                unset(name);
                return None;
            }
            Some((name.to_string(), value))
        })
        .collect()
}

/// The rules for this process: the secrets $E2E_SECRET_ENV names plus
/// every key pattern. Output: the rules, or the short-value error.
pub fn rules_from_env() -> Result<Rules, String> {
    let list = std::env::var(SECRET_ENV).unwrap_or_default();
    let unset = |name: &str| {
        eprintln!(
            "scan-secrets: {SECRET_ENV} names {name}, which is unset or empty here; no value to check for it"
        );
    };
    Rules::new(secrets_from(&list, |name| std::env::var(name).ok(), unset))
}

/// Splits a cast into the env names its header captured and its decoded
/// event stream. Input: the cast text. Output: the names and every
/// event's data joined in order.
fn cast_parts(text: &str) -> (Vec<String>, String) {
    let mut lines = text.lines();
    let env = lines
        .next()
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .and_then(|header| {
            header
                .get("env")
                .and_then(|env| env.as_object())
                .map(|env| env.keys().cloned().collect())
        })
        .unwrap_or_default();
    let mut stream = String::new();
    for line in lines {
        if let Ok(serde_json::Value::Array(event)) = serde_json::from_str(line)
            && let Some(data) = event.get(2).and_then(|d| d.as_str())
        {
            stream.push_str(data);
        }
    }
    (env, stream)
}

/// Scans one file's bytes. Input: the rules, the file path and its bytes.
/// Output: one finding per rule, from the first reading that shows it.
pub fn scan_bytes(rules: &Rules, file: &Path, bytes: &[u8]) -> Vec<Finding> {
    let raw = String::from_utf8_lossy(bytes);
    let plain = rules.plain(&raw);
    let mut views: Vec<(&'static str, String)> =
        vec![("raw", raw.into_owned()), ("escape-free", plain)];
    let mut findings = Vec::new();
    if file.extension().is_some_and(|e| e == "cast") {
        let (env, stream) = cast_parts(&views[0].1);
        for name in env
            .iter()
            .filter(|n| !CAST_ENV_ALLOWED.contains(&n.as_str()))
        {
            findings.push(Finding {
                file: file.to_path_buf(),
                view: "cast header",
                offset: 0,
                rule: format!("environment variable {name} captured in the cast header"),
            });
        }
        let plain = rules.plain(&stream);
        views.push(("cast output", stream));
        views.push(("escape-free cast output", plain));
    }
    let mut seen = HashSet::new();
    for (view, text) in &views {
        for (rule, offset) in rules.hits(text) {
            if seen.insert(rule.clone()) {
                findings.push(Finding {
                    file: file.to_path_buf(),
                    view,
                    offset,
                    rule,
                });
            }
        }
    }
    findings
}

/// Whether a file is a video or an image, which the scan cannot read as
/// text. Input: the path. Output: true for the media extensions.
fn media(file: &Path) -> bool {
    file.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| MEDIA.contains(&e.to_ascii_lowercase().as_str()))
}

/// Scans every file under the paths, following links. Input: the rules
/// and the paths. Output: files read, video or image files skipped, and
/// the findings, or an error for a missing path or an unreadable file.
pub fn scan_paths(
    rules: &Rules,
    paths: &[PathBuf],
) -> Result<(usize, usize, Vec<Finding>), String> {
    let mut read = 0usize;
    let mut skipped = 0usize;
    let mut findings = Vec::new();
    for path in paths {
        if !path.exists() {
            return Err(format!("scan-secrets: {} does not exist", path.display()));
        }
        for entry in walkdir::WalkDir::new(path).follow_links(true) {
            let entry = entry.map_err(|e| format!("scan-secrets: {e}"))?;
            if !entry.file_type().is_file() {
                continue;
            }
            if read + skipped >= MAX_FILES {
                return Err(format!("scan-secrets: over {MAX_FILES} files"));
            }
            let file = entry.path();
            if media(file) {
                skipped += 1;
                continue;
            }
            let size = entry
                .metadata()
                .map_err(|e| format!("scan-secrets: {}: {e}", file.display()))?
                .len();
            if size > MAX_FILE_BYTES {
                findings.push(Finding {
                    file: file.to_path_buf(),
                    view: "raw",
                    offset: 0,
                    rule: format!("over {} MiB, too large to scan", MAX_FILE_BYTES >> 20),
                });
                continue;
            }
            let bytes = std::fs::read(file)
                .map_err(|e| format!("scan-secrets: {}: {e}", file.display()))?;
            findings.extend(scan_bytes(rules, file, &bytes));
            read += 1;
        }
    }
    assert!(read + skipped <= MAX_FILES, "the walk is bounded");
    Ok((read, skipped, findings))
}

/// Runs the command. Input: the paths. Output: 0 when clean, else 1
/// after printing each finding as a workflow error.
pub fn main(args: &[String]) -> Result<u8, String> {
    if args.is_empty() {
        return Err("usage: scan-secrets <path...>".into());
    }
    let rules = rules_from_env()?;
    let paths: Vec<PathBuf> = args.iter().map(PathBuf::from).collect();
    let (read, skipped, findings) = scan_paths(&rules, &paths)?;
    println!(
        "scan-secrets: {read} files read, {skipped} video or image files skipped, {} secret values and {} key patterns checked",
        rules.secrets.len(),
        rules.patterns.len()
    );
    if findings.is_empty() {
        return Ok(0);
    }
    for finding in &findings {
        eprintln!("::error::{finding}");
    }
    eprintln!(
        "scan-secrets: {} findings; nothing under these paths may be uploaded or published",
        findings.len()
    );
    Ok(1)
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
    fn the_android_keyboard_setting_is_no_password_and_hides_none() {
        let rules = Rules::new(Vec::new()).unwrap();
        let hits = |text: &str| rules.hits(text);
        let flag = "enable_number_row_in_password=";
        for text in [
            format!("row=false_{flag}true_enable_pk_simulator=false_x"),
            format!("device=phone, {flag}false, enable_pk_simulator=false"),
        ] {
            assert_eq!(hits(&text), [], "{text}");
        }
        for text in [
            format!("{flag}true_password=hunter22"),
            format!("{flag}true\npassword=hunter22"),
            "row_in_password=true".to_string(),
            "password=true".to_string(),
        ] {
            let at = text.rfind("password=").unwrap();
            assert_eq!(hits(&text), [("password=".to_string(), at)], "{text}");
        }
        let text = format!("{flag}hunter22");
        assert_eq!(hits(&text).len(), 1, "{text}");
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
            secrets_from("A, B,,D", env, |_| ()),
            [("A".to_string(), KEY.to_string())]
        );
        assert!(Rules::new(secrets_from("C", env, |_| ())).is_err());
    }

    #[test]
    fn a_declared_secret_that_is_unset_is_reported_by_name() {
        let env = |n: &str| match n {
            "A" => Some(KEY.to_string()),
            "B" => Some("  ".to_string()),
            _ => None,
        };
        let mut unset = Vec::new();
        let found = secrets_from("A,B,D", env, |name| unset.push(name.to_string()));
        assert_eq!(found, [("A".to_string(), KEY.to_string())]);
        assert_eq!(unset, ["B", "D"]);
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

    /// Splits a workflow into its top part and its jobs, whatever the
    /// indentation. Input: the text. Output: the text before `jobs:` and
    /// (job, parts) per job, where part 0 is the job-level text and each
    /// later part is one step.
    fn jobs_of(workflow: &str) -> (&str, Vec<(String, Vec<String>)>) {
        let marker = Regex::new(r"(?m)^jobs:[ \t]*\r?$").expect("regex");
        let at = marker.find(workflow).expect("a workflow has jobs");
        let (top, jobs) = (&workflow[..at.start()], &workflow[at.end()..]);
        let indent_of = |l: &str| l.len() - l.trim_start().len();
        let live = |l: &str| !l.trim().is_empty() && !l.trim_start().starts_with('#');
        let Some(job_indent) = jobs.lines().find(|l| live(l)).map(indent_of) else {
            return (top, Vec::new());
        };
        let job_header =
            Regex::new(&format!(r"^ {{{job_indent}}}([A-Za-z0-9_-]+):\s*$")).expect("regex");
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        let mut step_indent: Option<usize> = None;
        let mut awaiting = false;
        for line in jobs.lines() {
            if let Some(c) = job_header.captures(line) {
                out.push((c[1].to_string(), vec![String::new()]));
                step_indent = None;
                awaiting = false;
                continue;
            }
            let Some((_, parts)) = out.last_mut() else {
                continue;
            };
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if step_indent.is_none() && trimmed == "steps:" {
                awaiting = true;
            } else if awaiting && live(line) {
                awaiting = false;
                if trimmed.starts_with("- ") {
                    step_indent = Some(indent_of(line));
                }
            }
            if step_indent == Some(indent_of(line)) && trimmed.starts_with("- ") {
                parts.push(String::new());
            }
            let part = parts.last_mut().expect("one part at least");
            part.push_str(line);
            part.push('\n');
        }
        (top, out)
    }

    /// Finds the secrets a job reads that its scan-secrets step does not
    /// get. Input: a workflow's text. Output: (job, secret) per gap.
    fn scan_env_gaps(workflow: &str) -> Vec<(String, String)> {
        let secret = Regex::new(r"secrets\.([A-Za-z0-9_]+)").expect("regex");
        let names = |text: &str| -> HashSet<String> {
            secret
                .captures_iter(text)
                .map(|c| c[1].to_string())
                .filter(|n| n != "GITHUB_TOKEN")
                .collect()
        };
        let (top, jobs) = jobs_of(workflow);
        let mut gaps = Vec::new();
        for (job, parts) in jobs {
            let shared: HashSet<String> = names(top).union(&names(&parts[0])).cloned().collect();
            let read = names(&parts.concat());
            for scan in parts[1..].iter().filter(|s| s.contains("scan-secrets")) {
                let got: HashSet<String> = shared.union(&names(scan)).cloned().collect();
                let mut missing: Vec<&String> = read.difference(&got).collect();
                missing.sort();
                gaps.extend(missing.into_iter().map(|n| (job.clone(), n.clone())));
            }
        }
        gaps
    }

    #[test]
    fn the_upload_guard_names_an_ungated_upload() {
        let workflow = "jobs:\n  a:\n    steps:\n      - uses: actions/upload-artifact@x\n        with:\n          name: early\n      - name: scan\n        id: scan\n        run: cargo xtask scan-secrets out\n      - uses: actions/upload-artifact@x\n        if: always() && steps.scan.outcome == 'success'\n        with:\n          name: kept\n      - uses: actions/upload-artifact@x\n        if: always() && (env.R != 'true' || steps.scan.outcome == 'success')\n        with:\n          name: bypass\n      - uses: actions/upload-artifact@x\n        with:\n          name: implicit\n";
        assert_eq!(
            upload_gaps(&format!("x\n{workflow}")),
            [
                "a: early: no clean scan gates it",
                "a: bypass: its if has || around the scan check",
            ]
        );
    }

    #[test]
    fn every_e2e_and_mobile_upload_waits_for_a_clean_scan() {
        let root = super::super::repo_root().join(".github/workflows");
        let mut ungated = Vec::new();
        for file in ["e2e.yml", "mobile.yml"] {
            let text = std::fs::read_to_string(root.join(file)).expect("workflow");
            assert!(text.contains("actions/upload-artifact@"), "{file} uploads");
            ungated.extend(
                upload_gaps(&text)
                    .into_iter()
                    .map(|u| format!("{file} {u}")),
            );
        }
        assert!(ungated.is_empty(), "{ungated:#?}");
    }

    #[test]
    fn the_guard_names_a_secret_the_scan_step_lacks() {
        let workflow = "env:\n  W: ${{ secrets.W }}\njobs:\n  build:\n    runs-on: ubuntu-latest\n    env:\n      C: ${{ secrets.C }}\n    steps:\n      - run: use\n        env:\n          A: ${{ secrets.A }}\n          B: ${{ secrets.B }}\n          T: ${{ secrets.GITHUB_TOKEN }}\n      - name: scan\n        env:\n          B: ${{ secrets.B }}\n        run: cargo xtask scan-secrets out\n  quiet:\n    runs-on: ubuntu-latest\n    steps:\n      - run: use\n        env:\n          E: ${{ secrets.E }}\n";
        assert_eq!(
            scan_env_gaps(workflow),
            [("build".to_string(), "A".to_string())]
        );
    }

    #[test]
    fn every_scan_step_gets_every_secret_its_job_reads() {
        let dir = super::super::repo_root().join(".github/workflows");
        let mut scanned = 0;
        let mut gaps = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("workflows") {
            let path = entry.expect("entry").path();
            if path.extension().is_some_and(|e| e == "yml") {
                let text = std::fs::read_to_string(&path).expect("workflow");
                scanned += usize::from(text.contains("scan-secrets"));
                for (job, name) in scan_env_gaps(&text) {
                    gaps.push(format!(
                        "{}: job {job} reads secrets.{name} but a scan-secrets step does not get it",
                        path.file_name().expect("name").to_string_lossy()
                    ));
                }
            }
        }
        assert!(scanned >= 2, "e2e.yml and mobile.yml scan");
        assert!(gaps.is_empty(), "{gaps:#?}");
    }

    /// One path a scan step covers. `guards` are the env variables that
    /// must be `true` for the scan to add it; `opaque` marks a path added
    /// under a condition the guard cannot read, which covers nothing.
    struct ScanPath {
        path: String,
        guards: Vec<String>,
        opaque: bool,
    }

    /// One scan-secrets step: its id, its `if`, and what can make it
    /// pass without scanning. Paths are as `normal_path` writes them.
    struct Scan {
        id: String,
        condition: Option<String>,
        soft: bool,
        masked: bool,
        paths: Vec<ScanPath>,
    }

    /// Resolves `.` and repeated slashes without touching the disk. A `..`
    /// is kept, since a symlink may make its lexical parent wrong, and
    /// `covers` then gives such a path no coverage. Input: a path. Output:
    /// the path in one form.
    fn collapse(path: &str) -> String {
        let rooted = path.starts_with('/');
        let mut out: Vec<&str> = Vec::new();
        for part in path.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    if !rooted || !out.is_empty() {
                        out.push("..");
                    }
                }
                _ => out.push(part),
            }
        }
        let joined = out.join("/");
        if rooted { format!("/{joined}") } else { joined }
    }

    /// Writes a workflow path one way: quotes dropped, the job's
    /// `$GITHUB_ENV` variables put in, `${{ runner.temp }}` as
    /// `$RUNNER_TEMP`, `..` resolved, no trailing slash. Input: a path and
    /// the variables. Output: the path.
    fn normal_path(raw: &str, vars: &[(String, String)]) -> String {
        let mut path = raw
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .to_string();
        for (name, value) in vars {
            for form in [
                format!("${{{name}:-}}"),
                format!("${{{name}}}"),
                format!("${name}"),
            ] {
                path = path.replace(&form, value);
            }
        }
        collapse(&path.replace("${{ runner.temp }}", "$RUNNER_TEMP"))
    }

    /// Roots a scan path in its step's `working-directory`. Input: the
    /// normal path and the directory. Output: the path from the workspace.
    fn rooted(path: String, dir: &str) -> String {
        let dir = dir.trim().trim_matches(|c| c == '"' || c == '\'');
        let absolute = path.starts_with(['/', '$', '~']);
        if dir.is_empty() || dir == "." || absolute {
            path
        } else {
            collapse(&format!("{dir}/{path}"))
        }
    }

    /// Whether a scanned path covers an upload path: equal, a parent, or
    /// the workspace root (the empty path) for a path inside the workspace.
    /// Input: the scanned path and the upload path. Output: covered or not.
    fn covers(scanned: &str, wanted: &str) -> bool {
        if scanned
            .split('/')
            .chain(wanted.split('/'))
            .any(|c| c == "..")
        {
            return false;
        }
        if scanned.is_empty() {
            return !wanted.starts_with(['/', '$', '~'])
                && wanted != ".."
                && !wanted.starts_with("../");
        }
        wanted == scanned || wanted.starts_with(&format!("{scanned}/"))
    }

    /// One enclosing shell block: the env variables that must be `true`,
    /// whether it is opaque, and the paths its existence tests name. A path
    /// added under a test of another path is conditional on that path.
    type Gate = (Vec<String>, bool, Vec<String>);

    /// The kind of block a `Gate` was opened by, so a closer is matched to it.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Opener {
        If,
        Loop,
    }

    /// What a shell `if` condition does to the paths added under it.
    /// Input: the text after `if`. Output: the `Gate`. A test of `-e`, `-d`
    /// or `-f` is kept with its path, and ignored only for that same path;
    /// `"$VAR" = true` is a guard; anything else is opaque.
    fn shell_gate(cond: &str) -> Gate {
        let exists = Regex::new(r"^\[\[?\s+-[edf]\s+(.+?)\s+\]\]?$").expect("regex");
        let equal =
            Regex::new(r#"^\[\[?\s+"?\$\{?([A-Z][A-Z0-9_]*)\}?"?\s*==?\s*"?true"?\s+\]\]?$"#)
                .expect("regex");
        let mut guards = Vec::new();
        let mut tests = Vec::new();
        for piece in cond.split("&&").map(str::trim) {
            if let Some(c) = exists.captures(piece) {
                tests.push(c[1].to_string());
                continue;
            }
            match equal.captures(piece) {
                Some(c) => guards.push(c[1].to_string()),
                None => return (guards, true, tests),
            }
        }
        (guards, false, tests)
    }

    /// Reads one scan-secrets step. Input: the step text, the job's
    /// `$GITHUB_ENV` variables and the job's working directory. Output:
    /// the `Scan`. The script is read as statements split on newlines and
    /// `;`, tracking the enclosing `if` and loops. Its paths are the words
    /// of `paths=(..)`, `paths+=(..)`, `for p in ..;` and the literal
    /// arguments of `scan-secrets`, up to `||`, `&&` or `|`. `masked` is
    /// set by `|| cmd` other than `|| exit N`, `set +e`, a negated or
    /// conditional scan command, a pipe without pipefail, or a shell
    /// without `-e`. A block opened mid-line (`then for`, `do while`, `{`,
    /// `case`, `(`) or an unbalanced or mismatched `fi`/`done`/`esac`/`}`, or an `elif`/`else`
    /// outside an `if`, makes every path of
    /// the step opaque, so no upload can rely on it.
    fn scan_of(step: &str, vars: &[(String, String)], job_dir: &str) -> Scan {
        let text = step.replace("\\\n", " ");
        let field = |key: &str| {
            Regex::new(&format!(r"(?m)^\s+(?:- )?{key}:\s*(.+?)\s*$"))
                .expect("regex")
                .captures(&text)
                .map(|c| c[1].to_string())
        };
        let dir = field("working-directory").unwrap_or_else(|| job_dir.to_string());
        let list = Regex::new(r"paths\+?=\(([^)]*)\)").expect("regex");
        let for_list = Regex::new(r"for p in ([^;\n]+);").expect("regex");
        let mut paths: Vec<ScanPath> = Vec::new();
        let mut push = |words: &str, stack: &[Gate]| {
            let guards: Vec<String> = stack.iter().flat_map(|(g, _, _)| g.clone()).collect();
            let end = words.split(['|', '&', ';']).next().unwrap_or_default();
            for w in end.split_whitespace().filter(|w| !w.contains("paths[@]")) {
                let path = rooted(normal_path(w, vars), &dir);
                let tested_elsewhere = stack.iter().any(|(_, _, tests)| {
                    tests.iter().any(|t| {
                        let tested = rooted(normal_path(t, vars), &dir);
                        !covers(&tested, &path)
                    })
                });
                paths.push(ScanPath {
                    path,
                    guards: guards.clone(),
                    opaque: stack.iter().any(|(_, o, _)| *o) || tested_elsewhere,
                });
            }
        };
        let negated = Regex::new(r"(^|\s)!\s").expect("regex");
        let or_exit = Regex::new(r"\|\|\s*exit\s+[1-9]").expect("regex");
        let pipe = Regex::new(r"[^|]\|[^|]").expect("regex");
        let mut stack: Vec<Gate> = Vec::new();
        let mut openers: Vec<Opener> = Vec::new();
        let mut untracked = false;
        let mut masked = Regex::new(r"set\s+\+(?:e|o\s+errexit)\b")
            .expect("regex")
            .is_match(&text);
        let strict = Regex::new(r"set\s+-[a-z]*e")
            .expect("regex")
            .is_match(&text);
        if let Some(shell) = field("shell") {
            let shell = shell.trim();
            if shell != "bash" && shell != "sh" && !shell.contains(" -e") && !strict {
                masked = true;
            }
        }
        for raw in text.split(['\n', ';']) {
            let mut stmt = raw.trim();
            let first = stmt.split_whitespace().next().unwrap_or_default();
            if matches!(first, "fi" | "done" | "esac" | "}") {
                let want = match first {
                    "fi" => Some(Opener::If),
                    "done" => Some(Opener::Loop),
                    _ => None,
                };
                if want.is_some() && openers.last().copied() == want {
                    openers.pop();
                    stack.pop();
                } else {
                    untracked = true;
                }
                continue;
            }
            if first == "if" || first == "elif" || first == "while" || first == "until" {
                if first == "elif" {
                    if openers.last().copied() == Some(Opener::If) {
                        openers.pop();
                        stack.pop();
                    } else {
                        untracked = true;
                    }
                }
                let cond = stmt[first.len()..].trim();
                if let Some((_, after)) = cond.split_once("scan-secrets") {
                    masked = true;
                    push(after, &stack);
                }
                stack.push(if first == "if" || first == "elif" {
                    shell_gate(cond)
                } else {
                    (Vec::new(), true, Vec::new())
                });
                openers.push(if first == "if" || first == "elif" {
                    Opener::If
                } else {
                    Opener::Loop
                });
                continue;
            }
            if first == "for" {
                for c in for_list.captures_iter(&format!("{stmt};")) {
                    push(&c[1], &stack);
                }
                stack.push((Vec::new(), true, Vec::new()));
                openers.push(Opener::Loop);
                continue;
            }
            if first == "else" {
                if openers.last().copied() == Some(Opener::If) {
                    if let Some(top) = stack.last_mut() {
                        *top = (Vec::new(), true, Vec::new());
                    }
                } else {
                    untracked = true;
                }
                stmt = stmt[first.len()..].trim();
            }
            for lead in ["then", "do"] {
                if stmt.split_whitespace().next() == Some(lead) {
                    stmt = stmt[lead.len()..].trim();
                }
            }
            let opens = stmt.split(['&', '|']).any(|piece| {
                let head = piece.split_whitespace().next().unwrap_or_default();
                matches!(
                    head,
                    "if" | "for" | "while" | "until" | "case" | "select" | "{"
                ) || head.starts_with('(')
                    || head.starts_with("$(")
            });
            if opens {
                untracked = true;
            }
            for c in list.captures_iter(stmt) {
                push(&c[1], &stack);
            }
            if let Some((before, after)) = stmt.split_once("scan-secrets") {
                push(after, &stack);
                if after.contains("&&")
                    || (stmt.contains("||") && !or_exit.is_match(stmt))
                    || negated.is_match(before)
                    || before.trim_start().starts_with('!')
                    || (pipe.is_match(stmt) && !text.contains("pipefail"))
                {
                    masked = true;
                }
            }
        }
        if untracked || !stack.is_empty() {
            for p in &mut paths {
                p.opaque = true;
            }
        }
        Scan {
            id: field("id").unwrap_or_default(),
            condition: field("if"),
            soft: text.contains("continue-on-error"),
            masked,
            paths,
        }
    }

    /// The `&&` terms of an `if`, with `${{ }}` and outer parens dropped.
    fn conjuncts(condition: &str) -> Vec<String> {
        condition
            .trim()
            .trim_start_matches("${{")
            .trim_end_matches("}}")
            .split("&&")
            .map(|t| t.trim().trim_matches(['(', ')']).trim().to_string())
            .collect()
    }

    /// Lists every problem of each upload-artifact step in a workflow.
    /// Rule: an upload with an `if` must require
    /// `steps.<scan>.outcome == 'success'` of an earlier scan of its job,
    /// with no `||` and no negation of that check in the `if` (a skipped
    /// scan's outcome is 'skipped', so the scan's own `if` may be
    /// narrower). An upload with no `if` runs on success(), which a
    /// skipped scan does not stop, so it needs an earlier scan whose `if`
    /// is absent or `always()`. A gating scan must not have
    /// `continue-on-error` or fail open (see `scan_of`), and each upload
    /// path must equal or sit under a path of its gating scans; a path the
    /// scan adds only when `$VAR` is true needs `env.VAR == 'true'` in the
    /// upload's `if`. Every `actions/upload-artifact@` use in the text must
    /// be examined. Input: the workflow text. Output: "job: artifact:
    /// problem" lines.
    fn upload_gaps(workflow: &str) -> Vec<String> {
        let name = Regex::new(r"(?m)^\s+name:\s*(\S+)\s*$").expect("regex");
        let condition = Regex::new(r"(?m)^\s+if:\s*(.+?)\s*$").expect("regex");
        let negation =
            Regex::new(r"!\s*\(|!\s*steps\.|steps\.[A-Za-z0-9_-]+\.outcome\s*!=").expect("regex");
        let path = Regex::new(r"(?m)^(\s+)path:\s*(.*?)\s*$").expect("regex");
        let exported =
            Regex::new(r#"([A-Z][A-Z0-9_]*)=([^"\s]+)"?\s*>>\s*"?\$GITHUB_ENV"#).expect("regex");
        let job_dir = Regex::new(r"(?m)^\s+working-directory:\s*(\S+)\s*$").expect("regex");
        let plain = |c: &Option<String>| {
            c.as_deref().is_none_or(|c| {
                c.trim_start_matches("${{").trim_end_matches("}}").trim() == "always()"
            })
        };
        let mut out = Vec::new();
        let mut examined = 0;
        for (job, parts) in jobs_of(workflow).1 {
            let vars: Vec<(String, String)> = exported
                .captures_iter(&parts.concat())
                .map(|c| (c[1].to_string(), c[2].to_string()))
                .collect();
            let dir = job_dir
                .captures(&parts[0])
                .map_or(String::new(), |c| c[1].to_string());
            let mut scans: Vec<Scan> = Vec::new();
            for step in &parts[1..] {
                if step.contains("scan-secrets") {
                    scans.push(scan_of(step, &vars, &dir));
                    continue;
                }
                if !step.contains("actions/upload-artifact@") {
                    continue;
                }
                examined += 1;
                let artifact = name.captures(step).map_or("?".into(), |c| c[1].to_string());
                let mut problem = |p: String| out.push(format!("{job}: {artifact}: {p}"));
                let upload_if = condition.captures(step).map(|c| c[1].to_string());
                let terms = upload_if.as_deref().map(conjuncts).unwrap_or_default();
                let gates: Vec<&Scan> = match &upload_if {
                    Some(c) if c.contains("||") => {
                        problem("its if has || around the scan check".into());
                        continue;
                    }
                    Some(c) if negation.is_match(c) => {
                        problem("its if negates a condition".into());
                        continue;
                    }
                    Some(_) => scans
                        .iter()
                        .filter(|s| {
                            !s.id.is_empty()
                                && terms.contains(&format!("steps.{}.outcome == 'success'", s.id))
                        })
                        .collect(),
                    None if !scans.is_empty() && !scans.iter().any(|s| plain(&s.condition)) => {
                        problem("no clean scan gates it: its scans run under a narrower if".into());
                        continue;
                    }
                    None => scans.iter().filter(|s| plain(&s.condition)).collect(),
                };
                if gates.is_empty() {
                    problem("no clean scan gates it".into());
                    continue;
                }
                for scan in &gates {
                    if scan.soft {
                        problem(format!("its scan {} has continue-on-error", scan.id));
                    }
                    if scan.masked {
                        problem(format!(
                            "its scan {} may fail open: || other than exit N, set +e, a negated or conditional scan, a pipe without pipefail, or a shell without -e",
                            scan.id
                        ));
                    }
                }
                let Some(c) = path.captures(step) else {
                    continue;
                };
                let lines: Vec<String> = if &c[2] == "|" {
                    let indent = c[1].len();
                    step[c.get(0).expect("match").end()..]
                        .lines()
                        .skip(1)
                        .take_while(|l| {
                            l.trim().is_empty() || l.len() - l.trim_start().len() > indent
                        })
                        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('!'))
                        .map(|l| normal_path(l, &vars))
                        .collect()
                } else {
                    vec![normal_path(&c[2], &vars)]
                };
                for wanted in lines {
                    let reaches = |have: &ScanPath| !have.opaque && covers(&have.path, &wanted);
                    let hits: Vec<&ScanPath> = gates
                        .iter()
                        .flat_map(|s| &s.paths)
                        .filter(|p| reaches(p))
                        .collect();
                    if hits.is_empty() {
                        problem(format!("path {wanted} is not in its scan's path list"));
                        continue;
                    }
                    let held = |p: &&ScanPath| {
                        p.guards
                            .iter()
                            .all(|g| terms.contains(&format!("env.{g} == 'true'")))
                    };
                    if let Some(open) = (!hits.iter().any(held))
                        .then(|| hits.iter().flat_map(|p| p.guards.first()).next())
                        .flatten()
                    {
                        problem(format!(
                            "path {wanted} is scanned only when {open} is true and its if does not require env.{open} == 'true'"
                        ));
                    }
                }
            }
        }
        let uses = workflow
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter(|l| l.contains("actions/upload-artifact@"))
            .count();
        if uses != examined {
            out.push(format!(
                "workflow: {uses} upload-artifact uses but {examined} examined"
            ));
        }
        out
    }

    /// Builds a one-job workflow from its steps. Input: the step texts.
    /// Output: the workflow text.
    fn one_job(steps: &str) -> String {
        format!("x\njobs:\n  a:\n    steps:\n{steps}")
    }

    #[test]
    fn the_upload_guard_names_a_path_missing_from_the_scan_list() {
        let workflow = one_job(
            "      - id: scan\n        if: always()\n        run: |\n          paths=(\"$RUNNER_TEMP/recordings/swift\")\n          cargo xtask scan-secrets \"${paths[@]}\"\n      - uses: actions/upload-artifact@x\n        if: always() && steps.scan.outcome == 'success'\n        with:\n          name: results\n          path: |\n            ${{ runner.temp }}/recordings/swift/a.cast\n            ${{ runner.temp }}/e2e-results-swift.jsonl\n",
        );
        assert_eq!(
            upload_gaps(&workflow),
            [
                "a: results: path $RUNNER_TEMP/e2e-results-swift.jsonl is not in its scan's path list"
            ]
        );
    }

    #[test]
    fn the_upload_guard_refuses_a_scan_that_may_fail_open() {
        let workflow = one_job(
            "      - id: soft\n        if: always()\n        continue-on-error: true\n        run: cargo xtask scan-secrets out\n      - uses: actions/upload-artifact@x\n        if: always() && steps.soft.outcome == 'success'\n        with:\n          name: one\n          path: out\n      - id: masked\n        if: always()\n        run: cargo xtask scan-secrets out || true\n      - uses: actions/upload-artifact@x\n        if: always() && steps.masked.outcome == 'success'\n        with:\n          name: two\n          path: out/\n",
        );
        assert_eq!(
            upload_gaps(&workflow),
            [
                "a: one: its scan soft has continue-on-error",
                "a: two: its scan masked may fail open: || other than exit N, set +e, a negated or conditional scan, a pipe without pipefail, or a shell without -e",
            ]
        );
    }

    #[test]
    fn the_upload_guard_refuses_a_narrow_scan_an_upload_can_skip() {
        let workflow = one_job(
            "      - id: scan\n        if: always() && env.E2E_RECORD == 'true'\n        run: cargo xtask scan-secrets out\n      - uses: actions/upload-artifact@x\n        if: always() && (env.E2E_RECORD != 'true' || steps.scan.outcome == 'success')\n        with:\n          name: bypass\n          path: out\n      - uses: actions/upload-artifact@x\n        with:\n          name: implicit\n          path: out\n      - uses: actions/upload-artifact@x\n        if: always() && steps.scan.outcome == 'success'\n        with:\n          name: kept\n          path: out\n",
        );
        assert_eq!(
            upload_gaps(&workflow),
            [
                "a: bypass: its if has || around the scan check",
                "a: implicit: no clean scan gates it: its scans run under a narrower if",
            ]
        );
    }

    fn scan_step(script: &str) -> String {
        let body: String = script.lines().map(|l| format!("          {l}\n")).collect();
        format!("      - id: scan\n        if: always()\n        run: |\n{body}")
    }

    fn upload_step(condition: &str, path: &str) -> String {
        format!(
            "      - uses: actions/upload-artifact@x\n        if: {condition}\n        with:\n          name: up\n          path: {path}\n"
        )
    }

    const KEPT: &str = "always() && steps.scan.outcome == 'success'";

    #[test]
    fn a_path_added_under_an_env_guard_needs_the_upload_to_carry_it() {
        let scan = scan_step(
            "set -euo pipefail\npaths=(results.json)\nif [ \"$E2E_RECORD\" = true ] && [ -d \"$RUNNER_TEMP/rec\" ]; then paths+=(\"$RUNNER_TEMP/rec\"); fi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
        );
        let loose = one_job(&format!(
            "{scan}{}",
            upload_step(KEPT, "${{ runner.temp }}/rec")
        ));
        assert_eq!(
            upload_gaps(&loose),
            [
                "a: up: path $RUNNER_TEMP/rec is scanned only when E2E_RECORD is true and its if does not require env.E2E_RECORD == 'true'"
            ]
        );
        let tight = one_job(&format!(
            "{scan}{}",
            upload_step(
                "always() && env.E2E_RECORD == 'true' && steps.scan.outcome == 'success'",
                "${{ runner.temp }}/rec"
            )
        ));
        assert!(upload_gaps(&tight).is_empty(), "{:?}", upload_gaps(&tight));
        let plain = one_job(&format!("{scan}{}", upload_step(KEPT, "results.json")));
        assert!(upload_gaps(&plain).is_empty(), "{:?}", upload_gaps(&plain));
    }

    #[test]
    fn a_path_added_under_an_else_or_a_negation_never_counts_as_scanned() {
        for script in [
            "if [ -d x ]; then :; else paths+=(out); fi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "if [ ! -d x ]; then paths+=(out); fi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "if [ \"$A\" = true ] || [ \"$B\" = true ]; then paths+=(out); fi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
        ] {
            let workflow = one_job(&format!(
                "{}{}",
                scan_step(&format!("set -e\n{script}")),
                upload_step(KEPT, "out")
            ));
            assert_eq!(
                upload_gaps(&workflow),
                ["a: up: path out is not in its scan's path list"],
                "{script}"
            );
        }
    }

    #[test]
    fn a_multiline_if_and_an_existence_only_if_still_cover_a_path() {
        let workflow = one_job(&format!(
            "{}{}",
            scan_step(
                "set -e\npaths=()\nif [ -e out ]\nthen\n  paths+=(out)\nfi\nif [ \"${#paths[@]}\" -gt 0 ]; then cargo xtask scan-secrets \"${paths[@]}\"; fi\n"
            ),
            upload_step(KEPT, "out")
        ));
        assert!(
            upload_gaps(&workflow).is_empty(),
            "{:?}",
            upload_gaps(&workflow)
        );
    }

    #[test]
    fn a_scan_whose_failure_a_list_suppresses_is_refused() {
        let gap = "a: up: its scan scan may fail open: || other than exit N, set +e, a negated or conditional scan, a pipe without pipefail, or a shell without -e";
        for script in [
            "set -e\ncargo xtask scan-secrets out && echo clean\n",
            "set -e\ncargo xtask scan-secrets out && echo clean || exit 1\n",
            "set -e\ncargo xtask scan-secrets out &&\necho clean\n",
            "set -e\nwhile cargo xtask scan-secrets out; do break; done\n",
        ] {
            let workflow = one_job(&format!(
                "{}{}",
                scan_step(script),
                upload_step(KEPT, "out")
            ));
            assert_eq!(upload_gaps(&workflow), [gap], "{script}");
        }
        let safe = one_job(&format!(
            "{}{}",
            scan_step("set -e\ncd sub && cargo xtask scan-secrets out || exit 1\n"),
            upload_step(KEPT, "out")
        ));
        assert!(upload_gaps(&safe).is_empty(), "{:?}", upload_gaps(&safe));
    }

    #[test]
    fn an_existence_test_of_another_path_keeps_the_added_path_conditional() {
        let script = "set -e\npaths=(safe)\nif [ -d sentinel ]; then paths+=(out); fi\ncargo xtask scan-secrets \"${paths[@]}\"\n";
        let workflow = one_job(&format!(
            "{}{}",
            scan_step(script),
            upload_step(KEPT, "out")
        ));
        assert_eq!(
            upload_gaps(&workflow),
            ["a: up: path out is not in its scan's path list"]
        );
        let same = script.replace("-d sentinel", "-d out");
        let workflow = one_job(&format!("{}{}", scan_step(&same), upload_step(KEPT, "out")));
        assert!(
            upload_gaps(&workflow).is_empty(),
            "{:?}",
            upload_gaps(&workflow)
        );
    }

    #[test]
    fn a_loop_list_inside_an_if_keeps_the_enclosing_guard() {
        let script = "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  for p in out; do\n    paths+=(\"$p\")\n  done\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n";
        let loose = one_job(&format!(
            "{}{}",
            scan_step(script),
            upload_step(KEPT, "out")
        ));
        assert_eq!(
            upload_gaps(&loose),
            [
                "a: up: path out is scanned only when E2E_RECORD is true and its if does not require env.E2E_RECORD == 'true'"
            ]
        );
        let tight = one_job(&format!(
            "{}{}",
            scan_step(script),
            upload_step(
                "always() && env.E2E_RECORD == 'true' && steps.scan.outcome == 'success'",
                "out"
            )
        ));
        assert!(upload_gaps(&tight).is_empty(), "{:?}", upload_gaps(&tight));
    }

    #[test]
    fn a_block_opened_mid_line_or_an_unbalanced_close_refuses_the_scan() {
        for script in [
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then for p in x; do :; done; paths+=(out); fi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then while false; do :; done; paths+=(out); fi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  case x in x) :;; esac\n  paths+=(out)\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  { :; }\n  paths+=(out)\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  done\n  paths+=(out)\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\npaths=(out)\nif [ -d x ]; then :; fi\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\npaths=(out)\nfor p in x; do :;\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  if [ -d x ]; then\n    done\n  fi\n  paths+=(out)\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  for p in x; do\n    fi\n  done\n  paths+=(out)\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  for p in x; do\n    elif [ -d y ]; then :\n  done\n  paths+=(out)\nfi\ncargo xtask scan-secrets \"${paths[@]}\"\n",
            "set -e\npaths=(out)\nfor p in x; do\n  else\n  :\ndone\ncargo xtask scan-secrets \"${paths[@]}\"\n",
        ] {
            let workflow = one_job(&format!(
                "{}{}",
                scan_step(script),
                upload_step(
                    "always() && env.E2E_RECORD == 'true' && steps.scan.outcome == 'success'",
                    "out"
                )
            ));
            assert_eq!(
                upload_gaps(&workflow),
                ["a: up: path out is not in its scan's path list"],
                "{script}"
            );
        }
    }

    #[test]
    fn a_well_formed_nested_if_and_for_still_passes() {
        let script = "set -e\nif [ \"$E2E_RECORD\" = true ]; then\n  if [ -d x ]; then\n    paths+=(x)\n  elif [ -d y ]; then\n    paths+=(y)\n  else\n    paths+=(z)\n  fi\n  for p in out; do\n    paths+=(\"$p\")\n  done\nfi\ncargo xtask scan-secrets out \"${paths[@]}\"\n";
        let workflow = one_job(&format!(
            "{}{}",
            scan_step(script),
            upload_step(
                "always() && env.E2E_RECORD == 'true' && steps.scan.outcome == 'success'",
                "out"
            )
        ));
        assert!(
            upload_gaps(&workflow).is_empty(),
            "{:?}",
            upload_gaps(&workflow)
        );
    }

    #[test]
    fn a_scan_of_the_workspace_root_covers_every_relative_upload() {
        for scan in [
            "set -e\ncargo xtask scan-secrets .\n".to_string(),
            "set -e\ncargo xtask scan-secrets \"$PWD\"/x .\n".to_string(),
        ] {
            let workflow = one_job(&format!("{}{}", scan_step(&scan), upload_step(KEPT, "out")));
            assert!(
                upload_gaps(&workflow).is_empty(),
                "{:?}",
                upload_gaps(&workflow)
            );
        }
        let dot_dir = format!(
            "x\njobs:\n  a:\n    steps:\n      - id: scan\n        if: always()\n        working-directory: .\n        run: cargo xtask scan-secrets .\n{}",
            upload_step(KEPT, "out/a")
        );
        assert!(
            upload_gaps(&dot_dir).is_empty(),
            "{:?}",
            upload_gaps(&dot_dir)
        );
        let temp = one_job(&format!(
            "{}{}",
            scan_step("set -e\ncargo xtask scan-secrets .\n"),
            upload_step(KEPT, "${{ runner.temp }}/x")
        ));
        assert_eq!(
            upload_gaps(&temp),
            ["a: up: path $RUNNER_TEMP/x is not in its scan's path list"]
        );
        let narrow = one_job(&format!(
            "{}{}",
            scan_step("set -e\ncargo xtask scan-secrets out\n"),
            upload_step(KEPT, "other")
        ));
        assert_eq!(
            upload_gaps(&narrow),
            ["a: up: path other is not in its scan's path list"]
        );
    }

    #[test]
    fn a_blank_line_inside_a_path_block_does_not_end_the_list() {
        let workflow = one_job(&format!(
            "{}{}",
            scan_step("set -e\ncargo xtask scan-secrets out\n"),
            "      - uses: actions/upload-artifact@x\n        if: always() && steps.scan.outcome == 'success'\n        with:\n          name: up\n          path: |\n            out/a\n\n            other/b\n"
        ));
        assert_eq!(
            upload_gaps(&workflow),
            ["a: up: path other/b is not in its scan's path list"]
        );
    }

    #[test]
    fn a_parent_traversal_gives_no_scan_coverage_and_is_refused_in_an_upload() {
        let table = [
            ("link/../report.txt", "report.txt", false),
            ("out/../out", "out/x", false),
            ("out", "out/../secrets", false),
            ("out", "out/x/../y", false),
            ("report.txt", "report.txt", true),
            ("out", "out/x", true),
        ];
        for (scan, up, ok) in table {
            let workflow = one_job(&format!(
                "{}{}",
                scan_step(&format!("set -e\ncargo xtask scan-secrets {scan}\n")),
                upload_step(KEPT, up)
            ));
            assert_eq!(
                upload_gaps(&workflow).is_empty(),
                ok,
                "scan {scan} upload {up}: {:?}",
                upload_gaps(&workflow)
            );
        }
    }

    #[test]
    fn a_scan_working_directory_moves_its_paths() {
        let workflow = format!(
            "x\njobs:\n  a:\n    steps:\n      - id: scan\n        if: always()\n        working-directory: sub\n        run: cargo xtask scan-secrets out\n{}",
            upload_step(KEPT, "out")
        );
        assert_eq!(
            upload_gaps(&workflow),
            ["a: up: path out is not in its scan's path list"]
        );
        let moved = workflow.replace("          path: out\n", "          path: sub/out\n");
        assert!(upload_gaps(&moved).is_empty(), "{:?}", upload_gaps(&moved));
    }

    #[test]
    fn every_fail_open_scan_shape_is_refused() {
        let gap = "a: up: its scan scan may fail open: || other than exit N, set +e, a negated or conditional scan, a pipe without pipefail, or a shell without -e";
        for script in [
            "set -e\ncargo xtask scan-secrets out || echo skipped\n",
            "set -e\ncargo xtask scan-secrets out || exit 0\n",
            "set -e\ncargo xtask scan-secrets out || true\n",
            "set +e\ncargo xtask scan-secrets out\n",
            "set -e\nif ! cargo xtask scan-secrets out; then echo hi; fi\n",
            "set -e\n! cargo xtask scan-secrets out\n",
            "set -e\nif cargo xtask scan-secrets out; then echo ok; fi\n",
            "cargo xtask scan-secrets out | tee log\n",
        ] {
            let workflow = one_job(&format!(
                "{}{}",
                scan_step(script),
                upload_step(KEPT, "out")
            ));
            assert_eq!(upload_gaps(&workflow), [gap], "{script}");
        }
        let custom = one_job(&format!(
            "{}{}",
            "      - id: scan\n        if: always()\n        shell: bash {0}\n        run: cargo xtask scan-secrets out\n",
            upload_step(KEPT, "out")
        ));
        assert_eq!(upload_gaps(&custom), [gap]);
        let safe = one_job(&format!(
            "{}{}",
            scan_step(
                "set -euo pipefail\ncargo xtask scan-secrets out || exit 1\ncargo xtask scan-secrets out | tee log\n"
            ),
            upload_step(KEPT, "out")
        ));
        assert!(upload_gaps(&safe).is_empty(), "{:?}", upload_gaps(&safe));
    }

    #[test]
    fn a_negated_gate_is_not_a_gate() {
        for condition in [
            "always() && !(steps.scan.outcome == 'success')",
            "always() && steps.scan.outcome != 'success'",
        ] {
            let workflow = one_job(&format!(
                "{}{}",
                scan_step("set -e\ncargo xtask scan-secrets out\n"),
                upload_step(condition, "out")
            ));
            assert_eq!(
                upload_gaps(&workflow),
                ["a: up: its if negates a condition"],
                "{condition}"
            );
        }
    }

    #[test]
    fn a_reindented_workflow_is_still_examined() {
        let workflow = "x\njobs:\n    a:\n        steps:\n            - uses: actions/upload-artifact@x\n              with:\n                  name: early\n                  path: out\n            - id: scan\n              if: always()\n              run: cargo xtask scan-secrets out\n";
        assert_eq!(upload_gaps(workflow), ["a: early: no clean scan gates it"]);
    }

    #[test]
    fn an_upload_the_parser_never_reached_is_a_gap() {
        let workflow =
            "x\nuses: actions/upload-artifact@x\njobs:\n  a:\n    steps:\n      - run: true\n";
        assert_eq!(
            upload_gaps(workflow),
            ["workflow: 1 upload-artifact uses but 0 examined"]
        );
        let commented =
            "x\njobs:\n  a:\n    steps:\n      - run: true\n# uses: actions/upload-artifact@x\n";
        assert!(upload_gaps(commented).is_empty());
    }

    #[test]
    fn dropping_e2e_record_from_the_real_recordings_uploads_is_caught() {
        let root = super::super::repo_root().join(".github/workflows");
        let text = std::fs::read_to_string(root.join("e2e.yml")).expect("e2e.yml");
        let loose = text.replace("env.E2E_RECORD == 'true' && ", "");
        assert_ne!(loose, text);
        let gaps = upload_gaps(&loose);
        assert_eq!(gaps.len(), 2, "{gaps:#?}");
        assert!(
            gaps.iter()
                .all(|g| g.contains("is scanned only when E2E_RECORD is true"))
        );
    }

    #[test]
    fn the_release_pr_runs_the_release_build_assertions() {
        let root = super::super::repo_root().join(".github/workflows");
        let ci = std::fs::read_to_string(root.join("ci.yml")).expect("ci.yml");
        let condition = Regex::new(r"(?m)^    if:\s*(.+?)\s*$").expect("regex");
        let release: Vec<String> = jobs_of(&ci)
            .1
            .into_iter()
            .filter(|(_, parts)| {
                condition.captures(&parts[0]).is_some_and(|c| {
                    c[1].contains("startsWith(github.head_ref, 'release/')")
                        && !c[1].contains("!startsWith(github.head_ref, 'release/')")
                })
            })
            .filter(|(_, parts)| {
                let steps = &parts[1..];
                let suite = steps
                    .iter()
                    .position(|s| s.contains("cargo test --workspace"));
                let asserts = steps
                    .iter()
                    .position(|s| s.contains("cargo xtask check-asserts"));
                match (suite, asserts) {
                    (Some(suite), Some(asserts)) => {
                        asserts > suite && steps[asserts].contains("if: ${{ !cancelled() }}")
                    }
                    _ => false,
                }
            })
            .map(|(job, _)| job)
            .collect();
        assert!(
            !release.is_empty(),
            "no release PR job runs check-asserts after its full suite, under if: !cancelled()"
        );
    }

    #[test]
    fn mobile_has_no_push_path() {
        let root = super::super::repo_root().join(".github/workflows");
        let mobile = std::fs::read_to_string(root.join("mobile.yml")).expect("mobile.yml");
        let e2e = std::fs::read_to_string(root.join("e2e.yml")).expect("e2e.yml");
        assert!(
            mobile.contains("  workflow_call:"),
            "mobile.yml is only called"
        );
        assert!(
            e2e.contains("github.event_name == 'pull_request' &&\n      startsWith(github.head_ref, 'release/')"),
            "e2e.yml calls mobile.yml on pull requests only"
        );
        for dead in ["FULL", "github.event_name", "needs.changes"] {
            assert!(
                !mobile.contains(dead),
                "mobile.yml still has the push path: {dead}"
            );
        }
    }

    #[test]
    fn the_cipher_job_runs_the_keyed_store_rows() {
        let root = super::super::repo_root().join(".github/workflows");
        let ci = std::fs::read_to_string(root.join("ci.yml")).expect("ci.yml");
        let jobs = jobs_of(&ci).1;
        let (_, parts) = jobs
            .iter()
            .find(|(job, _)| job == "cipher")
            .expect("ci.yml has a cipher job");
        let runs = parts[1..].iter().any(|step| {
            step.contains("cargo test -p troupekit-ffi-core")
                && step.contains("--features sqlcipher")
                && step.contains("store_key")
        });
        assert!(
            runs,
            "the cipher job runs no ffi-core store_key rows with sqlcipher"
        );
    }
}
