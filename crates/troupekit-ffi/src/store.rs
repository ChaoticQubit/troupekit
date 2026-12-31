use crate::error::TroupekitError;
use std::sync::Arc;
use troupekit_ffi_core as neutral;

/// How hard a store commit is pushed to disk, mirrored from
/// `StoreDurability`. `Full` survives power loss; `Normal` is faster and
/// can lose the last commits on power loss, never on a process kill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Enum)]
pub enum StoreDurability {
    #[default]
    Full,
    Normal,
}

/// Settings of a SQLite checkpoint file, mirrored from `SqliteOptions`.
/// The key is not a field: the generated Swift and Kotlin types print
/// every field, so the key travels as a `StoreKey`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct SqliteOptions {
    pub durability: StoreDurability,
}

impl From<SqliteOptions> for neutral::SqliteOptions {
    fn from(value: SqliteOptions) -> Self {
        let durability = match value.durability {
            StoreDurability::Full => neutral::StoreDurability::Full,
            StoreDurability::Normal => neutral::StoreDurability::Normal,
        };
        neutral::SqliteOptions { durability }
    }
}

/// The SQLCipher key of a checkpoint file. Wraps the neutral `StoreKey`:
/// built from text, no getter, `Debug` redacted.
#[derive(Debug, uniffi::Object)]
pub struct StoreKey(pub(crate) Arc<neutral::StoreKey>);

#[uniffi::export]
impl StoreKey {
    #[uniffi::constructor]
    pub fn new(text: String) -> Result<Arc<Self>, TroupekitError> {
        Ok(Arc::new(StoreKey(neutral::StoreKey::new(text)?)))
    }
}
