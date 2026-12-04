/// Every failure of an on-device model, its cache and its catalog.
///
/// Messages name the cause and never hold prompt or reply text.
/// [`LocalChat`](crate::LocalChat) reports these as
/// `ProviderErrorKind::Server` with this text.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum LocalError {
    /// The model file or its settings were refused at load.
    #[error("local model load failed: {0}")]
    Load(String),
    /// Text or token ids were refused by the tokenizer or a size limit.
    #[error("local tokenize failed: {0}")]
    Tokenize(String),
    /// Sampling settings were refused or a decode failed.
    #[error("local decode failed: {0}")]
    Decode(String),
    /// The prompt or the run needs `needed` tokens, above the context
    /// `limit`.
    #[error("local context full: {needed} tokens needed, limit {limit}")]
    ContextFull { needed: usize, limit: usize },
    /// A grammar or JSON Schema was refused.
    #[error("local grammar refused: {0}")]
    Grammar(String),
    /// The model does not support the named operation.
    #[error("local model does not support {0}")]
    Unsupported(&'static str),
    /// The model cache failed: a path, a download or a checksum.
    #[error("local model cache: {0}")]
    Cache(String),
    /// The model catalog or one of its rows was refused.
    #[error("local model catalog: {0}")]
    Catalog(String),
}
