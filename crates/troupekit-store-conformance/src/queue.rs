//! Job queue cases: one job per run, due order, lease expiry, stale
//! tokens, enqueue during a lease, one lease per job across handles and
//! claiming one run between steps, renewing a lease, the time a live
//! lease has left and leases on runs no worker queued.

use crate::{Cap, Case, CaseFuture, Opened, ensure, ok, slot};
use std::collections::BTreeSet;
use std::sync::Arc;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{JobQueue, JobState, Lease};

/// How long a lease lasts in these cases, in milliseconds.
const LEASE_MS: i64 = 1_000;

/// Claimers racing on one queue in `four_claimers_lease_each_job_once`.
const CLAIMERS: usize = 4;

/// Due jobs the racing claimers share.
const RACE_JOBS: usize = 100;

/// The job queue cases. Output: the cases in run order.
pub(crate) fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "one_job_per_run",
            needs: &[Cap::Queue],
            body: one_job_per_run,
        },
        Case {
            name: "claims_due_jobs_earliest_first",
            needs: &[Cap::Queue],
            body: due_order,
        },
        Case {
            name: "expired_lease_is_reclaimed_with_a_new_token",
            needs: &[Cap::Queue],
            body: expired_lease,
        },
        Case {
            name: "stale_or_unknown_lease_changes_nothing",
            needs: &[Cap::Queue],
            body: stale_lease,
        },
        Case {
            name: "enqueue_during_a_lease_applies_on_complete",
            needs: &[Cap::Queue],
            body: enqueue_while_leased,
        },
        Case {
            name: "reschedule_and_fail_end_the_lease",
            needs: &[Cap::Queue],
            body: reschedule_and_fail,
        },
        Case {
            name: "retry_keeps_the_attempt_count",
            needs: &[Cap::Queue],
            body: retry_keeps_attempts,
        },
        Case {
            name: "four_claimers_lease_each_job_once",
            needs: &[Cap::Queue],
            body: four_claimers,
        },
        Case {
            name: "claim_holds_one_run_unless_a_live_lease_does",
            needs: &[Cap::Queue],
            body: claim_one_run,
        },
        Case {
            name: "a_queue_that_renews_says_so",
            needs: &[Cap::Queue],
            body: renews_says_so,
        },
        Case {
            name: "a_live_lease_reports_the_time_it_has_left",
            needs: &[Cap::Queue],
            body: lease_left,
        },
        Case {
            name: "an_expired_lease_renews_until_another_holder_claims_it",
            needs: &[Cap::Queue],
            body: expired_renews,
        },
        Case {
            name: "renew_keeps_a_lease_past_its_length",
            needs: &[Cap::Queue],
            body: renew_keeps_lease,
        },
        Case {
            name: "a_private_lease_is_never_due",
            needs: &[Cap::Queue],
            body: private_never_due,
        },
        Case {
            name: "enqueue_makes_a_held_run_a_job",
            needs: &[Cap::Queue],
            body: enqueue_makes_job,
        },
        Case {
            name: "completing_a_private_lease_removes_the_job",
            needs: &[Cap::Queue],
            body: private_complete_removes,
        },
        Case {
            name: "a_failed_job_whose_holder_died_is_not_stepped_again",
            needs: &[Cap::Queue],
            body: failed_holder_died,
        },
        Case {
            name: "an_explicit_held_resume_can_still_claim_a_failed_job_after_its_holder_died",
            needs: &[Cap::Queue],
            body: failed_holder_died_resume,
        },
        Case {
            name: "a_done_job_whose_holder_died_is_not_stepped_again_or_lost",
            needs: &[Cap::Queue],
            body: done_holder_died,
        },
    ]
}

async fn queue(opened: &dyn Opened) -> Result<Arc<dyn JobQueue>, String> {
    let stores = ok(opened.handle().await, "handle")?;
    slot(&stores.queue, "Queue")
}

fn is_conflict(result: &Result<(), CoreError>) -> bool {
    matches!(result, Err(CoreError::Conflict { .. }))
}

