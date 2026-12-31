//! Checkpoint cases: the next-step rule, concurrent writers, history,
//! prune, branch writes and fork links.

use crate::{Cap, Case, CaseFuture, Opened, Outcome, ensure, ok, slot};
use serde_json::json;
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore, ForkLink};

/// Writers racing on one run in `eight_writers_one_wins_per_step`.
const WRITERS: usize = 8;

/// Steps the racing writers advance through.
const RACE_STEPS: u64 = 5;

/// The checkpoint cases. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "checkpoints_take_the_next_step_only",
            needs: &[Cap::Checkpoints],
            body: next_step_only,
        },
        Case {
            name: "eight_writers_one_wins_per_step",
            needs: &[Cap::Checkpoints],
            body: eight_writers,
        },
        Case {
            name: "history_and_at_read_every_kept_step",
            needs: &[Cap::Checkpoints, Cap::History],
            body: history_and_at,
        },
        Case {
            name: "prune_keeps_the_latest_steps",
            needs: &[Cap::Checkpoints, Cap::History],
            body: prune_keeps_latest,
        },
        Case {
            name: "branch_write_is_a_retry_only_with_the_same_write",
            needs: &[Cap::Checkpoints, Cap::BranchWrites],
            body: branch_writes,
        },
        Case {
            name: "branch_writes_take_every_u32_index",
            needs: &[Cap::Checkpoints, Cap::BranchWrites],
            body: every_branch_index,
        },
        Case {
            name: "fork_links_list_each_child_once",
            needs: &[Cap::Checkpoints, Cap::Forks],
            body: fork_links,
        },
    ]
}

fn cp(run_id: RunId, step: u64) -> Checkpoint {
    Checkpoint {
        run_id,
        step,
        state: json!({ "step": step }),
    }
}

fn is_conflict<T>(result: &Result<T, CoreError>) -> bool {
    matches!(result, Err(CoreError::Conflict { .. }))
}

async fn store(opened: &dyn Opened) -> Result<Arc<dyn CheckpointStore>, String> {
    let stores = ok(opened.handle().await, "handle")?;
    slot(&stores.checkpoints, "Checkpoints")
}

async fn save_steps(store: &dyn CheckpointStore, run: RunId, steps: u64) -> Outcome {
    for step in 0..steps {
        ok(store.save(cp(run, step)).await, "save")?;
    }
    Ok(())
}

fn steps_of(list: &[Checkpoint]) -> Vec<u64> {
    list.iter().map(|c| c.step).collect()
}

fn next_step_only(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let s = store(opened).await?;
        let run = RunId::new();
        ensure!(
            ok(s.latest(run).await, "latest")?.is_none(),
            "an unknown run has a checkpoint"
        );
        ensure!(
            is_conflict(&s.save(cp(run, 1)).await),
            "a first save at step 1 was accepted"
        );
        ok(s.save(cp(run, 0)).await, "save step 0")?;
        ensure!(
            is_conflict(&s.save(cp(run, 0)).await),
            "step 0 was saved twice"
        );
        ensure!(
            is_conflict(&s.save(cp(run, 2)).await),
            "step 2 was saved before step 1"
        );
        ok(s.save(cp(run, 1)).await, "save step 1")?;
        let latest = ok(s.latest(run).await, "latest")?;
        ensure!(
            latest == Some(cp(run, 1)),
            "latest is {latest:?}, not step 1"
        );
        let other = RunId::new();
        ok(s.save(cp(other, 0)).await, "save another run")?;
        let latest = ok(s.latest(run).await, "latest")?;
        ensure!(
            latest == Some(cp(run, 1)),
            "another run changed this run: {latest:?}"
        );
        Ok(())
    })
}

fn eight_writers(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let mut writers = Vec::with_capacity(WRITERS);
        for _ in 0..WRITERS {
            writers.push(store(opened).await?);
        }
        let run = RunId::new();
        for step in 0..RACE_STEPS {
            let tasks: Vec<_> = writers
                .iter()
                .map(|w| {
                    let w = w.clone();
                    tokio::spawn(async move { w.save(cp(run, step)).await })
                })
                .collect();
            let mut won = 0;
            for task in tasks {
                match task.await.map_err(|e| format!("writer task: {e}"))? {
                    Ok(()) => won += 1,
                    Err(CoreError::Conflict { .. }) => {}
                    Err(e) => return Err(format!("step {step}: a writer failed: {e}")),
                }
            }
            ensure!(
                won == 1,
                "step {step}: {won} of {WRITERS} writers won, not 1"
            );
        }
        let latest = ok(writers[0].latest(run).await, "latest")?;
        ensure!(
            latest.map(|c| c.step) == Some(RACE_STEPS - 1),
            "the run did not end at step {}",
            RACE_STEPS - 1
        );
        Ok(())
    })
}

fn history_and_at(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let s = store(opened).await?;
        let run = RunId::new();
        save_steps(s.as_ref(), run, 5).await?;
        let history = ok(s.history(run).await, "history")?;
        ensure!(
            history == (0..5).map(|i| cp(run, i)).collect::<Vec<_>>(),
            "history is {:?}",
            steps_of(&history)
        );
        ensure!(
            ok(s.at(run, 2).await, "at")? == Some(cp(run, 2)),
            "at(2) is not step 2"
        );
        ensure!(
            ok(s.at(run, 9).await, "at")?.is_none(),
            "at(9) found a step never saved"
        );
        ensure!(
            ok(s.history(RunId::new()).await, "history")?.is_empty(),
            "an unknown run has history"
        );
        Ok(())
    })
}

