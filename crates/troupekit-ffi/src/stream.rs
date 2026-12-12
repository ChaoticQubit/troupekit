use crate::error::TroupekitError;
use crate::host::{EventListener, ListenerBridge};
use crate::records::{Event, RunResult};
use std::sync::Arc;
use troupekit_ffi_core as neutral;

/// The events of one run, pulled with `next` or pushed to a listener.
/// Wraps the neutral `RunStream`; every method forwards unchanged.
/// Created by `AgentHandle::stream` and `GraphHandle::stream`.
#[derive(Debug, uniffi::Object)]
pub struct RunStream(pub(crate) Arc<neutral::RunStream>);

#[uniffi::export]
impl RunStream {
    /// Waits for the next event of the run; `None` once the run is over.
    ///
    /// This raw export ignores task and coroutine cancellation: a cancelled
    /// caller stops waiting but the run is not cancelled by that. The run
    /// ends when its work completes, when the stream is dropped, or when
    /// `cancel()` is called. It is
    /// exported as `nextIgnoringCancel()` in Swift and Kotlin. Call the
    /// cancel-aware wrapper instead: Swift `RunStream.next()`, Kotlin
    /// `dev.troupekit.next` (import it).
    ///
    /// # Errors
    ///
    /// The errors of the neutral `RunStream.next`, as a
    /// `TroupekitError` failure with the code as a number.
    pub async fn next(&self) -> Result<Option<Event>, TroupekitError> {
        Ok(self.0.next().await?.map(Into::into))
    }

    /// Sends every remaining event to `listener` instead of `next`.
    ///
    /// # Errors
    ///
    /// The errors of the neutral `RunStream.set_listener`, as a
    /// `TroupekitError` failure with the code as a number.
    pub fn set_listener(&self, listener: Arc<dyn EventListener>) -> Result<(), TroupekitError> {
        Ok(self.0.set_listener(Arc::new(ListenerBridge(listener)))?)
    }

    /// Stops the run at its next await point, which may be inside a model
    /// call. The last saved checkpoint stays, so the run can be resumed by
    /// id. Calling it twice, or after the end, does nothing.
    pub fn cancel(&self) {
        self.0.cancel()
    }

    /// Returns the run id text, known before the first event.
    /// Store it to resume the run after the app restarts.
    pub fn run_id(&self) -> String {
        self.0.run_id()
    }

    /// Returns how many text deltas were dropped because the buffer
    /// was full. The final text in `result` is complete
    /// either way.
    pub fn dropped_deltas(&self) -> u64 {
        self.0.dropped_deltas()
    }

    /// Waits for the run to end and returns its result, once.
    ///
    /// This raw export ignores task and coroutine cancellation: a cancelled
    /// caller stops waiting but the run is not cancelled by that. The run
    /// ends when its work completes, when the stream is dropped, or when
    /// `cancel()` is called. It is
    /// exported as `resultIgnoringCancel()` in Swift and Kotlin. Call the
    /// cancel-aware wrapper instead: Swift `RunStream.result()`, Kotlin
    /// `dev.troupekit.result` (import it).
    ///
    /// # Errors
    ///
    /// The errors of the neutral `RunStream.result`, as a
    /// `TroupekitError` failure with the code as a number.
    pub async fn result(&self) -> Result<RunResult, TroupekitError> {
        Ok(self.0.result().await?.into())
    }
}
