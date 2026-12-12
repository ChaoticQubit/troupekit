use std::sync::Arc;
use troupekit_ffi_core as neutral;

/// A stop request for one model-running call, set from any thread.
/// Wraps the neutral `CancelToken`; the Swift wrappers in
/// `Troupekit+Async.swift` set it when the awaiting `Task` is cancelled.
/// Kotlin passes none: its `dev.troupekit.next` and `result` wrappers call
/// `RunStream.cancel()` instead.
#[derive(Debug, uniffi::Object)]
pub struct CancelToken(pub(crate) Arc<neutral::CancelToken>);

#[uniffi::export]
impl CancelToken {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(CancelToken(neutral::CancelToken::new()))
    }

    pub fn cancel(&self) {
        self.0.cancel()
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }
}

/// Borrows the neutral token of an optional adapter token.
/// Input: the `cancel` argument of a model-running call. Output: the
/// token `neutral::until_cancelled` watches, or none.
pub(crate) fn neutral(cancel: &Option<Arc<CancelToken>>) -> Option<&neutral::CancelToken> {
    cancel.as_deref().map(|token| &*token.0)
}
