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
            if let Some(m) = re.find(text) {
                out.push(((*rule).to_string(), m.start()));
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
        if let Ok(serde_json::Value::Array(event)) = serde_json::from_str(line) {
            if let Some(data) = event.get(2).and_then(|d| d.as_str()) {
                stream.push_str(data);
            }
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

    /// Splits a workflow into its top part and its jobs. Input: the text.
    /// Output: the text before `jobs:` and (job, parts) per job, where
    /// part 0 is the job-level text and each later part is one step.
    fn jobs_of(workflow: &str) -> (&str, Vec<(String, Vec<String>)>) {
        let (top, jobs) = workflow
            .split_once("\njobs:\n")
            .expect("a workflow has jobs");
        let job_header = Regex::new(r"^  ([A-Za-z0-9_-]+):\s*$").expect("regex");
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for line in jobs.lines() {
            if let Some(c) = job_header.captures(line) {
                out.push((c[1].to_string(), vec![String::new()]));
                continue;
            }
            let parts = &mut out.last_mut().expect("lines follow a job").1;
            if line.starts_with("      - ") {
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

    /// One scan-secrets step: its id, its `if`, and what can make it
    /// pass without scanning. Paths are as `normal_path` writes them.
    struct Scan {
        id: String,
        condition: Option<String>,
        soft: bool,
        masked: bool,
        paths: Vec<String>,
    }

    /// Writes a workflow path one way: quotes dropped, the job's
    /// `$GITHUB_ENV` variables put in, `${{ runner.temp }}` as
    /// `$RUNNER_TEMP`, no trailing slash. Input: a path and the variables.
    /// Output: the path.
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
        path.replace("${{ runner.temp }}", "$RUNNER_TEMP")
            .trim_end_matches('/')
            .to_string()
    }

    /// Reads one scan-secrets step. Input: the step text and the job's
    /// `$GITHUB_ENV` variables. Output: the `Scan`; its paths are the
    /// words of `paths=(..)`, `paths+=(..)`, `for p in ..;` and the
    /// literal arguments of `scan-secrets`, up to `||`, `&&` or `;`.
    fn scan_of(step: &str, vars: &[(String, String)]) -> Scan {
        let text = step.replace("\\\n", " ");
        let field = |key: &str| {
            Regex::new(&format!(r"(?m)^\s+(?:- )?{key}:\s*(.+?)\s*$"))
                .expect("regex")
                .captures(&text)
                .map(|c| c[1].to_string())
        };
        let lists = [
            r"paths\+?=\(([^)]*)\)",
            r"for p in ([^;\n]+);",
            r"scan-secrets\s+([^\n]*)",
        ];
        let mut paths = Vec::new();
        for list in lists {
            for c in Regex::new(list).expect("regex").captures_iter(&text) {
                let words = c[1].split(['|', '&', ';']).next().unwrap_or_default();
                paths.extend(
                    words
                        .split_whitespace()
                        .filter(|w| !w.contains("paths[@]"))
                        .map(|w| normal_path(w, vars)),
                );
            }
        }
        let masked = Regex::new(r"(?m)\|\|\s*(?:true|:|exit\s+0)(?:\s|;|$)").expect("regex");
        Scan {
            id: field("id").unwrap_or_default(),
            condition: field("if"),
            soft: text.contains("continue-on-error"),
            masked: masked.is_match(&text),
            paths,
        }
    }

    /// Lists every problem of each upload-artifact step in a workflow.
    /// Rule: an upload with an `if` must require
    /// `steps.<scan>.outcome == 'success'` of an earlier scan of its job,
    /// with no `||` in that `if` (a skipped scan's outcome is 'skipped',
    /// so the scan's own `if` may be narrower). An upload with no `if`
    /// runs on success(), which a skipped scan does not stop, so it needs
    /// an earlier scan whose `if` is absent or `always()`. A gating scan
    /// must not have `continue-on-error` or end a command with `|| true`,
    /// `|| :` or `|| exit 0`, and each upload path must equal or sit
    /// under a path of its gating scans. Input: the workflow text.
    /// Output: "job: artifact: problem" lines.
    fn upload_gaps(workflow: &str) -> Vec<String> {
        let name = Regex::new(r"(?m)^\s+name:\s*(\S+)\s*$").expect("regex");
        let condition = Regex::new(r"(?m)^\s+if:\s*(.+?)\s*$").expect("regex");
        let path = Regex::new(r"(?m)^(\s+)path:\s*(.*?)\s*$").expect("regex");
        let exported =
            Regex::new(r#"([A-Z][A-Z0-9_]*)=([^"\s]+)"?\s*>>\s*"?\$GITHUB_ENV"#).expect("regex");
        let plain = |c: &Option<String>| {
            c.as_deref().map_or(true, |c| {
                c.trim_start_matches("${{").trim_end_matches("}}").trim() == "always()"
            })
        };
        let mut out = Vec::new();
        for (job, parts) in jobs_of(workflow).1 {
            let vars: Vec<(String, String)> = exported
                .captures_iter(&parts.concat())
                .map(|c| (c[1].to_string(), c[2].to_string()))
                .collect();
            let mut scans: Vec<Scan> = Vec::new();
            for step in &parts[1..] {
                if step.contains("scan-secrets") {
                    scans.push(scan_of(step, &vars));
                    continue;
                }
                if !step.contains("actions/upload-artifact@") {
                    continue;
                }
                let artifact = name.captures(step).map_or("?".into(), |c| c[1].to_string());
                let mut problem = |p: String| out.push(format!("{job}: {artifact}: {p}"));
                let gates: Vec<&Scan> = match condition.captures(step) {
                    Some(c) if c[1].contains("||") => {
                        problem("its if has || around the scan check".into());
                        continue;
                    }
                    Some(c) => scans
                        .iter()
                        .filter(|s| {
                            !s.id.is_empty()
                                && c[1].contains(&format!("steps.{}.outcome == 'success'", s.id))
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
                            "its scan {} hides a failure with || true, || : or || exit 0",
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
                        .take_while(|l| l.len() - l.trim_start().len() > indent)
                        .map(|l| normal_path(l, &vars))
                        .collect()
                } else {
                    vec![normal_path(&c[2], &vars)]
                };
                for wanted in lines {
                    let covered = gates
                        .iter()
                        .flat_map(|s| &s.paths)
                        .any(|have| wanted == *have || wanted.starts_with(&format!("{have}/")));
                    if !covered {
                        problem(format!("path {wanted} is not in its scan's path list"));
                    }
                }
            }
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
                "a: two: its scan masked hides a failure with || true, || : or || exit 0",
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