async fn claim(q: &dyn JobQueue) -> Result<Vec<Lease>, String> {
    ok(q.claim_due(10, LEASE_MS).await, "claim_due")
}

fn one_job_per_run(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        let now = opened.now_ms();
        ok(q.enqueue(run, now - 10).await, "enqueue")?;
        ok(q.enqueue(run, now - 20).await, "enqueue again")?;
        let leases = claim(q.as_ref()).await?;
        ensure!(
            leases.len() == 1 && leases[0].run_id == run,
            "two enqueues gave leases {leases:?}"
        );
        ensure!(
            leases[0].attempts == 1,
            "a first claim counts {} attempts",
            leases[0].attempts
        );
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a leased job was claimed again"
        );
        Ok(())
    })
}

fn due_order(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let (a, b, later) = (RunId::new(), RunId::new(), RunId::new());
        let now = opened.now_ms();
        ok(q.enqueue(a, now - 10).await, "enqueue")?;
        ok(q.enqueue(b, now - 20).await, "enqueue")?;
        ok(q.enqueue(later, now + 5_000).await, "enqueue")?;
        let leases = claim(q.as_ref()).await?;
        let runs: Vec<RunId> = leases.iter().map(|l| l.run_id).collect();
        ensure!(
            runs == [b, a],
            "claimed {runs:?}, not the two due jobs earliest first"
        );
        ensure!(
            leases[0].token < leases[1].token,
            "tokens do not rise: {leases:?}"
        );
        let one = ok(q.claim_due(1, LEASE_MS).await, "claim_due")?;
        ensure!(one.is_empty(), "a job not yet due was claimed");
        for lease in &leases {
            ok(q.complete(lease).await, "complete")?;
        }
        opened.advance(5_000);
        let leases = claim(q.as_ref()).await?;
        ensure!(
            leases.len() == 1 && leases[0].run_id == later,
            "the later job was not claimed once due"
        );
        Ok(())
    })
}

fn expired_lease(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        ok(q.enqueue(run, opened.now_ms()).await, "enqueue")?;
        let first = claim(q.as_ref()).await?;
        ensure!(first.len() == 1, "the due job was not claimed");
        opened.advance(LEASE_MS - 1);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a live lease was claimed again"
        );
        opened.advance(1);
        let second = claim(q.as_ref()).await?;
        ensure!(
            second.len() == 1 && second[0].run_id == run,
            "the expired lease was not reclaimed"
        );
        ensure!(
            second[0].token > first[0].token,
            "the new token does not rise"
        );
        ensure!(
            second[0].attempts == 2,
            "the reclaim counts {} attempts",
            second[0].attempts
        );
        ensure!(
            is_conflict(&q.complete(&first[0]).await),
            "the expired lease completed"
        );
        ok(q.complete(&second[0]).await, "complete")?;
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a completed job was claimed"
        );
        Ok(())
    })
}

fn stale_lease(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        ok(q.enqueue(run, opened.now_ms()).await, "enqueue")?;
        let lease = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the due job was not claimed")?;
        let forged = Lease {
            token: lease.token + 1000,
            ..lease.clone()
        };
        ensure!(
            is_conflict(&q.complete(&forged).await),
            "a forged token completed the job"
        );
        ensure!(
            is_conflict(&q.fail(&forged, "x").await),
            "a forged token failed the job"
        );
        ensure!(
            is_conflict(&q.reschedule(&forged, 0).await),
            "a forged token rescheduled the job"
        );
        ok(q.complete(&lease).await, "complete")?;
        ensure!(
            is_conflict(&q.complete(&lease).await),
            "a lease completed twice"
        );
        let unknown = Lease {
            run_id: RunId::new(),
            token: 1,
            attempts: 1,
        };
        ensure!(
            matches!(q.complete(&unknown).await, Err(CoreError::NotFound(_))),
            "a lease of an unknown job is not NotFound"
        );
        Ok(())
    })
}

