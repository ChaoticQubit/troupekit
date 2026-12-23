use crate::{BYTEA, INT4, INT8, PgStore, TEXT, pg};
use async_trait::async_trait;
use serde_json::Value;
use tokio_postgres::{IsolationLevel, Transaction};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::message::Message;
use troupekit_core::store::{
    BlobStore, BranchWrite, Checkpoint, CheckpointStore, ForkLink, MemoryLog,
};
use troupekit_trace::{Level, Span, Trace, content, trace_span};

const STATE_DEPTH_MAX: usize = 127;

/// Marks `span` failed with the fixed text `what`, records the code of `e`
/// as `reason` and keeps the text of `e` as content.
fn fail_span(span: &mut Span, what: &'static str, e: &CoreError) {
    span.fail(what);
    span.record("reason", e.code());
    span.record("error", content(e.to_string()));
}

/// Converts a caller's `u64` to a Postgres `bigint`.
/// Input: the value and its name for the message.
/// Output: the `i64`, or `CoreError::Store` when it does not fit.
pub(crate) fn to_sql_int(name: &str, value: u64) -> Result<i64, CoreError> {
    i64::try_from(value).map_err(|_| CoreError::Store(format!("{name} {value} is above i64::MAX")))
}

/// Converts a stored `bigint` back to `u64`.
/// Input: the value and its name. Output: the `u64`, or
/// `CoreError::Store("corrupt store: ...")` for a negative value.
pub(crate) fn from_sql_int(name: &str, value: i64) -> Result<u64, CoreError> {
    u64::try_from(value).map_err(|_| corrupt(format!("negative {name} {value}")))
}

/// Builds the error for a stored value that cannot be right.
/// Input: what was wrong. Output: `CoreError::Store("corrupt store: ...")`.
pub(crate) fn corrupt(what: String) -> CoreError {
    CoreError::Store(format!("corrupt store: {what}"))
}

/// Tells whether `value` nests arrays and objects at most `levels_left`
/// deep. Recursion stops one level past the limit, so it is bounded.
fn fits_depth(value: &Value, levels_left: usize) -> bool {
    assert!(
        levels_left <= STATE_DEPTH_MAX,
        "depth budget above the limit"
    );
    match value {
        Value::Array(items) => {
            levels_left > 0 && items.iter().all(|v| fits_depth(v, levels_left - 1))
        }
        Value::Object(map) => {
            levels_left > 0 && map.values().all(|v| fits_depth(v, levels_left - 1))
        }
        _ => true,
    }
}

/// Refuses JSON the read path could not decode because it nests too deep.
/// Input: the value and what it is. Output: `Ok`, or `CoreError::TooLarge`.
fn check_depth(value: &Value, what: &str) -> Result<(), CoreError> {
    if fits_depth(value, STATE_DEPTH_MAX) {
        return Ok(());
    }
    Err(CoreError::TooLarge(format!(
        "{what} nests deeper than {STATE_DEPTH_MAX} levels"
    )))
}

fn decode_state(bytes: &[u8]) -> Result<Value, CoreError> {
    serde_json::from_slice(bytes).map_err(|e| corrupt(format!("checkpoint state is not JSON: {e}")))
}

/// Parses a run id stored as text by this store.
/// Input: the text and the column it came from.
/// Output: the id, or `CoreError::Store("corrupt store: ...")`.
pub(crate) fn parse_run_id(text: String, column: &str) -> Result<RunId, CoreError> {
    serde_json::from_value(Value::String(text))
        .map_err(|_| corrupt(format!("{column} is not a run id")))
}

/// Refuses a list longer than `max` rows, read with `LIMIT max + 1`.
fn check_rows<T>(rows: &[T], max: u64, what: &str) -> Result<(), CoreError> {
    if rows.len() as u64 > max {
        return Err(CoreError::TooLarge(format!(
            "{what} has more than max_history_steps {max} rows"
        )));
    }
    Ok(())
}

fn row_checkpoint(run_id: RunId, step: i64, bytes: &[u8]) -> Result<Checkpoint, CoreError> {
    Ok(Checkpoint {
        run_id,
        step: from_sql_int("step", step)?,
        state: decode_state(bytes)?,
    })
}

