//! `cargo xtask recordings-index [--run-url <url> --artifacts <file>]
//! <claims.toml> <videos dir> <out.json> <results...>`: joins the claim
//! map, the result rows of a release-PR run and the recorded videos into
//! one machine-readable index, written next to the videos, plus a
//! Markdown table of every test with its claims and video links in the
//! same place with the `.md` extension. Results are the e2e-results.json
//! object or JSON lines files. A video belongs to a test when its file
//! stem is `slug(test name)`.
//!
//! The videos dir holds one folder per downloaded artifact. `--artifacts`
//! names a file of `<artifact id> <artifact name>` lines for this run, so
//! each video gets the download link of the artifact that holds it:
//! `<run url>/artifacts/<id>`. A test that ran (pass or fail) with no
//! video is listed under `tests_without_video`.
//!
//! A `[[test]]` may list some of its claims under `partial`: the test
//! touches the claim but does not prove all of it. A claim is `covered`
//! only when a test linked to it in full passed in this run, or when every
//! test of one of its `[[set]]` entries passed in this run; a partial link
//! alone never covers a claim. A set names a claim and two or more tests,
//! each of which must link to that claim.

use super::record::slug;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const VIDEO: [&str; 5] = ["mp4", "mov", "webm", "gif", "cast"];

/// Runs the command. Input: claims file, videos dir, output file and at
/// least one results file. Output: 0, after writing the index.
pub fn main(args: &[String]) -> Result<u8, String> {
    let usage = "usage: recordings-index [--run-url <url> --artifacts <file>] <claims.toml> <videos dir> <out.json> <results...>";
    let mut args = args;
    let mut run_url = None;
    let mut artifacts_file = None;
    while let [flag, value, rest @ ..] = args {
        match flag.as_str() {
            "--run-url" => run_url = Some(value.trim_end_matches('/').to_string()),
            "--artifacts" => artifacts_file = Some(value.clone()),
            _ => break,
        }
        args = rest;
    }
    if run_url.is_some() != artifacts_file.is_some() {
        return Err(format!("{usage}: --run-url and --artifacts go together"));
    }
    let artifacts = match (&run_url, &artifacts_file) {
        (Some(url), Some(file)) => artifact_urls(url, &read(Path::new(file))?)?,
        _ => BTreeMap::new(),
    };
    let [claims, videos, out, results @ ..] = args else {
        return Err(usage.to_string());
    };
    if results.is_empty() {
        return Err(usage.to_string());
    }
    let claims = read(Path::new(claims))?
        .parse::<toml::Table>()
        .map_err(|e| format!("recordings-index: {claims}: {e}"))?;
    let mut rows = Vec::new();
    let mut run = Map::new();
    let mut missing = Vec::new();
    for file in results {
        if !Path::new(file).is_file() {
            eprintln!("recordings-index: {file} is missing, its job left no results");
            missing.push(file.clone());
            continue;
        }
        let (meta, found) = parse_results(&read(Path::new(file))?)
            .map_err(|e| format!("recordings-index: {file}: {e}"))?;
        run.extend(meta);
        rows.extend(found);
    }
    let videos = list_videos(Path::new(videos))?;
    run.insert("missing_results".into(), json!(missing));
    let mut index = build(&claims, &rows, &videos, Value::Object(run))?;
    link(&mut index, &artifacts);
    let text = serde_json::to_string_pretty(&index).expect("index serializes");
    std::fs::write(out, text).map_err(|e| format!("recordings-index: {out}: {e}"))?;
    let md = Path::new(out).with_extension("md");
    std::fs::write(&md, summary(&index))
        .map_err(|e| format!("recordings-index: {}: {e}", md.display()))?;
    Ok(0)
}