fn enqueue_while_leased(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        ok(q.enqueue(run, opened.now_ms()).await, "enqueue")?;
        let lease = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the due job was not claimed")?;
        ok(
            q.enqueue(run, opened.now_ms() + 50).await,
            "enqueue while leased",
        )?;
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a leased job was claimed for its new enqueue"
        );
        ok(q.complete(&lease).await, "complete")?;
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "the new enqueue was claimed before it was due"
        );
        opened.advance(50);
        let next = claim(q.as_ref()).await?;
        ensure!(
            next.len() == 1 && next[0].run_id == run,
            "the enqueue during the lease was lost"
        );
        ensure!(next[0].attempts == 1, "attempts were not reset on complete");
        Ok(())
    })
}

fn retry_keeps_attempts(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        ok(q.enqueue(run, opened.now_ms()).await, "enqueue")?;
        let first = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the due job was not claimed")?;
        ok(q.retry(&first, opened.now_ms()).await, "retry")?;
        let second = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the retried job was not claimed")?;
        ensure!(
            second.attempts == first.attempts + 1,
            "a retry did not keep the count: {} then {}",
            first.attempts,
            second.attempts
        );
        ensure!(
            is_conflict(&q.retry(&first, opened.now_ms()).await),
            "a stale lease retried the job"
        );
        ok(q.reschedule(&second, opened.now_ms()).await, "reschedule")?;
        let third = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the rescheduled job was not claimed")?;
        ensure!(
            third.attempts == 1,
            "a reschedule kept the count: {}",
            third.attempts
        );
        ok(q.complete(&third).await, "complete")?;
        Ok(())
    })
}

fn reschedule_and_fail(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        ok(q.enqueue(run, opened.now_ms()).await, "enqueue")?;
        let lease = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the due job was not claimed")?;
        ok(
            q.reschedule(&lease, opened.now_ms() + 500).await,
            "reschedule",
        )?;
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a rescheduled job was claimed early"
        );
        opened.advance(500);
        let lease = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the rescheduled job was not claimed")?;
        ensure!(lease.attempts == 1, "attempts were not reset on reschedule");
        ok(q.fail(&lease, "gave up").await, "fail")?;
        opened.advance(10_000);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a failed job was claimed"
        );
        ok(q.enqueue(run, opened.now_ms()).await, "enqueue after fail")?;
        ensure!(
            claim(q.as_ref()).await?.len() == 1,
            "a failed job did not take a new enqueue"
        );
        Ok(())
    })
}

async fn claim_run(
    q: &dyn JobQueue,
    run: RunId,
) -> Result<Option<(Lease, Option<JobState>)>, String> {
    ok(q.claim(run, LEASE_MS).await, "claim")
}

fn claim_one_run(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        let (held, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        ensure!(held.run_id == run, "claim leased another run");
        ensure!(prior.is_none(), "a run never enqueued had a job: {prior:?}");
        ensure!(
            claim_run(q.as_ref(), run).await?.is_none(),
            "a held run was claimed twice"
        );
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker claimed a held run"
        );
        ok(q.reschedule(&held, opened.now_ms()).await, "reschedule")?;
        let worker = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the released job was not claimed")?;
        ensure!(
            claim_run(q.as_ref(), run).await?.is_none(),
            "claim took a worker's live lease"
        );
        opened.advance(LEASE_MS);
        let (taken, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("an expired lease was not claimed")?;
        ensure!(
            matches!(prior, Some(JobState::Leased { .. })),
            "the expired lease was not the prior state: {prior:?}"
        );
        ensure!(
            is_conflict(&q.complete(&worker).await),
            "the expired worker lease still ended the job"
        );
        ok(q.complete(&taken).await, "complete")?;
        ok(
            q.enqueue(run, opened.now_ms() + 5_000).await,
            "enqueue later",
        )?;
        let (early, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a job not yet due was not claimed")?;
        ensure!(
            matches!(prior, Some(JobState::Pending { .. })),
            "the pending job was not the prior state: {prior:?}"
        );
        ok(q.complete(&early).await, "complete")?;
        Ok(())
    })
}