fn prune_keeps_latest(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let s = store(opened).await?;
        let run = RunId::new();
        save_steps(s.as_ref(), run, 5).await?;
        ensure!(
            matches!(s.prune(run, 0).await, Err(CoreError::Store(_))),
            "prune with keep_last 0 was accepted"
        );
        ensure!(
            ok(s.prune(run, 2).await, "prune")? == 3,
            "prune did not delete 3 steps"
        );
        let history = ok(s.history(run).await, "history")?;
        ensure!(
            steps_of(&history) == [3, 4],
            "after prune history is {:?}",
            steps_of(&history)
        );
        ok(s.save(cp(run, 5)).await, "save after prune")?;
        ensure!(
            ok(s.prune(RunId::new(), 1).await, "prune")? == 0,
            "prune of an unknown run deleted steps"
        );
        Ok(())
    })
}

fn branch_writes(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let s = store(opened).await?;
        let run = RunId::new();
        ok(s.save(cp(run, 0)).await, "save")?;
        let first = BranchWrite::new(0, "a", json!({ "x": 1 }));
        ensure!(
            ok(s.save_branch(run, 1, first.clone()).await, "save_branch")?,
            "a branch write was not kept"
        );
        ensure!(
            ok(
                s.save_branch(run, 1, first.clone()).await,
                "save_branch retry"
            )?,
            "the same write was not a retry"
        );
        let other = BranchWrite::new(0, "a", json!({ "x": 2 }));
        ensure!(
            is_conflict(&s.save_branch(run, 1, other).await),
            "a different write for one branch was accepted"
        );
        let second = BranchWrite::new(1, "b", json!({ "y": 1 }));
        ensure!(
            ok(s.save_branch(run, 1, second.clone()).await, "save_branch")?,
            "branch 1 was not kept"
        );
        let kept = ok(s.branch_writes(run, 1).await, "branch_writes")?;
        ensure!(
            kept == [first.clone(), second.clone()],
            "branch writes are {kept:?}"
        );
        let stale = BranchWrite::new(0, "a", json!({}));
        ensure!(
            is_conflict(&s.save_branch(run, 0, stale).await),
            "a write for a saved step was accepted"
        );
        ok(s.save(cp(run, 1)).await, "save step 1")?;
        let kept = ok(s.branch_writes(run, 1).await, "branch_writes")?;
        ensure!(kept.len() == 2, "save dropped branch writes: {kept:?}");
        ensure!(
            ok(s.drop_branch_writes(run, 2).await, "drop_branch_writes")? == 2,
            "drop did not delete 2 writes"
        );
        ensure!(
            ok(s.branch_writes(run, 1).await, "branch_writes")?.is_empty(),
            "dropped writes are still listed"
        );
        Ok(())
    })
}

fn every_branch_index(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let s = store(opened).await?;
        let run = RunId::new();
        ok(s.save(cp(run, 0)).await, "save")?;
        let top = i32::MAX.unsigned_abs();
        let in_order = [0, top, top + 1, u32::MAX]
            .map(|branch| BranchWrite::new(branch, "a", json!({ "branch": branch })));
        for write in in_order.iter().rev() {
            ensure!(
                ok(s.save_branch(run, 1, write.clone()).await, "save_branch")?,
                "branch {} was not kept",
                write.branch()
            );
        }
        let kept = ok(s.branch_writes(run, 1).await, "branch_writes")?;
        ensure!(kept == in_order, "branch writes are {kept:?}");
        ensure!(
            ok(s.drop_branch_writes(run, 2).await, "drop_branch_writes")? == 4,
            "drop did not delete 4 writes"
        );
        ensure!(
            ok(s.branch_writes(run, 1).await, "branch_writes")?.is_empty(),
            "dropped writes are still listed"
        );
        Ok(())
    })
}

fn fork_links(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let s = store(opened).await?;
        let parent = RunId::new();
        let (a, b) = (RunId::new(), RunId::new());
        ensure!(
            ok(s.link_fork(ForkLink::new(a, parent, 2)).await, "link_fork")?,
            "a fork link was not kept"
        );
        ensure!(
            ok(
                s.link_fork(ForkLink::new(a, parent, 2)).await,
                "link_fork retry"
            )?,
            "the same link was not a retry"
        );
        ensure!(
            is_conflict(&s.link_fork(ForkLink::new(a, parent, 3)).await),
            "a second parent step for one child was accepted"
        );
        ensure!(
            matches!(
                s.link_fork(ForkLink::new(parent, parent, 0)).await,
                Err(CoreError::Store(_))
            ),
            "a run was forked from itself"
        );
        ensure!(
            ok(s.link_fork(ForkLink::new(b, parent, 0)).await, "link_fork")?,
            "a second child was not kept"
        );
        let mut children: Vec<String> = ok(s.forks(parent).await, "forks")?
            .iter()
            .map(|l| l.child().to_string())
            .collect();
        children.sort();
        let mut expected = vec![a.to_string(), b.to_string()];
        expected.sort();
        ensure!(children == expected, "children are {children:?}");
        ensure!(
            ok(s.forks(a).await, "forks")?.is_empty(),
            "a child lists children of its own"
        );
        Ok(())
    })
}
