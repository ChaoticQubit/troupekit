//! `cargo xtask contrast [root]`: checks WCAG AA contrast (4.5:1) for every
//! text colour of both site themes in website/assets/rust-dark.css. Prints one
//! table row per pair, then "contrast ok N" and exits 0, or exits 1 on any low pair.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::compat::{read, repr, split_ws};

const MIN: f64 = 4.5;
const TEXT_ON: [(&str, &[&str]); 18] = [
    (
        "--fg",
        &[
            "--bg",
            "--table-alternate-bg",
            "--table-header-bg",
            "--quote-bg",
            "--search-mark-bg",
        ],
    ),
    ("--sidebar-fg", &["--sidebar-bg"]),
    ("--sidebar-active", &["--sidebar-bg"]),
    ("--sidebar-non-existant", &["--sidebar-bg"]),
    (
        "--links",
        &[
            "--bg",
            "--table-alternate-bg",
            "--table-header-bg",
            "--quote-bg",
            "--sidebar-bg",
        ],
    ),
    ("--heading-color", &["--bg"]),
    ("--logo-troupe", &["--bg"]),
    ("--logo-kit", &["--bg"]),
    (
        "--inline-code-color",
        &[
            "--bg",
            "--table-alternate-bg",
            "--table-header-bg",
            "--quote-bg",
        ],
    ),
    ("--searchbar-fg", &["--searchbar-bg"]),
    ("--searchresults-header-fg", &["--bg"]),
    ("--matrix-yes-color", &["--bg", "--table-alternate-bg"]),
    ("--matrix-no-color", &["--bg", "--table-alternate-bg"]),
    ("--blockquote-note-color", &["--bg"]),
    ("--blockquote-tip-color", &["--bg"]),
    ("--blockquote-important-color", &["--bg"]),
    ("--blockquote-warning-color", &["--bg"]),
    ("--blockquote-caution-color", &["--bg"]),
];
static VAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(--[\w-]+):\s*(#[0-9A-Fa-f]{6})\s*;").unwrap());

/// The relative luminance of a colour. Input: `#rrggbb`. Output: 0.0 to 1.0.
fn lum(hex6: &str) -> Result<f64, String> {
    let mut c = [0.0; 3];
    for (k, i) in [1, 3, 5].into_iter().enumerate() {
        let byte = hex6
            .get(i..i + 2)
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .ok_or_else(|| format!("colour {}", repr(hex6)))?;
        let x = f64::from(byte) / 255.0;
        c[k] = if x <= 0.03928 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        };
    }
    Ok(0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2])
}

/// The WCAG contrast ratio of two colours. Input: two `#rrggbb`. Output: 1.0 to 21.0.
fn ratio(a: &str, b: &str) -> Result<f64, String> {
    let (la, lb) = (lum(a)?, lum(b)?);
    let (x, y) = if la >= lb { (la, lb) } else { (lb, la) };
    Ok((x + 0.05) / (y + 0.05))
}

/// The custom properties of the first top-level `selector {` block. Input:
/// the CSS and a selector. Output: property name to colour, later ones winning.
fn block_vars(css: &str, selector: &str) -> Result<HashMap<String, String>, String> {
    let re = Regex::new(&format!(r"(?ms)^{} \{{(.*?)^\}}", regex::escape(selector)))
        .map_err(|e| e.to_string())?;
    let m = re.captures(css).ok_or_else(|| selector.to_string())?;
    Ok(VAR
        .captures_iter(&m[1])
        .map(|v| (v[1].to_string(), v[2].to_string()))
        .collect())
}

