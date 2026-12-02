use super::Agent;
use crate::built::{BuiltAgent, Input};
use crate::error::KitError;
use troupekit_core::ids::RunId;

impl Agent {
    /// Builds the agent and starts a run on `input` with no model call.
    ///
    /// Returns the built agent and the run id to store for
    /// [`BuiltAgent::resume`](crate::BuiltAgent::resume) or
    /// [`BuiltAgent::resume_for`](crate::BuiltAgent::resume_for).
    ///
    /// # Errors
    ///
    /// Fails as [`build`](Self::build) does, then as
    /// [`BuiltAgent::start`](crate::BuiltAgent::start).
    pub async fn start(self, input: impl Into<Input>) -> Result<(BuiltAgent, RunId), KitError> {
        let built = self.build().await?;
        let run_id = built.start(input).await?;
        Ok((built, run_id))
    }
}
