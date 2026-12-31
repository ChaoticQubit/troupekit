//! `cargo xtask check-dev-deps [dir]`: fails when a published crate in the
//! workspace at `dir` (default ".") has a path dependency on another
//! published crate without a version, since cargo strips it from the
//! published manifest and a dev one leaves the crates.io package unable
//! to build its tests, or when the workspace
//! crates cannot be put in publish phases. crates.io resolves a versioned
//! dev-dependency at upload, and release-plz orders crates by normal
//! dependencies only, so `publish-crates` publishes in the phases of
//! `phases`: each phase only after the crates its dev-dependencies name.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use super::{capture, cargo, code, fail};

/// Runs the command. Input: the optional workspace folder. Output: 0, 1
/// naming each bad dependency or the cycle, or cargo's exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let dir = Path::new(args.first().map_or(".", String::as_str));
    code(check(dir).and_then(|bad| {
        if bad.is_empty() {
            println!("dev-deps ok");
            return Ok(());
        }
        Err(fail(1, &format!("published crates need a version on each path dev-dependency, and an order that publishes it first:\n{}", bad.join("\n"))))
    }))
}

/// The workspace metadata. Input: the workspace folder. Output: cargo
/// metadata JSON without dependencies, or cargo's exit code.
pub(crate) fn metadata(dir: &Path) -> Result<Value, u8> {
    let meta = capture(cargo().current_dir(dir).args([
        "metadata",
        "--no-deps",
        "--offline",
        "--format-version",
        "1",
    ]))?;
    serde_json::from_str(&meta).map_err(|e| fail(1, &format!("cargo metadata is not JSON: {e}")))
}

/// The problems. Input: the workspace folder. Output: rows "crate -> dep
/// (kind)" for each bare dependency, a cycle row, or cargo's exit code.
fn check(dir: &Path) -> Result<Vec<String>, u8> {
    let meta = metadata(dir)?;
    let mut bad = bare_path(&meta);
    if let Err(cycle) = levels(&meta) {
        bad.push(cycle);
    }
    Ok(bad)
}

/// The published packages of the workspace. Input: cargo metadata JSON.
/// Output: the packages whose `publish` is null.
fn published(meta: &Value) -> Vec<&Value> {
    let packages = meta["packages"].as_array().map_or(&[][..], Vec::as_slice);
    packages.iter().filter(|p| p["publish"].is_null()).collect()
}