/// Locks the head row of `run`, creating it at `next_step = 0` first when
/// missing, and returns `next_step`. Every write that depends on the run's
/// latest step holds this lock until commit, so under `READ COMMITTED` two
/// writers are serialised on the row and none acts on a stale step.
async fn lock_run(tx: &Transaction<'_>, s: &str, run: &str) -> Result<u64, CoreError> {
    tx.execute_typed(
        &format!("INSERT INTO {s}.run_head (run_id, next_step) VALUES ($1, 0) ON CONFLICT (run_id) DO NOTHING"),
        &[(&run, TEXT)],
    )
    .await
    .map_err(pg)?;
    let next: i64 = tx
        .query_typed_one(
            &format!("SELECT next_step FROM {s}.run_head WHERE run_id = $1 FOR UPDATE"),
            &[(&run, TEXT)],
        )
        .await
        .map_err(pg)?
        .try_get(0)
        .map_err(pg)?;
    from_sql_int("next_step", next)
}

/// Locks the head row of `log`, creating it at `len = 0` when missing, and
/// returns `len`. Same rule as `lock_run`, for `append`.
async fn lock_log(tx: &Transaction<'_>, s: &str, log: &str) -> Result<u64, CoreError> {
    tx.execute_typed(
        &format!(
            "INSERT INTO {s}.memory_head (log, len) VALUES ($1, 0) ON CONFLICT (log) DO NOTHING"
        ),
        &[(&log, TEXT)],
    )
    .await
    .map_err(pg)?;
    let len: i64 = tx
        .query_typed_one(
            &format!("SELECT len FROM {s}.memory_head WHERE log = $1 FOR UPDATE"),
            &[(&log, TEXT)],
        )
        .await
        .map_err(pg)?
        .try_get(0)
        .map_err(pg)?;
    from_sql_int("log length", len)
}

impl PgStore {
    async fn save_checkpoint(&self, cp: Checkpoint, bytes: Vec<u8>) -> Result<(), CoreError> {
        let s = self.schema();
        let run = cp.run_id.to_string();
        let step = to_sql_int("step", cp.step)?;
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let expected = lock_run(&tx, s, &run).await?;
        if cp.step != expected {
            return Err(CoreError::Conflict {
                expected,
                actual: cp.step,
            });
        }
        let next = to_sql_int(
            "step",
            cp.step
                .checked_add(1)
                .ok_or_else(|| corrupt("step at u64::MAX".into()))?,
        )?;
        let inserted = tx
            .execute_typed(
                &format!("INSERT INTO {s}.checkpoint (run_id, step, state) VALUES ($1, $2, $3)"),
                &[(&run, TEXT), (&step, INT8), (&bytes, BYTEA)],
            )
            .await
            .map_err(pg)?;
        assert_eq!(inserted, 1);
        let updated = tx
            .execute_typed(
                &format!("UPDATE {s}.run_head SET next_step = $2 WHERE run_id = $1"),
                &[(&run, TEXT), (&next, INT8)],
            )
            .await
            .map_err(pg)?;
        assert_eq!(updated, 1);
        tx.commit().await.map_err(pg)
    }

    async fn latest_checkpoint(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let run = run_id.to_string();
        let rows = self
            .one(
                &format!(
                    "SELECT step, state FROM {}.checkpoint WHERE run_id = $1 ORDER BY step DESC LIMIT 1",
                    self.schema()
                ),
                &[(&run, TEXT)],
                true,
            )
            .await?;
        assert!(rows.len() <= 1);
        rows.into_iter()
            .next()
            .map(|row| {
                let step: i64 = row.try_get(0).map_err(pg)?;
                let bytes: Vec<u8> = row.try_get(1).map_err(pg)?;
                row_checkpoint(run_id, step, &bytes)
            })
            .transpose()
    }
}

