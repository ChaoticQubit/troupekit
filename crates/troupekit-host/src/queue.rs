use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use troupekit_core::clock::Clock;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;

pub use troupekit_core::store::{JobQueue, JobState, Lease};

/// One run's job. `private` marks a lease `claim` took on a run no
/// worker queued, on a failed job or on a done job, and that lease's
/// failure: `claim_due` never takes it, and only an enqueue, reschedule or
/// retry makes it a job a worker takes, so a dead process's run is not
/// stepped by a worker. Completing a private lease removes a job `claim`
/// created and a failed job, but a done job stays done. Private jobs are
/// leases with no enqueue or failed. `failure` is the error of the failed
/// private job a private lease took over and `was_done` marks a private
/// lease over a done job, so a claim after that lease expired still
/// reports the failed or done job.
#[derive(Debug)]
struct Job {
    state: JobState,
    attempts: u32,
    private: bool,
    failure: Option<String>,
    was_done: bool,
}

#[derive(Debug, Default)]
struct Jobs {
    map: HashMap<RunId, Job>,
    next_token: u64,
}

/// In-memory [`JobQueue`] for tests, examples and single-process hosts.
///
/// Times come from the injected clock, so tests move leases forward with a
/// [`FixedClock`](troupekit_core::clock::FixedClock).
///
/// # Panics
///
/// [`claim_due`](JobQueue::claim_due) panics when `lease_ms` is not
/// positive.
pub struct InMemQueue {
    clock: Arc<dyn Clock>,
    jobs: Mutex<Jobs>,
}

