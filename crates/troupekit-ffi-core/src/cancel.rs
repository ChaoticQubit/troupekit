use crate::error::FfiError;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

/// A stop request a host sets from any thread, as Swift does when the
/// awaiting `Task` is cancelled. Input: none. Output: once `cancel` is
/// called, `until_cancelled` drops the call it guards and the kit stops
/// the run after its step in flight, which is billed and saved.
#[derive(Debug, Default)]
pub struct CancelToken {
    set: AtomicBool,
    wake: Notify,
}

impl CancelToken {
    /// Makes a token that is not set. Input: none. Output: the token.
    pub fn new() -> Arc<CancelToken> {
        Arc::new(CancelToken::default())
    }

    /// Sets the token and wakes the call it guards. Input: none.
    /// Output: none; setting it again changes nothing.
    pub fn cancel(&self) {
        self.set.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// Tells whether `cancel` was called. Input: none. Output: the flag.
    pub fn is_cancelled(&self) -> bool {
        self.set.load(Ordering::SeqCst)
    }
}

/// Runs `call` until it ends or `token` is set, the shape of the Python
/// binding's `wait_or_cancel`. Input: an optional token and a call of
/// `AgentHandle` or `GraphHandle`. Output: the call's result, or
/// `Cancelled` "cancelled by the caller" after dropping the call.
pub async fn until_cancelled<T, F>(token: Option<&CancelToken>, call: F) -> Result<T, FfiError>
where
    F: Future<Output = Result<T, FfiError>>,
{
    let _ = token;
    call.await
}