#[async_trait]
impl CheckpointStore for PgStore {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        to_sql_int("step", cp.step)?;
        check_depth(&cp.state, "checkpoint state")?;
        let bytes = serde_json::to_vec(&cp.state)
            .map_err(|e| CoreError::Store(format!("cannot encode checkpoint state: {e}")))?;
        let max = self.limits().state_bytes_max;
        if bytes.len() as u64 > max {
            return Err(CoreError::TooLarge(format!(
                "checkpoint state is {} bytes, above max_state_bytes {max}",
                bytes.len()
            )));
        }
        let run = cp.run_id.to_string();
        let mut span = trace_span!(
            level: Level::Debug,
            Trace::Store,
            "checkpoint.save",
            store = "postgres",
            run = run.as_str(),
            step = cp.step,
            bytes = bytes.len()
        );
        let result = span.instrument(self.save_checkpoint(cp, bytes)).await;
        if let Err(e) = &result {
            fail_span(&mut span, "checkpoint save failed", e);
        }
        result
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let run = run_id.to_string();
        let mut span = trace_span!(
            level: Level::Debug,
            Trace::Store,
            "checkpoint.latest",
            store = "postgres",
            run = run.as_str()
        );
        let result = span.instrument(self.latest_checkpoint(run_id)).await;
        match &result {
            Ok(Some(cp)) => span.record("found_step", cp.step),
            Ok(None) => span.record("found", false),
            Err(e) => fail_span(&mut span, "checkpoint load failed", e),
        }
        result
    }

    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        let s = self.schema();
        let run = run_id.to_string();
        let max = self.limits().history_steps_max;
        let max_bytes = self.limits().history_bytes_max;
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::RepeatableRead, true)
            .await?;
        let sizes = tx
            .query_typed_one(
                &format!(
                    "SELECT count(*), coalesce(sum(octet_length(state)), 0)::bigint \
                     FROM {s}.checkpoint WHERE run_id = $1"
                ),
                &[(&run, TEXT)],
            )
            .await
            .map_err(pg)?;
        let count = from_sql_int("count", sizes.try_get(0).map_err(pg)?)?;
        let bytes = from_sql_int("history bytes", sizes.try_get(1).map_err(pg)?)?;
        if count > max {
            return Err(CoreError::TooLarge(format!(
                "run has {count} kept steps, above max_history_steps {max}"
            )));
        }
        if bytes > max_bytes {
            return Err(CoreError::Store(format!(
                "run history is above max_history_bytes {max_bytes}"
            )));
        }
        let rows = tx
            .query_typed(
                &format!("SELECT step, state FROM {s}.checkpoint WHERE run_id = $1 ORDER BY step"),
                &[(&run, TEXT)],
            )
            .await
            .map_err(pg)?;
        let mut out = Vec::with_capacity(rows.len());
        let mut total = 0u64;
        for row in rows {
            let step: i64 = row.try_get(0).map_err(pg)?;
            let bytes: Vec<u8> = row.try_get(1).map_err(pg)?;
            total = total.saturating_add(bytes.len() as u64);
            if total > max_bytes {
                return Err(CoreError::Store(format!(
                    "run history is above max_history_bytes {max_bytes}"
                )));
            }
            out.push(row_checkpoint(run_id, step, &bytes)?);
        }
        tx.commit().await.map_err(pg)?;
        assert_eq!(
            out.len() as u64,
            count,
            "one snapshot gives the count and the rows"
        );
        assert!(out.windows(2).all(|w| w[0].step < w[1].step));
        Ok(out)
    }

    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        let run = run_id.to_string();
        let step_sql = to_sql_int("step", step)?;
        let rows = self
            .one(
                &format!(
                    "SELECT state FROM {}.checkpoint WHERE run_id = $1 AND step = $2",
                    self.schema()
                ),
                &[(&run, TEXT), (&step_sql, INT8)],
                true,
            )
            .await?;
        assert!(rows.len() <= 1);
        rows.into_iter()
            .next()
            .map(|row| {
                let bytes: Vec<u8> = row.try_get(0).map_err(pg)?;
                row_checkpoint(run_id, step_sql, &bytes)
            })
            .transpose()
    }

    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        if keep_last == 0 {
            return Err(CoreError::Store(
                "prune keep_last must be at least 1".into(),
            ));
        }
        let s = self.schema();
        let run = run_id.to_string();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let head = tx
            .query_typed_opt(
                &format!("SELECT next_step FROM {s}.run_head WHERE run_id = $1 FOR UPDATE"),
                &[(&run, TEXT)],
            )
            .await
            .map_err(pg)?;
        let next = match head {
            Some(row) => from_sql_int("next_step", row.try_get(0).map_err(pg)?)?,
            None => 0,
        };
        if next == 0 {
            return Ok(0);
        }
        let cutoff = next.saturating_sub(keep_last);
        assert!(cutoff < next, "prune never reaches the latest step");
        let cutoff = to_sql_int("step", cutoff)?;
        let deleted = tx
            .execute_typed(
                &format!("DELETE FROM {s}.checkpoint WHERE run_id = $1 AND step < $2"),
                &[(&run, TEXT), (&cutoff, INT8)],
            )
            .await
            .map_err(pg)?;
        let latest = to_sql_int("step", next - 1)?;
        let kept = tx
            .query_typed_opt(
                &format!("SELECT 1 FROM {s}.checkpoint WHERE run_id = $1 AND step = $2"),
                &[(&run, TEXT), (&latest, INT8)],
            )
            .await
            .map_err(pg)?;
        if kept.is_none() {
            return Err(corrupt(format!(
                "run head says step {latest} but it is missing"
            )));
        }
        tx.commit().await.map_err(pg)?;
        Ok(deleted)
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        let step_sql = to_sql_int("step", step)?;
        check_depth(write.write(), "branch write")?;
        let bytes = serde_json::to_vec(write.write())
            .map_err(|e| CoreError::Store(format!("cannot encode branch write: {e}")))?;
        let max = self.limits().branch_write_bytes();
        let size = bytes.len() as u64 + write.node().len() as u64;
        if size > max {
            return Err(CoreError::TooLarge(format!(
                "branch write is {size} bytes, above max_branch_write_bytes {max}"
            )));
        }
        let s = self.schema();
        let run = run_id.to_string();
        let branch = i32::try_from(write.branch()).map_err(|_| {
            CoreError::Store(format!("branch index {} is above i32::MAX", write.branch()))
        })?;
        let node = write.node().to_string();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let next = lock_run(&tx, s, &run).await?;
        if step < next {
            return Err(CoreError::Conflict {
                expected: next,
                actual: step,
            });
        }
        let inserted = tx
            .execute_typed(
                &format!(
                    "INSERT INTO {s}.branch_write (run_id, step, branch, node, write) VALUES ($1, $2, $3, $4, $5) \
                     ON CONFLICT (run_id, step, branch) DO NOTHING"
                ),
                &[(&run, TEXT), (&step_sql, INT8), (&branch, INT4), (&node, TEXT), (&bytes, BYTEA)],
            )
            .await
            .map_err(pg)?;
        if inserted == 1 {
            tx.commit().await.map_err(pg)?;
            return Ok(true);
        }
        assert_eq!(inserted, 0);
        let kept = tx
            .query_typed_one(
                &format!("SELECT node, write FROM {s}.branch_write WHERE run_id = $1 AND step = $2 AND branch = $3"),
                &[(&run, TEXT), (&step_sql, INT8), (&branch, INT4)],
            )
            .await
            .map_err(pg)?;
        let kept_node: String = kept.try_get(0).map_err(pg)?;
        let kept_bytes: Vec<u8> = kept.try_get(1).map_err(pg)?;
        if kept_node == node && kept_bytes == bytes {
            return Ok(true);
        }
        Err(CoreError::Conflict {
            expected: step,
            actual: step,
        })
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        let step = to_sql_int("step", step)?;
        let run = run_id.to_string();
        let max = self.limits().history_steps_max;
        let limit = to_sql_int("limit", max.saturating_add(1))?;
        let rows = self
            .one(
                &format!(
                    "SELECT branch, node, write FROM {}.branch_write \
                     WHERE run_id = $1 AND step = $2 ORDER BY branch LIMIT $3",
                    self.schema()
                ),
                &[(&run, TEXT), (&step, INT8), (&limit, INT8)],
                true,
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let branch: i32 = row.try_get(0).map_err(pg)?;
            let node: String = row.try_get(1).map_err(pg)?;
            let bytes: Vec<u8> = row.try_get(2).map_err(pg)?;
            let branch =
                u32::try_from(branch).map_err(|_| corrupt(format!("branch index {branch}")))?;
            let write: Value = serde_json::from_slice(&bytes)
                .map_err(|e| corrupt(format!("branch write is not JSON: {e}")))?;
            out.push(BranchWrite::new(branch, node, write));
            check_rows(&out, max, "step")?;
        }
        assert!(out.windows(2).all(|w| w[0].branch() < w[1].branch()));
        Ok(out)
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        let s = self.schema();
        let below = to_sql_int("step", below)?;
        let run = run_id.to_string();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        lock_run(&tx, s, &run).await?;
        let deleted = tx
            .execute_typed(
                &format!("DELETE FROM {s}.branch_write WHERE run_id = $1 AND step < $2"),
                &[(&run, TEXT), (&below, INT8)],
            )
            .await
            .map_err(pg)?;
        let left: i64 = tx
            .query_typed_one(
                &format!("SELECT count(*) FROM {s}.branch_write WHERE run_id = $1 AND step < $2"),
                &[(&run, TEXT), (&below, INT8)],
            )
            .await
            .map_err(pg)?
            .try_get(0)
            .map_err(pg)?;
        assert_eq!(left, 0, "the run lock keeps save_branch out until commit");
        tx.commit().await.map_err(pg)?;
        Ok(deleted)
    }

    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        if link.child() == link.parent() {
            return Err(CoreError::Store(
                "a run cannot be forked from itself".into(),
            ));
        }
        let s = self.schema();
        let parent_step = to_sql_int("parent_step", link.parent_step())?;
        let child = link.child().to_string();
        let parent = link.parent().to_string();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let inserted = tx
            .execute_typed(
                &format!(
                    "INSERT INTO {s}.run_fork (child, parent, parent_step) VALUES ($1, $2, $3) \
                     ON CONFLICT (child) DO NOTHING"
                ),
                &[(&child, TEXT), (&parent, TEXT), (&parent_step, INT8)],
            )
            .await
            .map_err(pg)?;
        if inserted == 1 {
            tx.commit().await.map_err(pg)?;
            return Ok(true);
        }
        let kept = tx
            .query_typed_one(
                &format!("SELECT parent, parent_step FROM {s}.run_fork WHERE child = $1"),
                &[(&child, TEXT)],
            )
            .await
            .map_err(pg)?;
        let kept_parent: String = kept.try_get(0).map_err(pg)?;
        let kept_step: i64 = kept.try_get(1).map_err(pg)?;
        if kept_parent == parent && kept_step == parent_step {
            return Ok(true);
        }
        Err(CoreError::Conflict {
            expected: from_sql_int("parent_step", kept_step)?,
            actual: link.parent_step(),
        })
    }

    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        let parent_text = parent.to_string();
        let max = self.limits().history_steps_max;
        let limit = to_sql_int("limit", max.saturating_add(1))?;
        let rows = self
            .one(
                &format!(
                    "SELECT child, parent_step FROM {}.run_fork WHERE parent = $1 \
                     ORDER BY child COLLATE \"C\" LIMIT $2",
                    self.schema()
                ),
                &[(&parent_text, TEXT), (&limit, INT8)],
                true,
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let child = parse_run_id(row.try_get(0).map_err(pg)?, "run_fork child")?;
            let step: i64 = row.try_get(1).map_err(pg)?;
            out.push(ForkLink::new(
                child,
                parent,
                from_sql_int("parent_step", step)?,
            ));
            check_rows(&out, max, "fork list")?;
        }
        assert!(out.windows(2).all(|w| w[0].child() < w[1].child()));
        Ok(out)
    }
}

