//! The agent skills the docs site serves to coding agents. Each source
//! website/agent-skills/<name>/SKILL.md is written to
//! .well-known/agent-skills/<name>/SKILL.md in the built site, with the
//! [workspace.package] version of Cargo.toml in place of the placeholder.

use std::fs;
use std::path::Path;

use super::compat::{read, write};
use crate::ci::release_update::workspace_version;

pub const PLACEHOLDER: &str = "{{troupekit_version}}";
pub const SKILLS: [&str; 1] = ["troupekit"];

/// The served path of one skill below the build folder. Input: the skill
/// name. Output: e.g. ".well-known/agent-skills/troupekit/SKILL.md".
pub fn served(name: &str) -> String {
    format!(".well-known/agent-skills/{name}/SKILL.md")
}

/// The workspace version. Input: repo root. Output: "x.y.z" from the
/// [workspace.package] table of Cargo.toml, or an error when it has none.
fn version(root: &Path) -> Result<String, String> {
    let v = workspace_version(&read(&root.join("Cargo.toml"))?);
    if v.split('.').count() != 3 || v.split('.').any(|p| p.parse::<u64>().is_err()) {
        return Err(format!(
            "Cargo.toml: no x.y.z version in [workspace.package], got {v:?}"
        ));
    }
    Ok(v)
}

/// One skill as it must be served. Input: repo root and skill name.
/// Output: the source with every placeholder replaced by the workspace
/// version, or an error when the source lacks front matter naming the
/// skill or lacks the placeholder.
pub fn filled(root: &Path, name: &str) -> Result<String, String> {
    let path = root.join(format!("website/agent-skills/{name}/SKILL.md"));
    let source = read(&path)?;
    if !source.starts_with(&format!("---\nname: {name}\ndescription: ")) {
        return Err(format!(
            "{}: front matter must start with name: {name} and a description",
            path.display()
        ));
    }
    if !source.contains(PLACEHOLDER) {
        return Err(format!("{}: no {PLACEHOLDER} placeholder", path.display()));
    }
    let text = source.replace(PLACEHOLDER, &version(root)?);
    assert!(!text.contains(PLACEHOLDER));
    Ok(text)
}

/// Write mode. Input: repo root and build folder. Output: every skill
/// written at its served path.
pub fn write_all(root: &Path, html: &Path) -> Result<(), String> {
    for name in SKILLS {
        let out = html.join(served(name));
        let dir = out.parent().expect("a served path has a folder");
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        write(&out, &filled(root, name)?)?;
    }
    Ok(())
}

/// Check mode. Input: repo root and build folder. Output: one FAIL line
/// per skill that is missing, still holds the placeholder, or differs
/// from its source filled with the workspace version.
pub fn check_all(root: &Path, html: &Path) -> Result<Vec<String>, String> {
    let mut bad = Vec::new();
    for name in SKILLS {
        let rel = served(name);
        let out = html.join(&rel);
        if !out.is_file() {
            bad.push(format!("FAIL: {rel} is missing"));
            continue;
        }
        let text = read(&out)?;
        if text.contains(PLACEHOLDER) {
            bad.push(format!("FAIL: {rel} still holds {PLACEHOLDER}"));
        } else if text != filled(root, name)? {
            bad.push(format!(
                "FAIL: {rel} differs from its source filled with version {}",
                version(root)?
            ));
        }
    }
    Ok(bad)
}