fn four_claimers(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let first = queue(opened).await?;
        let now = opened.now_ms();
        let mut runs = BTreeSet::new();
        for _ in 0..RACE_JOBS {
            let run = RunId::new();
            ok(first.enqueue(run, now).await, "enqueue")?;
            runs.insert(run.to_string());
        }
        let mut tasks = Vec::with_capacity(CLAIMERS);
        for _ in 0..CLAIMERS {
            let q = queue(opened).await?;
            tasks.push(tokio::spawn(async move {
                let mut mine = Vec::new();
                loop {
                    let got = q.claim_due(7, 60_000).await?;
                    if got.is_empty() {
                        return Ok::<_, CoreError>(mine);
                    }
                    mine.extend(got);
                }
            }));
        }
        let mut claimed = Vec::new();
        for task in tasks {
            let mine = task.await.map_err(|e| format!("claimer task: {e}"))?;
            claimed.extend(ok(mine, "claim_due")?);
        }
        let ids: BTreeSet<String> = claimed.iter().map(|l| l.run_id.to_string()).collect();
        ensure!(
            claimed.len() == RACE_JOBS,
            "{} leases for {RACE_JOBS} jobs",
            claimed.len()
        );
        ensure!(ids == runs, "the claimed jobs are not the enqueued ones");
        let tokens: BTreeSet<u64> = claimed.iter().map(|l| l.token).collect();
        ensure!(tokens.len() == RACE_JOBS, "two leases share a token");
        Ok(())
    })
}

fn renew_keeps_lease(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        ok(q.enqueue(run, opened.now_ms()).await, "enqueue")?;
        let first = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the due job was not claimed")?;
        opened.advance(LEASE_MS - 1);
        ok(q.renew(&first, LEASE_MS).await, "renew")?;
        opened.advance(LEASE_MS - 1);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a renewed lease was claimed past its first length"
        );
        ensure!(
            claim_run(q.as_ref(), run).await?.is_none(),
            "claim took a renewed lease"
        );
        opened.advance(1);
        let second = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("the lease no renew kept was not reclaimed")?;
        ensure!(second.run_id == run, "the reclaim took another run");
        ensure!(
            is_conflict(&q.renew(&first, LEASE_MS).await),
            "a stale lease was renewed"
        );
        ok(q.renew(&second, LEASE_MS).await, "renew")?;
        ok(q.complete(&second).await, "complete after renew")?;
        ensure!(
            is_conflict(&q.renew(&second, LEASE_MS).await),
            "an ended lease was renewed"
        );
        Ok(())
    })
}

fn private_never_due(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        let (held, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        ensure!(prior.is_none(), "a run never enqueued had a job: {prior:?}");
        ok(q.renew(&held, LEASE_MS).await, "renew")?;
        opened.advance(LEASE_MS);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker adopted an expired lease on a run no worker queued"
        );
        let (taken, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("an expired private lease was not claimed")?;
        ensure!(
            prior.is_none(),
            "an expired private lease was reported as a job: {prior:?}"
        );
        ensure!(taken.token > held.token, "the new token does not rise");
        ensure!(
            is_conflict(&q.complete(&held).await),
            "the expired private lease still ended the job"
        );
        opened.advance(LEASE_MS);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker adopted a reclaimed private lease"
        );
        let (again, _) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("the expired private lease was not claimed again")?;
        ok(q.reschedule(&again, opened.now_ms()).await, "reschedule")?;
        let worker = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("a rescheduled private lease did not become a job")?;
        ensure!(worker.run_id == run, "the worker claimed another run");
        ok(q.complete(&worker).await, "complete")?;
        Ok(())
    })
}

