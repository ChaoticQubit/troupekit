//! `cargo xtask pdf-front [root]`: adds a cover page and a linked table of
//! contents to the mdBook print page. Reads website/build/html/print.html, the
//! version from Cargo.toml and the long logo from assets/brand/logo-light.svg.
//! Rewrites print.html in place with both pages shown only in print, copies the
//! logo beside it, and prints "front matter added for N chapters".

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::compat::{read, repr, split_ws, strip, write};
use super::convert;

const BREAK: &str = r#"<div style="break-before: page; page-break-before: always;"></div>"#;
const FRONT_START: &str = r#"<div id="troupekit-front">"#;
const FRONT_END: &str = r#"<div id="troupekit-front-end"></div>"#;
pub const NAME: &str = "Troupekit";
pub const TAGLINE: &str = "A Rust framework for LLM agents that run inside your own program.";
const LOGO: &str = "troupekit-logo.svg";
const STYLE: &str = r#"<style>
@media screen {
    #troupekit-front { display: none; }
}
@page :first { margin: 0; }
@media print {
    #troupekit-front { color: #231A2C; }
    .troupekit-cover {
        box-sizing: border-box;
        height: 10.9in;
        display: flex;
        flex-direction: column;
        justify-content: center;
        gap: 0.35in;
        break-after: page;
        page-break-after: always;
        border-top: 0.5in solid #7A2848;
        border-bottom: 0.12in solid #F2A33A;
        padding: 0 1in;
        background: #FBF8F4;
        print-color-adjust: exact;
        -webkit-print-color-adjust: exact;
    }
    .troupekit-cover img { width: 4.2in; height: auto; }
    .troupekit-cover-name { font-family: "Bricolage Grotesque", sans-serif; font-size: 40pt; font-weight: 700; margin: 0; color: #231A2C; }
    .troupekit-cover-tagline { font-family: "Instrument Sans", sans-serif; font-size: 18pt; margin: 0; color: #231A2C; }
    .troupekit-cover-version { font-family: "JetBrains Mono", monospace; font-size: 13pt; margin: 0; color: #7A2848; }
    .troupekit-toc { break-after: page; page-break-after: always; font-size: 10.5pt; line-height: 1.4; }
    .troupekit-toc h1 { margin-top: 0; }
    .troupekit-toc-parts { columns: 2; column-gap: 0.4in; }
    .troupekit-toc-part { font-family: "Bricolage Grotesque", sans-serif; font-weight: 700; color: #7A2848; margin: 0.8em 0 0.2em; break-after: avoid; }
    .troupekit-toc ol { list-style: none; margin: 0; padding: 0; }
    .troupekit-toc li { margin: 0.15em 0; break-inside: avoid; }
    .troupekit-toc a { color: #231A2C; text-decoration: none; }
}
</style>"#;

static H1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)\A\s*<h1 id="(?P<id>[^"]+)"[^>]*>(?P<inner>.*?)</h1>"#).unwrap()
});
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(?:#([0-9]+);?|#[xX]([0-9a-fA-F]+);?|([A-Za-z][A-Za-z0-9]*);)").unwrap()
});
static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[0-9]+\.[0-9]+\.[0-9]+\z").unwrap());

/// One print-page chapter: its h1 id and its plain-text title.
pub type Chapter = (String, String);

/// Python's `html.escape` with quotes. Input: text. Output: text with
/// `& < > " '` written as entities.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

/// Python's `html.unescape` for the entities mdBook writes. Input: HTML text.
/// Output: the text with numeric and common named entities decoded, or an
/// error naming an entity this tool does not know.
fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for m in ENTITY.captures_iter(s) {
        let all = m.get(0).map_or(0..0, |a| a.range());
        out.push_str(&s[last..all.start]);
        last = all.end;
        let code = match (m.get(1), m.get(2), m.get(3)) {
            (Some(d), _, _) => d.as_str().parse::<u32>().ok(),
            (_, Some(h), _) => u32::from_str_radix(h.as_str(), 16).ok(),
            (_, _, Some(name)) => {
                let named = match name.as_str() {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => '\u{a0}',
                    other => return Err(format!("unknown HTML entity &{other};")),
                };
                out.push(named);
                continue;
            }
            _ => unreachable!("ENTITY always captures one of its three groups"),
        };
        out.push(
            code.filter(|&c| c != 0)
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}'),
        );
    }
    out.push_str(&s[last..]);
    Ok(out)
}

