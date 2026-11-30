//! `cargo xtask changed-crates [base]`: prints `-p <crate> ` for every crate
//! under crates/ changed since the merge base with `base` (default main),
//! counting untracked files. Exits 3 when no crate changed.

use std::path::Path;

use super::{capture, code, fail, git};

/// Runs the command. Input: the optional base ref. Output: the exit code.
pub fn main(args: &[String]) -> Result<u8, String> {
    let base = args.first().map_or("main", String::as_str);
    code(changed(Path::new("."), base).map(|flags| print!("{flags}")))
}

/// The cargo package flags for crates changed since `base`. Input: the
/// repository directory and the base ref. Output: "-p a -p b ", or exit 3.
fn changed(dir: &Path, base: &str) -> Result<String, u8> {
    let from = capture(&mut git(dir, &["merge-base", base, "HEAD"]))?;
    let diff = capture(&mut git(
        dir,
        &["diff", "--name-only", &from, "--", "crates"],
    ))?;
    let new = capture(&mut git(
        dir,
        &["ls-files", "--others", "--exclude-standard", "--", "crates"],
    ))?;
    let crates = crate_names(diff.lines().chain(new.lines()));
    if crates.is_empty() {
        return Err(fail(3, &format!("no crate changed since {base}")));
    }
    Ok(crates.iter().map(|c| format!("-p {c} ")).collect())
}

/// The sorted, unique second path parts, like `cut -d/ -f2 | sort -u`.
/// Input: paths under crates/. Output: the crate folder names.
fn crate_names<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = paths
        .filter(|p| !p.is_empty())
        .map(|p| p.split('/').nth(1).unwrap_or(p).to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_names_are_unique_and_sorted() {
        let paths = [
            "crates/troupekit-kit/src/lib.rs",
            "crates/troupekit-core/src/a.rs",
            "crates/troupekit-kit/Cargo.toml",
            "",
        ];
        assert_eq!(
            crate_names(paths.into_iter()),
            ["troupekit-core", "troupekit-kit"]
        );
    }
}