fn enqueue_makes_job(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let crashed = RunId::new();
        let _held = claim_run(q.as_ref(), crashed)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        ok(q.enqueue(crashed, opened.now_ms()).await, "enqueue")?;
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker claimed a live lease"
        );
        let ended = RunId::new();
        let (held, _) = claim_run(q.as_ref(), ended)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        ok(q.enqueue(ended, opened.now_ms()).await, "enqueue")?;
        ok(q.complete(&held).await, "complete")?;
        let due = claim(q.as_ref()).await?;
        ensure!(
            due.len() == 1 && due[0].run_id == ended,
            "a job queued during a private lease was not due when it ended: {due:?}"
        );
        ok(q.complete(&due[0]).await, "complete")?;
        opened.advance(LEASE_MS);
        let adopted = claim(q.as_ref()).await?;
        ensure!(
            adopted.len() == 1 && adopted[0].run_id == crashed,
            "a queued run's expired lease was not adopted: {adopted:?}"
        );
        ok(q.complete(&adopted[0]).await, "complete")?;
        Ok(())
    })
}

fn private_complete_removes(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        let (held, _) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        ok(q.complete(&held).await, "complete")?;
        let (again, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a run whose private lease ended was not claimed")?;
        ensure!(
            prior.is_none(),
            "a completed private lease left a job: {prior:?}"
        );
        ok(q.fail(&again, "kept").await, "fail")?;
        let (last, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a failed private lease was not claimed")?;
        ensure!(
            matches!(prior, Some(JobState::Failed { .. })),
            "a failed private lease left no failed job: {prior:?}"
        );
        opened.advance(LEASE_MS);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker adopted an expired lease on a run whose private lease failed"
        );
        let (retried, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("an expired lease on a failed private job was not claimed")?;
        ensure!(
            matches!(prior, Some(JobState::Failed { .. })),
            "a failed private job lost its failure: {prior:?}"
        );
        ensure!(
            is_conflict(&q.complete(&last).await),
            "the expired lease still ended the job"
        );
        ok(q.complete(&retried).await, "complete")?;
        ensure!(
            claim_run(q.as_ref(), run)
                .await?
                .is_some_and(|(_, prior)| prior.is_none()),
            "a completed private lease on a failed job left a job"
        );
        Ok(())
    })
}

async fn failed_job(opened: &dyn Opened, q: &dyn JobQueue) -> Result<RunId, String> {
    let run = RunId::new();
    ok(q.enqueue(run, opened.now_ms() - 10).await, "enqueue")?;
    let worker = claim(q).await?.pop().ok_or("a due job was not claimed")?;
    ok(q.fail(&worker, "kept").await, "fail")?;
    Ok(run)
}

fn failed_holder_died(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = failed_job(opened, q.as_ref()).await?;
        let (_held, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a failed job was not claimed")?;
        ensure!(
            matches!(prior, Some(JobState::Failed { .. })),
            "a held claim did not report the failed job: {prior:?}"
        );
        opened.advance(LEASE_MS);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker stepped a failed job again after its holder died"
        );
        Ok(())
    })
}

fn failed_holder_died_resume(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = failed_job(opened, q.as_ref()).await?;
        let (held, _) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a failed job was not claimed")?;
        opened.advance(LEASE_MS);
        let (resumed, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a failed job was stuck after its holder died")?;
        ensure!(
            matches!(&prior, Some(JobState::Failed { error }) if error == "kept"),
            "the failed job lost its error: {prior:?}"
        );
        ensure!(resumed.token > held.token, "the new token does not rise");
        ensure!(
            is_conflict(&q.complete(&held).await),
            "the dead holder still ended the job"
        );
        opened.advance(LEASE_MS);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker stepped a failed job again after a second holder died"
        );
        Ok(())
    })
}

