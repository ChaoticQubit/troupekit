use super::{
    BuiltAgent, Cancel, Claim, Held, Input, detached, kept_store, leased, note_retry, outcome,
    retry_left,
};
use crate::error::KitError;
use std::sync::Arc;
use std::time::{Duration, Instant};
use troupekit_agent::{AgentIo, AgentRun, RunState, StepOutcome};
use troupekit_core::ids::RunId;
use troupekit_core::store::CheckpointStore;

/// Most steps one `resume_for` call takes before it returns `Pending`,
/// whatever the budget. Bounds a window even when steps are instant.
/// Fixed at 10 000.
pub const MAX_STEPS_PER_WINDOW: u32 = 10_000;

/// Where a run stands after one `resume_for` window.
/// `Done` holds the answer as text; `Pending` means the budget or the
/// step bound ran out first, and the run resumes from its last save.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Progress {
    Done(String),
    Pending { run_id: RunId },
}

impl BuiltAgent {
    /// Starts a run on `input`: checks it, saves the first checkpoint and
    /// returns the run id, with no model call.
    ///
    /// Continue it with [`resume`](Self::resume) or
    /// [`resume_for`](Self::resume_for).
    ///
    /// # Errors
    ///
    /// - [`KitError::Config`] when the agent has in-memory checkpoints;
    ///   `start` needs [`Storage::custom`](crate::Storage::custom) or
    ///   `Storage::sqlite`.
    /// - [`KitError::Agent`] when the input cannot start a run, such as an
    ///   empty conversation.
    /// - [`KitError::Store`] when the first checkpoint cannot be saved.
    pub async fn start(&self, input: impl Into<Input>) -> Result<RunId, KitError> {
        let input = input.into();
        self.traced(None, self.start_untraced(input), |run_id| *run_id)
            .await
    }

    async fn start_untraced(&self, input: Input) -> Result<RunId, KitError> {
        let store = self.durable("start")?;
        let messages = self.messages(input).await?;
        let inner = &self.inner;
        let run = AgentRun::new(
            &inner.persona,
            messages,
            inner.limits.clone(),
            inner.io.as_ref(),
        )
        .await?;
        store.save(run.checkpoint()).await?;
        Ok(run.run_id())
    }

    /// Continues run `run_id` for about `budget`, saving after every step.
    ///
    /// A step in flight finishes, so leave one model call of slack in a
    /// background window. A retry wait that would pass the budget returns
    /// [`Progress::Pending`] and is saved, so the next window waits out
    /// what is left of it. While another call in this process steps the
    /// run, it returns `Pending` at once. Only one process may resume a run
    /// at a time.
    ///
    /// # Errors
    ///
    /// Same as [`resume`](Self::resume): `Config` without durable
    /// checkpoints, a missing checkpoint or another agent's run, and
    /// `Failed`, `Paused` or `Retries` when the run ends without an answer.
    pub async fn resume_for(&self, run_id: RunId, budget: Duration) -> Result<Progress, KitError> {
        let work = self.resume_for_untraced(run_id, budget);
        self.traced(Some(run_id), work, |_| run_id).await
    }

    async fn resume_for_untraced(
        &self,
        run_id: RunId,
        budget: Duration,
    ) -> Result<Progress, KitError> {
        let store = self.durable("resume_for")?;
        let Some(claim) = Claim::try_take(run_id) else {
            return Ok(Progress::Pending { run_id });
        };
        let deadline = Instant::now().checked_add(budget);
        let agent = self.clone();
        detached(claim, move |stop| async move {
            let Some(held) = agent.try_lease(run_id).await? else {
                return Ok(Progress::Pending { run_id });
            };
            let store = kept_store(store, held.as_ref().map(Held::keeper));
            leased(run_id, held, async move {
                agent.window_held(run_id, store, deadline, &stop).await
            })
            .await
        })
        .await
    }

