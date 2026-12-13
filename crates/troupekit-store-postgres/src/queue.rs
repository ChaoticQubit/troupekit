use crate::stores::{corrupt, parse_run_id};
use crate::{BOOL, INT8, PgStore, TEXT, pg};
use async_trait::async_trait;
use tokio_postgres::{IsolationLevel, Row, Transaction};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{JobQueue, JobState, Lease};

const JOB_COLUMNS: &str =
    "state, claim_at_ms, token, next_due_ms, error, attempts, private, held_error, held_done";

/// One decoded job row: its state, its attempts, whether it is private (a
/// lease `claim` took on a run no worker queued, on a failed job or on a
/// done job, or that lease's failure) and, on a private lease, the error
/// of the failed job it took over or whether it took over a done job.
struct Job {
    state: JobState,
    attempts: u32,
    private: bool,
    held_error: Option<String>,
    held_done: bool,
}

/// Decodes the nine `JOB_COLUMNS` of `row`, starting at column `at`.
/// Output: the [`Job`], or `CoreError::Store("corrupt store: ...")` for a
/// bad row.
fn to_state(row: &Row, at: usize) -> Result<Job, CoreError> {
    let state: String = row.try_get(at).map_err(pg)?;
    let claim_at_ms: Option<i64> = row.try_get(at + 1).map_err(pg)?;
    let token: Option<i64> = row.try_get(at + 2).map_err(pg)?;
    let next_due_ms: Option<i64> = row.try_get(at + 3).map_err(pg)?;
    let error: Option<String> = row.try_get(at + 4).map_err(pg)?;
    let attempts: i64 = row.try_get(at + 5).map_err(pg)?;
    let private: bool = row.try_get(at + 6).map_err(pg)?;
    let held_error: Option<String> = row.try_get(at + 7).map_err(pg)?;
    let held_done: bool = row.try_get(at + 8).map_err(pg)?;
    let attempts =
        u32::try_from(attempts).map_err(|_| corrupt(format!("job attempts {attempts}")))?;
    let token = token
        .map(|t| u64::try_from(t).map_err(|_| corrupt(format!("job token {t}"))))
        .transpose()?;
    let state = match (state.as_str(), claim_at_ms, token, next_due_ms, error) {
        ("pending", Some(due_ms), None, None, None) => JobState::Pending { due_ms },
        ("leased", Some(until_ms), Some(token), next_due_ms, None) if token > 0 => {
            JobState::Leased {
                token,
                until_ms,
                next_due_ms,
            }
        }
        ("done", None, None, None, None) => JobState::Done,
        ("failed", None, None, None, Some(error)) => JobState::Failed { error },
        (state, ..) => {
            return Err(corrupt(format!(
                "job row in state {state:?} has a bad shape"
            )));
        }
    };
    Ok(Job {
        state,
        attempts,
        private,
        held_error,
        held_done,
    })
}

/// Writes `state`, `attempts`, the private flag and the held error or held
/// done job of a private lease over the locked job row of `run`. Input:
/// the transaction holding the row lock. Output: `Ok` or the error.
async fn write_job(
    tx: &Transaction<'_>,
    s: &str,
    run: &str,
    state: &JobState,
    attempts: u32,
    private: bool,
    held: (Option<&str>, bool),
) -> Result<(), CoreError> {
    let (held_error, held_done) = held;
    assert!(
        !private
            || matches!(
                state,
                JobState::Leased {
                    next_due_ms: None,
                    ..
                } | JobState::Failed { .. }
            ),
        "only a lease with no enqueue or a failure is private"
    );
    assert!(
        held_error.is_none() || (private && matches!(state, JobState::Leased { .. })),
        "only a private lease holds a failure"
    );
    assert!(
        !held_done || (private && held_error.is_none() && matches!(state, JobState::Leased { .. })),
        "only a private lease holds a done job, and not with a failure"
    );
    let (name, claim_at_ms, token, next_due_ms, error): (
        &str,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<&str>,
    ) = match state {
        JobState::Pending { due_ms } => ("pending", Some(*due_ms), None, None, None),
        JobState::Leased {
            token,
            until_ms,
            next_due_ms,
        } => (
            "leased",
            Some(*until_ms),
            Some(crate::stores::to_sql_int("token", *token)?),
            *next_due_ms,
            None,
        ),
        JobState::Done => ("done", None, None, None, None),
        JobState::Failed { error } => ("failed", None, None, None, Some(error.as_str())),
    };
    let attempts = i64::from(attempts);
    let updated = tx
        .execute_typed(
            &format!(
                "UPDATE {s}.job SET state = $2, claim_at_ms = $3, token = $4, next_due_ms = $5, \
                 error = $6, attempts = $7, private = $8, held_error = $9, held_done = $10 \
                 WHERE run_id = $1"
            ),
            &[
                (&run, TEXT),
                (&name, TEXT),
                (&claim_at_ms, INT8),
                (&token, INT8),
                (&next_due_ms, INT8),
                (&error, TEXT),
                (&attempts, INT8),
                (&private, BOOL),
                (&held_error, TEXT),
                (&held_done, BOOL),
            ],
        )
        .await
        .map_err(pg)?;
    assert_eq!(updated, 1, "the job row is locked by this transaction");
    Ok(())
}

