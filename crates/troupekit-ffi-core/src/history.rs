use crate::agent::{AgentHandle, parse_run_id};
use crate::error::{ErrorCode, FfiError};
use crate::graph::GraphHandle;
use crate::records::{FfiCheckpoint, FfiForkLink, RunResult};
use crate::runtime::{check_input, spawn};
use troupekit_core::message::Message;
use troupekit_kit::Input;

impl AgentHandle {
    /// Returns every kept checkpoint of run `run_id`, oldest step first.
    /// Needs `sqlite`. Output: the checkpoints, or the error with its code.
    pub async fn history(&self, run_id: String) -> Result<Vec<FfiCheckpoint>, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let agent = self.agent.clone();
        let history =
            spawn(async move { agent.history(run_id).await.map_err(FfiError::from) }).await?;
        Ok(history.iter().map(FfiCheckpoint::from_core).collect())
    }

    /// Starts a new run from kept step `step` of run `run_id` and links it
    /// to the parent; the parent never changes. Needs `sqlite`.
    /// Output: the new run id text, to continue with `resume`.
    pub async fn fork(&self, run_id: String, step: u64) -> Result<String, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let agent = self.agent.clone();
        let child =
            spawn(async move { agent.fork(run_id, step).await.map_err(FfiError::from) }).await?;
        assert_ne!(child, run_id, "a fork is a new run");
        Ok(child.to_string())
    }

    /// Continues run `run_id` as a new linked run that keeps its first
    /// `message_index` messages, then `input` as one user message (none
    /// when empty), and runs it to the end. Needs `sqlite`.
    /// Output: the new run's result.
    pub async fn continue_from(
        &self,
        run_id: String,
        message_index: u64,
        input: String,
    ) -> Result<RunResult, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let index = usize::try_from(message_index).map_err(|_| {
            FfiError::new(
                ErrorCode::InvalidArgument,
                "message_index does not fit this platform",
            )
        })?;
        let input: Input = if input.is_empty() {
            Input::from(Vec::<Message>::new())
        } else {
            check_input("input", &input)?;
            Input::from(input)
        };
        let agent = self.agent.clone();
        let outcome = spawn(async move {
            agent
                .continue_from(run_id, index, input)
                .await
                .map_err(FfiError::from)
        })
        .await?;
        Ok(RunResult::from_outcome(&outcome))
    }
}

impl GraphHandle {
    /// Returns every kept checkpoint of graph run `run_id`, lowest step
    /// first. Output: the checkpoints, or `Config` for an unknown run.
    pub async fn history(&self, run_id: String) -> Result<Vec<FfiCheckpoint>, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let graph = self.graph.clone();
        let history =
            spawn(async move { graph.history(run_id).await.map_err(FfiError::from) }).await?;
        Ok(history.iter().map(FfiCheckpoint::from_core).collect())
    }

    /// Forks graph run `run_id` at its kept step `step` into a new queued
    /// run; the original never changes. Output: the new run id text, to
    /// run with `resume`.
    pub async fn fork(&self, run_id: String, step: u64) -> Result<String, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let graph = self.graph.clone();
        let child =
            spawn(async move { graph.fork(run_id, step).await.map_err(FfiError::from) }).await?;
        assert_ne!(child, run_id, "a fork is a new run");
        Ok(child.to_string())
    }

    /// Returns the runs forked from graph run `run_id`, by `fork` or
    /// `replay_from`; children of children are not listed.
    /// Output: the links, empty for an unknown run.
    pub async fn forks(&self, run_id: String) -> Result<Vec<FfiForkLink>, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        let graph = self.graph.clone();
        let links = spawn(async move { graph.forks(run_id).await.map_err(FfiError::from) }).await?;
        Ok(links.iter().map(FfiForkLink::from_core).collect())
    }

    /// Forks graph run `run_id` just before node `node` first ran, so the
    /// new run runs it again. Output: the new run id text.
    pub async fn replay_from(&self, run_id: String, node: String) -> Result<String, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        check_input("node id", &node)?;
        let graph = self.graph.clone();
        let child = spawn(async move {
            graph
                .replay_from(run_id, &node)
                .await
                .map_err(FfiError::from)
        })
        .await?;
        Ok(child.to_string())
    }

    /// Answers human node `node` of paused graph run `run_id` with the JSON
    /// `value_json` (`true` or `false` for an approval, a route label as a
    /// JSON string for a question) and continues the run.
    /// Output: the last node's output as JSON text, as `resume` gives.
    pub async fn answer(
        &self,
        run_id: String,
        node: String,
        value_json: String,
    ) -> Result<String, FfiError> {
        let run_id = parse_run_id(&run_id)?;
        check_input("node id", &node)?;
        let value = parse_json(&value_json)?;
        let graph = self.graph.clone();
        let output = spawn(async move {
            graph
                .answer(run_id, &node, value)
                .await
                .map_err(FfiError::from)
        })
        .await?;
        Ok(output.to_string())
    }

    /// Sets the output of node `node` of graph run `run_id` to the JSON
    /// `value_json` and keeps it as one step; `resume` continues from it.
    /// Output: nothing, or `InvalidArgument` for text that is not JSON.
    pub async fn update_state(
        &self,
        run_id: String,
        node: String,
        value_json: String,
    ) -> Result<(), FfiError> {
        let run_id = parse_run_id(&run_id)?;
        check_input("node id", &node)?;
        let value = parse_json(&value_json)?;
        let graph = self.graph.clone();
        spawn(async move {
            graph
                .update_state(run_id, &node, value)
                .await
                .map_err(FfiError::from)
        })
        .await
    }
}

/// Parses caller text `value_json` as JSON after the input checks.
/// Output: the value, or `InvalidArgument` that does not echo the text.
fn parse_json(value_json: &str) -> Result<serde_json::Value, FfiError> {
    check_input("value_json", value_json)?;
    serde_json::from_str(value_json)
        .map_err(|_| FfiError::new(ErrorCode::InvalidArgument, "value_json is not JSON"))
}
