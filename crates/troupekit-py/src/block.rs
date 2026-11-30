use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

/// How long one wait runs with the GIL released before it takes the GIL
/// back to check for a signal such as Ctrl-C. Fixed at 100 ms.
const SIGNAL_POLL: Duration = Duration::from_millis(100);

/// Wakes the thread that is blocked in `poll_for`.
/// Input: the thread to unpark. Output: none.
/// One per `poll_for` call.
struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark()
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark()
    }
}

/// Polls one neutral future on the calling thread for at most `slice`.
/// The neutral futures only await a tokio `JoinHandle` (decision P4), which
/// needs no executor of its own, so parking between polls is enough.
/// Output: the value, or `None` when `slice` ran out first.
fn poll_for<F: Future>(mut future: Pin<&mut F>, slice: Duration) -> Option<F::Output> {
    assert!(!slice.is_zero());
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut context = Context::from_waker(&waker);
    let deadline = Instant::now() + slice;
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return Some(value);
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::park_timeout(deadline - now);
    }
}

/// Runs one neutral call with the GIL released, then raises its error.
/// Every `SIGNAL_POLL` it checks for a signal; a raised one, such as
/// `KeyboardInterrupt`, drops the call, which cancels the run after its
/// step in flight. Output: the value, the signal's error or the
/// `TroupekitError` its `FfiError` becomes.
pub(crate) fn wait<T, F>(py: pyo3::Python<'_>, future: F) -> pyo3::PyResult<T>
where
    T: Send,
    F: Future<Output = Result<T, troupekit_ffi_core::FfiError>> + Send,
{
    let mut future = std::pin::pin!(future);
    loop {
        let polled = py.detach(|| poll_for(future.as_mut(), SIGNAL_POLL));
        if let Some(result) = polled {
            return result.map_err(|error| crate::error::raise(py, error));
        }
        py.check_signals()?;
    }
}