/// Path dependencies of `package` on other published crates. A crate's
/// dev-dependency on itself, which turns on its own features for its
/// tests, is left out: cargo drops it from the published manifest.
/// Input: the package and the published names. Output: (name, is dev) pairs.
fn path_deps<'a>(package: &'a Value, names: &[&str]) -> Vec<(&'a str, bool)> {
    let own = package["name"].as_str().unwrap_or("");
    let deps = package["dependencies"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    deps.iter()
        .filter(|d| !d["path"].is_null())
        .filter_map(|d| d["name"].as_str().map(|n| (n, d["kind"] == "dev")))
        .filter(|(n, _)| *n != own && names.contains(n))
        .collect()
}

/// Whether `deps` hold a versionless path dev-dependency on an unpublished
/// workspace crate, which cargo strips, so the packaged tests cannot build.
fn strips_unpublished(meta: &Value, deps: &[Value]) -> bool {
    let packages = meta["packages"].as_array().map_or(&[][..], Vec::as_slice);
    deps.iter().any(|d| {
        d["kind"] == "dev"
            && !d["path"].is_null()
            && d["req"] == "*"
            && packages
                .iter()
                .any(|p| p["name"] == d["name"] && !p["publish"].is_null())
    })
}

/// Path dependencies without a version, of any kind, from published
/// packages on other published crates; cargo strips them from the published
/// manifest. A versionless dependency on the package itself is accepted only
/// when it sets neither features nor `default-features`, since cargo strips
/// it and the packaged tests would lose them, unless `strips_unpublished`
/// holds, so those tests cannot build anyway. Input: cargo metadata JSON.
/// Output: "crate -> dep (kind)" rows.
fn bare_path(meta: &Value) -> Vec<String> {
    let packages = published(meta);
    let names: Vec<&str> = packages.iter().filter_map(|p| p["name"].as_str()).collect();
    let mut bad = Vec::new();
    for package in packages {
        let name = package["name"].as_str().unwrap_or("");
        let deps = package["dependencies"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for dep in deps {
            let target = dep["name"].as_str().unwrap_or("");
            let selfish = target == name;
            let tuned = !dep["features"].as_array().is_none_or(Vec::is_empty)
                || dep["uses_default_features"] == false;
            if !dep["path"].is_null()
                && dep["req"] == "*"
                && (!selfish
                    || (tuned && !(dep["kind"] == "dev" && strips_unpublished(meta, deps))))
                && names.contains(&target)
            {
                let kind = dep["kind"].as_str().unwrap_or("normal");
                bad.push(format!("{name} -> {target} ({kind})"));
            }
        }
    }
    bad
}

/// The publish level of each published crate: at least the level of each
/// normal or build dependency, and one above each dev-dependency, so a
/// phase holding every crate up to a level needs only earlier phases for
/// its dev-dependencies. Input: cargo metadata JSON. Output: name to
/// level, or a message naming a crate on a cycle.
pub(crate) fn levels(meta: &Value) -> Result<BTreeMap<String, usize>, String> {
    let packages = published(meta);
    let names: Vec<&str> = packages.iter().filter_map(|p| p["name"].as_str()).collect();
    let mut level: BTreeMap<String, usize> = BTreeMap::new();
    while level.len() < packages.len() {
        let before = level.len();
        for package in &packages {
            let name = package["name"].as_str().unwrap_or("");
            if level.contains_key(name) {
                continue;
            }
            let deps = path_deps(package, &names);
            let known: Option<Vec<usize>> = deps
                .iter()
                .map(|(dep, dev)| level.get(*dep).map(|l| l + usize::from(*dev)))
                .collect();
            if let Some(known) = known {
                level.insert(name.to_string(), known.into_iter().max().unwrap_or(0));
            }
        }
        if level.len() == before {
            let stuck = names
                .iter()
                .find(|n| !level.contains_key(**n))
                .unwrap_or(&"");
            return Err(format!(
                "{stuck} is on a dependency cycle that counts dev-dependencies"
            ));
        }
    }
    assert_eq!(level.len(), packages.len());
    Ok(level)
}

#[cfg(test)]
mod tests {
    use super::super::repo_root;
    use super::*;

    fn ws(root: &Path, name: &str, package: &str, dev: &str) -> std::path::PathBuf {
        let dir = root.join(name);
        for member in ["a", "b"] {
            std::fs::create_dir_all(dir.join(member).join("src")).unwrap();
            std::fs::write(dir.join(member).join("src/lib.rs"), "").unwrap();
        }
        std::fs::write(
            dir.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("b/Cargo.toml"),
            format!("[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{package}\n\n[dev-dependencies]\n{dev}\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn bare_path_dev_dependency_of_a_published_crate_fails() {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let versioned = ws(
            w,
            "versioned",
            "",
            r#"a = { path = "../a", version = "0.1.0" }"#,
        );
        assert_eq!(
            check(&versioned),
            Ok(vec![]),
            "versioned dev-dependency rejected"
        );
        let private = ws(w, "private", "publish = false", r#"a = { path = "../a" }"#);
        assert_eq!(check(&private), Ok(vec![]), "unpublished crate rejected");
        let bare = ws(w, "bare", "", r#"a = { path = "../a" }"#);
        assert_eq!(check(&bare), Ok(vec!["b -> a (dev)".to_string()]));
    }

    #[test]
    fn a_versionless_self_dev_dependency_with_features_fails() {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let plain = ws(w, "plain", "", r#"b = { path = "." }"#);
        assert_eq!(check(&plain), Ok(vec![]), "plain self edge rejected");
        let featured = ws(
            w,
            "featured",
            "[features]\nextra = []",
            r#"b = { path = ".", features = ["extra"] }"#,
        );
        assert_eq!(check(&featured), Ok(vec!["b -> b (dev)".to_string()]));
        let bare = ws(
            w,
            "nodefault",
            "",
            r#"b = { path = ".", default-features = false }"#,
        );
        assert_eq!(check(&bare), Ok(vec!["b -> b (dev)".to_string()]));
        let versioned = ws(
            w,
            "versioned",
            "[features]\nextra = []",
            r#"b = { path = ".", version = "0.1.0", features = ["extra"] }"#,
        );
        assert_eq!(
            check(&versioned),
            Ok(vec![]),
            "versioned self edge rejected"
        );
    }

    fn ws_self_edge(root: &Path, name: &str, a: &str, table: &str) -> std::path::PathBuf {
        let dir = ws(
            root,
            name,
            &format!("[features]\nextra = []\n{table}"),
            r#"b = { path = ".", features = ["extra"] }"#,
        );
        std::fs::write(
            dir.join("a/Cargo.toml"),
            format!("[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{a}\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn a_self_dev_dependency_beside_a_stripped_unpublished_one_passes() {
        let work = tempfile::tempdir().unwrap();
        let dir = ws_self_edge(
            work.path(),
            "stripped",
            "publish = false",
            "[dev-dependencies.a]\npath = \"../a\"",
        );
        assert_eq!(check(&dir), Ok(vec![]));
    }

    #[test]
    fn a_self_dev_dependency_beside_a_versioned_published_one_fails() {
        let work = tempfile::tempdir().unwrap();
        let dir = ws_self_edge(
            work.path(),
            "published",
            "",
            "[dev-dependencies.a]\npath = \"../a\"\nversion = \"0.1.0\"",
        );
        assert_eq!(check(&dir), Ok(vec!["b -> b (dev)".to_string()]));
    }

    #[test]
    fn an_unpublished_normal_or_build_dependency_does_not_excuse_a_self_edge() {
        let work = tempfile::tempdir().unwrap();
        for table in ["dependencies", "build-dependencies"] {
            let dir = ws_self_edge(
                work.path(),
                table,
                "publish = false",
                &format!("[{table}.a]\npath = \"../a\""),
            );
            assert_eq!(check(&dir), Ok(vec!["b -> b (dev)".to_string()]), "{table}");
        }
    }

    #[test]
    fn a_real_cycle_is_reported_beside_a_self_dev_dependency() {
        let work = tempfile::tempdir().unwrap();
        let dir = ws(
            work.path(),
            "cycle",
            "[features]\nextra = []",
            "a = { path = \"../a\", version = \"0.1.0\" }\nb = { path = \".\", version = \"0.1.0\", features = [\"extra\"] }",
        );
        std::fs::write(
            dir.join("a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nb = { path = \"../b\", version = \"0.1.0\" }\n",
        )
        .unwrap();
        let bad = check(&dir).unwrap();
        assert_eq!(bad.len(), 1, "{bad:?}");
        assert!(bad[0].contains("cycle"), "{bad:?}");
    }

    fn meta(packages: &[(&str, &[(&str, &str)])]) -> Value {
        let packages: Vec<Value> =
            packages
                .iter()
                .map(|(name, deps)| {
                    let deps: Vec<Value> = deps
                    .iter()
                    .map(|(dep, kind)| {
                        let kind = if kind.is_empty() { Value::Null } else { Value::from(*kind) };
                        serde_json::json!({"name": dep, "path": "x", "kind": kind, "req": "^0.1"})
                    })
                    .collect();
                    serde_json::json!({"name": name, "publish": null, "dependencies": deps})
                })
                .collect();
        serde_json::json!({ "packages": packages })
    }

    #[test]
    fn a_dev_dependency_puts_its_crate_one_phase_later() {
        let graph = meta(&[
            ("context", &[("core", ""), ("store", "dev")]),
            ("core", &[]),
            ("store", &[("core", "")]),
            ("providers", &[("context", "")]),
        ]);
        let level = levels(&graph).unwrap();
        assert_eq!(level["core"], 0);
        assert_eq!(level["store"], 0);
        assert_eq!(level["context"], 1);
        assert_eq!(level["providers"], 1);
    }

    #[test]
    fn a_dev_dependency_on_itself_is_not_a_cycle() {
        let graph = meta(&[("a", &[("a", "dev")])]);
        assert_eq!(levels(&graph).unwrap()["a"], 0);
    }

    #[test]
    fn a_cycle_through_a_dev_dependency_fails() {
        let graph = meta(&[("a", &[("b", "dev")]), ("b", &[("a", "")])]);
        assert!(levels(&graph).unwrap_err().contains("cycle"));
    }

    #[test]
    fn this_workspace_versions_its_dev_dependencies_and_orders_them() {
        assert_eq!(check(&repo_root()), Ok(vec![]));
        let level = levels(&metadata(&repo_root()).unwrap()).unwrap();
        assert!(level["troupekit-store-sqlite"] < level["troupekit-context"]);
    }

    #[test]
    fn every_published_crate_links_the_docs_site() {
        let meta = capture(cargo().current_dir(repo_root()).args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ]))
        .unwrap();
        let meta: Value = serde_json::from_str(&meta).unwrap();
        let packages = meta["packages"].as_array().unwrap();
        let wrong: Vec<&str> = packages
            .iter()
            .filter(|p| p["publish"].is_null())
            .filter(|p| p["homepage"] != "https://troupekit.org")
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert!(packages.len() > 1);
        assert_eq!(wrong, Vec::<&str>::new());
    }
}
