//! `cargo xtask versions [root]`: checks that every troupekit dependency pin
//! in README.md and website/content names the workspace's major.minor (for
//! example "0.3"), so a patch release never leaves a stale pin in the docs.
//! Prints one line per stale pin and exits 1 on any.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::compat::{read, repr, rglob};
use super::pdf_front;

static PIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?m)^\s*troupekit\s*=\s*(?:\{[^}]*?version\s*=\s*)?"([^"]+)""#).unwrap()
});

/// The version docs must name. Input: the workspace version. Output:
/// "MAJOR.MINOR", or an error unless it is three dot-separated numbers.
fn wanted(version: &str) -> Result<String, String> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() != 3
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(format!("version {}", repr(version)));
    }
    Ok(parts[..2].join("."))
}

/// The pins in one file that differ. Input: the file's display name, its
/// text and the wanted version. Output: one "file:line: found" per pin.
fn stale_in(name: &str, text: &str, want: &str) -> Vec<String> {
    PIN.captures_iter(text)
        .filter(|m| &m[1] != want)
        .map(|m| {
            let at = m.get(0).map_or(0, |all| all.start());
            let line = text[..at].matches('\n').count() + 1;
            format!("{name}:{line}: \"{}\", want \"{want}\"", &m[1])
        })
        .collect()
}

/// Runs the check. Input: the repo root (default "."). Output: the stale
/// pins on stdout; exit 1 on any.
pub fn main(args: &[String]) -> Result<u8, String> {
    let root = Path::new(args.first().map_or(".", String::as_str));
    let want = wanted(&pdf_front::version_of(root)?)?;
    let readme = root.join("README.md");
    if !readme.is_file() {
        return Err("README.md missing".into());
    }
    let mut files = vec![readme];
    files.extend(rglob(&root.join("website/content"), ".md")?);
    let mut bad = Vec::new();
    for f in &files {
        let name = f.strip_prefix(root).unwrap_or(f).display().to_string();
        bad.extend(stale_in(&name, &read(f)?, &want));
    }
    for b in &bad {
        println!("{b}");
    }
    Ok(if bad.is_empty() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wanted_is_major_minor() {
        assert_eq!(wanted("0.3.1").unwrap(), "0.3");
        assert_eq!(wanted("0.3").unwrap_err(), "version '0.3'");
        assert_eq!(wanted("0.3.x").unwrap_err(), "version '0.3.x'");
    }

    #[test]
    fn stale_pins_match_python() {
        let text = "# x\n\n```toml\n[dependencies]\ntroupekit = \"0.3.1\"\ntroupekit = { version = \"0.3\", features = [\"knowledge\"] }\ntroupekit = { version = \"0.2.0\" }\n```\n\n`troupekit = { git = \"https://x\", branch = \"main\" }`\n";
        assert_eq!(
            stale_in("install.md", text, "0.3"),
            vec![
                "install.md:5: \"0.3.1\", want \"0.3\"",
                "install.md:7: \"0.2.0\", want \"0.3\""
            ]
        );
        assert_eq!(
            stale_in("a.md", "\n\ntroupekit = \"0.2\"", "0.3"),
            vec!["a.md:1: \"0.2\", want \"0.3\""]
        );
    }
}
