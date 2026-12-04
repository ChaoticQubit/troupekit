//! `cargo xtask samples [root]`: checks every rust, toml and text code block
//! under website/content against the files website/tools/samples.toml names
//! for it. The block's non-empty lines, stripped, must appear as one contiguous
//! run in one named file or folder. Prints one line per bad block and exits 1 on any.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::compat::{posix, read, repr, repr_list, rglob, splitlines, strip};

const CHECKED: [&str; 3] = ["rust", "toml", "text"];
static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?ms)^```(\w*)\n(.*?)^```").unwrap());
static PINNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://github\.com/[\w.-]+/[\w.-]+/blob/[0-9a-f]{40}/\S+$").unwrap()
});

/// One `[[block]]` row of samples.toml.
struct Entry {
    page: String,
    n: i64,
    starts: String,
    files: Option<Vec<String>>,
    url: Option<String>,
    composed: bool,
}

/// Parses samples.toml. Input: its text. Output: the rows in file order, or
/// an error naming the first row that lacks a field.
fn entries(text: &str) -> Result<Vec<Entry>, String> {
    let table: toml::Table = text.parse().map_err(|e| format!("samples.toml: {e}"))?;
    let blocks = table
        .get("block")
        .and_then(|b| b.as_array())
        .ok_or("samples.toml: no [[block]] rows")?;
    let mut out = Vec::with_capacity(blocks.len());
    for (k, b) in blocks.iter().enumerate() {
        let field = |name: &str| {
            b.get(name)
                .ok_or_else(|| format!("samples.toml block {}: no {name}", k + 1))
        };
        let text_of = |name: &str| -> Result<String, String> {
            field(name)?
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("samples.toml block {}: {name} is not a string", k + 1))
        };
        let files = match b.get("files") {
            None => None,
            Some(v) => {
                let list = v
                    .as_array()
                    .ok_or_else(|| format!("samples.toml block {}: files is not a list", k + 1))?;
                let names: Option<Vec<String>> = list
                    .iter()
                    .map(|f| f.as_str().map(str::to_string))
                    .collect();
                Some(names.ok_or_else(|| {
                    format!("samples.toml block {}: a file is not a string", k + 1)
                })?)
            }
        };
        out.push(Entry {
            page: text_of("page")?,
            n: field("n")?
                .as_integer()
                .ok_or_else(|| format!("samples.toml block {}: n is not an integer", k + 1))?,
            starts: text_of("starts")?,
            files,
            url: match b.get("url") {
                None => None,
                Some(_) => Some(text_of("url")?),
            },
            composed: b.get("composed").and_then(|c| c.as_bool()).unwrap_or(false),
        });
    }
    Ok(out)
}

