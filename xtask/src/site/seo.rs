//! `cargo xtask seo <root> [--check]`: adds search-engine files to the built
//! docs site. Write mode gives every page from website/build/src a canonical
//! link and an og:url in its head, and writes sitemap.xml, robots.txt and
//! the agent skills under .well-known/agent-skills/ and the ARD manifest.
//! Check mode exits 1 unless every built HTML page is in sitemap.xml with a
//! canonical link to its own URL, robots.txt matches the generated one and
//! every agent skill matches its source filled with the workspace version
//! and the ARD manifest is valid and served unchanged.

use std::collections::HashSet;
use std::fs::{self, FileType};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::compat::{posix, read, rglob, write};
use super::{ard, skill};

const BASE: &str = "https://troupekit.org/";
const NOT_PAGES: [&str; 3] = ["print.html", "404.html", "toc.html"];
static LOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<loc>([^<]+)</loc>").unwrap());

/// Python's `xml.sax.saxutils.escape`. Input: text and whether to escape
/// double quotes too. Output: the escaped text.
fn escape(s: &str, quote: bool) -> String {
    let out = s
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    if quote {
        out.replace('"', "&quot;")
    } else {
        out
    }
}

/// Maps an output path to its public URL. Input: e.g. "concepts/tools.html".
/// Output: the absolute URL; index.html is the base.
fn url_of(rel: &str) -> Result<String, String> {
    if !rel.ends_with(".html") || rel.starts_with('/') {
        return Err(rel.to_string());
    }
    Ok(if rel == "index.html" {
        BASE.to_string()
    } else {
        format!("{BASE}{rel}")
    })
}

/// The pages mdBook built from the converted source. Input: repo root.
/// Output: sorted output paths, one per source .md except SUMMARY.md.
fn source_pages(root: &Path) -> Result<Vec<String>, String> {
    let src = root.join("website/build/src");
    let mut pages = Vec::new();
    for p in rglob(&src, ".md")? {
        if p.file_name().is_some_and(|n| n == "SUMMARY.md") {
            continue;
        }
        pages.push(posix(&p.with_extension("html"), &src)?);
    }
    pages.sort();
    if pages.is_empty() {
        return Err(format!("no source pages under {}", src.display()));
    }
    Ok(pages)
}

/// The HTML pages a reader can land on. Input: the build folder. Output:
/// sorted output paths without the print, 404 and toc pages.
fn built_pages(html: &Path) -> Result<Vec<String>, String> {
    let mut pages = Vec::new();
    for p in rglob(html, ".html")? {
        let rel = posix(&p, html)?;
        if !NOT_PAGES.contains(&rel.as_str()) {
            pages.push(rel);
        }
    }
    pages.sort();
    Ok(pages)
}

/// The hidden entries the Pages artifact must not carry. Input: the build
/// folder. Output: sorted relative paths of every file or folder with a
/// component starting with "." other than the root .nojekyll file and the
/// root .well-known folder; nothing inside .well-known may be hidden.
fn stray_hidden(html: &Path) -> Result<Vec<String>, String> {
    let mut bad = Vec::new();
    let mut found = Vec::new();
    entries(html, &mut found)?;
    for (path, kind) in found {
        let rel = posix(&path, html)?;
        let parts: Vec<&str> = rel.split('/').collect();
        let hidden: Vec<usize> = (0..parts.len())
            .filter(|&i| parts[i].starts_with('.'))
            .collect();
        let allowed = match hidden.as_slice() {
            [] => true,
            [0] => {
                (parts[0] == ".nojekyll" && parts.len() == 1 && kind.is_file())
                    || (parts[0] == ".well-known" && (parts.len() > 1 || kind.is_dir()))
            }
            _ => false,
        };
        if !allowed {
            bad.push(rel);
        }
    }
    bad.sort();
    Ok(bad)
}

/// Every file, folder and symbolic link under `dir`, depth first, without
/// following symbolic links. Input: the folder and the list so far.
/// Output: each path with its file type, or the first entry that could not
/// be read.
fn entries(dir: &Path, out: &mut Vec<(PathBuf, FileType)>) -> Result<(), String> {
    let read = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in read {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        out.push((path.clone(), kind));
        if kind.is_dir() {
            entries(&path, out)?;
        }
    }
    Ok(())
}

