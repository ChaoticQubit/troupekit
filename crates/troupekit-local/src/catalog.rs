use crate::error::LocalError;
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::OnceLock;

const BUILTIN: &str = include_str!("../catalog/local.toml");

const ID_MAX_BYTES: usize = 64;
const URL_MAX_BYTES: usize = 2_048;
const ROWS_MAX: usize = 256;

/// The device a catalog row targets, [`DeviceClass::Desktop`] by default;
/// [`LocalCatalog::pick`] filters by it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceClass {
    /// A phone.
    Phone,
    /// A single-board computer such as a Raspberry Pi.
    Pi,
    /// A desktop or laptop.
    #[default]
    Desktop,
}

/// One downloadable model: id, https URL, SHA-256, size in bytes,
/// resident RAM estimate, context, device class, licence, embedding
/// support and the recommended flag.
///
/// [`LocalSpec::new`] checks the required fields; the `with_*` setters
/// fill the rest.
///
/// # Examples
///
/// ```
/// use troupekit_local::{DeviceClass, LocalSpec};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let spec = LocalSpec::new(
///     "tiny-chat",
///     "https://example.com/tiny-chat.gguf",
///     &"0".repeat(64),
///     1_000_000,
/// )?
/// .with_class(DeviceClass::Pi)
/// .with_ram_bytes(1_500_000);
/// assert_eq!(spec.context(), 4_096);
/// # Ok(())
/// # }
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSpec {
    id: String,
    url: String,
    sha256: String,
    bytes: u64,
    ram_bytes: u64,
    context: usize,
    class: DeviceClass,
    licence: String,
    embeddings: bool,
    recommended: bool,
}

impl LocalSpec {
    /// Checks and creates a row from its id, download URL, SHA-256 and
    /// size in bytes; the RAM estimate starts at the file size.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::Catalog`] when the id is not 1 to 64 bytes of
    /// lowercase letters, digits, `-`, `_` and `.` without a leading dot,
    /// when the URL is not an `https://` URL of at most 2 048 bytes with no
    /// control character or space, when `sha256` is not 64 lowercase hex
    /// characters, or when `bytes` is 0.
    pub fn new(id: &str, url: &str, sha256: &str, bytes: u64) -> Result<Self, LocalError> {
        let id_ok = !id.is_empty()
            && id.len() <= ID_MAX_BYTES
            && !id.starts_with('.')
            && id.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            });
        if !id_ok {
            return Err(LocalError::Catalog(format!(
                "model id {id:?} is not a valid id"
            )));
        }
        let url_ok = url.len() <= URL_MAX_BYTES
            && url.len() > "https://".len()
            && url.starts_with("https://")
            && !url.bytes().any(|b| b.is_ascii_control() || b == b' ');
        if !url_ok {
            return Err(LocalError::Catalog(format!(
                "model {id}: url must be an https URL"
            )));
        }
        let hash_ok = sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !hash_ok {
            return Err(LocalError::Catalog(format!(
                "model {id}: sha256 must be 64 lowercase hex characters"
            )));
        }
        if bytes == 0 {
            return Err(LocalError::Catalog(format!(
                "model {id}: bytes must be above 0"
            )));
        }
        Ok(Self {
            id: id.to_string(),
            url: url.to_string(),
            sha256: sha256.to_string(),
            bytes,
            ram_bytes: bytes,
            context: 4_096,
            class: DeviceClass::default(),
            licence: String::new(),
            embeddings: false,
            recommended: false,
        })
    }

    /// Sets the resident memory estimate at the default context, the file
    /// size by default; [`LocalCatalog::pick`] compares it with the app's
    /// RAM budget.
    pub fn with_ram_bytes(mut self, ram_bytes: u64) -> Self {
        self.ram_bytes = ram_bytes;
        self
    }

    /// Sets the context length the row is meant to run with, 4 096 by
    /// default.
    ///
    /// Informational only; the loader's own settings set the real context.
    pub fn with_context(mut self, context: usize) -> Self {
        self.context = context;
        self
    }

    /// Sets the device class, [`DeviceClass::Desktop`] by default;
    /// [`LocalCatalog::pick`] only returns rows of the asked class.
    pub fn with_class(mut self, class: DeviceClass) -> Self {
        self.class = class;
        self
    }

    /// Sets the licence name, such as `apache-2.0`; empty by default.
    pub fn with_licence(mut self, licence: impl Into<String>) -> Self {
        self.licence = licence.into();
        self
    }

    /// Marks the model as able to embed, false by default.
    ///
    /// With the `llama` feature, load it with embeddings turned on in
    /// `LlamaSettings` to use it.
    pub fn with_embeddings(mut self, embeddings: bool) -> Self {
        self.embeddings = embeddings;
        self
    }

    /// Marks the row as the recommended one for its class, false by
    /// default; [`LocalCatalog::new`] allows at most one per class.
    pub fn with_recommended(mut self, recommended: bool) -> Self {
        self.recommended = recommended;
        self
    }

    /// Returns the model id, also the stem of its cache file name.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the https download URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns the expected SHA-256 as 64 lowercase hex characters.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Returns the exact file size in bytes, always above 0.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Returns the resident memory estimate in bytes, the file size by
    /// default.
    pub fn ram_bytes(&self) -> u64 {
        self.ram_bytes
    }

    /// Returns the intended context length, 4 096 by default.
    pub fn context(&self) -> usize {
        self.context
    }

    /// Returns the device class, [`DeviceClass::Desktop`] by default.
    pub fn class(&self) -> DeviceClass {
        self.class
    }

    /// Returns the licence name, empty by default.
    pub fn licence(&self) -> &str {
        &self.licence
    }

    /// Returns whether the model can embed, false by default.
    pub fn embeddings(&self) -> bool {
        self.embeddings
    }

    /// Returns whether the row is recommended for its class, false by
    /// default.
    pub fn recommended(&self) -> bool {
        self.recommended
    }
}

