//! The agent skills the docs site serves to coding agents. Each source
//! website/agent-skills/<name>/SKILL.md is written to
//! .well-known/agent-skills/<name>/SKILL.md in the built site, with the
//! [workspace.package] version of Cargo.toml in place of the placeholder,
//! and .well-known/agent-skills/index.json lists them per the Agent Skills
//! Discovery RFC v0.2.0 with the SHA-256 of each built file.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use super::compat::{read, write};
use crate::ci::release_update::workspace_version;
use crate::ci::sha256;

pub const PLACEHOLDER: &str = "{{troupekit_version}}";
pub const SKILLS: [&str; 1] = ["troupekit"];
pub const INDEX: &str = ".well-known/agent-skills/index.json";
const SCHEMA: &str = "https://schemas.agentskills.io/discovery/0.2.0/schema.json";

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

/// The front matter description of a skill. Input: SKILL.md text.
/// Output: the value of its third line, without the double quotes of a
/// quoted scalar, or an error when it is absent, escaped or too long.
fn description(text: &str) -> Result<String, String> {
    let line = text.lines().nth(2).unwrap_or("");
    let raw = line
        .strip_prefix("description: ")
        .ok_or("SKILL.md: line 3 is not the description")?;
    let value = match raw.strip_prefix('"') {
        Some(rest) => rest
            .strip_suffix('"')
            .ok_or("SKILL.md: unclosed description quote")?,
        None => raw,
    };
    if value.is_empty() || value.chars().count() > 1024 || value.contains(['"', '\\']) {
        return Err(format!(
            "SKILL.md: description must be 1 to 1024 chars with no quote or backslash, got {value:?}"
        ));
    }
    Ok(value.to_string())
}

/// The discovery index for the skills as built. Input: the build folder.
/// Output: the index.json text, each digest the SHA-256 of the built
/// SKILL.md bytes, or an error when a skill is missing or unreadable.
pub fn index(html: &Path) -> Result<String, String> {
    let mut skills = Vec::new();
    for name in SKILLS {
        let path = html.join(served(name));
        let text = read(&path)?;
        let hex = sha256(&path).map_err(|c| format!("{}: sha256 exited {c}", path.display()))?;
        assert!(hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        skills.push(json!({
            "name": name,
            "type": "skill-md",
            "description": description(&text)?,
            "url": format!("/{}", served(name)),
            "digest": format!("sha256:{}", hex.to_ascii_lowercase()),
        }));
    }
    let doc: Value = json!({ "$schema": SCHEMA, "skills": skills });
    let out = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    Ok(out + "\n")
}

/// Write mode. Input: repo root and build folder. Output: every skill
/// written at its served path, then the index over the written bytes.
pub fn write_all(root: &Path, html: &Path) -> Result<(), String> {
    for name in SKILLS {
        let out = html.join(served(name));
        let dir = out.parent().expect("a served path has a folder");
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        write(&out, &filled(root, name)?)?;
    }
    write(&html.join("AGENTS.md"), &read(&root.join("AGENT.md"))?)?;
    write(&html.join(INDEX), &index(html)?)
}

/// Check mode. Input: repo root and build folder. Output: one FAIL line
/// per skill that is missing, still holds the placeholder, or differs
/// from its source filled with the workspace version.
pub fn check_all(root: &Path, html: &Path) -> Result<Vec<String>, String> {
    let mut bad = Vec::new();
    let guide = html.join("AGENTS.md");
    if !guide.is_file() || read(&guide)? != read(&root.join("AGENT.md"))? {
        bad.push("FAIL: AGENTS.md is missing or differs from AGENT.md".into());
    }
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
    if !bad.is_empty() {
        return Ok(bad);
    }
    let built = html.join(INDEX);
    if !built.is_file() {
        bad.push(format!("FAIL: {INDEX} is missing"));
    } else if read(&built)? != index(html)? {
        bad.push(format!(
            "FAIL: {INDEX} does not match the built skills and their SHA-256"
        ));
    }
    Ok(bad)
}