    /// Restores run `run_id` from `store` under its claim and lease, under
    /// the stricter of its saved and current limits, settles a spent run
    /// and steps it for one window. Output: the window's progress, or
    /// `Config` for an unknown run or another agent's run.
    async fn window_held(
        &self,
        run_id: RunId,
        store: Arc<dyn CheckpointStore>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Progress, KitError> {
        let Some(checkpoint) = store.latest(run_id).await? else {
            return Err(KitError::config(
                &self.inner.persona.name,
                format!("no checkpoint for run {run_id}"),
            ));
        };
        let mut run = AgentRun::from_checkpoint(&checkpoint)?;
        let name = self.inner.persona.name.as_str();
        if run.persona() != name {
            return Err(KitError::config(
                name,
                format!(
                    "run {run_id} was started by agent `{}`; resume it with that agent",
                    run.persona()
                ),
            ));
        }
        let current = self
            .inner
            .limits
            .clone()
            .with_budget(&self.inner.persona.budget);
        run.tighten(&current);
        self.settle_exhausted(&mut run, store.as_ref()).await?;
        let settled = if run.owes() {
            None
        } else {
            Some(run.state().clone())
        };
        match settled {
            Some(RunState::Done { output }) => {
                return Ok(Progress::Done(
                    outcome(&run, output, &self.inner.member_tools).text,
                ));
            }
            Some(RunState::Failed { error }) => {
                return Err(KitError::failed(run_id, error, run.host_failed()));
            }
            Some(RunState::Paused { reason, .. }) => {
                return Err(KitError::Paused { run_id, reason });
            }
            _ => {}
        }
        self.refuse_exhausted(&run)?;
        self.window(run, store, deadline, cancel).await
    }

    /// Steps `run` until it ends, `deadline` passes, `MAX_STEPS_PER_WINDOW`
    /// steps ran or `cancel` is set after a step, saving after each step
    /// to `store`. Returns the window's progress, or the run's error.
    async fn window(
        &self,
        mut run: AgentRun,
        store: Arc<dyn CheckpointStore>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Progress, KitError> {
        let run_id = run.run_id();
        let spent = |extra: Duration| match deadline {
            Some(deadline) => Instant::now() + extra >= deadline,
            None => false,
        };
        let io: &dyn AgentIo = self.inner.io.as_ref();
        cancel.stepped(run.owes(), None);
        let saved_wait = retry_left(&run, io.clock().now_ms());
        if !saved_wait.is_zero() {
            if spent(saved_wait) {
                return Ok(Progress::Pending { run_id });
            }
            if cancel.sleep(saved_wait).await {
                return Err(KitError::Cancelled { run_id });
            }
        }
        run.set_stop(cancel.stop());
        let mut steps = 0u32;
        while steps < MAX_STEPS_PER_WINDOW && !spent(Duration::ZERO) {
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
            }
            let step = run.step(io).await;
            let wait = note_retry(&mut run, &step, io.clock().now_ms());
            if let Err(e) = store.save(run.checkpoint()).await {
                return Err(self.lost(&run, e.into()).await);
            }
            steps += 1;
            cancel.stepped(run.owes(), crate::built::step_word(&step));
            if cancel.is_set() {
                return Err(KitError::Cancelled { run_id });
            }
            match step {
                StepOutcome::Continue => {}
                StepOutcome::Done(output) => {
                    return Ok(Progress::Done(
                        outcome(&run, output, &self.inner.member_tools).text,
                    ));
                }
                StepOutcome::Retry { error, .. } => {
                    assert!(run.retries() > 0);
                    let attempts = run.retries() - 1;
                    if attempts >= self.inner.retries {
                        return Err(KitError::Retries {
                            run_id,
                            attempts,
                            last_error: error,
                        });
                    }
                    let wait = wait.expect("a retry step has a wait");
                    if spent(wait) {
                        return Ok(Progress::Pending { run_id });
                    }
                    if cancel.sleep(wait).await {
                        return Err(KitError::Cancelled { run_id });
                    }
                }
                StepOutcome::Paused(reason) => return Err(KitError::Paused { run_id, reason }),
                StepOutcome::Failed(reason) => {
                    return Err(KitError::failed(run_id, reason, run.host_failed()));
                }
            }
            assert!(run.retries() <= self.inner.retries);
        }
        assert!(steps <= MAX_STEPS_PER_WINDOW);
        Ok(Progress::Pending { run_id })
    }

    /// Returns the durable store for `what`. Refuses a team agent, whose
    /// runs are graph runs, and an agent without `Storage::sqlite(..)` or
    /// `Storage::custom(..)` checkpoints. Read only.
    pub(crate) fn durable(&self, what: &str) -> Result<Arc<dyn CheckpointStore>, KitError> {
        if self.is_team() {
            let m = format!("{what} is not built yet for a team agent");
            return Err(KitError::config(&self.inner.persona.name, m));
        }
        match &self.inner.store {
            Some(store) => Ok(store.clone()),
            None => Err(KitError::config(
                &self.inner.persona.name,
                format!("{what} needs Storage::sqlite(..) or Storage::custom(..) checkpoints"),
            )),
        }
    }
}
