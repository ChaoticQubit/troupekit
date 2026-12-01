//! `cargo xtask dep-budget [--record]`: fails when the published crates
//! resolve to an external package that `xtask/dep-budget.txt` does not
//! list, or no longer resolve to one it does. It runs `cargo tree` over
//! normal and build edges of every published workspace member, for every
//! target, once with default features and once with every feature, so
//! only packages that compile are counted. `--record` rewrites the list
//! instead.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{capture, cargo, code, fail, repo_root};

/// The two feature sets the budget records, as the section name in the
/// list file and the extra `cargo tree` arguments.
const SETS: [(&str, &[&str]); 2] = [("default", &[]), ("all-features", &["--all-features"])];

/// Runs the command. Input: `--record` or nothing. Output: 0, 1 naming
/// each added or removed package, or cargo's exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let record = match args.first().map(String::as_str) {
        None => false,
        Some("--record") => true,
        Some(other) => return Err(format!("dep-budget: unknown argument {other}")),
    };
    let root = repo_root();
    code(resolve(&root).and_then(|now| {
        let file = budget_file(&root);
        if record {
            std::fs::write(&file, render(&now))
                .map_err(|e| fail(1, &format!("{}: {e}", file.display())))?;
            println!("dep-budget recorded {}", summary(&now));
            return Ok(());
        }
        let text = std::fs::read_to_string(&file)
            .map_err(|e| fail(1, &format!("{}: {e}", file.display())))?;
        let recorded = parse(&text).map_err(|e| fail(1, &e))?;
        let drift = compare(&recorded, &now);
        if drift.is_empty() {
            println!("dep-budget ok {}", summary(&now));
            return Ok(());
        }
        Err(fail(
            1,
            &format!(
                "the external packages changed; update the list with `cargo xtask dep-budget --record` in the same PR:\n{}",
                drift.join("\n")
            ),
        ))
    }))
}

/// The recorded list's path. Input: the repository root. Output: the
/// path of `xtask/dep-budget.txt`.
fn budget_file(root: &Path) -> PathBuf {
    root.join("xtask").join("dep-budget.txt")
}

/// The external package names per feature set for the workspace at
/// `dir`. Input: the workspace folder. Output: set name to names, or
/// cargo's exit code.
fn resolve(dir: &Path) -> Result<BTreeMap<String, BTreeSet<String>>, u8> {
    let mut cmd = cargo();
    cmd.current_dir(dir)
        .args(["metadata", "--no-deps", "--format-version", "1", "--locked"]);
    let meta: Value = serde_json::from_str(&capture(&mut cmd)?)
        .map_err(|e| fail(1, &format!("cargo metadata is not JSON: {e}")))?;
    let empty = Vec::new();
    let packages = meta["packages"].as_array().unwrap_or(&empty);
    let members: BTreeSet<String> = packages
        .iter()
        .filter_map(|p| p["name"].as_str().map(String::from))
        .collect();
    let published: Vec<&str> = packages
        .iter()
        .filter(|p| p["publish"].is_null())
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(!published.is_empty(), "the workspace publishes a crate");
    let mut sets = BTreeMap::new();
    for (name, extra) in SETS {
        let mut cmd = cargo();
        cmd.current_dir(dir)
            .args(["tree", "-e", "normal,build", "--target", "all"])
            .args(["--prefix", "none", "--locked"])
            .args(extra);
        for package in &published {
            cmd.args(["-p", package]);
        }
        sets.insert(name.to_string(), external(&capture(&mut cmd)?, &members));
    }
    Ok(sets)
}

/// External package names in `cargo tree --prefix none` output. Input:
/// the tree text and the workspace member names. Output: the first word
/// of every line that does not name a workspace member.
fn external(tree: &str, members: &BTreeSet<String>) -> BTreeSet<String> {
    tree.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| !members.contains(*name))
        .map(String::from)
        .collect()
}