/// The head tags for one page. Input: its URL. Output: HTML text.
fn tag(url: &str) -> String {
    let u = escape(url, true);
    format!("<link rel=\"canonical\" href=\"{u}\">\n<meta property=\"og:url\" content=\"{u}\">\n")
}

/// Inserts the canonical link and og:url into one page. Input: the file and
/// its URL. Output: the file rewritten in place.
fn add_head(path: &Path, url: &str) -> Result<(), String> {
    let text = read(path)?;
    if text.matches("</head>").count() != 1 {
        return Err(format!("{}: expected one </head>", path.display()));
    }
    if text.contains("rel=\"canonical\"") {
        return Err(format!("{}: already has a canonical link", path.display()));
    }
    write(path, &text.replacen("</head>", &(tag(url) + "</head>"), 1))
}

/// Builds sitemap.xml. Input: the page URLs. Output: the XML text.
fn sitemap(urls: &[String]) -> String {
    let rows: String = urls
        .iter()
        .map(|u| format!("  <url><loc>{}</loc></url>\n", escape(u, false)))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n{rows}</urlset>\n"
    )
}

/// The robots.txt text. Input: none. Output: one group for every agent that
/// allows the whole site and carries the Content Signals line in the form
/// contentsignals.org serves, then the sitemap line.
fn robots() -> String {
    format!(
        "User-agent: *\nContent-Signal: ai-train=yes, search=yes, ai-input=yes\nAllow: /\n\nSitemap: {BASE}sitemap.xml\n"
    )
}

/// Write mode. Input: repo root. Output: pages, sitemap.xml and robots.txt
/// in website/build/html, and a count on stdout.
fn write_mode(root: &Path) -> Result<u8, String> {
    let html = root.join("website/build/html");
    let pages = source_pages(root)?;
    let mut urls = Vec::with_capacity(pages.len());
    for rel in &pages {
        let page = html.join(rel);
        if !page.is_file() {
            return Err(format!("source page {rel} was not built"));
        }
        let url = url_of(rel)?;
        add_head(&page, &url)?;
        urls.push(url);
    }
    if urls.iter().collect::<HashSet<_>>().len() != urls.len() {
        return Err("two pages share a URL".into());
    }
    write(&html.join("sitemap.xml"), &sitemap(&urls))?;
    write(&html.join("robots.txt"), &robots())?;
    skill::write_all(root, &html)?;
    ard::write_all(root, &html)?;
    println!("sitemap.xml lists {} pages", urls.len());
    Ok(0)
}

/// Check mode. Input: repo root. Output: one line per problem and exit 1, or
/// a count and exit 0.
fn check_mode(root: &Path) -> Result<u8, String> {
    let html = root.join("website/build/html");
    let smap = html.join("sitemap.xml");
    if !smap.is_file() {
        println!("FAIL: sitemap.xml is missing");
        return Ok(1);
    }
    let text = read(&smap)?;
    let listed: HashSet<&str> = LOC
        .captures_iter(&text)
        .filter_map(|m| m.get(1))
        .map(|m| m.as_str())
        .collect();
    let mut bad = Vec::new();
    let pages = built_pages(&html)?;
    for rel in &pages {
        let url = url_of(rel)?;
        if !listed.contains(escape(&url, false).as_str()) {
            bad.push(format!("FAIL: {rel} is not in sitemap.xml"));
        }
        if !read(&html.join(rel))?.contains(&tag(&url)) {
            bad.push(format!("FAIL: {rel} has no canonical link to {url}"));
        }
    }
    let robots_txt = html.join("robots.txt");
    if !robots_txt.is_file() || read(&robots_txt)? != robots() {
        bad.push("FAIL: robots.txt is missing or lacks the Content-Signal or Sitemap line".into());
    }
    bad.extend(skill::check_all(root, &html)?);
    bad.extend(ard::check_all(root, &html)?);
    for rel in stray_hidden(&html)? {
        bad.push(format!(
            "FAIL: hidden entry {rel} would ship in the Pages artifact"
        ));
    }
    for line in &bad {
        println!("{line}");
    }
    if !bad.is_empty() || pages.is_empty() {
        return Ok(1);
    }
    println!("sitemap.xml covers all {} built pages", pages.len());
    Ok(0)
}