/// The highlight colours of one theme. Input: the CSS and a theme class.
/// Output: (label, colour, ground) for the code text and each `.hljs-*` rule.
fn code_pairs(css: &str, theme: &str) -> Result<Vec<(String, String, String)>, String> {
    let t = regex::escape(theme);
    let bg_re = Regex::new(&format!(
        r"\.{t} \.hljs \{{\s*background: (#[0-9A-Fa-f]{{6}});\s*color: (#[0-9A-Fa-f]{{6}});"
    ))
    .map_err(|e| e.to_string())?;
    let bg = bg_re.captures(css).ok_or_else(|| theme.to_string())?;
    let ground = bg[1].to_string();
    let mut out = vec![("code text".to_string(), bg[2].to_string(), ground.clone())];
    let rule = Regex::new(&format!(
        r"((?:\s*\.{t} \.hljs-[\w-]+,?)+)\s*\{{\s*color: (#[0-9A-Fa-f]{{6}});"
    ))
    .map_err(|e| e.to_string())?;
    for m in rule.captures_iter(css) {
        let last = split_ws(&m[1]).last().unwrap_or_default().trim_matches(',');
        let name = last.strip_prefix(".hljs-").unwrap_or(last);
        out.push((format!("code {name}"), m[2].to_string(), ground.clone()));
    }
    Ok(out)
}

/// Checks both themes. Input: the repo root (default "."). Output: every pair
/// on stdout; exit 1 when any pair is under 4.5:1.
pub fn main(args: &[String]) -> Result<u8, String> {
    let root = Path::new(args.first().map_or(".", String::as_str));
    let css = read(&root.join("website/assets/rust-dark.css"))?;
    let (mut low, mut rows) = (0, 0);
    for (name, theme) in [("dark", "rust-dark"), ("light", "rust")] {
        let v = block_vars(&css, &format!(".{theme}"))?;
        let var = |k: &str| {
            v.get(k)
                .cloned()
                .ok_or_else(|| format!("KeyError: {}", repr(k)))
        };
        let mut pairs = Vec::new();
        for (fg, grounds) in TEXT_ON {
            for g in grounds {
                pairs.push((
                    fg.to_string(),
                    var(fg)?,
                    format!("{g} {}", var(g)?),
                    var(g)?,
                ));
            }
        }
        for (n, c, g) in code_pairs(&css, theme)? {
            pairs.push((n, c, format!("code {g}"), g));
        }
        for (label, fg, at, ground) in pairs {
            let r = ratio(&fg, &ground)?;
            rows += 1;
            let is_low = r < MIN;
            low += usize::from(is_low);
            println!(
                "| {name} | {label} | {fg} | {at} | {r:.2} |{}",
                if is_low { " LOW" } else { "" }
            );
        }
    }
    if rows <= 40 {
        return Err(rows.to_string());
    }
    if low > 0 {
        println!("low {low}");
        return Ok(1);
    }
    println!("contrast ok {rows}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSS: &str = ".rust-dark {\n    --fg: #EEEEEE;\n    --bg: #111111;\n}\n.rust-dark .hljs {\n    background: #222222;\n    color: #DDDDDD;\n}\n.rust-dark .hljs-keyword,\n.rust-dark .hljs-built_in {\n    color: #FF8800;\n}\n";

    #[test]
    fn ratios_match_python() {
        assert_eq!(
            format!("{:.2}", ratio("#EEEEEE", "#111111").unwrap()),
            "16.28"
        );
        assert_eq!(
            format!("{:.2}", ratio("#2A7058", "#F3ECE6").unwrap()),
            "5.05"
        );
        assert_eq!(
            format!("{:.2}", ratio("#000000", "#FFFFFF").unwrap()),
            "21.00"
        );
        assert!((lum("#7A2848").unwrap() - 0.06123038282802455).abs() < 1e-15);
        assert!(lum("#12").is_err());
    }

    #[test]
    fn css_parsing_matches_python() {
        let v = block_vars(CSS, ".rust-dark").unwrap();
        assert_eq!(
            (v["--fg"].as_str(), v["--bg"].as_str(), v.len()),
            ("#EEEEEE", "#111111", 2)
        );
        let pairs = code_pairs(CSS, "rust-dark").unwrap();
        let shown: Vec<String> = pairs
            .iter()
            .map(|(n, c, g)| format!("{n} {c} {g} {:.2}", ratio(c, g).unwrap()))
            .collect();
        assert_eq!(
            shown,
            vec![
                "code text #DDDDDD #222222 11.71",
                "code built_in #FF8800 #222222 6.65"
            ]
        );
        assert!(code_pairs(CSS, "rust").is_err());
        assert!(block_vars(CSS, ".rust").is_err());
    }

    #[test]
    fn site_css_passes() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        assert_eq!(main(&[root.to_string()]).unwrap(), 0);
    }
}