/// Parses `<id> <name>` lines into artifact name to download link; a name
/// listed twice (a re-run attempt) keeps its highest id.
/// Input: the run URL and the file text. Output: the links, or an error
/// naming a bad line.
fn artifact_urls(run_url: &str, text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut newest: BTreeMap<String, u64> = BTreeMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (id, name) = line
            .trim()
            .split_once(' ')
            .filter(|(id, name)| id.bytes().all(|b| b.is_ascii_digit()) && !name.is_empty())
            .ok_or_else(|| format!("recordings-index: bad artifacts line {line:?}"))?;
        let id: u64 = id
            .parse()
            .map_err(|e| format!("recordings-index: artifact id {id:?}: {e}"))?;
        let kept = newest.entry(name.trim().to_string()).or_insert(id);
        *kept = (*kept).max(id);
    }
    Ok(newest
        .into_iter()
        .map(|(name, id)| (name, format!("{run_url}/artifacts/{id}")))
        .collect())
}

/// Adds `video_links` to every test (each video path with the download
/// link of the artifact folder it sits in, or null when that artifact is
/// unknown) and `tests_without_video` (tests that ran but have no video).
/// Input: the index from `build` and the artifact links.
fn link(index: &mut Value, artifacts: &BTreeMap<String, String>) {
    let mut without = Vec::new();
    let tests = index["tests"]
        .as_array_mut()
        .expect("build writes a tests array");
    for test in tests.iter_mut() {
        let videos: Vec<String> = test["videos"]
            .as_array()
            .expect("build writes a videos array")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        let ran = matches!(test["status"].as_str(), Some("pass" | "fail"));
        if ran && videos.is_empty() {
            without.push(test["test"].clone());
        }
        let links: Vec<Value> = videos
            .iter()
            .map(|v| {
                let folder = v.split(['/', '\\']).next().unwrap_or_default();
                json!({"file": v, "artifact": folder, "url": artifacts.get(folder)})
            })
            .collect();
        test["video_links"] = Value::Array(links);
    }
    index["tests_without_video"] = Value::Array(without);
}

/// Renders the index as Markdown: counts, the claims not covered, then one
/// row per test with its status, claims (partial ones marked) and one
/// video, the first of mp4, webm, mov, gif, cast; then one row per mapped
/// test that wrote no result. Input: the linked index. Output: the text.
fn summary(index: &Value) -> String {
    let count = |key: &str| index[key].as_array().map_or(0, Vec::len);
    let ids = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let cell = |text: &str| text.replace('|', "\\|");
    let claims_of = |test: &Value| -> String {
        let mut claims = ids(&test["claims"]);
        claims.extend(
            ids(&test["partial_claims"])
                .into_iter()
                .map(|c| format!("{c} (partial)")),
        );
        cell(&claims.join(", "))
    };
    let mut out = format!(
        "## Recordings\n\n{} tests, {} without a video, {} mapped tests with no result, {} without a claim; {} claims not covered: {}\n\nA video link downloads the artifact zip that holds it; the label is the file inside.\n\n| Test | Status | Claims | Video |\n|---|---|---|---|\n",
        count("tests"),
        count("tests_without_video"),
        count("tests_without_results"),
        count("tests_without_claims"),
        count("claims_not_covered"),
        ids(&index["claims_not_covered"]).join(", "),
    );
    for test in index["tests"].as_array().into_iter().flatten() {
        let links = test["video_links"].as_array().cloned().unwrap_or_default();
        let best = VIDEO.iter().find_map(|ext| {
            links.iter().find(|l| {
                l["file"]
                    .as_str()
                    .is_some_and(|f| f.ends_with(&format!(".{ext}")))
            })
        });
        let video = best.map_or_else(
            || "none".to_string(),
            |l| {
                let file = l["file"].as_str().unwrap_or_default();
                let name = file.rsplit(['/', '\\']).next().unwrap_or(file);
                match l["url"].as_str() {
                    Some(url) => format!("[{}]({url})", cell(name)),
                    None => cell(file),
                }
            },
        );
        out.push_str(&format!(
            "| {} | {} | {} | {video} |\n",
            cell(test["test"].as_str().unwrap_or_default()),
            test["status"].as_str().unwrap_or("none"),
            claims_of(test),
        ));
    }
    for test in index["tests_without_results"]
        .as_array()
        .into_iter()
        .flatten()
    {
        out.push_str(&format!(
            "| {} | no result | {} | none |\n",
            cell(test["test"].as_str().unwrap_or_default()),
            claims_of(test),
        ));
    }
    out
}

