//! `cargo xtask convert <content dir> <out dir>`: turns the tool-neutral pages
//! in website/content into an mdBook source folder. Writes every page listed in
//! _outline.md with its front matter stripped, plus SUMMARY.md in outline order.
//! Fails when a page and the outline disagree, or a page has front matter other
//! than title and description.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::compat::{posix, read, repr, repr_list, rglob, splitlines, strip, write};

static ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\| (?P<title>[^|]+?) \| `(?P<file>[^`]+\.md)` \|").unwrap());
static FRONT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\A---\n(?P<body>.*?)\n---\n\n?").unwrap());

/// The outline sections that hold pages, in book order.
pub const SECTIONS: [&str; 8] = [
    "Start here",
    "Concepts",
    "Why troupekit",
    "Compare",
    "Guides",
    "Course",
    "Reference",
    "Project",
];

/// The sections SUMMARY.md shows as numbered parts, in book order.
const PARTS: [&str; 5] = ["Why troupekit", "Compare", "Guides", "Course", "Reference"];

/// Reads _outline.md. Input: its path. Output: (section, file) pairs in page
/// order for the sections in SECTIONS, or an error when none or a duplicate.
pub fn outline(path: &Path) -> Result<Vec<(String, String)>, String> {
    let text = read(path)?;
    let mut rows = Vec::new();
    let mut section: Option<String> = None;
    for line in splitlines(&text) {
        if let Some(rest) = line.strip_prefix("## ") {
            section = Some(strip(rest).to_string());
            continue;
        }
        if let (Some(m), Some(s)) = (ROW.captures(line), section.as_deref()) {
            if SECTIONS.contains(&s) {
                rows.push((s.to_string(), m["file"].to_string()));
            }
        }
    }
    if rows.is_empty() {
        return Err("no page rows in the outline".into());
    }
    let unique: BTreeSet<&str> = rows.iter().map(|(_, f)| f.as_str()).collect();
    if unique.len() != rows.len() {
        return Err("a page is listed twice in the outline".into());
    }
    Ok(rows)
}

/// Splits one page. Input: its path and text. Output: (title, body) with the
/// front matter removed, or an error when the front matter or H1 is wrong.
fn split_page(path: &Path, text: &str) -> Result<(String, String), String> {
    let shown = path.display();
    let m = FRONT
        .captures(text)
        .ok_or_else(|| format!("{shown}: no front matter"))?;
    let mut meta = BTreeMap::new();
    for line in splitlines(&m["body"]) {
        let (key, value) = line
            .split_once(": ")
            .ok_or_else(|| format!("{shown}: front matter line {}", repr(line)))?;
        meta.insert(key.to_string(), strip(value).to_string());
    }
    let keys: Vec<&String> = meta.keys().collect();
    if keys != ["description", "title"] {
        return Err(format!("{shown}: front matter keys {}", repr_list(&keys)));
    }
    let body = &text[m.get(0).map_or(0, |all| all.end())..];
    if !body.starts_with("# ") {
        return Err(format!("{shown}: page does not open with its H1"));
    }
    Ok((meta["title"].clone(), body.to_string()))
}

/// Builds SUMMARY.md. Input: outline rows and a file-to-title map. Output: the
/// first page as a prefix chapter, the rest of Start here numbered, Concepts
/// under a draft chapter, Guides, Course and Reference as parts, and Project
/// as suffix chapters after a separator.
fn summary(rows: &[(String, String)], titles: &HashMap<String, String>) -> Result<String, String> {
    let by = |s: &str| -> Vec<&str> {
        rows.iter()
            .filter(|(sec, _)| sec == s)
            .map(|(_, f)| f.as_str())
            .collect()
    };
    if SECTIONS.iter().any(|s| by(s).is_empty()) {
        return Err("an outline section is empty".into());
    }
    let link = |f: &str| format!("[{}]({f})", titles[f]);
    let start = by("Start here");
    let mut out = vec![
        "# Summary".to_string(),
        String::new(),
        link(start[0]),
        String::new(),
    ];
    out.extend(start[1..].iter().map(|f| format!("- {}", link(f))));
    out.push("- [Concepts]()".into());
    out.extend(by("Concepts").iter().map(|f| format!("    - {}", link(f))));
    for part in PARTS {
        out.extend([String::new(), format!("# {part}"), String::new()]);
        out.extend(by(part).iter().map(|f| format!("- {}", link(f))));
    }
    out.extend([String::new(), "---".into(), String::new()]);
    for f in by("Project") {
        out.extend([link(f), String::new()]);
    }
    Ok(out.join("\n"))
}

/// Runs the conversion. Input: the content folder and the output folder,
/// which is wiped first. Output: the mdBook source on disk and a count on stdout.
pub fn main(args: &[String]) -> Result<u8, String> {
    let [src, dst] = args else {
        return Err("usage: cargo xtask convert <content dir> <out dir>".into());
    };
    let (src, dst) = (Path::new(src), Path::new(dst));
    let rows = outline(&src.join("_outline.md"))?;
    let listed: BTreeSet<String> = rows.iter().map(|(_, f)| f.clone()).collect();
    let mut present = BTreeSet::new();
    for p in rglob(src, ".md")? {
        present.insert(posix(&p, src)?);
    }
    present.remove("_outline.md");
    if listed != present {
        let differ: Vec<&String> = listed.symmetric_difference(&present).collect();
        return Err(format!("outline and pages differ: {}", repr_list(&differ)));
    }
    if dst.exists() {
        fs::remove_dir_all(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    let mut titles = HashMap::new();
    for (_, f) in &rows {
        let page = src.join(f);
        let (title, body) = split_page(&page, &read(&page)?)?;
        titles.insert(f.clone(), title);
        let out = dst.join(f);
        let parent = out
            .parent()
            .ok_or_else(|| format!("{}: no parent", out.display()))?;
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        write(&out, &body)?;
    }
    write(&dst.join("SUMMARY.md"), &summary(&rows, &titles)?)?;
    let written = rglob(dst, ".md")?.len();
    if written != rows.len() + 1 {
        return Err(format!("wrote {written} files for {} pages", rows.len()));
    }
    println!("converted {} pages into {}", rows.len(), dst.display());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows() -> Vec<(String, String)> {
        [
            ("Start here", "index.md"),
            ("Start here", "install.md"),
            ("Concepts", "c/a.md"),
            ("Why troupekit", "w.md"),
            ("Compare", "x.md"),
            ("Guides", "g.md"),
            ("Course", "k.md"),
            ("Reference", "r.md"),
            ("Project", "p.md"),
            ("Project", "q.md"),
        ]
        .iter()
        .map(|(s, f)| (s.to_string(), f.to_string()))
        .collect()
    }

    #[test]
    fn summary_matches_python() {
        let titles: HashMap<String, String> = [
            ("index.md", "Home"),
            ("install.md", "Install"),
            ("c/a.md", "A"),
            ("w.md", "W"),
            ("x.md", "X"),
            ("g.md", "G"),
            ("k.md", "K"),
            ("r.md", "R"),
            ("p.md", "P"),
            ("q.md", "Q"),
        ]
        .iter()
        .map(|(f, t)| (f.to_string(), t.to_string()))
        .collect();
        let want = "# Summary\n\n[Home](index.md)\n\n- [Install](install.md)\n- [Concepts]()\n    - [A](c/a.md)\n\n# Why troupekit\n\n- [W](w.md)\n\n# Compare\n\n- [X](x.md)\n\n# Guides\n\n- [G](g.md)\n\n# Course\n\n- [K](k.md)\n\n# Reference\n\n- [R](r.md)\n\n---\n\n[P](p.md)\n\n[Q](q.md)\n";
        assert_eq!(summary(&rows(), &titles).unwrap(), want);
        let no_course: Vec<_> = rows().into_iter().filter(|(s, _)| s != "Course").collect();
        assert_eq!(
            summary(&no_course, &titles).unwrap_err(),
            "an outline section is empty"
        );
    }

    #[test]
    fn split_page_strips_front_matter_and_names_bad_keys() {
        let p = Path::new("x.md");
        let (title, body) =
            split_page(p, "---\ntitle: Hi \ndescription: d\n---\n\n# Hi\ntext\n").unwrap();
        assert_eq!((title.as_str(), body.as_str()), ("Hi", "# Hi\ntext\n"));
        assert_eq!(
            split_page(p, "# Hi\n").unwrap_err(),
            "x.md: no front matter"
        );
        assert_eq!(
            split_page(p, "---\ntitle: a\nfoo\n---\n# a").unwrap_err(),
            "x.md: front matter line 'foo'"
        );
        assert_eq!(
            split_page(p, "---\ntitle: a\n---\n# a").unwrap_err(),
            "x.md: front matter keys ['title']"
        );
        assert_eq!(
            split_page(p, "---\ntitle: a\ndescription: b\n---\ntext").unwrap_err(),
            "x.md: page does not open with its H1"
        );
    }

    #[test]
    fn convert_writes_pages_and_summary() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("content");
        let mut outline_md = String::from("# Outline\n");
        for (section, file) in rows() {
            outline_md.push_str(&format!("\n## {section}\n\n| T | `{file}` | x |\n"));
            let page = src.join(&file);
            fs::create_dir_all(page.parent().unwrap()).unwrap();
            fs::write(
                page,
                format!("---\ntitle: {file}\ndescription: d\n---\n\n# {file}\n"),
            )
            .unwrap();
        }
        fs::write(src.join("_outline.md"), outline_md).unwrap();
        let out = dir.path().join("out");
        let args = [src.display().to_string(), out.display().to_string()];
        assert_eq!(main(&args).unwrap(), 0);
        assert_eq!(
            fs::read_to_string(out.join("c/a.md")).unwrap(),
            "# c/a.md\n"
        );
        assert!(
            fs::read_to_string(out.join("SUMMARY.md"))
                .unwrap()
                .starts_with("# Summary\n\n[index.md](index.md)\n")
        );
        fs::write(src.join("extra.md"), "x").unwrap();
        assert_eq!(
            main(&args).unwrap_err(),
            "outline and pages differ: ['extra.md']"
        );
    }
}