/// Locks the job row of `run` and returns its state, or `None` when the
/// run has no job. Input: the open transaction.
async fn lock_job(tx: &Transaction<'_>, s: &str, run: &str) -> Result<Option<Job>, CoreError> {
    let row = tx
        .query_typed_opt(
            &format!("SELECT {JOB_COLUMNS} FROM {s}.job WHERE run_id = $1 FOR UPDATE"),
            &[(&run, TEXT)],
        )
        .await
        .map_err(pg)?;
    row.as_ref().map(|r| to_state(r, 0)).transpose()
}

/// Checks that `state` is the lease with token `actual`. Output: the
/// lease's `next_due_ms`, or `Conflict` for another lease or none.
fn held_by(state: &JobState, actual: u64) -> Result<Option<i64>, CoreError> {
    match state {
        JobState::Leased {
            token, next_due_ms, ..
        } if *token == actual => Ok(*next_due_ms),
        JobState::Leased { token, .. } => Err(CoreError::Conflict {
            expected: *token,
            actual,
        }),
        _ => Err(CoreError::Conflict {
            expected: 0,
            actual,
        }),
    }
}

fn earlier(a: Option<i64>, b: i64) -> i64 {
    a.map_or(b, |a| a.min(b))
}

/// The state an enqueue at `due_ms` leaves: the earlier due time for a
/// pending job, a next due time for a leased one, a new pending job for
/// an ended or missing one. Same rule as the SQLite and in-memory queues.
fn enqueued(state: JobState, due_ms: i64) -> JobState {
    match state {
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
    }
}

impl PgStore {
    /// Returns where the job of `run_id` stands, or `None` when the run
    /// was never enqueued. Read only. Output: the state or a store error.
    pub async fn job(&self, run_id: RunId) -> Result<Option<JobState>, CoreError> {
        let run = run_id.to_string();
        let rows = self
            .one(
                &format!(
                    "SELECT {JOB_COLUMNS} FROM {}.job WHERE run_id = $1",
                    self.schema()
                ),
                &[(&run, TEXT)],
                true,
            )
            .await?;
        assert!(rows.len() <= 1);
        rows.first()
            .map(|r| to_state(r, 0).map(|job| job.state))
            .transpose()
    }

    /// Ends `lease` with the state `f` builds from its next due time, when
    /// the lease is still the live one. Output: `Ok`, `NotFound` for an
    /// unknown run, `Conflict` for a stale or ended lease.
    async fn end_lease(
        &self,
        lease: &Lease,
        keep_attempts: bool,
        f: impl FnOnce(Option<i64>) -> JobState + Send,
    ) -> Result<(), CoreError> {
        let s = self.schema();
        let run = lease.run_id.to_string();
        let actual = lease.token;
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let Job {
            state,
            attempts,
            private,
            held_done,
            ..
        } = lock_job(&tx, s, &run)
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("job for run {}", lease.run_id)))?;
        let next_due_ms = held_by(&state, actual)?;
        let next = f(next_due_ms);
        if private && !held_done && next == JobState::Done {
            let removed = tx
                .execute_typed(
                    &format!("DELETE FROM {s}.job WHERE run_id = $1"),
                    &[(&run, TEXT)],
                )
                .await
                .map_err(pg)?;
            assert_eq!(
                removed, 1,
                "the private job row is locked by this transaction"
            );
            return tx.commit().await.map_err(pg);
        }
        let attempts = if keep_attempts { attempts } else { 0 };
        let private = private && matches!(next, JobState::Failed { .. });
        write_job(&tx, s, &run, &next, attempts, private, (None, false)).await?;
        tx.commit().await.map_err(pg)
    }
}

