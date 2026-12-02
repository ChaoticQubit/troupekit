//! The ARD manifest the docs site serves: website/well-known/ard.json is
//! checked and written byte for byte to .well-known/ard.json, the ARD path,
//! and .well-known/ai-catalog.json, the predecessor path scanners still read.

use std::path::Path;

use serde_json::Value;

use super::compat::{read, write};

pub const SOURCE: &str = "website/well-known/ard.json";
pub const SERVED: [&str; 2] = [".well-known/ard.json", ".well-known/ai-catalog.json"];
const SITE: &str = "https://troupekit.org/";
const PUBLISHER: &str = "urn:air:troupekit.org:";
const SERVICES: [&str; 5] = [
    "application/mcp-server-card+json",
    "application/a2a-agent-card+json",
    "application/agent-card+json",
    "application/ai-registry+json",
    "application/ai-registry",
];

/// Whether one URN component is valid. Input: a name or kind. Output:
/// true when it is 1 or more of the RFC 8141 characters ARD allows.
fn component(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~!$&'()*+,;=@/-".contains(&b))
}

/// The problems of one entry. Input: the entry, its index and the build
/// folder. Output: one line per broken rule.
fn entry_problems(e: &Value, i: usize, html: &Path) -> Vec<String> {
    let mut bad = Vec::new();
    let text = |k: &str| {
        e.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    };
    let id = text("identifier").unwrap_or("");
    let parts: Vec<&str> = id
        .strip_prefix(PUBLISHER)
        .map_or(Vec::new(), |r| r.split(':').collect());
    if !(1..=2).contains(&parts.len()) || !parts.iter().all(|p| component(p)) {
        bad.push(format!(
            "entry {i}: identifier must be {PUBLISHER}<name>[:<kind>], got {id:?}"
        ));
    }
    if text("displayName").is_none() {
        bad.push(format!("entry {i}: no displayName"));
    }
    match text("type") {
        None => bad.push(format!("entry {i}: no type")),
        Some(t) if SERVICES.contains(&t) => bad.push(format!(
            "entry {i}: type {t} advertises a service troupekit.org does not host"
        )),
        Some(_) => {}
    }
    match (e.get("url"), e.get("data")) {
        (Some(_), Some(_)) | (None, None) => {
            bad.push(format!("entry {i}: needs exactly one of url or data"))
        }
        (Some(u), None) => match u.as_str() {
            Some(u) if u.starts_with(SITE) => {
                let path = &u[SITE.len()..];
                let file = if path.is_empty() { "index.html" } else { path };
                if file.contains("..") || !html.join(file).is_file() {
                    bad.push(format!("entry {i}: {u} is not in the build"));
                }
            }
            Some(u) if u.starts_with("https://") => {}
            _ => bad.push(format!("entry {i}: url must be an https URL")),
        },
        (None, Some(_)) => {}
    }
    let queries = e.get("representativeQueries").and_then(Value::as_array);
    let ok = queries.is_some_and(|q| {
        (2..=5).contains(&q.len())
            && q.iter()
                .all(|s| s.as_str().is_some_and(|s| !s.trim().is_empty()))
    });
    if !ok {
        bad.push(format!(
            "entry {i}: representativeQueries must be 2 to 5 strings"
        ));
    }
    bad
}

/// The problems of a manifest. Input: its text and the build folder.
/// Output: one line per broken rule, empty when the manifest is valid.
pub fn problems(text: &str, html: &Path) -> Vec<String> {
    let doc: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return vec![format!("not JSON: {e}")],
    };
    let mut bad = Vec::new();
    if doc.get("specVersion").and_then(Value::as_str) != Some("1.0") {
        bad.push("specVersion must be \"1.0\"".to_string());
    }
    let host = doc.get("host");
    let host_ok = ["displayName", "identifier"].iter().all(|k| {
        host.and_then(|h| h.get(*k))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    });
    if !host_ok {
        bad.push("host needs a displayName and an identifier".to_string());
    }
    match doc.get("entries").and_then(Value::as_array) {
        Some(entries) if !entries.is_empty() => {
            let mut ids: Vec<&str> = entries
                .iter()
                .filter_map(|e| e.get("identifier")?.as_str())
                .collect();
            ids.sort_unstable();
            if ids.windows(2).any(|w| w[0] == w[1]) {
                bad.push("two entries share an identifier".to_string());
            }
            for (i, e) in entries.iter().enumerate() {
                bad.extend(entry_problems(e, i, html));
            }
        }
        _ => bad.push("entries must be a non-empty array".to_string()),
    }
    bad
}

/// Write mode. Input: repo root and build folder, with the skills already
/// written. Output: the manifest at both served paths, or the first
/// problems when the source is invalid.
pub fn write_all(root: &Path, html: &Path) -> Result<(), String> {
    let text = read(&root.join(SOURCE))?;
    let bad = problems(&text, html);
    if !bad.is_empty() {
        return Err(format!("{SOURCE}: {}", bad.join("; ")));
    }
    for rel in SERVED {
        write(&html.join(rel), &text)?;
    }
    Ok(())
}

/// Check mode. Input: repo root and build folder. Output: one FAIL line
/// per served copy that is missing or differs from the source, and per
/// problem of the source against the build.
pub fn check_all(root: &Path, html: &Path) -> Result<Vec<String>, String> {
    let text = read(&root.join(SOURCE))?;
    let mut bad: Vec<String> = problems(&text, html)
        .into_iter()
        .map(|p| format!("FAIL: {SOURCE}: {p}"))
        .collect();
    for rel in SERVED {
        let out = html.join(rel);
        if !out.is_file() || read(&out)? != text {
            bad.push(format!("FAIL: {rel} is missing or differs from {SOURCE}"));
        }
    }
    Ok(bad)
}