impl InMemQueue {
    /// Builds an empty queue reading time from `clock`.
    ///
    /// Share the clock with the runner's io.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            jobs: Mutex::new(Jobs::default()),
        }
    }

    /// Returns the state of `run_id`'s job, or `None` when the run was
    /// never enqueued.
    ///
    /// Tests read it to check what the runner did.
    pub fn job(&self, run_id: RunId) -> Option<JobState> {
        self.lock().map.get(&run_id).map(|j| j.state.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Jobs> {
        self.jobs.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn end_lease(
        &self,
        lease: &Lease,
        keep_attempts: bool,
        f: impl FnOnce(Option<i64>) -> JobState,
    ) -> Result<(), CoreError> {
        let mut jobs = self.lock();
        let job = jobs
            .map
            .get_mut(&lease.run_id)
            .ok_or_else(|| CoreError::NotFound(format!("job for run {}", lease.run_id)))?;
        let JobState::Leased {
            token, next_due_ms, ..
        } = job.state
        else {
            return Err(CoreError::Conflict {
                expected: 0,
                actual: lease.token,
            });
        };
        if token != lease.token {
            return Err(CoreError::Conflict {
                expected: token,
                actual: lease.token,
            });
        }
        let state = f(next_due_ms);
        if job.private && !job.was_done && state == JobState::Done {
            assert!(next_due_ms.is_none(), "a private lease has no enqueue");
            jobs.map.remove(&lease.run_id);
            return Ok(());
        }
        job.private = job.private && matches!(state, JobState::Failed { .. });
        job.failure = None;
        job.was_done = false;
        job.state = state;
        if !keep_attempts {
            job.attempts = 0;
        }
        Ok(())
    }
}

fn earlier(a: Option<i64>, b: i64) -> i64 {
    a.map_or(b, |a| a.min(b))
}

#[async_trait]
impl JobQueue for InMemQueue {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        let mut jobs = self.lock();
        let job = jobs.map.entry(run_id).or_insert(Job {
            state: JobState::Done,
            attempts: 0,
            private: false,
            failure: None,
            was_done: false,
        });
        job.private = false;
        job.failure = None;
        job.was_done = false;
        job.state = match job.state.clone() {
            JobState::Pending { due_ms: d } => JobState::Pending {
                due_ms: d.min(due_ms),
            },
            JobState::Leased {
                token,
                until_ms,
                next_due_ms,
            } => JobState::Leased {
                token,
                until_ms,
                next_due_ms: Some(earlier(next_due_ms, due_ms)),
            },
            JobState::Done | JobState::Failed { .. } => JobState::Pending { due_ms },
        };
        Ok(())
    }

    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let now = self.clock.now_ms();
        let mut jobs = self.lock();
        let mut due: Vec<(i64, RunId)> = jobs
            .map
            .iter()
            .filter_map(|(id, j)| match j.state {
                JobState::Pending { due_ms } if due_ms <= now => Some((due_ms, *id)),
                JobState::Leased { until_ms, .. } if until_ms <= now && !j.private => {
                    Some((until_ms, *id))
                }
                _ => None,
            })
            .collect();
        due.sort();
        due.truncate(limit);
        let mut leases = Vec::with_capacity(due.len());
        for (_, run_id) in due {
            jobs.next_token += 1;
            let token = jobs.next_token;
            let job = jobs.map.get_mut(&run_id).expect("job listed above");
            let next_due_ms = match job.state {
                JobState::Leased { next_due_ms, .. } => next_due_ms,
                _ => None,
            };
            job.state = JobState::Leased {
                token,
                until_ms: now + lease_ms,
                next_due_ms,
            };
            job.attempts += 1;
            leases.push(Lease {
                run_id,
                token,
                attempts: job.attempts,
            });
        }
        Ok(leases)
    }

    async fn complete(&self, lease: &Lease) -> Result<(), CoreError> {
        self.end_lease(lease, false, |next| match next {
            Some(due_ms) => JobState::Pending { due_ms },
            None => JobState::Done,
        })
    }

    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError> {
        self.end_lease(lease, false, |_| JobState::Failed {
            error: error.to_string(),
        })
    }

    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.end_lease(lease, false, |next| JobState::Pending {
            due_ms: earlier(next, due_ms),
        })
    }

    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.end_lease(lease, true, |next| JobState::Pending {
            due_ms: earlier(next, due_ms),
        })
    }

    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let now = self.clock.now_ms();
        let until_ms = now.checked_add(lease_ms).ok_or_else(|| {
            CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
        })?;
        let mut jobs = self.lock();
        let found = jobs
            .map
            .get(&run_id)
            .map(|j| (j.state.clone(), j.private, j.failure.clone(), j.was_done));
        let next_due_ms = match &found {
            Some((JobState::Leased { until_ms: held, .. }, ..)) if *held > now => {
                return Ok(None);
            }
            Some((JobState::Leased { next_due_ms, .. }, ..)) => *next_due_ms,
            _ => None,
        };
        let private = found.as_ref().is_none_or(|(state, p, ..)| {
            *p || matches!(state, JobState::Failed { .. } | JobState::Done)
        });
        let prior = found.and_then(|(state, p, failure, was_done)| match state {
            JobState::Leased { .. } if p && was_done => Some(JobState::Done),
            JobState::Leased { .. } if p => failure.map(|error| JobState::Failed { error }),
            state => Some(state),
        });
        let failure = match &prior {
            Some(JobState::Failed { error }) if private => Some(error.clone()),
            _ => None,
        };
        jobs.next_token += 1;
        let token = jobs.next_token;
        let job = jobs.map.entry(run_id).or_insert(Job {
            state: JobState::Done,
            attempts: 0,
            private,
            failure: None,
            was_done: false,
        });
        assert!(
            !private || next_due_ms.is_none(),
            "a private lease has no enqueue"
        );
        job.private = private;
        job.failure = failure;
        job.was_done = private && prior == Some(JobState::Done);
        job.state = JobState::Leased {
            token,
            until_ms,
            next_due_ms,
        };
        let lease = Lease {
            run_id,
            token,
            attempts: job.attempts,
        };
        Ok(Some((lease, prior)))
    }

    fn renews(&self) -> bool {
        true
    }

    async fn lease_left_ms(&self, run_id: RunId) -> Result<Option<i64>, CoreError> {
        let now = self.clock.now_ms();
        Ok(match self.job(run_id) {
            Some(JobState::Leased { until_ms, .. }) if until_ms > now => Some(until_ms - now),
            _ => None,
        })
    }

    async fn renew(&self, lease: &Lease, lease_ms: i64) -> Result<(), CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let now = self.clock.now_ms();
        let until = now.checked_add(lease_ms).ok_or_else(|| {
            CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
        })?;
        let mut jobs = self.lock();
        let job = jobs
            .map
            .get_mut(&lease.run_id)
            .ok_or_else(|| CoreError::NotFound(format!("job for run {}", lease.run_id)))?;
        match &mut job.state {
            JobState::Leased {
                token, until_ms, ..
            } if *token == lease.token => {
                *until_ms = until;
                Ok(())
            }
            JobState::Leased { token, .. } => Err(CoreError::Conflict {
                expected: *token,
                actual: lease.token,
            }),
            _ => Err(CoreError::Conflict {
                expected: 0,
                actual: lease.token,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit_core::clock::FixedClock;

    fn queue() -> (Arc<FixedClock>, InMemQueue) {
        let clock = Arc::new(FixedClock::new(1_000));
        (clock.clone(), InMemQueue::new(clock))
    }

    #[tokio::test]
    async fn claim_holds_a_run_unless_a_live_lease_does() {
        let (clock, q) = queue();
        let run = RunId::new();
        q.enqueue(run, 2_000).await.unwrap();
        let (held, prior) = q.claim(run, 500).await.unwrap().unwrap();
        assert_eq!(prior, Some(JobState::Pending { due_ms: 2_000 }));
        assert!(q.claim(run, 500).await.unwrap().is_none());
        q.reschedule(&held, 1_000).await.unwrap();
        let worker = q.claim_due(10, 500).await.unwrap().pop().unwrap();
        assert!(
            q.claim(run, 500).await.unwrap().is_none(),
            "a live worker lease wins"
        );
        clock.advance(500);
        let (taken, prior) = q.claim(run, 500).await.unwrap().unwrap();
        assert!(matches!(prior, Some(JobState::Leased { .. })));
        assert!(matches!(
            q.complete(&worker).await,
            Err(CoreError::Conflict { .. })
        ));
        q.complete(&taken).await.unwrap();
        assert_eq!(q.job(run), Some(JobState::Done));
        let fresh = RunId::new();
        let (lease, prior) = q.claim(fresh, 500).await.unwrap().unwrap();
        assert_eq!(prior, None);
        q.complete(&lease).await.unwrap();
    }

    #[tokio::test]
    async fn retry_keeps_the_attempt_count_and_reschedule_resets_it() {
        let (_, q) = queue();
        let run = RunId::new();
        q.enqueue(run, 1_000).await.unwrap();
        let first = q.claim_due(10, 500).await.unwrap().pop().unwrap();
        assert_eq!(first.attempts, 1);
        q.retry(&first, 1_000).await.unwrap();
        let second = q.claim_due(10, 500).await.unwrap().pop().unwrap();
        assert_eq!(second.attempts, 2, "a retry counts the try");
        q.reschedule(&second, 1_000).await.unwrap();
        let third = q.claim_due(10, 500).await.unwrap().pop().unwrap();
        assert_eq!(third.attempts, 1, "a reschedule starts the count again");
        assert!(matches!(
            q.retry(&second, 1_000).await,
            Err(CoreError::Conflict { .. })
        ));
    }

    #[tokio::test]
    async fn one_job_per_run() {
        let (_, q) = queue();
        let run = RunId::new();
        q.enqueue(run, 900).await.unwrap();
        q.enqueue(run, 950).await.unwrap();
        assert_eq!(q.job(run), Some(JobState::Pending { due_ms: 900 }));
        q.enqueue(run, 100).await.unwrap();
        assert_eq!(q.job(run), Some(JobState::Pending { due_ms: 100 }));
        let leases = q.claim_due(10, 500).await.unwrap();
        assert_eq!(leases.len(), 1);
        assert!(q.claim_due(10, 500).await.unwrap().is_empty());
        assert_eq!(q.job(RunId::new()), None);
    }

    #[tokio::test]
    async fn claims_due_in_order_with_leases() {
        let (clock, q) = queue();
        let (a, b, c) = (RunId::new(), RunId::new(), RunId::new());
        q.enqueue(a, 800).await.unwrap();
        q.enqueue(b, 700).await.unwrap();
        q.enqueue(c, 2_000).await.unwrap();
        let first = q.claim_due(1, 500).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].run_id, b);
        assert_eq!(first[0].attempts, 1);
        let rest = q.claim_due(10, 500).await.unwrap();
        assert_eq!(rest.iter().map(|l| l.run_id).collect::<Vec<_>>(), vec![a]);
        assert_ne!(rest[0].token, first[0].token);
        assert_eq!(
            q.job(a),
            Some(JobState::Leased {
                token: rest[0].token,
                until_ms: 1_500,
                next_due_ms: None
            })
        );
        q.complete(&first[0]).await.unwrap();
        assert_eq!(q.job(b), Some(JobState::Done));
        q.fail(&rest[0], "boom").await.unwrap();
        assert_eq!(
            q.job(a),
            Some(JobState::Failed {
                error: "boom".into()
            })
        );
        clock.advance(1_000);
        let late = q.claim_due(10, 500).await.unwrap();
        assert_eq!(late.iter().map(|l| l.run_id).collect::<Vec<_>>(), vec![c]);
        q.reschedule(&late[0], 2_500).await.unwrap();
        assert_eq!(q.job(c), Some(JobState::Pending { due_ms: 2_500 }));
    }

    #[tokio::test]
    async fn expired_lease_is_reclaimed() {
        let (clock, q) = queue();
        let run = RunId::new();
        q.enqueue(run, 1_000).await.unwrap();
        let first = q.claim_due(10, 500).await.unwrap().remove(0);
        clock.advance(499);
        assert!(q.claim_due(10, 500).await.unwrap().is_empty());
        clock.advance(1);
        let second = q.claim_due(10, 500).await.unwrap().remove(0);
        assert_eq!(second.run_id, run);
        assert_eq!(second.attempts, 2);
        assert_ne!(second.token, first.token);
        q.reschedule(&second, 0).await.unwrap();
        assert_eq!(q.claim_due(10, 500).await.unwrap()[0].attempts, 1);
    }

    #[tokio::test]
    async fn stale_token_changes_nothing() {
        let (clock, q) = queue();
        let run = RunId::new();
        q.enqueue(run, 1_000).await.unwrap();
        let stale = q.claim_due(10, 500).await.unwrap().remove(0);
        clock.advance(500);
        let fresh = q.claim_due(10, 500).await.unwrap().remove(0);
        let held = q.job(run);
        for result in [
            q.complete(&stale).await,
            q.fail(&stale, "x").await,
            q.reschedule(&stale, 0).await,
        ] {
            assert!(
                matches!(result, Err(CoreError::Conflict { .. })),
                "{result:?}"
            );
        }
        assert_eq!(q.job(run), held);
        q.complete(&fresh).await.unwrap();
        assert!(matches!(
            q.complete(&fresh).await,
            Err(CoreError::Conflict { .. })
        ));
    }

    #[tokio::test]
    async fn enqueue_while_leased_applies_on_complete() {
        let (_, q) = queue();
        let run = RunId::new();
        q.enqueue(run, 1_000).await.unwrap();
        let lease = q.claim_due(10, 500).await.unwrap().remove(0);
        q.enqueue(run, 1_200).await.unwrap();
        q.enqueue(run, 1_100).await.unwrap();
        assert!(q.claim_due(10, 500).await.unwrap().is_empty());
        q.complete(&lease).await.unwrap();
        assert_eq!(q.job(run), Some(JobState::Pending { due_ms: 1_100 }));
        let lease = q.claim_due(10, 500).await.unwrap();
        assert!(lease.is_empty(), "not due until 1100");
        let lease2 = {
            q.enqueue(run, 1_000).await.unwrap();
            q.claim_due(10, 500).await.unwrap().remove(0)
        };
        q.enqueue(run, 5_000).await.unwrap();
        q.reschedule(&lease2, 3_000).await.unwrap();
        assert_eq!(q.job(run), Some(JobState::Pending { due_ms: 3_000 }));
    }
}