fn done_holder_died(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        ok(q.enqueue(run, opened.now_ms() - 10).await, "enqueue")?;
        let worker = claim(q.as_ref())
            .await?
            .pop()
            .ok_or("a due job was not claimed")?;
        ok(q.complete(&worker).await, "complete")?;
        let (held, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a done job was not claimed")?;
        ensure!(
            matches!(prior, Some(JobState::Done)),
            "a held claim did not report the done job: {prior:?}"
        );
        opened.advance(LEASE_MS);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker stepped a done job again after its holder died"
        );
        let (resumed, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a done job was stuck after its holder died")?;
        ensure!(
            matches!(prior, Some(JobState::Done)),
            "a done job lost its state after its holder died: {prior:?}"
        );
        ensure!(resumed.token > held.token, "the new token does not rise");
        ok(q.complete(&resumed).await, "complete")?;
        let (last, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a done job was not claimed after a held complete")?;
        ensure!(
            matches!(prior, Some(JobState::Done)),
            "a held complete on a done job changed it: {prior:?}"
        );
        opened.advance(LEASE_MS);
        ensure!(
            claim(q.as_ref()).await?.is_empty(),
            "a worker stepped a done job again after a third holder died"
        );
        let (third, prior) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a done job was stuck after a third holder died")?;
        ensure!(
            matches!(prior, Some(JobState::Done)),
            "a done job lost its state after a third holder died: {prior:?}"
        );
        ensure!(third.token > last.token, "the new token does not rise");
        Ok(())
    })
}

fn lease_left(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        let left =
            |q: Arc<dyn JobQueue>| async move { ok(q.lease_left_ms(run).await, "lease_left_ms") };
        ensure!(
            left(q.clone()).await?.is_none(),
            "a run with no job reports a lease"
        );
        let (held, _) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        ensure!(
            left(q.clone()).await? == Some(LEASE_MS),
            "a new lease does not report its whole length left"
        );
        opened.advance(LEASE_MS - 1);
        ensure!(
            left(q.clone()).await? == Some(1),
            "a lease does not count down on the queue's clock"
        );
        ok(q.renew(&held, LEASE_MS).await, "renew")?;
        ensure!(
            left(q.clone()).await? == Some(LEASE_MS),
            "a renewed lease does not report its new length left"
        );
        opened.advance(LEASE_MS);
        ensure!(
            left(q.clone()).await?.is_none(),
            "an expired lease reports time left"
        );
        let (again, _) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("an expired lease was not claimed")?;
        ok(q.complete(&again).await, "complete")?;
        ensure!(
            left(q.clone()).await?.is_none(),
            "an ended lease reports time left"
        );
        Ok(())
    })
}

/// An expired lease no one else claimed still renews and completes: its
/// token is still the job's. Once another holder claims the run, the old
/// lease's renew is a `Conflict`, so its holder saves nothing more.
fn expired_renews(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        let (held, _) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        opened.advance(LEASE_MS + 1);
        ok(q.renew(&held, LEASE_MS).await, "renew of an expired lease")?;
        ensure!(
            ok(q.lease_left_ms(run).await, "lease_left_ms")? == Some(LEASE_MS),
            "a renewed expired lease does not report its new length left"
        );
        ok(q.complete(&held).await, "complete of a renewed lease")?;
        let taken = RunId::new();
        let (lost, _) = claim_run(q.as_ref(), taken)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        opened.advance(LEASE_MS + 1);
        let (again, _) = claim_run(q.as_ref(), taken)
            .await?
            .ok_or("an expired lease was not claimed")?;
        ensure!(
            matches!(
                q.renew(&lost, LEASE_MS).await,
                Err(CoreError::Conflict { .. })
            ),
            "a lease another holder claimed still renews"
        );
        ok(q.complete(&again).await, "complete")?;
        Ok(())
    })
}

fn renews_says_so(opened: &dyn Opened) -> CaseFuture<'_> {
    Box::pin(async move {
        let q = queue(opened).await?;
        let run = RunId::new();
        let (held, _) = claim_run(q.as_ref(), run)
            .await?
            .ok_or("a run never enqueued was not claimed")?;
        ok(q.renew(&held, LEASE_MS).await, "renew")?;
        ensure!(
            q.renews(),
            "a queue whose renew works says it does not renew, so hosts fail its jobs"
        );
        ok(q.complete(&held).await, "complete")?;
        Ok(())
    })
}
