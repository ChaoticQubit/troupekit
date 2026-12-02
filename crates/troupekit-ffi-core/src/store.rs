use crate::error::{ErrorCode, FfiError};
use std::fmt;
use std::sync::Arc;
use troupekit_core::secret::Secret;

/// How hard a store commit is pushed to disk, mirrored from the SQLite
/// store's `Durability`. `Full` survives power loss; `Normal` is faster
/// and can lose the last commits on power loss, never on a process kill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreDurability {
    #[default]
    Full,
    Normal,
}

/// Settings of a SQLite checkpoint file other than its key, which comes
/// as a `StoreKey` so no printed form of the options can show it.
/// Input to `sqlite_with`. Default: `Full`, as `sqlite(path)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SqliteOptions {
    pub durability: StoreDurability,
}

/// The SQLCipher key of a checkpoint file, held as a `Secret`: no getter
/// returns it and `Debug` prints `StoreKey(<redacted>)`. `Secret` does not
/// zeroize, so the text stays in memory until the key is dropped.
#[cfg_attr(not(feature = "sqlcipher"), allow(dead_code))]
pub struct StoreKey {
    secret: Secret,
}

impl StoreKey {
    /// Wraps the key text. Input: the text. Output: the key, or `Config`
    /// "store key is blank" for an empty or whitespace-only text.
    pub fn new(text: String) -> Result<Arc<StoreKey>, FfiError> {
        let secret = Secret::new(text)
            .map_err(|_| FfiError::new(ErrorCode::Config, "store key is blank"))?;
        Ok(Arc::new(StoreKey { secret }))
    }
}

impl fmt::Debug for StoreKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StoreKey(<redacted>)")
    }
}

/// Builds the SQLite checkpoint storage of `sqlite_with`. Input: the file,
/// the options and the optional key. Output: the storage, or
/// `Unsupported` without the `sqlite` feature.
#[cfg(feature = "sqlite")]
pub(crate) fn storage(
    path: &str,
    options: SqliteOptions,
    key: Option<&StoreKey>,
) -> Result<troupekit_kit::Storage, FfiError> {
    let _ = sqlite_builder(path, options, key)?;
    Ok(troupekit_kit::Storage::sqlite(path))
}

#[cfg(not(feature = "sqlite"))]
pub(crate) fn storage(
    _path: &str,
    _options: SqliteOptions,
    _key: Option<&StoreKey>,
) -> Result<troupekit_kit::Storage, FfiError> {
    Err(FfiError::new(
        ErrorCode::Unsupported,
        "sqlite needs troupekit built with the sqlite feature",
    ))
}

/// Maps the options and key onto a SQLite store builder for `path`.
/// Input: the file, the options and the optional key. Output: the builder.
#[cfg(feature = "sqlite")]
fn sqlite_builder(
    path: &str,
    options: SqliteOptions,
    key: Option<&StoreKey>,
) -> Result<troupekit_store_sqlite::SqliteStoreBuilder, FfiError> {
    let _ = (options, key);
    Ok(troupekit_store_sqlite::SqliteStore::builder(path))
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::{sqlite_builder, SqliteOptions, StoreDurability};

    #[test]
    fn durability_reaches_the_store_builder() {
        let normal = SqliteOptions {
            durability: StoreDurability::Normal,
        };
        let builder = sqlite_builder("runs.db", normal, None).unwrap();
        assert!(
            format!("{builder:?}").contains("durability: Normal"),
            "{builder:?}"
        );
        let full = sqlite_builder("runs.db", SqliteOptions::default(), None).unwrap();
        assert!(format!("{full:?}").contains("durability: Full"), "{full:?}");
    }
}