/// A checked list of downloadable models: unique ids, at most one
/// recommended row per class, at most 256 rows.
///
/// [`get`](LocalCatalog::get) finds a row and [`pick`](LocalCatalog::pick)
/// chooses one for a device class and RAM budget.
///
/// # Examples
///
/// ```
/// use troupekit_local::{DeviceClass, LocalCatalog};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let catalog = LocalCatalog::load(&format!(
///     r#"
///     [[model]]
///     id = "tiny-chat"
///     url = "https://example.com/tiny-chat.gguf"
///     sha256 = "{}"
///     bytes = 1000000
///     class = "pi"
///     recommended = true
///     "#,
///     "0".repeat(64)
/// ))?;
/// let row = catalog.pick(DeviceClass::Pi, 2_000_000).expect("the row fits");
/// assert_eq!(row.id(), "tiny-chat");
/// assert!(catalog.pick(DeviceClass::Pi, 1_000).is_none());
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCatalog {
    rows: Vec<LocalSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    model: Vec<Row>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    id: String,
    url: String,
    sha256: String,
    bytes: u64,
    ram_bytes: Option<u64>,
    context: Option<usize>,
    class: Option<DeviceClass>,
    licence: Option<String>,
    embeddings: Option<bool>,
    recommended: Option<bool>,
}

impl LocalCatalog {
    /// The largest catalog text [`load`](LocalCatalog::load) accepts, in
    /// bytes: 64 KiB.
    pub const MAX_BYTES: usize = 64 * 1024;

