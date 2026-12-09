//! Recursive directory listing on `std::fs`, in place of an external
//! walker crate.

use std::path::{Path, PathBuf};

/// Every regular file under `root`, depth first, each folder's entries in
/// file name order. Symbolic links are listed as neither files nor
/// folders, so they are never followed. A folder below `root` for which
/// `prune` returns true is skipped with everything in it.
/// Input: the root folder and the prune test. Output: the file paths, or
/// the first folder that could not be read.
pub fn files(root: &Path, prune: &dyn Fn(&Path) -> bool) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    visit(root, prune, &mut out)?;
    assert!(
        out.iter().all(|p| p.starts_with(root)),
        "every file is under the root"
    );
    Ok(out)
}

/// Lists `dir` into `out` in file name order, descending into each folder
/// where it sorts. Input: the folder, the prune test and the list so far.
/// Output: the first folder that could not be read.
fn visit(dir: &Path, prune: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries = std::fs::read_dir(dir)
        .and_then(|rd| rd.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if kind.is_dir() {
            if !prune(&path) {
                visit(&path, prune, out)?;
            }
        } else if kind.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_files_in_name_order_and_skips_pruned_folders() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path();
        for dir in ["b", "a/deep", "target/x"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "z.txt",
            "b/2.txt",
            "b/1.txt",
            "a/deep/f.rs",
            "target/x/skip.rs",
        ] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        let got = files(root, &|p| p.file_name().is_some_and(|n| n == "target")).unwrap();
        let want: Vec<PathBuf> = ["a/deep/f.rs", "b/1.txt", "b/2.txt", "z.txt"]
            .iter()
            .map(|f| root.join(f))
            .collect();
        assert_eq!(got, want);
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symbolic_links() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().join("root");
        let outside = work.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("file-link")).unwrap();
        assert_eq!(files(&root, &|_| false).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_missing_root_is_an_error() {
        let work = tempfile::tempdir().unwrap();
        assert!(files(&work.path().join("none"), &|_| false).is_err());
    }
}