/// Finds the book content. Input: print.html text. Output: the byte offsets
/// of the text inside its single `<main>` element.
fn main_html(page: &str) -> Result<(usize, usize), String> {
    if page.matches("<main>").count() != 1 || page.matches("</main>").count() != 1 {
        return Err("print.html has one <main>".into());
    }
    let start = page.find("<main>").map_or(0, |i| i + "<main>".len());
    let end = page.find("</main>").unwrap_or(0);
    if start >= end {
        return Err("print.html has <main> after </main>".into());
    }
    Ok((start, end))
}

/// Lists the chapters of the print page in book order, skipping any front
/// matter this tool added. Input: print.html text. Output: one (id, title)
/// per chapter from its first h1.
pub fn chapters(page: &str) -> Result<Vec<Chapter>, String> {
    let (start, end) = main_html(page)?;
    let mut body = &page[start..end];
    if body.contains(FRONT_START) {
        let cut = body
            .find(FRONT_END)
            .ok_or("front matter has no end marker")?
            + FRONT_END.len();
        body = &body[cut..];
    }
    let mut out = Vec::new();
    for chunk in body.split(BREAK) {
        let Some(m) = H1.captures(chunk) else {
            let head: String = strip(chunk).chars().take(80).collect();
            return Err(format!("chapter does not open with an h1: {}", repr(&head)));
        };
        let text = unescape(&TAG.replace_all(&m["inner"], ""))?;
        let title = split_ws(&text).collect::<Vec<_>>().join(" ");
        if title.is_empty() {
            return Err(format!("chapter {} has an empty h1", &m["id"]));
        }
        out.push((m["id"].to_string(), title));
    }
    let ids: HashSet<&str> = out.iter().map(|(i, _)| i.as_str()).collect();
    if ids.len() != out.len() {
        return Err("two chapters share an id".into());
    }
    Ok(out)
}