    /// Parses catalog TOML: `[[model]]` tables with `id`, `url`, `sha256`,
    /// `bytes` and optional `ram_bytes`, `context`, `class`, `licence`,
    /// `embeddings` and `recommended`.
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::Catalog`] when the text is above
    /// [`MAX_BYTES`](LocalCatalog::MAX_BYTES), is not valid TOML of this
    /// shape (unknown keys are refused), holds a row [`LocalSpec::new`]
    /// refuses, or breaks a [`LocalCatalog::new`] rule.
    pub fn load(text: &str) -> Result<Self, LocalError> {
        if text.len() > Self::MAX_BYTES {
            return Err(LocalError::Catalog(format!(
                "catalog is {} bytes, limit {}",
                text.len(),
                Self::MAX_BYTES
            )));
        }
        let file: File =
            toml::from_str(text).map_err(|e| LocalError::Catalog(e.message().to_string()))?;
        let rows = file
            .model
            .into_iter()
            .map(|r| {
                let mut spec = LocalSpec::new(&r.id, &r.url, &r.sha256, r.bytes)?;
                if let Some(v) = r.ram_bytes {
                    spec = spec.with_ram_bytes(v);
                }
                if let Some(v) = r.context {
                    spec = spec.with_context(v);
                }
                if let Some(v) = r.class {
                    spec = spec.with_class(v);
                }
                if let Some(v) = r.licence {
                    spec = spec.with_licence(v);
                }
                Ok(spec
                    .with_embeddings(r.embeddings.unwrap_or(false))
                    .with_recommended(r.recommended.unwrap_or(false)))
            })
            .collect::<Result<Vec<_>, LocalError>>()?;
        Self::new(rows)
    }

    /// Returns the catalog shipped with the crate (`catalog/local.toml`),
    /// parsed once.
    ///
    /// # Panics
    ///
    /// Panics only if the shipped file is invalid, which a test guards.
    pub fn builtin() -> &'static LocalCatalog {
        static CATALOG: OnceLock<LocalCatalog> = OnceLock::new();
        CATALOG
            .get_or_init(|| Self::load(BUILTIN).expect("the shipped catalog/local.toml is valid"))
    }

    /// Creates a catalog from rows built by [`LocalSpec::new`].
    ///
    /// # Errors
    ///
    /// Returns [`LocalError::Catalog`] for more than 256 rows, an id that
    /// appears twice, or two recommended rows of one device class.
    pub fn new(rows: Vec<LocalSpec>) -> Result<Self, LocalError> {
        if rows.len() > ROWS_MAX {
            return Err(LocalError::Catalog(format!(
                "{} rows, limit {ROWS_MAX}",
                rows.len()
            )));
        }
        let mut ids = HashSet::new();
        let mut recommended = HashSet::new();
        for row in &rows {
            if !ids.insert(row.id.as_str()) {
                return Err(LocalError::Catalog(format!(
                    "model id {} appears twice",
                    row.id
                )));
            }
            if row.recommended && !recommended.insert(row.class) {
                return Err(LocalError::Catalog(format!(
                    "two recommended rows for class {:?}",
                    row.class
                )));
            }
        }
        Ok(Self { rows })
    }

    /// Finds a row by id, or `None` when no row has it.
    pub fn get(&self, id: &str) -> Option<&LocalSpec> {
        self.rows.iter().find(|r| r.id == id)
    }

    /// Returns every row in file order.
    pub fn rows(&self) -> &[LocalSpec] {
        &self.rows
    }

    /// Chooses a model for a device: the recommended row of `class` if its
    /// RAM estimate fits `ram_budget_bytes`, else the fitting row of that
    /// class with the largest estimate; `None` when no row fits.
    pub fn pick(&self, class: DeviceClass, ram_budget_bytes: u64) -> Option<&LocalSpec> {
        let fitting: Vec<&LocalSpec> = self
            .rows
            .iter()
            .filter(|r| r.class == class && r.ram_bytes <= ram_budget_bytes)
            .collect();
        fitting
            .iter()
            .find(|r| r.recommended)
            .or_else(|| fitting.iter().max_by_key(|r| (r.ram_bytes, r.bytes)))
            .copied()
    }
}