/// Rows for every package that differs. Input: the recorded and the
/// resolved sets. Output: "+ set name" for an added package and
/// "- set name" for a removed one, empty when they match.
fn compare(
    recorded: &BTreeMap<String, BTreeSet<String>>,
    now: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    let empty = BTreeSet::new();
    let mut rows = Vec::new();
    for (set, _) in SETS {
        let was = recorded.get(set).unwrap_or(&empty);
        let is = now.get(set).unwrap_or(&empty);
        rows.extend(is.difference(was).map(|n| format!("+ {set} {n}")));
        rows.extend(was.difference(is).map(|n| format!("- {set} {n}")));
    }
    rows
}

/// The list file's text. Input: names per set. Output: a "[set]" line
/// per set, then one name per line.
fn render(sets: &BTreeMap<String, BTreeSet<String>>) -> String {
    let mut text = String::new();
    for (set, _) in SETS {
        text.push_str(&format!("[{set}]\n"));
        for name in sets.get(set).into_iter().flatten() {
            text.push_str(name);
            text.push('\n');
        }
    }
    text
}

/// Reads the list file. Input: its text. Output: names per set, or the
/// first line that is not under a known section.
fn parse(text: &str) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    let mut sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(set) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            if !SETS.iter().any(|(s, _)| *s == set) {
                return Err(format!("dep-budget.txt: unknown section [{set}]"));
            }
            current = Some(set.to_string());
            sets.entry(set.to_string()).or_default();
            continue;
        }
        let set = current
            .as_ref()
            .ok_or_else(|| format!("dep-budget.txt: {line} is outside a section"))?;
        sets.entry(set.clone())
            .or_default()
            .insert(line.to_string());
    }
    Ok(sets)
}

/// A short count line. Input: names per set. Output: "default N,
/// all-features M".
fn summary(sets: &BTreeMap<String, BTreeSet<String>>) -> String {
    SETS.iter()
        .map(|(s, _)| format!("{s} {}", sets.get(*s).map_or(0, BTreeSet::len)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TREE: &str = "app v0.1.0 (/w/app)\nserde v1.0.0\nserde_derive v1.0.0 (proc-macro)\nlib v0.1.0 (/w/lib)\ncc v1.2.0\nserde v1.0.0 (*)\n";

    fn members() -> BTreeSet<String> {
        ["app", "lib", "tool"].map(String::from).into()
    }

    fn both(names: &BTreeSet<String>) -> BTreeMap<String, BTreeSet<String>> {
        SETS.iter()
            .map(|(s, _)| (s.to_string(), names.clone()))
            .collect()
    }

    #[test]
    fn keeps_external_packages_and_drops_workspace_members() {
        let want: BTreeSet<String> = ["cc", "serde", "serde_derive"].map(String::from).into();
        assert_eq!(external(TREE, &members()), want);
    }

    #[test]
    fn a_workspace_with_one_extra_dependency_fails() {
        let recorded = both(&external(TREE, &members()));
        let extra = format!("{TREE}left-pad v1.0.0\n");
        let now = both(&external(&extra, &members()));
        assert_eq!(
            compare(&recorded, &now),
            vec![
                "+ default left-pad".to_string(),
                "+ all-features left-pad".to_string()
            ]
        );
        assert_eq!(
            compare(&now, &recorded),
            vec![
                "- default left-pad".to_string(),
                "- all-features left-pad".to_string()
            ]
        );
        assert!(compare(&recorded, &recorded).is_empty());
    }

    #[test]
    fn the_list_file_round_trips() {
        let sets = both(&external(TREE, &members()));
        assert_eq!(parse(&render(&sets)), Ok(sets));
        assert!(parse("serde\n").is_err());
        assert!(parse("[nightly]\nserde\n").is_err());
    }

    #[test]
    fn this_workspace_matches_its_recorded_budget() {
        let root = repo_root();
        let text = std::fs::read_to_string(budget_file(&root)).unwrap();
        let recorded = parse(&text).unwrap();
        let now = resolve(&root).unwrap();
        assert_eq!(compare(&recorded, &now), Vec::<String>::new());
    }
}
