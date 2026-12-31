use serde::{Deserialize, Serialize};

/// Errors from core types and storage backends.
///
/// Covers bad input, optimistic-lock conflicts, vector dimension mismatches,
/// missing records, values above a store's size or depth caps (`TooLarge`,
/// never fixed by a retry) and backend failures; each variant carries its
/// detail.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CoreError {
    #[error("invalid message: {0}")]
    InvalidMessage(String),
    #[error("conflict: expected version {expected}, found {actual}")]
    Conflict { expected: u64, actual: u64 },
    #[error("vector dimension mismatch: expected {expected}, got {actual}")]
    DimensionMismatch { expected: usize, actual: usize },
    #[error("not found: {0}")]
    NotFound(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("too large: {0}")]
    TooLarge(String),
}

impl CoreError {
    /// Returns the fixed code of this error for trace records, which holds
    /// none of its text.
    #[doc(hidden)]
    pub fn code(&self) -> &'static str {
        match self {
            CoreError::InvalidMessage(_) => "invalid_message",
            CoreError::Conflict { .. } => "conflict",
            CoreError::DimensionMismatch { .. } => "dimension_mismatch",
            CoreError::NotFound(_) => "not_found",
            CoreError::Store(_) => "store",
            CoreError::TooLarge(_) => "too_large",
        }
    }
}

/// Kind of a failed model or provider call.
///
/// The kind alone decides whether a retry middleware may repeat the call;
/// see [`ProviderError::is_retryable`]. `Host`: a model supplied by a
/// binding host failed in its own callback; it is never retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderErrorKind {
    RateLimited,
    Auth,
    BadRequest,
    Server,
    Network,
    Stalled,
    Decode,
    Host,
}

impl ProviderErrorKind {
    /// Returns the fixed code of this kind for trace records.
    #[doc(hidden)]
    pub fn code(self) -> &'static str {
        match self {
            ProviderErrorKind::RateLimited => "rate_limited",
            ProviderErrorKind::Auth => "auth",
            ProviderErrorKind::BadRequest => "bad_request",
            ProviderErrorKind::Server => "server",
            ProviderErrorKind::Network => "network",
            ProviderErrorKind::Stalled => "stalled",
            ProviderErrorKind::Decode => "decode",
            ProviderErrorKind::Host => "host",
        }
    }
}

/// A failed provider call.
///
/// Holds its kind, a human-readable message and an optional server-sent
/// retry delay in milliseconds. Displays as `Kind: message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{kind:?}: {message}")]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

impl ProviderError {
    /// Builds an error of `kind` with a human-readable `message`.
    ///
    /// The retry delay starts empty; add one with
    /// [`with_retry_after`](ProviderError::with_retry_after).
    ///
    /// # Examples
    ///
    /// ```
    /// use troupekit_core::error::{ProviderError, ProviderErrorKind};
    ///
    /// let error = ProviderError::new(ProviderErrorKind::RateLimited, "slow down")
    ///     .with_retry_after(1500);
    /// assert!(error.is_retryable());
    /// assert_eq!(error.to_string(), "RateLimited: slow down");
    /// ```
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after_ms: None,
        }
    }

    /// Returns the error with its retry delay set to `ms` milliseconds, as
    /// sent by the provider, so it chains after
    /// [`new`](ProviderError::new).
    pub fn with_retry_after(mut self, ms: u64) -> Self {
        self.retry_after_ms = Some(ms);
        self
    }

    /// Reports whether the failure is transient.
    ///
    /// True for rate limits, server errors, network errors and stalls;
    /// false for auth, bad request, decode and host errors.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.kind,
            ProviderErrorKind::RateLimited
                | ProviderErrorKind::Server
                | ProviderErrorKind::Network
                | ProviderErrorKind::Stalled
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_kinds() {
        for k in [
            ProviderErrorKind::RateLimited,
            ProviderErrorKind::Server,
            ProviderErrorKind::Network,
            ProviderErrorKind::Stalled,
        ] {
            assert!(ProviderError::new(k, "x").is_retryable());
        }
        for k in [
            ProviderErrorKind::Auth,
            ProviderErrorKind::BadRequest,
            ProviderErrorKind::Decode,
            ProviderErrorKind::Host,
        ] {
            assert!(!ProviderError::new(k, "x").is_retryable());
        }
    }

    #[test]
    fn carries_retry_after() {
        let e =
            ProviderError::new(ProviderErrorKind::RateLimited, "slow down").with_retry_after(1500);
        assert_eq!(e.retry_after_ms, Some(1500));
        assert_eq!(e.to_string(), "RateLimited: slow down");
    }
}