/// Reads a text file. Output: its text, or an error naming it.
fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("recordings-index: {}: {e}", path.display()))
}

/// Parses one results file: the e2e-results.json object (run fields plus
/// `results`) or JSON lines of rows. Output: the run fields and the rows.
fn parse_results(text: &str) -> Result<(Map<String, Value>, Vec<Value>), String> {
    if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(text) {
        match obj.remove("results") {
            Some(Value::Array(rows)) => return Ok((obj, rows)),
            Some(_) => return Err("a results field that is not an array".into()),
            None => {}
        }
    }
    let rows = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(|e| format!("bad line {l:?}: {e}")))
        .collect::<Result<Vec<Value>, String>>()?;
    Ok((Map::new(), rows))
}

/// Lists every video file under `dir` by stem. Output: stem to the paths
/// relative to `dir`, sorted.
fn list_videos(dir: &Path) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in walkdir::WalkDir::new(dir) {
        let entry = entry.map_err(|e| format!("recordings-index: {}: {e}", dir.display()))?;
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !VIDEO.contains(&ext) {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let rel = path.strip_prefix(dir).expect("walked under dir");
        out.entry(stem)
            .or_default()
            .push(rel.to_string_lossy().into_owned());
    }
    for files in out.values_mut() {
        files.sort();
    }
    Ok(out)
}

