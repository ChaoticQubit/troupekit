use crate::built::Held;
use crate::error::KitError;
use crate::graph::BuiltGraph;
use serde_json::Value;
use troupekit_core::ids::RunId;
use troupekit_core::store::{Checkpoint, ForkLink};
use troupekit_graph::GraphRun;

impl BuiltGraph {
    /// Returns every kept checkpoint of run `run_id`, lowest step first:
    /// step 0 is the run as started, each later one the run after a step.
    /// Returns `Config` for a run this graph's storage does not hold or
    /// another workflow started.
    pub async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, KitError> {
        let (store, owner) = self.kept_in();
        let history = store.history(run_id).await?;
        let Some(first) = history.first() else {
            return Err(KitError::config(
                owner,
                format!("no checkpoint for run {run_id}"),
            ));
        };
        self.own_checkpoint(first)?;
        assert!(
            history.windows(2).all(|w| w[0].step < w[1].step),
            "history is in step order"
        );
        Ok(history)
    }

    /// Forks run `run_id` at its kept step `step` into a new queued run and
    /// returns its id; `resume` runs it. The original never changes.
    /// Returns `Config` for a missing run or step.
    pub async fn fork(&self, run_id: RunId, step: u64) -> Result<RunId, KitError> {
        let history = self.history(run_id).await?;
        let Some(cp) = history.iter().find(|cp| cp.step == step) else {
            let (_, owner) = self.kept_in();
            return Err(KitError::config(
                owner,
                format!("run {run_id} has no kept step {step}"),
            ));
        };
        self.fork_at(cp).await
    }

    /// Returns the runs forked from run `run_id`, by `fork` or
    /// `replay_from`, as links to their parent step. Children of children
    /// are not listed. An unknown run has none; a run another workflow
    /// started returns `Config`.
    pub async fn forks(&self, run_id: RunId) -> Result<Vec<ForkLink>, KitError> {
        let (store, _) = self.kept_in();
        if let Some(cp) = store.latest(run_id).await? {
            self.own_checkpoint(&cp)?;
        }
        Ok(store.forks(run_id).await?)
    }

    /// Checks that checkpoint `cp` holds a run this workflow started, as
    /// `resume` and `fork` do, so one graph never reads another's state on
    /// a shared store. Returns `Config` naming the other run otherwise.
    fn own_checkpoint(&self, cp: &Checkpoint) -> Result<(), KitError> {
        let run = GraphRun::from_checkpoint(cp)?;
        if run.workflow() != self.workflow() {
            let (_, owner) = self.kept_in();
            return Err(KitError::config(
                owner,
                format!("run {} was started by a different workflow", cp.run_id),
            ));
        }
        assert_eq!(run.run_id(), cp.run_id, "a checkpoint restores its own run");
        Ok(())
    }

    /// Sets the output of node `node` of paused or unfinished run `run_id`
    /// to `value` (text for a step or agent) and keeps it as one step;
    /// `resume` continues from it. A finished run is forked first.
    /// Returns the graph error for a refused edit, or `Config` while any
    /// graph built in this process, another process or a host worker on
    /// this storage's job queue steps or edits the run.
    pub async fn update_state(
        &self,
        run_id: RunId,
        node: &str,
        value: Value,
    ) -> Result<(), KitError> {
        let (busy, claim) = self.hold_for_edit(run_id)?;
        let held = self.hold(run_id).await?;
        let keeper = held.as_ref().map(Held::keeper);
        let edited = async {
            let mut run = self.load(run_id).await?;
            let before = run.steps();
            run.update_state(node, value, Some(node))?;
            assert_eq!(run.steps(), before + 1, "an edit is one step");
            self.keep_held(&run, keeper.as_ref()).await
        }
        .await;
        let released = match held {
            Some(held) => held.release().await,
            None => Ok(()),
        };
        drop(busy);
        drop(claim);
        edited?;
        released.map_err(|e| KitError::in_run(run_id, e.into()))
    }

    /// Forks run `run_id` at the last checkpoint before node `node` first
    /// ran, so the new run runs `node` again, and returns its id; `resume`
    /// runs it. Returns `Config` when `node` never ran or ran first.
    pub async fn replay_from(&self, run_id: RunId, node: &str) -> Result<RunId, KitError> {
        let history = self.history(run_id).await?;
        let Some(cp) = GraphRun::checkpoint_before(&history, node) else {
            let (_, owner) = self.kept_in();
            return Err(KitError::config(
                owner,
                format!("run {run_id} has no checkpoint before node `{node}` ran"),
            ));
        };
        self.fork_at(cp).await
    }

    /// Starts a fork of checkpoint `cp`, checks it runs this workflow,
    /// keeps it as its step 0 and links it to its parent. Returns the
    /// child id, or `Config` for a run another workflow started.
    async fn fork_at(&self, cp: &Checkpoint) -> Result<RunId, KitError> {
        let (store, owner) = self.kept_in();
        let child = GraphRun::fork(cp)?;
        if child.workflow() != self.workflow() {
            return Err(KitError::config(
                owner,
                format!("run {} was started by a different workflow", cp.run_id),
            ));
        }
        assert_eq!(
            child.parent(),
            Some((cp.run_id, cp.step)),
            "a fork links to its source"
        );
        assert_eq!(child.steps(), 0, "a fork starts at step 0");
        self.keep(&child).await?;
        let _kept = store
            .link_fork(ForkLink::new(child.run_id(), cp.run_id, cp.step))
            .await?;
        Ok(child.run_id())
    }
}
