use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Resolves the store file an example opens.
/// `TROUPEKIT_DB` wins; otherwise `<home>/.troupekit/<name>` with the folder
/// created owner-only, so no other local user can pre-create or read it.
pub fn store_path(
    env_db: Option<OsString>,
    home: Option<OsString>,
    name: &str,
) -> Result<PathBuf, String> {
    if let Some(p) = env_db {
        return Ok(PathBuf::from(p));
    }
    let home = home
        .filter(|h| !h.is_empty())
        .ok_or("set TROUPEKIT_DB or HOME so the example has a private store file")?;
    let dir = Path::new(&home).join(".troupekit");
    create_private(&dir).map_err(|e| format!("cannot prepare {}: {e}", dir.display()))?;
    Ok(dir.join(name))
}

#[cfg(unix)]
fn create_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = std::fs::metadata(dir)?;
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_private(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_path_wins() {
        let p = store_path(Some("/x/y.db".into()), None, "a.db").unwrap();
        assert_eq!(p, PathBuf::from("/x/y.db"));
    }

    #[test]
    fn default_is_under_home_not_shared_temp() {
        let home = tempfile::tempdir().unwrap();
        let p = store_path(None, Some(home.path().into()), "a.db").unwrap();
        assert_eq!(p, home.path().join(".troupekit").join("a.db"));
    }

    #[cfg(unix)]
    #[test]
    fn folder_is_owner_only_even_when_it_pre_exists_open() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".troupekit");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        store_path(None, Some(home.path().into()), "a.db").unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }

    #[test]
    fn no_home_is_an_error() {
        assert!(store_path(None, None, "a.db").is_err());
        assert!(store_path(None, Some("".into()), "a.db").is_err());
    }
}