/// Turns a glob such as `crates/*/src/**/*.rs` into an anchored regex over
/// slash-separated relative paths. Input: the glob. Output: the regex.
fn glob_regex(pattern: &str) -> Result<Regex, String> {
    let mut re = String::from("^");
    let mut rest = pattern;
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix("**/") {
            re.push_str("(?:[^/]+/)*");
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("**") {
            re.push_str(".*");
            rest = tail;
        } else {
            let c = rest.chars().next().unwrap_or_default();
            match c {
                '*' => re.push_str("[^/]*"),
                '?' => re.push_str("[^/]"),
                c => re.push_str(&regex::escape(&c.to_string())),
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    re.push('$');
    Regex::new(&re).map_err(|e| format!("glob {}: {e}", repr(pattern)))
}

/// Expands the paths a row names. Input: repo root and the path strings.
/// Output: every named file, every file under a named folder, and every
/// file matching a name with `*`.
fn candidates(root: &Path, paths: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for p in paths {
        let f = root.join(p);
        if f.is_dir() {
            files.extend(rglob(&f, "")?);
        } else if f.is_file() {
            files.push(f);
        } else if p.contains('*') {
            let fixed: Vec<&str> = p
                .split('/')
                .take_while(|part| !part.contains(['*', '?']))
                .collect();
            let base = root.join(fixed.join("/"));
            if base.is_dir() {
                let re = glob_regex(p)?;
                for found in rglob(&base, "")? {
                    if re.is_match(&posix(&found, root)?) {
                        files.push(found);
                    }
                }
            }
        }
    }
    Ok(files)
}

/// Stripped, non-empty lines of a text. Input: text. Output: the lines.
fn kept(text: &str) -> Vec<&str> {
    splitlines(text)
        .into_iter()
        .map(strip)
        .filter(|l| !l.is_empty())
        .collect()
}

/// Whether the block appears in one of the files. Input: the fence language,
/// the block text and the candidate files. Output: true when found.
fn found(lang: &str, body: &str, files: &[PathBuf]) -> Result<bool, String> {
    let want = kept(body);
    assert!(
        !want.is_empty(),
        "found() is only called for a block with a first line"
    );
    for f in files {
        let bytes = fs::read(f).map_err(|e| format!("{}: {e}", f.display()))?;
        let raw: String = bytes.utf8_chunks().map(|c| c.valid()).collect();
        let have = kept(&raw);
        if have.windows(want.len()).any(|w| w == want.as_slice()) {
            return Ok(true);
        }
        if lang == "text" {
            let unescaped = raw.replace("\\n", "\n");
            let esc: Vec<String> = kept(&unescaped)
                .iter()
                .map(|l| l.replace("\\\"", "\""))
                .collect();
            if in_order(&want, &esc) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Whether each wanted line is part of a line of `have`, in the same order.
/// Input: wanted lines and file lines. Output: true when all are found in
/// order; a swapped pair is false.
fn in_order<H: AsRef<str>>(want: &[&str], have: &[H]) -> bool {
    let mut rest = have.iter();
    want.iter().all(|w| rest.any(|h| h.as_ref().contains(w)))
}

/// Runs the check. Input: the repo root (default "."). Output: one line per
/// bad block and "bad N" on stdout; exit 1 when N is not zero.
pub fn main(args: &[String]) -> Result<u8, String> {
    let root = Path::new(args.first().map_or(".", String::as_str));
    let content = root.join("website/content");
    let mut by_page: Vec<(String, Vec<Entry>)> = Vec::new();
    for e in entries(&read(&root.join("website/tools/samples.toml"))?)? {
        match by_page.iter_mut().find(|(p, _)| *p == e.page) {
            Some((_, list)) => list.push(e),
            None => by_page.push((e.page.clone(), vec![e])),
        }
    }
    let mut bad = 0;
    let pages = rglob(&content, ".md")?;
    for md in &pages {
        let page = posix(md, &content)?;
        let text = read(md)?;
        let blocks: Vec<regex::Captures> = FENCE
            .captures_iter(&text)
            .filter(|m| CHECKED.contains(&&m[1]))
            .collect();
        let listed = match by_page.iter().position(|(p, _)| *p == page) {
            Some(i) => by_page.remove(i).1,
            None => Vec::new(),
        };
        if listed.len() != blocks.len() {
            println!(
                "COUNT {page}: {} blocks, {} in samples.toml",
                blocks.len(),
                listed.len()
            );
            bad += 1;
            continue;
        }
        for (i, (m, e)) in blocks.iter().zip(&listed).enumerate() {
            let at = m.get(0).map_or(0, |all| all.start());
            let line = text[..at].matches('\n').count() + 1;
            let starts = *kept(&m[2])
                .first()
                .ok_or_else(|| format!("{page}:{line}: block has no lines"))?;
            if e.n != i as i64 + 1 || e.starts != starts {
                println!(
                    "ORDER {page}:{line}: samples.toml entry {} starts {}",
                    e.n,
                    repr(&e.starts)
                );
                bad += 1;
                continue;
            }
            if e.composed {
                continue;
            }
            if let Some(url) = &e.url {
                if !PINNED.is_match(url) {
                    println!(
                        "URL {page}:{line}: {} is not a GitHub permalink at a commit",
                        repr(url)
                    );
                    bad += 1;
                }
                continue;
            }
            let names = e
                .files
                .as_ref()
                .ok_or_else(|| format!("samples.toml entry {} of {page} has no files", e.n))?;
            let files = candidates(root, names)?;
            if !found(&m[1], &m[2], &files)? {
                let mut shown = Vec::new();
                for f in &files {
                    shown.push(posix(f, root)?);
                }
                shown.truncate(3);
                println!("MISS {page}:{line} files={}", repr_list(&shown));
                bad += 1;
            }
        }
    }
    for (page, _) in &by_page {
        println!("STALE samples.toml names {page}, which has no page");
        bad += 1;
    }
    if pages.is_empty() {
        return Err("no pages found".into());
    }
    println!("bad {bad}");
    Ok(if bad > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn found_needs_a_contiguous_run() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.rs");
        fs::write(&f, "fn a() {\n    let x = 1;\n\n    x\n}\n").unwrap();
        let files = vec![f];
        assert!(found("rust", "let x = 1;\nx\n", &files).unwrap());
        assert!(!found("rust", "fn a() {\nx\n", &files).unwrap());
        let g = dir.path().join("b.rs");
        fs::write(&g, "println!(\"usage: run \\\"x\\\"\\nnext line\");\n").unwrap();
        assert!(
            found(
                "text",
                "usage: run \"x\"\nnext line\n",
                std::slice::from_ref(&g)
            )
            .unwrap()
        );
        assert!(!found("rust", "usage: run \"x\"\nnext line\n", &[g]).unwrap());
    }

    #[test]
    fn text_blocks_keep_their_line_order() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("out.rs");
        fs::write(
            &src,
            "println!(\"| name | score |\");\nprintln!(\"|---|---|\");\n",
        )
        .unwrap();
        let files = vec![src];
        assert!(found("text", "| name | score |\n|---|---|\n", &files).unwrap());
        assert!(!found("text", "|---|---|\n| name | score |\n", &files).unwrap());
        assert!(in_order(&["a", "c"], &["xa", "b", "cx"]));
        assert!(!in_order(&["c", "a"], &["xa", "b", "cx"]));
    }

    #[test]
    fn url_rows_must_be_commit_permalinks() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert!(PINNED.is_match(&format!("https://github.com/o-1/r.s/blob/{sha}/src/lib.rs")));
        assert!(!PINNED.is_match("https://github.com/o/r/blob/main/src/lib.rs"));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("website/content")).unwrap();
        fs::create_dir_all(root.join("website/tools")).unwrap();
        fs::write(
            root.join("website/content/p.md"),
            "```rust\nfn x() {}\n```\n",
        )
        .unwrap();
        let run = |url: &str| {
            let row = format!(
                "[[block]]\npage = \"p.md\"\nn = 1\nstarts = \"fn x() {{}}\"\nurl = \"{url}\"\n"
            );
            fs::write(root.join("website/tools/samples.toml"), row).unwrap();
            main(&[root.display().to_string()]).unwrap()
        };
        assert_eq!(run(&format!("https://github.com/o/r/blob/{sha}/a.rs")), 0);
        assert_eq!(run("https://github.com/o/r/blob/main/a.rs"), 1);
    }

    #[test]
    fn candidates_expand_folders_and_globs() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("d/e")).unwrap();
        fs::write(dir.path().join("d/e/x.rs"), "").unwrap();
        fs::write(dir.path().join("d/y.toml"), "").unwrap();
        let rel = |paths: &[&str]| -> Vec<String> {
            let names: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            candidates(dir.path(), &names)
                .unwrap()
                .iter()
                .map(|p| posix(p, dir.path()).unwrap())
                .collect()
        };
        assert_eq!(rel(&["d"]), vec!["d/e/x.rs", "d/y.toml"]);
        assert_eq!(rel(&["d/**/*.rs"]), vec!["d/e/x.rs"]);
        assert_eq!(rel(&["d/*.toml", "missing"]), vec!["d/y.toml"]);
    }

    #[test]
    fn main_reports_count_order_miss_and_stale() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("website/content")).unwrap();
        fs::create_dir_all(root.join("website/tools")).unwrap();
        fs::write(root.join("src.rs"), "let a = 1;\n").unwrap();
        fs::write(
            root.join("website/content/p.md"),
            "# P\n\n```rust\nlet a = 1;\n```\n\n```sh\nls\n```\n",
        )
        .unwrap();
        let toml = |starts: &str, extra: &str| {
            format!(
                "[[block]]\npage = \"p.md\"\nn = 1\nstarts = \"{starts}\"\nfiles = [\"src.rs\"]\n{extra}"
            )
        };
        let run = |samples: String| {
            fs::write(root.join("website/tools/samples.toml"), samples).unwrap();
            main(&[root.display().to_string()]).unwrap()
        };
        assert_eq!(run(toml("let a = 1;", "")), 0);
        assert_eq!(run(toml("let b = 1;", "")), 1);
        assert_eq!(
            run(toml(
                "let a = 1;",
                "\n[[block]]\npage = \"gone.md\"\nn = 1\nstarts = \"x\"\ncomposed = true\n"
            )),
            1
        );
        fs::write(root.join("src.rs"), "let b = 2;\n").unwrap();
        assert_eq!(run(toml("let a = 1;", "")), 1);
    }
}