#[async_trait]
impl MemoryLog for PgStore {
    async fn append(
        &self,
        log: &str,
        expected_len: u64,
        entries: Vec<Message>,
    ) -> Result<u64, CoreError> {
        let mut encoded = Vec::with_capacity(entries.len());
        for message in &entries {
            let value = serde_json::to_value(message)
                .map_err(|e| CoreError::Store(format!("cannot encode message: {e}")))?;
            check_depth(&value, "message")?;
            encoded.push(
                serde_json::to_vec(&value)
                    .map_err(|e| CoreError::Store(format!("cannot encode message: {e}")))?,
            );
        }
        let s = self.schema();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let actual = lock_log(&tx, s, log).await?;
        if actual != expected_len {
            return Err(CoreError::Conflict {
                expected: expected_len,
                actual,
            });
        }
        let added = encoded.len() as u64;
        let len = actual
            .checked_add(added)
            .ok_or_else(|| corrupt("log index at u64::MAX".into()))?;
        let insert =
            format!("INSERT INTO {s}.memory_entry (log, idx, message) VALUES ($1, $2, $3)");
        for (offset, bytes) in encoded.iter().enumerate() {
            let idx = to_sql_int("log index", actual + offset as u64)?;
            let inserted = tx
                .execute_typed(&insert, &[(&log, TEXT), (&idx, INT8), (bytes, BYTEA)])
                .await
                .map_err(pg)?;
            assert_eq!(inserted, 1);
        }
        let len_sql = to_sql_int("log length", len)?;
        let updated = tx
            .execute_typed(
                &format!("UPDATE {s}.memory_head SET len = $2 WHERE log = $1"),
                &[(&log, TEXT), (&len_sql, INT8)],
            )
            .await
            .map_err(pg)?;
        assert_eq!(updated, 1);
        tx.commit().await.map_err(pg)?;
        Ok(len)
    }

