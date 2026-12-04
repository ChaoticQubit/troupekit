use super::Agent;
use crate::built::{Input, RunStream};
use crate::error::KitError;

impl Agent {
    /// Builds the agent and starts a streamed run on `input`, returning the
    /// stream once the run id is known.
    ///
    /// Keep a [`BuiltAgent`](crate::BuiltAgent) and call its
    /// [`stream`](crate::BuiltAgent::stream) instead to run many times.
    ///
    /// # Errors
    ///
    /// Fails as [`build`](Self::build) does, then as
    /// [`BuiltAgent::stream`](crate::BuiltAgent::stream).
    pub async fn stream(self, input: impl Into<Input>) -> Result<RunStream, KitError> {
        let built = self.build().await?;
        built.stream(input).await
    }
}