/// Runs write or check mode. Input: the repo root and an optional
/// "--check". Output: the mode's exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    match args {
        [root] => write_mode(Path::new(root)),
        [root, flag] if flag == "--check" => check_mode(Path::new(root)),
        [_, flag] => Err(flag.clone()),
        _ => Err("usage: cargo xtask seo <root> [--check]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn tags_and_sitemap_match_python() {
        let url = url_of("concepts/tools.html").unwrap();
        assert_eq!(
            tag(&url),
            "<link rel=\"canonical\" href=\"https://troupekit.org/concepts/tools.html\">\n<meta property=\"og:url\" content=\"https://troupekit.org/concepts/tools.html\">\n"
        );
        assert_eq!(
            tag("https://x/a&\"b.html"),
            "<link rel=\"canonical\" href=\"https://x/a&amp;&quot;b.html\">\n<meta property=\"og:url\" content=\"https://x/a&amp;&quot;b.html\">\n"
        );
        let urls = vec![
            url_of("index.html").unwrap(),
            "https://x/a&b<c>.html".to_string(),
        ];
        assert_eq!(
            sitemap(&urls),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n  <url><loc>https://troupekit.org/</loc></url>\n  <url><loc>https://x/a&amp;b&lt;c&gt;.html</loc></url>\n</urlset>\n"
        );
        assert!(url_of("/a.html").is_err());
        assert!(url_of("a.md").is_err());
        assert!(robots().starts_with(
            "User-agent: *\nContent-Signal: ai-train=yes, search=yes, ai-input=yes\nAllow: /\n"
        ));
    }

    const CATALOG: &str = r#"{"specVersion": "1.0", "host": {"displayName": "t", "identifier": "https://troupekit.org"}, "entries": [
        {"identifier": "urn:air:troupekit.org:troupekit:skill", "displayName": "s", "type": "text/markdown", "url": "https://troupekit.org/.well-known/agent-skills/troupekit/SKILL.md", "representativeQueries": ["a", "b"]},
        {"identifier": "urn:air:troupekit.org:guide", "displayName": "g", "type": "text/html", "url": "https://troupekit.org/", "representativeQueries": ["a", "b", "c"]}]}"#;

    #[test]
    fn write_then_check_passes_and_a_missing_tag_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("website/build/src");
        let html = root.join("website/build/html");
        fs::create_dir_all(src.join("c")).unwrap();
        fs::create_dir_all(html.join("c")).unwrap();
        for rel in ["index", "c/a"] {
            fs::write(src.join(format!("{rel}.md")), "# x").unwrap();
            fs::write(
                html.join(format!("{rel}.html")),
                "<html><head></head></html>",
            )
            .unwrap();
        }
        fs::write(src.join("SUMMARY.md"), "").unwrap();
        fs::write(html.join("print.html"), "").unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.4.3\"\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("website/well-known")).unwrap();
        fs::write(root.join(ard::SOURCE), CATALOG).unwrap();
        fs::create_dir_all(root.join("website/agent-skills/troupekit")).unwrap();
        fs::write(
            root.join("website/agent-skills/troupekit/SKILL.md"),
            format!(
                "---\nname: troupekit\ndescription: d\n---\n\ntroupekit {}\n",
                skill::PLACEHOLDER
            ),
        )
        .unwrap();
        fs::write(root.join("AGENT.md"), "# Public guide\n").unwrap();
        fs::write(root.join("AGENTS.md"), "private instructions").unwrap();
        fs::write(html.join(".nojekyll"), "").unwrap();
        let r = root.display().to_string();
        assert_eq!(main(std::slice::from_ref(&r)).unwrap(), 0);
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        assert!(
            main(std::slice::from_ref(&r))
                .unwrap_err()
                .ends_with("already has a canonical link")
        );
        let guide = html.join("AGENTS.md");
        assert_eq!(fs::read_to_string(&guide).unwrap(), "# Public guide\n");
        fs::write(&guide, "stale").unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::remove_file(&guide).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::write(&guide, "# Public guide\n").unwrap();
        let built = html.join(skill::served("troupekit"));
        let good = "---\nname: troupekit\ndescription: d\n---\n\ntroupekit 0.4.3\n";
        assert_eq!(fs::read_to_string(&built).unwrap(), good);
        for wrong in [
            good.replace("0.4.3", skill::PLACEHOLDER),
            good.replace("0.4.3", "0.4.2"),
        ] {
            fs::write(&built, wrong).unwrap();
            assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        }
        fs::write(&built, good).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        let index = html.join(skill::INDEX);
        let listed = fs::read_to_string(&index).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&listed).unwrap();
        let entry = &doc["skills"][0];
        assert_eq!(
            doc["$schema"],
            "https://schemas.agentskills.io/discovery/0.2.0/schema.json"
        );
        assert_eq!(entry["name"], "troupekit");
        assert_eq!(entry["type"], "skill-md");
        assert_eq!(entry["description"], "d");
        assert_eq!(entry["url"], "/.well-known/agent-skills/troupekit/SKILL.md");
        let digest = entry["digest"].as_str().unwrap();
        assert!(digest.starts_with("sha256:") && digest.len() == 71);
        let source = root.join("website/agent-skills/troupekit/SKILL.md");
        let edited = good.replace("0.4.3", "0.4.3 ");
        fs::write(&source, edited.replace("0.4.3", skill::PLACEHOLDER)).unwrap();
        fs::write(&built, &edited).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::write(&index, skill::index(&html).unwrap()).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        fs::write(&source, good.replace("0.4.3", skill::PLACEHOLDER)).unwrap();
        fs::write(&built, good).unwrap();
        fs::write(&index, &listed).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        fs::write(&index, listed.replace(&digest[7..], &"0".repeat(64))).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::remove_file(&index).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::write(&index, &listed).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        for rel in ard::SERVED {
            assert_eq!(fs::read_to_string(html.join(rel)).unwrap(), CATALOG);
        }
        assert!(ard::problems(CATALOG, &html).is_empty());
        let broken = [
            (
                CATALOG.replace(
                    "\"url\": \"https://troupekit.org/\"",
                    "\"url\": \"https://troupekit.org/\", \"data\": {}",
                ),
                "exactly one of url or data",
            ),
            (
                CATALOG.replace(
                    "https://troupekit.org/\"",
                    "https://troupekit.org/missing.html\"",
                ),
                "is not in the build",
            ),
            (
                CATALOG.replace("\"text/html\"", "\"application/mcp-server-card+json\""),
                "advertises a service",
            ),
            (
                CATALOG.replace("urn:air:troupekit.org:guide", "urn:air:example.com:guide"),
                "identifier must be",
            ),
            (
                CATALOG.replace("[\"a\", \"b\"]", "[\"a\"]"),
                "representativeQueries",
            ),
        ];
        for (text, why) in &broken {
            let found = ard::problems(text, &html);
            assert!(
                found.len() == 1 && found[0].contains(why),
                "{why}: {found:?}"
            );
        }
        fs::write(root.join(ard::SOURCE), &broken[0].0).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::write(root.join(ard::SOURCE), CATALOG).unwrap();
        fs::remove_file(html.join(ard::SERVED[1])).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::write(html.join(ard::SERVED[1]), CATALOG).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        fs::write(
            html.join("robots.txt"),
            format!("User-agent: *\nAllow: /\n\nSitemap: {BASE}sitemap.xml\n"),
        )
        .unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::write(html.join("robots.txt"), robots()).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        fs::write(html.join(".env"), "KEY=1").unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::remove_file(html.join(".env")).unwrap();
        fs::create_dir_all(html.join("a/.git")).unwrap();
        fs::write(html.join("a/.git/x"), "").unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::remove_dir_all(html.join("a")).unwrap();
        fs::write(html.join(".well-known/.secret"), "").unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        fs::remove_file(html.join(".well-known/.secret")).unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 0);
        assert_eq!(stray_hidden(html.as_path()).unwrap(), Vec::<String>::new());
        fs::write(html.join("c/b.html"), "<head></head>").unwrap();
        assert_eq!(main(&[r.clone(), "--check".into()]).unwrap(), 1);
        assert_eq!(main(&[r, "--chek".into()]).unwrap_err(), "--chek");
    }
}