    async fn read(&self, log: &str) -> Result<Vec<Message>, CoreError> {
        let rows = self
            .one(
                &format!(
                    "SELECT idx, message FROM {}.memory_entry WHERE log = $1 ORDER BY idx",
                    self.schema()
                ),
                &[(&log, TEXT)],
                true,
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let idx: i64 = row.try_get(0).map_err(pg)?;
            if from_sql_int("log index", idx)? != out.len() as u64 {
                return Err(corrupt(format!("log has a gap at index {}", out.len())));
            }
            let bytes: Vec<u8> = row.try_get(1).map_err(pg)?;
            out.push(
                serde_json::from_slice(&bytes)
                    .map_err(|e| corrupt(format!("message is not valid: {e}")))?,
            );
        }
        Ok(out)
    }
}

#[async_trait]
impl BlobStore for PgStore {
    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<(), CoreError> {
        let max = self.limits().blob_bytes_max;
        if bytes.len() as u64 > max {
            return Err(CoreError::TooLarge(format!(
                "blob is {} bytes, above max_blob_bytes {max}",
                bytes.len()
            )));
        }
        let rows = self
            .one(
                &format!(
                    "INSERT INTO {}.blob_entry (path, bytes) VALUES ($1, $2) \
                     ON CONFLICT (path) DO UPDATE SET bytes = excluded.bytes RETURNING 1",
                    self.schema()
                ),
                &[(&path, TEXT), (&bytes, BYTEA)],
                false,
            )
            .await?;
        assert_eq!(rows.len(), 1);
        Ok(())
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, CoreError> {
        let rows = self
            .one(
                &format!(
                    "SELECT bytes FROM {}.blob_entry WHERE path = $1",
                    self.schema()
                ),
                &[(&path, TEXT)],
                true,
            )
            .await?;
        assert!(rows.len() <= 1);
        match rows.into_iter().next() {
            Some(row) => row.try_get(0).map_err(pg),
            None => Err(CoreError::NotFound(path.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit_trace::{MemorySink, Tracer};

    #[tokio::test]
    async fn a_failed_store_span_says_why_without_its_error_text() {
        let sink = std::sync::Arc::new(MemorySink::default());
        let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
        let error = CoreError::Store("/home/planted/secrets.db sk-planted-0000".into());
        tracer
            .in_scope(async {
                let mut span = trace_span!(Trace::Store, "checkpoint.save");
                fail_span(&mut span, "checkpoint save failed", &error);
            })
            .await;
        drop(tracer);
        let lines = sink.lines().join("\n");
        assert!(!lines.contains("planted"), "{lines}");
        let records: Vec<Value> = sink
            .lines()
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let end = records.iter().find(|r| r["t"] == "end").unwrap();
        assert_eq!(end["level"], "error", "{lines}");
        assert_eq!(end["err"], "checkpoint save failed", "{lines}");
        assert_eq!(end["fields"]["reason"], "store", "{lines}");
        assert!(end["fields"]["error"]["bytes"].is_u64(), "{lines}");
    }
}