/// Builds the cover and the table of contents. Input: the version and the
/// chapters grouped by part. Output: the HTML to put first in `<main>`.
fn front(version: &str, parts: &[(String, Vec<Chapter>)]) -> String {
    let mut toc = String::new();
    for (name, rows) in parts {
        toc.push_str(&format!(
            r#"<p class="troupekit-toc-part">{}</p><ol>"#,
            escape(name)
        ));
        for (i, t) in rows {
            toc.push_str(&format!(
                r##"<li><a href="#{}">{}</a></li>"##,
                escape(i),
                escape(t)
            ));
        }
        toc.push_str("</ol>");
    }
    [
        FRONT_START,
        STYLE,
        r#"<section class="troupekit-cover">"#,
        &format!(r#"<img src="{LOGO}" alt="troupekit">"#),
        &format!(r#"<p class="troupekit-cover-name">{NAME}</p>"#),
        &format!(r#"<p class="troupekit-cover-tagline">{}</p>"#, escape(TAGLINE)),
        &format!(r#"<p class="troupekit-cover-version">Version {}</p>"#, escape(version)),
        "</section>",
        r#"<nav class="troupekit-toc" aria-label="Contents"><h1 id="troupekit-contents">Contents</h1>"#,
        r#"<div class="troupekit-toc-parts">"#,
        &toc,
        "</div></nav>",
        "</div>",
        FRONT_END,
    ]
    .concat()
}

/// Groups chapters under the outline's sections. Input: outline rows and the
/// print chapters in the same order. Output: (section, chapters) in book order.
fn parts_of(
    rows: &[(String, String)],
    found: &[Chapter],
) -> Result<Vec<(String, Vec<Chapter>)>, String> {
    if rows.len() != found.len() {
        return Err(format!(
            "{} outline pages but {} print chapters",
            rows.len(),
            found.len()
        ));
    }
    let mut parts: Vec<(String, Vec<Chapter>)> = Vec::new();
    for ((section, _), chapter) in rows.iter().zip(found) {
        match parts.last_mut() {
            Some((name, list)) if name == section => list.push(chapter.clone()),
            _ => parts.push((section.clone(), vec![chapter.clone()])),
        }
    }
    assert_eq!(
        parts.iter().map(|(_, c)| c.len()).sum::<usize>(),
        found.len()
    );
    Ok(parts)
}

/// Reads the workspace version. Input: the repo root. Output: e.g. "0.3.1".
pub fn version_of(root: &Path) -> Result<String, String> {
    let meta: toml::Table = read(&root.join("Cargo.toml"))?
        .parse()
        .map_err(|e| format!("Cargo.toml: {e}"))?;
    let version = meta
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .ok_or("Cargo.toml has no workspace.package.version")?;
    if !VERSION.is_match(version) {
        return Err(format!("version {}", repr(version)));
    }
    Ok(version.to_string())
}

/// Rewrites print.html. Input: the repo root (default "."). Output: the
/// page and the logo on disk and a count on stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    let root = Path::new(args.first().map_or(".", String::as_str));
    let out = root.join("website/build/html");
    let path = out.join("print.html");
    let page = read(&path)?;
    if page.contains(FRONT_START) {
        return Err("print.html already has front matter".into());
    }
    let found = chapters(&page)?;
    let parts = parts_of(
        &convert::outline(&root.join("website/content/_outline.md"))?,
        &found,
    )?;
    let (start, _) = main_html(&page)?;
    let page = [
        &page[..start],
        &front(&version_of(root)?, &parts),
        &page[start..],
    ]
    .concat();
    write(&path, &page)?;
    let logo = root.join("assets/brand/logo-light.svg");
    fs::copy(&logo, out.join(LOGO)).map_err(|e| format!("{}: {e}", logo.display()))?;
    if chapters(&page)? != found {
        return Err("front matter changed the chapter list".into());
    }
    println!("front matter added for {} chapters", found.len());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> String {
        format!(
            "<html><main>\n<h1 id=\"a\"><a class=\"header\" href=\"#a\">A &amp; B</a></h1><p>x</p>{BREAK}<h1 id=\"b\">It&#39;s &quot;C&quot;  &lt;now&gt;</h1></main></html>"
        )
    }

    #[test]
    fn chapters_and_front_match_python() {
        let ch = chapters(&page()).unwrap();
        assert_eq!(
            ch,
            vec![
                ("a".into(), "A & B".into()),
                ("b".into(), "It's \"C\" <now>".into())
            ]
        );
        let parts = vec![
            ("Start here".to_string(), vec![ch[0].clone()]),
            ("Guides".to_string(), vec![ch[1].clone()]),
        ];
        let html = front("0.3.1", &parts);
        assert_eq!(html.len(), 2315);
        let toc = &html[html.find(r#"<div class="troupekit-toc-parts">"#).unwrap()..];
        assert_eq!(
            toc,
            r##"<div class="troupekit-toc-parts"><p class="troupekit-toc-part">Start here</p><ol><li><a href="#a">A &amp; B</a></li></ol><p class="troupekit-toc-part">Guides</p><ol><li><a href="#b">It&#x27;s &quot;C&quot; &lt;now&gt;</a></li></ol></div></nav></div><div id="troupekit-front-end"></div>"##
        );
        let p = page();
        let (start, _) = main_html(&p).unwrap();
        let with_front = [&p[..start], &html, &p[start..]].concat();
        assert_eq!(chapters(&with_front).unwrap(), ch);
    }

    #[test]
    fn bad_pages_name_the_problem() {
        assert_eq!(
            chapters("<main></main><main>").unwrap_err(),
            "print.html has one <main>"
        );
        assert_eq!(
            chapters("<main><p>hi</p></main>").unwrap_err(),
            "chapter does not open with an h1: '<p>hi</p>'"
        );
        assert_eq!(
            chapters("<main><h1 id=\"x\"> </h1></main>").unwrap_err(),
            "chapter x has an empty h1"
        );
        assert_eq!(
            chapters(&format!(
                "<main><h1 id=\"x\">a</h1>{BREAK}<h1 id=\"x\">b</h1></main>"
            ))
            .unwrap_err(),
            "two chapters share an id"
        );
        assert_eq!(
            unescape("&hellip;").unwrap_err(),
            "unknown HTML entity &hellip;"
        );
        assert_eq!(unescape("R&D &#x41;&#66; &nbsp;").unwrap(), "R&D AB \u{a0}");
    }

    #[test]
    fn parts_follow_outline_sections() {
        let rows: Vec<(String, String)> = [("S", "a.md"), ("S", "b.md"), ("G", "c.md")]
            .iter()
            .map(|(s, f)| (s.to_string(), f.to_string()))
            .collect();
        let found: Vec<Chapter> = ["a", "b", "c"]
            .iter()
            .map(|i| (i.to_string(), i.to_uppercase()))
            .collect();
        let parts = parts_of(&rows, &found).unwrap();
        assert_eq!(
            parts
                .iter()
                .map(|(s, c)| (s.as_str(), c.len()))
                .collect::<Vec<_>>(),
            vec![("S", 2), ("G", 1)]
        );
        assert_eq!(
            parts_of(&rows[..2], &found).unwrap_err(),
            "2 outline pages but 3 print chapters"
        );
    }

    #[test]
    fn version_comes_from_the_workspace() {
        let root = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
        assert!(VERSION.is_match(&version_of(root).unwrap()));
    }
}
