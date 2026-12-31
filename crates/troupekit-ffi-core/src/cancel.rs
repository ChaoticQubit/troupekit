use crate::error::{ErrorCode, FfiError};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;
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

    /// Sets the token and wakes every call it guards, also one whose wait
    /// was made but not yet polled. Input: none. Output: none; setting it
    /// again changes nothing.
    pub fn cancel(&self) {
        self.set.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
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
    let Some(token) = token else {
        return call.await;
    };
    let mut call = std::pin::pin!(call);
    let mut woken = std::pin::pin!(token.wake.notified());
    std::future::poll_fn(|cx| {
        loop {
            if token.is_cancelled() {
                return Poll::Ready(Err(FfiError::new(
                    ErrorCode::Cancelled,
                    "cancelled by the caller",
                )));
            }
            if let Poll::Ready(result) = call.as_mut().poll(cx) {
                return Poll::Ready(result);
            }
            match woken.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => woken.set(token.wake.notified()),
            }
        }
    })
    .await
}