/// Joins claims, rows and videos. Input: the claims table, the result
/// rows, the videos by stem and the run fields. Output: the index.
fn build(
    claims: &toml::Table,
    rows: &[Value],
    videos: &BTreeMap<String, Vec<String>>,
    run: Value,
) -> Result<Value, String> {
    let list = |key: &str| -> Vec<toml::Value> {
        claims
            .get(key)
            .and_then(toml::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let text_of =
        |v: &toml::Value, k: &str| v.get(k).and_then(toml::Value::as_str).map(str::to_string);
    let claim_list: Vec<(String, String)> = list("claim")
        .iter()
        .map(|c| {
            Ok((
                text_of(c, "id").ok_or("a claim without id")?,
                text_of(c, "text").ok_or("a claim without text")?,
            ))
        })
        .collect::<Result<_, &str>>()?;
    let ids: BTreeSet<&str> = claim_list.iter().map(|(id, _)| id.as_str()).collect();
    let strings = |t: &toml::Value, k: &str| -> Vec<String> {
        t.get(k)
            .and_then(toml::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut map: BTreeMap<String, (Vec<String>, Vec<String>)> = BTreeMap::new();
    for t in list("test") {
        let name = text_of(&t, "name").ok_or("a test without name")?;
        let ids_of = strings(&t, "claims");
        if ids_of.is_empty() {
            return Err(format!("test {name} has no claims"));
        }
        if let Some(bad) = ids_of.iter().find(|c| !ids.contains(c.as_str())) {
            return Err(format!("test {name} names unknown claim {bad}"));
        }
        let partial = strings(&t, "partial");
        if let Some(bad) = partial.iter().find(|c| !ids_of.contains(c)) {
            return Err(format!(
                "test {name} marks {bad} partial but does not claim it"
            ));
        }
        let full = ids_of
            .into_iter()
            .filter(|c| !partial.contains(c))
            .collect();
        map.insert(name, (full, partial));
    }
    let mut sets: Vec<(String, Vec<String>)> = Vec::new();
    for set in list("set") {
        let claim = text_of(&set, "claim").ok_or("a set without claim")?;
        if !ids.contains(claim.as_str()) {
            return Err(format!("a set names unknown claim {claim}"));
        }
        let members = strings(&set, "tests");
        if members.len() < 2 {
            return Err(format!("a set for {claim} needs two or more tests"));
        }
        for m in &members {
            let linked = map
                .get(m)
                .is_some_and(|(full, partial)| full.contains(&claim) || partial.contains(&claim));
            if !linked {
                return Err(format!(
                    "set for {claim} names {m}, which does not link to {claim}"
                ));
            }
        }
        sets.push((claim, members));
    }
    let mut tests = Vec::new();
    let mut by_claim: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut partial_by_claim: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut covered: BTreeSet<&str> = BTreeSet::new();
    let mut unmapped = Vec::new();
    for row in rows {
        let name = row.get("test").and_then(Value::as_str).unwrap_or_default();
        let (claims_of, partial_of) = map.get(name).cloned().unwrap_or_default();
        if claims_of.is_empty() && partial_of.is_empty() {
            unmapped.push(name.to_string());
        }
        let passed = row.get("status").and_then(Value::as_str) == Some("pass");
        for id in &claims_of {
            if let Some(key) = ids.get(id.as_str()) {
                by_claim.entry(key).or_default().push(name.to_string());
                if passed {
                    covered.insert(key);
                }
            }
        }
        for id in &partial_of {
            if let Some(key) = ids.get(id.as_str()) {
                partial_by_claim
                    .entry(key)
                    .or_default()
                    .push(name.to_string());
            }
        }
        tests.push(json!({
            "test": name,
            "feature": row.get("feature"),
            "source": row.get("source"),
            "status": row.get("status"),
            "cost_usd_micros": row.get("cost_usd_micros"),
            "claims": claims_of,
            "partial_claims": partial_of,
            "videos": videos.get(&slug(name)).cloned().unwrap_or_default(),
        }));
    }
    let passed: BTreeSet<&str> = rows
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("pass"))
        .filter_map(|r| r.get("test").and_then(Value::as_str))
        .collect();
    let mut sets_by_claim: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for (claim, members) in &sets {
        let all = members.iter().all(|m| passed.contains(m.as_str()));
        let key = ids.get(claim.as_str()).expect("checked above");
        if all {
            covered.insert(key);
        }
        sets_by_claim
            .entry(key)
            .or_default()
            .push(json!({"tests": members, "passed": all}));
    }
    let claims_out: Vec<Value> = claim_list
        .iter()
        .map(|(id, text)| {
            json!({
                "id": id,
                "text": text,
                "covered": covered.contains(id.as_str()),
                "tests": by_claim.get(id.as_str()).cloned().unwrap_or_default(),
                "partial_tests": partial_by_claim.get(id.as_str()).cloned().unwrap_or_default(),
                "sets": sets_by_claim.get(id.as_str()).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let without: Vec<&str> = claim_list
        .iter()
        .map(|(id, _)| id.as_str())
        .filter(|id| !by_claim.contains_key(id))
        .collect();
    let not_covered: Vec<&str> = claim_list
        .iter()
        .map(|(id, _)| id.as_str())
        .filter(|id| !covered.contains(id))
        .collect();
    let reported: BTreeSet<&str> = rows
        .iter()
        .filter_map(|r| r.get("test").and_then(Value::as_str))
        .collect();
    let no_result: Vec<Value> = map
        .iter()
        .filter(|(name, _)| !reported.contains(name.as_str()))
        .map(|(name, (full, partial))| {
            json!({"test": name, "claims": full, "partial_claims": partial})
        })
        .collect();
    Ok(json!({
        "run": run,
        "claims": claims_out,
        "tests": tests,
        "tests_without_results": no_result,
        "tests_without_claims": unmapped,
        "claims_without_tests": without,
        "claims_not_covered": not_covered,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_each_video_to_its_artifact_and_lists_tests_without_one() {
        let claims: toml::Table = r#"
            [[claim]]
            id = "M1"
            text = "caps stop runs"
            [[test]]
            name = "a|b"
            claims = ["M1"]
            partial = ["M1"]
        "#
        .parse()
        .unwrap();
        let rows = parse_results(
            "{\"test\":\"a|b\",\"status\":\"pass\"}\n{\"test\":\"c\",\"status\":\"fail\"}\n{\"test\":\"d\",\"status\":\"skip\"}\n",
        )
        .unwrap()
        .1;
        let videos = BTreeMap::from([(
            slug("a|b"),
            vec![
                format!("recordings-e2e/e2e/{}.cast", slug("a|b")),
                format!("recordings-e2e/e2e/{}.mp4", slug("a|b")),
            ],
        )]);
        let artifacts = artifact_urls(
            "https://github.com/o/r/actions/runs/9",
            "17 recordings-e2e\n\n18 recordings-ios\n12 recordings-e2e\n",
        )
        .unwrap();
        let mut index = build(&claims, &rows, &videos, Value::Null).unwrap();
        link(&mut index, &artifacts);
        assert_eq!(
            index["tests"][0]["video_links"][0]["url"],
            json!("https://github.com/o/r/actions/runs/9/artifacts/17")
        );
        assert_eq!(index["tests_without_video"], json!(["c"]));
        let md = summary(&index);
        assert!(md.contains("| a\\|b | pass | M1 (partial) | ["), "{md}");
        assert!(
            md.contains("](https://github.com/o/r/actions/runs/9/artifacts/17) |"),
            "{md}"
        );
        assert!(md.contains("| c | fail |  | none |"), "{md}");
        assert!(md.contains(".mp4](") && !md.contains(".cast]("), "{md}");
        let mut claims = claims;
        let extra: toml::Table = "[[test]]\nname = \"never\"\nclaims = [\"M1\"]\n"
            .parse()
            .unwrap();
        claims
            .get_mut("test")
            .and_then(toml::Value::as_array_mut)
            .unwrap()
            .extend(extra["test"].as_array().unwrap().iter().cloned());
        let mut index = build(&claims, &rows, &videos, Value::Null).unwrap();
        link(&mut index, &artifacts);
        assert_eq!(index["tests_without_results"][0]["test"], json!("never"));
        assert!(summary(&index).contains("| never | no result | M1 | none |"));
        assert!(artifact_urls("u", "x recordings-e2e").is_err());
    }

    #[test]
    fn joins_claims_rows_and_videos() {
        let claims: toml::Table = r#"
            [[claim]]
            id = "M1"
            text = "caps stop runs"
            [[claim]]
            id = "D6"
            text = "power loss"
            [[test]]
            name = "spend::run_limit_stops_before_the_call"
            claims = ["M1"]
        "#
        .parse()
        .unwrap();
        let (run, rows) = parse_results(
            r#"{"commit":"abc","results":[{"test":"spend::run_limit_stops_before_the_call","status":"pass"},{"test":"other","status":"skip"}]}"#,
        )
        .unwrap();
        let mut videos = BTreeMap::new();
        videos.insert(
            "spend--run_limit_stops_before_the_call".to_string(),
            vec!["e2e/spend--run_limit_stops_before_the_call.mp4".to_string()],
        );
        let index = build(&claims, &rows, &videos, Value::Object(run)).unwrap();
        assert_eq!(index["run"]["commit"], "abc");
        assert_eq!(
            index["tests"][0]["videos"][0],
            "e2e/spend--run_limit_stops_before_the_call.mp4"
        );
        assert_eq!(
            index["claims"][0]["tests"][0],
            "spend::run_limit_stops_before_the_call"
        );
        assert_eq!(index["claims_without_tests"], json!(["D6"]));
        assert_eq!(index["tests_without_claims"], json!(["other"]));
    }

    #[test]
    fn partial_link_never_covers_a_claim() {
        let claims: toml::Table = r#"
            [[claim]]
            id = "M1"
            text = "caps stop runs"
            [[claim]]
            id = "M5"
            text = "caps hold across restarts"
            [[test]]
            name = "a"
            claims = ["M1", "M5"]
            partial = ["M5"]
            [[test]]
            name = "b"
            claims = ["M1"]
        "#
        .parse()
        .unwrap();
        let (_, rows) = parse_results(
            "{\"test\":\"a\",\"status\":\"pass\"}\n{\"test\":\"b\",\"status\":\"skip\"}\n",
        )
        .unwrap();
        let index = build(&claims, &rows, &BTreeMap::new(), Value::Null).unwrap();
        assert_eq!(index["claims"][0]["covered"], json!(true));
        assert_eq!(index["claims"][0]["tests"], json!(["a", "b"]));
        assert_eq!(index["claims"][1]["covered"], json!(false));
        assert_eq!(index["claims"][1]["tests"], json!([]));
        assert_eq!(index["claims"][1]["partial_tests"], json!(["a"]));
        assert_eq!(index["tests"][0]["partial_claims"], json!(["M5"]));
        assert_eq!(index["claims_without_tests"], json!(["M5"]));
        assert_eq!(index["claims_not_covered"], json!(["M5"]));
    }

    /// Claims M2 with two partial rows and one set of both.
    /// Output: the claims table.
    fn set_claims() -> toml::Table {
        r#"
            [[claim]]
            id = "M2"
            text = "estimate counts output and searches"
            [[test]]
            name = "a"
            claims = ["M2"]
            partial = ["M2"]
            [[test]]
            name = "b"
            claims = ["M2"]
            partial = ["M2"]
            [[set]]
            claim = "M2"
            tests = ["a", "b"]
        "#
        .parse()
        .unwrap()
    }

    #[test]
    fn a_set_covers_a_claim_only_when_every_test_passed() {
        let both = "{\"test\":\"a\",\"status\":\"pass\"}\n{\"test\":\"b\",\"status\":\"pass\"}\n";
        let (_, rows) = parse_results(both).unwrap();
        let index = build(&set_claims(), &rows, &BTreeMap::new(), Value::Null).unwrap();
        assert_eq!(index["claims"][0]["covered"], json!(true));
        assert_eq!(index["claims"][0]["sets"][0]["passed"], json!(true));
        for half in [
            "{\"test\":\"a\",\"status\":\"pass\"}\n{\"test\":\"b\",\"status\":\"fail\"}\n",
            "{\"test\":\"a\",\"status\":\"pass\"}\n",
        ] {
            let (_, rows) = parse_results(half).unwrap();
            let index = build(&set_claims(), &rows, &BTreeMap::new(), Value::Null).unwrap();
            assert_eq!(index["claims"][0]["covered"], json!(false), "{half}");
            assert_eq!(index["claims_not_covered"], json!(["M2"]));
        }
    }

    #[test]
    fn refuses_a_set_that_is_not_linked_or_too_small() {
        for bad in [
            "[[set]]\nclaim = \"M2\"\ntests = [\"a\"]\n",
            "[[set]]\nclaim = \"M2\"\ntests = [\"a\", \"c\"]\n",
            "[[set]]\nclaim = \"Z9\"\ntests = [\"a\", \"b\"]\n",
        ] {
            let mut claims = set_claims();
            claims.remove("set");
            let extra: toml::Table = bad.parse().unwrap();
            claims.extend(extra);
            assert!(
                build(&claims, &[], &BTreeMap::new(), Value::Null).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn skipped_test_never_covers_a_claim() {
        let claims: toml::Table =
            "[[claim]]\nid = \"P2\"\ntext = \"t\"\n[[test]]\nname = \"x\"\nclaims = [\"P2\"]\n"
                .parse()
                .unwrap();
        let (_, rows) = parse_results("{\"test\":\"x\",\"status\":\"skip\"}\n").unwrap();
        let index = build(&claims, &rows, &BTreeMap::new(), Value::Null).unwrap();
        assert_eq!(index["claims"][0]["covered"], json!(false));
    }

    #[test]
    fn refuses_a_partial_claim_the_test_does_not_name() {
        let claims: toml::Table = "[[claim]]\nid = \"M1\"\ntext = \"t\"\n[[test]]\nname = \"x\"\nclaims = [\"M1\"]\npartial = [\"M5\"]\n"
            .parse()
            .unwrap();
        assert!(build(&claims, &[], &BTreeMap::new(), Value::Null).is_err());
    }

    #[test]
    fn refuses_a_test_naming_an_unknown_claim() {
        let claims: toml::Table =
            "[[claim]]\nid = \"M1\"\ntext = \"t\"\n[[test]]\nname = \"x\"\nclaims = [\"Z9\"]\n"
                .parse()
                .unwrap();
        assert!(build(&claims, &[], &BTreeMap::new(), Value::Null).is_err());
    }

    #[test]
    fn reads_a_one_row_json_lines_file() {
        let (run, rows) = parse_results("{\"test\":\"a\",\"status\":\"pass\"}\n").unwrap();
        assert!(run.is_empty());
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn reads_json_lines() {
        let (run, rows) = parse_results("{\"test\":\"a\"}\n{\"test\":\"b\"}\n").unwrap();
        assert!(run.is_empty());
        assert_eq!(rows.len(), 2);
    }
}
