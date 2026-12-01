//! `cargo xtask check-dev-deps [dir]`: fails when a published crate in the
//! workspace at `dir` (default ".") has a path dev-dependency with a version.
//! crates.io resolves it at upload, and release-plz orders crates by normal
//! dependencies only, so the upload can fail. A path-only one is dropped.

use std::path::Path;

use serde_json::Value;

use super::{capture, cargo, code, fail};

/// Runs the command. Input: the optional workspace folder. Output: 0, 1
/// naming each bad dependency, or cargo's exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let dir = Path::new(args.first().map_or(".", String::as_str));
    code(check(dir).and_then(|bad| {
        if bad.is_empty() {
            println!("dev-deps ok");
            return Ok(());
        }
        Err(fail(1, &format!("a published crate has a path dev-dependency with a version; crates.io needs it published first:\n{}", bad.join("\n"))))
    }))
}

/// The bad dependencies. Input: the workspace folder. Output: rows
/// "crate -> dep (kind)", or cargo's exit code.
fn check(dir: &Path) -> Result<Vec<String>, u8> {
    let meta = capture(cargo().current_dir(dir).args([
        "metadata",
        "--no-deps",
        "--offline",
        "--format-version",
        "1",
    ]))?;
    let meta: Value = serde_json::from_str(&meta)
        .map_err(|e| fail(1, &format!("cargo metadata is not JSON: {e}")))?;
    Ok(versioned_dev(&meta))
}

/// Path dev-dependencies with a version in published packages. Input:
/// cargo metadata JSON. Output: "crate -> dep (kind)" rows.
fn versioned_dev(meta: &Value) -> Vec<String> {
    let mut bad = Vec::new();
    let packages = meta["packages"].as_array().map_or(&[][..], Vec::as_slice);
    for package in packages.iter().filter(|p| p["publish"].is_null()) {
        let name = package["name"].as_str().unwrap_or("");
        let deps = package["dependencies"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for dep in deps {
            if !dep["path"].is_null() && dep["kind"] == "dev" && dep["req"] != "*" {
                let kind = dep["kind"].as_str().unwrap_or("normal");
                bad.push(format!(
                    "{name} -> {} ({kind})",
                    dep["name"].as_str().unwrap_or("")
                ));
            }
        }
    }
    bad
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
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("b/Cargo.toml"),
            format!("[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{package}\n\n[dev-dependencies]\n{dev}\n"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn versioned_path_dev_dependency_of_a_published_crate_fails() {
        let work = tempfile::tempdir().unwrap();
        let w = work.path();
        let bare = ws(w, "bare", "", r#"a = { path = "../a" }"#);
        assert_eq!(
            check(&bare),
            Ok(vec![]),
            "path-only dev-dependency rejected"
        );
        let private = ws(
            w,
            "private",
            "publish = false",
            r#"a = { path = "../a", version = "0.1.0" }"#,
        );
        assert_eq!(check(&private), Ok(vec![]), "unpublished crate rejected");
        let versioned = ws(
            w,
            "versioned",
            "",
            r#"a = { path = "../a", version = "0.1.0" }"#,
        );
        assert_eq!(check(&versioned), Ok(vec!["b -> a (dev)".to_string()]));
    }

    #[test]
    fn this_workspace_leaves_path_dev_dependencies_unversioned() {
        assert_eq!(check(&repo_root()), Ok(vec![]));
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
            .filter(|p| p["homepage"] != "https://chaoticqubit.github.io/troupekit/")
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert!(packages.len() > 1);
        assert_eq!(wrong, Vec::<&str>::new());
    }
}