#[async_trait]
impl JobQueue for PgStore {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        let s = self.schema();
        let run = run_id.to_string();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let inserted = tx
            .execute_typed(
                &format!(
                    "INSERT INTO {s}.job (run_id, state, claim_at_ms, attempts) VALUES ($1, 'pending', $2, 0) \
                     ON CONFLICT (run_id) DO NOTHING"
                ),
                &[(&run, TEXT), (&due_ms, INT8)],
            )
            .await
            .map_err(pg)?;
        if inserted == 0 {
            let Job {
                state, attempts, ..
            } = lock_job(&tx, s, &run)
                .await?
                .ok_or_else(|| corrupt(format!("job {run} vanished under its insert")))?;
            write_job(
                &tx,
                s,
                &run,
                &enqueued(state, due_ms),
                attempts,
                false,
                (None, false),
            )
            .await?;
        }
        tx.commit().await.map_err(pg)
    }

    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        if limit == 0 {
            return Ok(Vec::new());
        }
        let s = self.schema();
        let limit_sql = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        let until_ms = now.checked_add(lease_ms).ok_or_else(|| {
            CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
        })?;
        assert!(until_ms > now, "a lease ends after it starts");
        let rows = tx
            .query_typed(
                &format!(
                    "SELECT run_id, {JOB_COLUMNS} FROM {s}.job \
                     WHERE claim_at_ms IS NOT NULL AND claim_at_ms <= $1 AND NOT private \
                     ORDER BY claim_at_ms, run_id COLLATE \"C\" LIMIT $2 FOR UPDATE SKIP LOCKED"
                ),
                &[(&now, INT8), (&limit_sql, INT8)],
            )
            .await
            .map_err(pg)?;
        let mut leases = Vec::with_capacity(rows.len());
        for row in &rows {
            let run: String = row.try_get(0).map_err(pg)?;
            let Job {
                state,
                attempts,
                private,
                ..
            } = to_state(row, 1)?;
            assert!(!private, "claim_due takes no private job");
            let next_due_ms = match state {
                JobState::Leased {
                    until_ms,
                    next_due_ms,
                    ..
                } => {
                    assert!(until_ms <= now, "only expired leases are claimed");
                    next_due_ms
                }
                JobState::Pending { due_ms } => {
                    assert!(due_ms <= now, "only due jobs are claimed");
                    None
                }
                JobState::Done | JobState::Failed { .. } => {
                    return Err(corrupt(format!("ended job {run} has a claim time")));
                }
            };
            let attempts = attempts
                .checked_add(1)
                .ok_or_else(|| corrupt(format!("job {run} attempts at u32::MAX")))?;
            let token: i64 = tx
                .query_typed_one(&format!("SELECT nextval('{s}.lease_token')"), &[])
                .await
                .map_err(pg)?
                .try_get(0)
                .map_err(pg)?;
            let token =
                u64::try_from(token).map_err(|_| corrupt(format!("lease token {token}")))?;
            assert!(token > 0, "tokens start at 1");
            write_job(
                &tx,
                s,
                &run,
                &JobState::Leased {
                    token,
                    until_ms,
                    next_due_ms,
                },
                attempts,
                false,
                (None, false),
            )
            .await?;
            leases.push(Lease {
                run_id: parse_run_id(run, "job run_id")?,
                token,
                attempts,
            });
        }
        assert!(leases.len() <= limit);
        tx.commit().await.map_err(pg)?;
        Ok(leases)
    }

    async fn complete(&self, lease: &Lease) -> Result<(), CoreError> {
        self.end_lease(lease, false, |next| match next {
            Some(due_ms) => JobState::Pending { due_ms },
            None => JobState::Done,
        })
        .await
    }

    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError> {
        let error = error.to_string();
        self.end_lease(lease, false, move |_| JobState::Failed { error })
            .await
    }

    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let s = self.schema();
        let run = run_id.to_string();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        let until_ms = now.checked_add(lease_ms).ok_or_else(|| {
            CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
        })?;
        let inserted = tx
            .execute_typed(
                &format!(
                    "INSERT INTO {s}.job (run_id, state, attempts) VALUES ($1, 'done', 0) \
                     ON CONFLICT (run_id) DO NOTHING"
                ),
                &[(&run, TEXT)],
            )
            .await
            .map_err(pg)?;
        let Job {
            state,
            attempts,
            private,
            held_error,
            held_done,
        } = lock_job(&tx, s, &run)
            .await?
            .ok_or_else(|| corrupt(format!("job {run} vanished under its insert")))?;
        let next_due_ms = match &state {
            JobState::Leased { until_ms: held, .. } if inserted == 0 && *held > now => {
                return Ok(None);
            }
            JobState::Leased { next_due_ms, .. } => *next_due_ms,
            _ => None,
        };
        let private =
            inserted == 1 || private || matches!(state, JobState::Failed { .. } | JobState::Done);
        let prior = match state {
            _ if inserted == 1 => None,
            JobState::Leased { .. } if private && held_done => Some(JobState::Done),
            JobState::Leased { .. } if private => {
                held_error.map(|error| JobState::Failed { error })
            }
            state => Some(state),
        };
        let held_error = match &prior {
            Some(JobState::Failed { error }) if private => Some(error.as_str()),
            _ => None,
        };
        let held_done = private && prior == Some(JobState::Done);
        let token: i64 = tx
            .query_typed_one(&format!("SELECT nextval('{s}.lease_token')"), &[])
            .await
            .map_err(pg)?
            .try_get(0)
            .map_err(pg)?;
        let token = u64::try_from(token).map_err(|_| corrupt(format!("lease token {token}")))?;
        assert!(token > 0, "tokens start at 1");
        let leased = JobState::Leased {
            token,
            until_ms,
            next_due_ms,
        };
        write_job(
            &tx,
            s,
            &run,
            &leased,
            attempts,
            private,
            (held_error, held_done),
        )
        .await?;
        tx.commit().await.map_err(pg)?;
        let lease = Lease {
            run_id,
            token,
            attempts,
        };
        Ok(Some((lease, prior)))
    }

    fn renews(&self) -> bool {
        true
    }

    async fn renew(&self, lease: &Lease, lease_ms: i64) -> Result<(), CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let s = self.schema();
        let run = lease.run_id.to_string();
        let actual = lease.token;
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        let until_ms = now.checked_add(lease_ms).ok_or_else(|| {
            CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
        })?;
        let Job {
            state,
            attempts,
            private,
            held_error,
            held_done,
        } = lock_job(&tx, s, &run)
            .await?
            .ok_or_else(|| CoreError::NotFound(format!("job for run {}", lease.run_id)))?;
        let next_due_ms = held_by(&state, actual)?;
        let renewed = JobState::Leased {
            token: actual,
            until_ms,
            next_due_ms,
        };
        write_job(
            &tx,
            s,
            &run,
            &renewed,
            attempts,
            private,
            (held_error.as_deref(), held_done),
        )
        .await?;
        tx.commit().await.map_err(pg)
    }

    async fn lease_left_ms(&self, run_id: RunId) -> Result<Option<i64>, CoreError> {
        let s = self.schema();
        let run = run_id.to_string();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        let ends = match lock_job(&tx, s, &run).await? {
            Some(Job {
                state: JobState::Leased { until_ms, .. },
                ..
            }) if until_ms > now => Some(until_ms - now),
            _ => None,
        };
        tx.commit().await.map_err(pg)?;
        Ok(ends)
    }

    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.end_lease(lease, true, move |next| JobState::Pending {
            due_ms: earlier(next, due_ms),
        })
        .await
    }

    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.end_lease(lease, false, move |next| JobState::Pending {
            due_ms: earlier(next, due_ms),
        })
        .await
    }
}
