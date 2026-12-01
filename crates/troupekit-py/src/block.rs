use pyo3::prelude::*;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// A stop flag that `troupekit.aio` hands to a blocking call it runs on a
/// thread and sets when the awaiting task is cancelled. Input: none.
/// Output: `set` asks the call to drop its run at the next signal check.
#[pyclass(frozen, name = "_Cancel", module = "troupekit")]
pub struct Cancel(Arc<AtomicBool>);

#[pymethods]
impl Cancel {
    #[new]
    fn new() -> Self {
        Cancel(Arc::new(AtomicBool::new(false)))
    }

    fn set(&self) {
        self.0.store(true, Ordering::SeqCst)
    }

    fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Copies the flag out of an optional `_Cancel`, so the wait can read it
/// with the GIL released. Input: the argument. Output: the shared flag.
pub(crate) fn flag(cancel: Option<PyRef<'_, Cancel>>) -> Option<Arc<AtomicBool>> {
    cancel.map(|cancel| cancel.0.clone())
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
    wait_or_cancel(py, future, None)
}

/// Runs one neutral call as `wait` does, and also drops it once `cancel`
/// is set, checked before the first poll and after every `SIGNAL_POLL`,
/// so the run stops after its step in flight, which is billed. Output: the
/// value, the signal's error, or `TroupekitError` with code `Cancelled`.
pub(crate) fn wait_or_cancel<T, F>(
    py: pyo3::Python<'_>,
    future: F,
    cancel: Option<Arc<AtomicBool>>,
) -> pyo3::PyResult<T>
where
    T: Send,
    F: Future<Output = Result<T, troupekit_ffi_core::FfiError>> + Send,
{
    let cancelled = || {
        cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    };
    let mut future = std::pin::pin!(future);
    loop {
        if cancelled() {
            let error = troupekit_ffi_core::FfiError::new(
                troupekit_ffi_core::ErrorCode::Cancelled,
                "cancelled by the caller",
            );
            return Err(crate::error::raise(py, error));
        }
        let polled = py.detach(|| poll_for(future.as_mut(), SIGNAL_POLL));
        if let Some(result) = polled {
            return result.map_err(|error| crate::error::raise(py, error));
        }
        py.check_signals()?;
    }
}
