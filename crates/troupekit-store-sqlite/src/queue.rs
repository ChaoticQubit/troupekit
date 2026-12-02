use crate::stores::{corrupt, immediate};
use crate::{SqliteStore, db};
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::store::{JobQueue, JobState, Lease};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    state: String,
    claim_at_ms: Option<i64>,
    token: Option<i64>,
    next_due_ms: Option<i64>,
    error: Option<String>,
}

fn to_state(row: Row) -> Result<JobState, CoreError> {
    let token = row
        .token
        .map(|t| u64::try_from(t).map_err(|_| corrupt(format!("job token {t}"))))
        .transpose()?;
    let state = match (
        row.state.as_str(),
        row.claim_at_ms,
        token,
        row.next_due_ms,
        row.error,
    ) {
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
    Ok(state)
}

fn to_row(state: &JobState) -> Result<Row, CoreError> {
    let row = match state {
        JobState::Pending { due_ms } => Row {
            state: "pending".into(),
            claim_at_ms: Some(*due_ms),
            token: None,
            next_due_ms: None,
            error: None,
        },
        JobState::Leased {
            token,
            until_ms,
            next_due_ms,
        } => Row {
            state: "leased".into(),
            claim_at_ms: Some(*until_ms),
            token: Some(crate::stores::to_sql_int("token", *token)?),
            next_due_ms: *next_due_ms,
            error: None,
        },
        JobState::Done => Row {
            state: "done".into(),
            claim_at_ms: None,
            token: None,
            next_due_ms: None,
            error: None,
        },
        JobState::Failed { error } => Row {
            state: "failed".into(),
            claim_at_ms: None,
            token: None,
            next_due_ms: None,
            error: Some(error.clone()),
        },
    };
    Ok(row)
}

fn to_attempts(value: i64) -> Result<u32, CoreError> {
    u32::try_from(value).map_err(|_| corrupt(format!("job attempts {value}")))
}

fn parse_run(text: &str) -> Result<RunId, CoreError> {
    serde_json::from_value(Value::String(text.to_string()))
        .map_err(|_| corrupt(format!("job run id {text:?}")))
}

fn read_job(conn: &Connection, run: &str) -> Result<Option<(JobState, u32)>, CoreError> {
    Ok(read_held(conn, run)?.map(|(state, attempts, _)| (state, attempts)))
}

/// Reads `run`'s job with whether it is private: a lease `claim` took on
/// a run no worker queued, or that lease's failure, which `claim_due`
/// never takes. Output: the state, attempts and flag, or `None`.
fn read_held(conn: &Connection, run: &str) -> Result<Option<(JobState, u32, bool)>, CoreError> {
    let row = conn
        .query_row(
            "SELECT state, claim_at_ms, token, next_due_ms, error, attempts, private FROM job \
             WHERE run_id = ?1",
            [run],
            |r| {
                let row = Row {
                    state: r.get(0)?,
                    claim_at_ms: r.get(1)?,
                    token: r.get(2)?,
                    next_due_ms: r.get(3)?,
                    error: r.get(4)?,
                };
                Ok((row, r.get::<_, i64>(5)?, r.get::<_, bool>(6)?))
            },
        )
        .optional()
        .map_err(db)?;
    row.map(|(row, attempts, private)| Ok((to_state(row)?, to_attempts(attempts)?, private)))
        .transpose()
}

fn write_job(
    tx: &Transaction<'_>,
    run: &str,
    state: &JobState,
    attempts: u32,
) -> Result<(), CoreError> {
    write_held(tx, run, state, attempts, false)
}

/// Writes `run`'s job as `state`, private when `private`: a lease on a
/// run no worker queued. Input: the job. Output: the store error.
fn write_held(
    tx: &Transaction<'_>,
    run: &str,
    state: &JobState,
    attempts: u32,
    private: bool,
) -> Result<(), CoreError> {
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
    let row = to_row(state)?;
    let written = tx
        .execute(
            "INSERT INTO job (run_id, state, claim_at_ms, token, next_due_ms, error, attempts, \
             private) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT (run_id) DO UPDATE SET \
             state = excluded.state, claim_at_ms = excluded.claim_at_ms, \
             token = excluded.token, next_due_ms = excluded.next_due_ms, \
             error = excluded.error, attempts = excluded.attempts, private = excluded.private",
            params![
                run,
                row.state,
                row.claim_at_ms,
                row.token,
                row.next_due_ms,
                row.error,
                attempts,
                private
            ],
        )
        .map_err(db)?;
    assert_eq!(written, 1);
    assert_eq!(
        read_held(tx, run)?,
        Some((state.clone(), attempts, private))
    );
    Ok(())
}

fn next_token(tx: &Transaction<'_>) -> Result<u64, CoreError> {
    let last: i64 = tx
        .query_row(
            "UPDATE lease_token SET last = last + 1 WHERE id = 1 RETURNING last",
            [],
            |r| r.get(0),
        )
        .map_err(db)?;
    let token = u64::try_from(last).map_err(|_| corrupt(format!("lease token {last}")))?;
    assert!(token > 0, "tokens start at 1");
    Ok(token)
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

fn enqueued(state: Option<JobState>, due_ms: i64) -> JobState {
    match state {
        Some(JobState::Pending { due_ms: d }) => JobState::Pending {
            due_ms: d.min(due_ms),
        },
        Some(JobState::Leased {
            token,
            until_ms,
            next_due_ms,
        }) => JobState::Leased {
            token,
            until_ms,
            next_due_ms: Some(earlier(next_due_ms, due_ms)),
        },
        None | Some(JobState::Done) | Some(JobState::Failed { .. }) => JobState::Pending { due_ms },
    }
}

fn due_runs(tx: &Transaction<'_>, now: i64, limit: usize) -> Result<Vec<String>, CoreError> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = tx
        .prepare_cached(
            "SELECT run_id FROM job WHERE claim_at_ms IS NOT NULL AND claim_at_ms <= ?1 \
             AND private = 0 ORDER BY claim_at_ms, run_id LIMIT ?2",
        )
        .map_err(db)?;
    let rows = stmt
        .query_map(params![now, limit], |r| r.get::<_, String>(0))
        .map_err(db)?;
    rows.map(|r| r.map_err(db)).collect()
}

fn claim_one(tx: &Transaction<'_>, run: &str, now: i64, until_ms: i64) -> Result<Lease, CoreError> {
    let (state, attempts) =
        read_job(tx, run)?.ok_or_else(|| corrupt(format!("due job {run} vanished")))?;
    let next_due_ms = match state {
        JobState::Leased {
            until_ms: held,
            next_due_ms,
            ..
        } => {
            assert!(held <= now, "only expired leases are claimed");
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
    let token = next_token(tx)?;
    write_job(
        tx,
        run,
        &JobState::Leased {
            token,
            until_ms,
            next_due_ms,
        },
        attempts,
    )?;
    Ok(Lease {
        run_id: parse_run(run)?,
        token,
        attempts,
    })
}

impl SqliteStore {
    /// Returns the state of `run_id`'s job, or `None` when the run was
    /// never enqueued, as `troupekit_host`'s `InMemQueue::job` does.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Store`] when the read fails or the job row
    /// holds a value the file should not hold.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime.
    pub async fn job(&self, run_id: RunId) -> Result<Option<JobState>, CoreError> {
        let run = run_id.to_string();
        self.call(move |conn| Ok(read_job(conn, &run)?.map(|(state, _)| state)))
            .await
    }

    async fn end_lease(
        &self,
        lease: &Lease,
        keep_attempts: bool,
        f: impl FnOnce(Option<i64>) -> JobState + Send + 'static,
    ) -> Result<(), CoreError> {
        let run_id = lease.run_id;
        let actual = lease.token;
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let run = run_id.to_string();
            let (state, attempts, private) = read_held(&tx, &run)?
                .ok_or_else(|| CoreError::NotFound(format!("job for run {run_id}")))?;
            let next_due_ms = held_by(&state, actual)?;
            let next = f(next_due_ms);
            if private && next == JobState::Done {
                let removed = tx
                    .execute("DELETE FROM job WHERE run_id = ?1", [&run])
                    .map_err(db)?;
                assert_eq!(removed, 1, "the private job was read in this transaction");
                return tx.commit().map_err(db);
            }
            let attempts = if keep_attempts { attempts } else { 0 };
            let private = private && matches!(next, JobState::Failed { .. });
            write_held(&tx, &run, &next, attempts, private)?;
            tx.commit().map_err(db)
        })
        .await
    }
}

#[async_trait]
impl JobQueue for SqliteStore {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        let run = run_id.to_string();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let current = read_job(&tx, &run)?;
            let attempts = current.as_ref().map_or(0, |(_, a)| *a);
            let state = enqueued(current.map(|(s, _)| s), due_ms);
            write_job(&tx, &run, &state, attempts)?;
            tx.commit().map_err(db)
        })
        .await
    }

    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let clock = self.inner.clock.clone();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let now = clock.now_ms();
            let until_ms = now.checked_add(lease_ms).ok_or_else(|| {
                CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
            })?;
            assert!(until_ms > now, "a lease ends after it starts");
            let runs = due_runs(&tx, now, limit)?;
            let mut leases = Vec::with_capacity(runs.len());
            for run in &runs {
                leases.push(claim_one(&tx, run, now, until_ms)?);
            }
            assert!(leases.len() <= limit);
            assert_eq!(leases.len(), runs.len());
            tx.commit().map_err(db)?;
            Ok(leases)
        })
        .await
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

    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.end_lease(lease, false, move |next| JobState::Pending {
            due_ms: earlier(next, due_ms),
        })
        .await
    }

    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.end_lease(lease, true, move |next| JobState::Pending {
            due_ms: earlier(next, due_ms),
        })
        .await
    }

    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let clock = self.inner.clock.clone();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let now = clock.now_ms();
            let until_ms = now.checked_add(lease_ms).ok_or_else(|| {
                CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
            })?;
            let run = run_id.to_string();
            let current = read_held(&tx, &run)?;
            let next_due_ms = match &current {
                Some((JobState::Leased { until_ms: held, .. }, ..)) if *held > now => {
                    return Ok(None);
                }
                Some((JobState::Leased { next_due_ms, .. }, ..)) => *next_due_ms,
                _ => None,
            };
            let attempts = current.as_ref().map_or(0, |(_, a, _)| *a);
            let private = current.as_ref().map_or(true, |(.., p)| *p);
            let current = current
                .filter(|(state, _, p)| !p || !matches!(state, JobState::Leased { .. }))
                .map(|(state, attempts, _)| (state, attempts));
            let token = next_token(&tx)?;
            let state = JobState::Leased {
                token,
                until_ms,
                next_due_ms,
            };
            write_held(&tx, &run, &state, attempts, private)?;
            tx.commit().map_err(db)?;
            let lease = Lease {
                run_id,
                token,
                attempts,
            };
            Ok(Some((lease, current.map(|(s, _)| s))))
        })
        .await
    }

    fn renews(&self) -> bool {
        true
    }

    async fn lease_left_ms(&self, run_id: RunId) -> Result<Option<i64>, CoreError> {
        let clock = self.inner.clock.clone();
        self.call(move |conn| {
            let now = clock.now_ms();
            Ok(match read_held(conn, &run_id.to_string())? {
                Some((JobState::Leased { until_ms, .. }, _, _)) if until_ms > now => {
                    Some(until_ms - now)
                }
                _ => None,
            })
        })
        .await
    }

    async fn renew(&self, lease: &Lease, lease_ms: i64) -> Result<(), CoreError> {
        assert!(lease_ms > 0, "a lease lasts some time");
        let clock = self.inner.clock.clone();
        let run_id = lease.run_id;
        let actual = lease.token;
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let until_ms = clock.now_ms().checked_add(lease_ms).ok_or_else(|| {
                CoreError::Store(format!("lease of {lease_ms} ms overflows the clock"))
            })?;
            let run = run_id.to_string();
            let (state, attempts, private) = read_held(&tx, &run)?
                .ok_or_else(|| CoreError::NotFound(format!("job for run {run_id}")))?;
            let next_due_ms = held_by(&state, actual)?;
            let renewed = JobState::Leased {
                token: actual,
                until_ms,
                next_due_ms,
            };
            write_held(&tx, &run, &renewed, attempts, private)?;
            tx.commit().map_err(db)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_row_shape_maps_to_its_job_state() {
        let states = [
            JobState::Pending { due_ms: 5 },
            JobState::Leased {
                token: 3,
                until_ms: 9,
                next_due_ms: None,
            },
            JobState::Leased {
                token: 4,
                until_ms: 9,
                next_due_ms: Some(7),
            },
            JobState::Done,
            JobState::Failed {
                error: "boom".into(),
            },
        ];
        for state in states {
            assert_eq!(to_state(to_row(&state).unwrap()).unwrap(), state);
        }
        let bad = Row {
            state: "leased".into(),
            claim_at_ms: Some(1),
            token: None,
            next_due_ms: None,
            error: None,
        };
        assert!(
            matches!(to_state(bad), Err(CoreError::Store(m)) if m.starts_with("corrupt store"))
        );
        let unknown = Row {
            state: "lost".into(),
            claim_at_ms: None,
            token: None,
            next_due_ms: None,
            error: None,
        };
        assert!(to_state(unknown).is_err());
        assert!(parse_run("not a uuid").is_err());
        let run = RunId::new();
        assert_eq!(parse_run(&run.to_string()).unwrap(), run);
    }
}
