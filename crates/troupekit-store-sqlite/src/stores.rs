use crate::{SqliteStore, db};
use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::message::Message;
use troupekit_core::store::{
    BlobStore, BranchWrite, Checkpoint, CheckpointStore, ForkLink, Hold, MemoryLog, UsageLedger,
    random_hold_id,
};
use troupekit_trace::{Level, Trace, content, trace, trace_span};

/// Starts the write transaction every check-then-write uses. `IMMEDIATE`
/// takes the write lock at once, so two handles never both pass a check.
pub(crate) fn immediate(conn: &mut Connection) -> Result<Transaction<'_>, CoreError> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)
}

/// Converts a caller's `u64` named `name` to a SQLite integer, refusing a
/// value above `i64::MAX` with `CoreError::Store`.
pub(crate) fn to_sql_int(name: &str, value: u64) -> Result<i64, CoreError> {
    i64::try_from(value).map_err(|_| CoreError::Store(format!("{name} {value} is above i64::MAX")))
}

/// Converts a stored SQLite integer back to `u64`, refusing a negative
/// value as a corrupt store.
pub(crate) fn from_sql_int(name: &str, value: i64) -> Result<u64, CoreError> {
    u64::try_from(value).map_err(|_| corrupt(format!("negative {name} {value}")))
}

/// Builds the `CoreError::Store("corrupt store: ...")` error for a value
/// read from the file that cannot be right.
pub(crate) fn corrupt(what: String) -> CoreError {
    CoreError::Store(format!("corrupt store: {what}"))
}

const STATE_DEPTH_MAX: usize = 127;

/// Tells whether `value` nests arrays and objects at most `levels_left`
/// deep, which is what `decode_state` can read back. Recursion stops one
/// level past the limit, so it is bounded.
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

/// Refuses JSON the read path could not decode because it nests too
/// deep. Input: the value and what it is, for the message. Output: `Ok`
/// when it fits, `CoreError::TooLarge` naming the limit otherwise.
pub(crate) fn check_depth(value: &Value, what: &str) -> Result<(), CoreError> {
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

fn max_step(tx: &Transaction<'_>, run: &str) -> Result<Option<u64>, CoreError> {
    let max: Option<i64> = tx
        .query_row(
            "SELECT MAX(step) FROM checkpoint WHERE run_id = ?1",
            [run],
            |row| row.get(0),
        )
        .map_err(db)?;
    max.map(|m| from_sql_int("step", m)).transpose()
}

/// Counts the branch writes of `run` below step `below`.
/// Input: the open transaction, the run and the step. Output: the count;
/// `drop_branch_writes` asserts it is zero after its delete.
fn branch_writes_below(tx: &Transaction<'_>, run: &str, below: i64) -> Result<i64, CoreError> {
    tx.query_row(
        "SELECT COUNT(*) FROM branch_write WHERE run_id = ?1 AND step < ?2",
        params![run, below],
        |row| row.get(0),
    )
    .map_err(db)
}

/// Parses a run id stored as text by this store.
/// Input: the text and the column it came from, for the message.
/// Output: the id, or `CoreError::Store("corrupt store: ...")`.
fn parse_run_id(text: String, column: &str) -> Result<RunId, CoreError> {
    serde_json::from_value(Value::String(text))
        .map_err(|_| corrupt(format!("{column} is not a run id")))
}

/// Refuses a list longer than `max` rows, read with `LIMIT max + 1`.
/// Input: the rows read, the cap and what they are. Output: `Ok` when
/// the list fits, `CoreError::TooLarge` naming `max_history_steps` otherwise.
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

#[async_trait]
impl CheckpointStore for SqliteStore {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        let step = to_sql_int("step", cp.step)?;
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
        let actual = cp.step;
        let mut span = trace_span!(
            level: Level::Debug,
            Trace::Store,
            "checkpoint.save",
            store = "sqlite",
            run = run.as_str(),
            step = actual,
            bytes = bytes.len()
        );
        let result = span
            .instrument(self.call(move |conn| {
                let tx = immediate(conn)?;
                let expected = match max_step(&tx, &run)? {
                    None => 0,
                    Some(m) => m
                        .checked_add(1)
                        .ok_or_else(|| corrupt("step at u64::MAX".into()))?,
                };
                if actual != expected {
                    return Err(CoreError::Conflict { expected, actual });
                }
                let inserted = tx
                    .execute(
                        "INSERT INTO checkpoint (run_id, step, state_json) VALUES (?1, ?2, ?3)",
                        params![run, step, bytes],
                    )
                    .map_err(db)?;
                assert_eq!(inserted, 1);
                assert_eq!(max_step(&tx, &run)?, Some(actual));
                tx.commit().map_err(db)
            }))
            .await;
        if let Err(e) = &result {
            span.fail("checkpoint save failed");
            span.record("reason", e.code());
            span.record("error", content(e.to_string()));
        }
        result
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let run = run_id.to_string();
        let mut span = trace_span!(
            level: Level::Debug,
            Trace::Store,
            "checkpoint.latest",
            store = "sqlite",
            run = run.as_str()
        );
        let result = span
            .instrument(self.call(move |conn| {
                let row: Option<(i64, Vec<u8>)> = conn
                    .query_row(
                        "SELECT step, state_json FROM checkpoint WHERE run_id = ?1 \
                     ORDER BY step DESC LIMIT 1",
                        [&run],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(db)?;
                row.map(|(step, bytes)| row_checkpoint(run_id, step, &bytes))
                    .transpose()
            }))
            .await;
        match &result {
            Ok(Some(cp)) => span.record("found_step", cp.step),
            Ok(None) => span.record("found", false),
            Err(e) => {
                span.fail("checkpoint load failed");
                span.record("reason", e.code());
                span.record("error", content(e.to_string()));
            }
        }
        result
    }

    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        let run = run_id.to_string();
        let max = self.limits().history_steps_max;
        let max_bytes = self.limits().history_bytes_max;
        self.call(move |conn| {
            let tx = conn.transaction().map_err(db)?;
            let count: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM checkpoint WHERE run_id = ?1",
                    [&run],
                    |r| r.get(0),
                )
                .map_err(db)?;
            let count = from_sql_int("count", count)?;
            if count > max {
                return Err(CoreError::TooLarge(format!(
                    "run has {count} kept steps, above max_history_steps {max}"
                )));
            }
            let mut stmt = tx
                .prepare_cached(
                    "SELECT step, state_json FROM checkpoint WHERE run_id = ?1 ORDER BY step",
                )
                .map_err(db)?;
            let rows = stmt
                .query_map([&run], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .map_err(db)?;
            let mut out = Vec::with_capacity(count as usize);
            let mut total = 0u64;
            for row in rows {
                let (step, bytes) = row.map_err(db)?;
                total = total.saturating_add(bytes.len() as u64);
                if total > max_bytes {
                    return Err(CoreError::Store(format!(
                        "run history is above max_history_bytes {max_bytes}"
                    )));
                }
                out.push(row_checkpoint(run_id, step, &bytes)?);
            }
            assert!(total <= max_bytes);
            assert_eq!(out.len() as u64, count);
            assert!(out.windows(2).all(|w| w[0].step < w[1].step));
            Ok(out)
        })
        .await
    }

    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        let run = run_id.to_string();
        let step_sql = to_sql_int("step", step)?;
        self.call(move |conn| {
            let bytes: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT state_json FROM checkpoint WHERE run_id = ?1 AND step = ?2",
                    params![run, step_sql],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?;
            bytes
                .map(|b| row_checkpoint(run_id, step_sql, &b))
                .transpose()
        })
        .await
    }

    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        if keep_last == 0 {
            return Err(CoreError::Store(
                "prune keep_last must be at least 1".into(),
            ));
        }
        let run = run_id.to_string();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let Some(max) = max_step(&tx, &run)? else {
                return Ok(0);
            };
            let cutoff = (max + 1).saturating_sub(keep_last);
            assert!(cutoff <= max, "prune never reaches the latest step");
            let cutoff = to_sql_int("step", cutoff)?;
            let deleted = tx
                .execute(
                    "DELETE FROM checkpoint WHERE run_id = ?1 AND step < ?2",
                    params![run, cutoff],
                )
                .map_err(db)?;
            assert_eq!(max_step(&tx, &run)?, Some(max));
            tx.commit().map_err(db)?;
            Ok(deleted as u64)
        })
        .await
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
        let run = run_id.to_string();
        let branch = i64::from(write.branch());
        let node = write.node().to_string();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            if let Some(latest) = max_step(&tx, &run)?
                && step <= latest
            {
                let expected = latest
                    .checked_add(1)
                    .ok_or_else(|| corrupt("step at u64::MAX".into()))?;
                return Err(CoreError::Conflict {
                    expected,
                    actual: step,
                });
            }
            let kept: Option<(String, Vec<u8>)> = tx
                .query_row(
                    "SELECT node, write_json FROM branch_write \
                     WHERE run_id = ?1 AND step = ?2 AND branch = ?3",
                    params![run, step_sql, branch],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db)?;
            match kept {
                Some((kept_node, kept_bytes)) if kept_node == node && kept_bytes == bytes => {
                    Ok(true)
                }
                Some(_) => Err(CoreError::Conflict {
                    expected: step,
                    actual: step,
                }),
                None => {
                    let inserted = tx
                        .execute(
                            "INSERT INTO branch_write (run_id, step, branch, node, write_json) \
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![run, step_sql, branch, node, bytes],
                        )
                        .map_err(db)?;
                    assert_eq!(inserted, 1);
                    tx.commit().map_err(db)?;
                    Ok(true)
                }
            }
        })
        .await
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        let step = to_sql_int("step", step)?;
        let run = run_id.to_string();
        let max = self.limits().history_steps_max;
        self.call(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT branch, node, write_json FROM branch_write \
                     WHERE run_id = ?1 AND step = ?2 ORDER BY branch LIMIT ?3",
                )
                .map_err(db)?;
            let limit = to_sql_int("limit", max.saturating_add(1))?;
            let rows = stmt
                .query_map(params![run, step, limit], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                    ))
                })
                .map_err(db)?;
            let mut out = Vec::new();
            for row in rows {
                let (branch, node, bytes) = row.map_err(db)?;
                let branch =
                    u32::try_from(branch).map_err(|_| corrupt(format!("branch index {branch}")))?;
                let write: Value = serde_json::from_slice(&bytes)
                    .map_err(|e| corrupt(format!("branch write is not JSON: {e}")))?;
                out.push(BranchWrite::new(branch, node, write));
                check_rows(&out, max, "step")?;
            }
            assert!(out.windows(2).all(|w| w[0].branch() < w[1].branch()));
            Ok(out)
        })
        .await
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        let below = to_sql_int("step", below)?;
        let run = run_id.to_string();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let deleted = tx
                .execute(
                    "DELETE FROM branch_write WHERE run_id = ?1 AND step < ?2",
                    params![run, below],
                )
                .map_err(db)?;
            assert_eq!(branch_writes_below(&tx, &run, below)?, 0);
            tx.commit().map_err(db)?;
            Ok(deleted as u64)
        })
        .await
    }

    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        if link.child() == link.parent() {
            return Err(CoreError::Store(
                "a run cannot be forked from itself".into(),
            ));
        }
        let parent_step = to_sql_int("parent_step", link.parent_step())?;
        let child = link.child().to_string();
        let parent = link.parent().to_string();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let kept: Option<(String, i64)> = tx
                .query_row(
                    "SELECT parent, parent_step FROM run_fork WHERE child = ?1",
                    [&child],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db)?;
            match kept {
                Some((kept_parent, kept_step))
                    if kept_parent == parent && kept_step == parent_step =>
                {
                    Ok(true)
                }
                Some((_, kept_step)) => Err(CoreError::Conflict {
                    expected: from_sql_int("parent_step", kept_step)?,
                    actual: link.parent_step(),
                }),
                None => {
                    let inserted = tx
                        .execute(
                            "INSERT INTO run_fork (child, parent, parent_step) VALUES (?1, ?2, ?3)",
                            params![child, parent, parent_step],
                        )
                        .map_err(db)?;
                    assert_eq!(inserted, 1);
                    tx.commit().map_err(db)?;
                    Ok(true)
                }
            }
        })
        .await
    }

    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        let parent_text = parent.to_string();
        let max = self.limits().history_steps_max;
        self.call(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT child, parent_step FROM run_fork WHERE parent = ?1 \
                     ORDER BY child LIMIT ?2",
                )
                .map_err(db)?;
            let limit = to_sql_int("limit", max.saturating_add(1))?;
            let rows = stmt
                .query_map(params![parent_text, limit], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(db)?;
            let mut out = Vec::new();
            for row in rows {
                let (child, step) = row.map_err(db)?;
                let child = parse_run_id(child, "run_fork child")?;
                out.push(ForkLink::new(
                    child,
                    parent,
                    from_sql_int("parent_step", step)?,
                ));
                check_rows(&out, max, "fork list")?;
            }
            assert!(out.windows(2).all(|w| w[0].child() < w[1].child()));
            Ok(out)
        })
        .await
    }
}

/// Returns the length of `log` as its last index plus one, 0 for an empty
/// log, with one primary key seek instead of a count over the whole log.
/// `append` keeps the indexes gapless and `read` refuses a gap.
fn log_len(tx: &Transaction<'_>, log: &str) -> Result<u64, CoreError> {
    let last: Option<i64> = tx
        .query_row(
            "SELECT MAX(idx) FROM memory_entry WHERE log = ?1",
            [log],
            |row| row.get(0),
        )
        .map_err(db)?;
    match last {
        None => Ok(0),
        Some(idx) => from_sql_int("log index", idx)?
            .checked_add(1)
            .ok_or_else(|| corrupt("log index at u64::MAX".into())),
    }
}

#[async_trait]
impl MemoryLog for SqliteStore {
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
                serde_json::to_vec(message)
                    .map_err(|e| CoreError::Store(format!("cannot encode message: {e}")))?,
            );
        }
        let log = log.to_string();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let actual = log_len(&tx, &log)?;
            if actual != expected_len {
                return Err(CoreError::Conflict {
                    expected: expected_len,
                    actual,
                });
            }
            let added = encoded.len() as u64;
            {
                let mut insert = tx
                    .prepare_cached(
                        "INSERT INTO memory_entry (log, idx, message_json) VALUES (?1, ?2, ?3)",
                    )
                    .map_err(db)?;
                for (offset, bytes) in encoded.iter().enumerate() {
                    let idx = to_sql_int("log index", actual + offset as u64)?;
                    let inserted = insert.execute(params![log, idx, bytes]).map_err(db)?;
                    assert_eq!(inserted, 1);
                }
            }
            let len = log_len(&tx, &log)?;
            assert_eq!(len, actual + added);
            tx.commit().map_err(db)?;
            Ok(len)
        })
        .await
    }

    async fn read(&self, log: &str) -> Result<Vec<Message>, CoreError> {
        let log = log.to_string();
        self.call(move |conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT idx, message_json FROM memory_entry WHERE log = ?1 ORDER BY idx",
                )
                .map_err(db)?;
            let rows = stmt
                .query_map([&log], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
                })
                .map_err(db)?;
            let mut out = Vec::new();
            for row in rows {
                let (idx, bytes) = row.map_err(db)?;
                if from_sql_int("log index", idx)? != out.len() as u64 {
                    return Err(corrupt(format!("log has a gap at index {}", out.len())));
                }
                let message = serde_json::from_slice(&bytes)
                    .map_err(|e| corrupt(format!("message is not valid: {e}")))?;
                out.push(message);
            }
            Ok(out)
        })
        .await
    }
}

#[async_trait]
impl BlobStore for SqliteStore {
    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<(), CoreError> {
        let max = self.limits().blob_bytes_max;
        if bytes.len() as u64 > max {
            return Err(CoreError::TooLarge(format!(
                "blob is {} bytes, above max_blob_bytes {max}",
                bytes.len()
            )));
        }
        let path = path.to_string();
        self.call(move |conn| {
            let written = conn
                .execute(
                    "INSERT INTO blob_entry (path, bytes) VALUES (?1, ?2) \
                     ON CONFLICT (path) DO UPDATE SET bytes = excluded.bytes",
                    params![path, bytes],
                )
                .map_err(db)?;
            assert_eq!(written, 1);
            Ok(())
        })
        .await
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, CoreError> {
        let path = path.to_string();
        self.call(move |conn| {
            let bytes: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT bytes FROM blob_entry WHERE path = ?1",
                    [&path],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?;
            bytes.ok_or(CoreError::NotFound(path))
        })
        .await
    }
}

/// Adds `usage` to the total of `key` inside the open write `tx`, refusing
/// with `CoreError::Store` a counter that would pass `i64::MAX`.
fn add_usage(tx: &Transaction<'_>, key: &str, usage: Usage) -> Result<(), CoreError> {
    let total = read_usage(tx, key)?;
    let input = add_counter("input_tokens", total.input_tokens, usage.input_tokens)?;
    let output = add_counter("output_tokens", total.output_tokens, usage.output_tokens)?;
    let cost = add_counter(
        "cost_usd_micros",
        total.cost_usd_micros,
        usage.cost_usd_micros,
    )?;
    let written = tx
        .execute(
            "INSERT INTO usage_total \
             (ledger_key, input_tokens, output_tokens, cost_usd_micros) \
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (ledger_key) DO UPDATE SET \
             input_tokens = excluded.input_tokens, \
             output_tokens = excluded.output_tokens, \
             cost_usd_micros = excluded.cost_usd_micros",
            params![key, input, output, cost],
        )
        .map_err(db)?;
    assert_eq!(written, 1);
    let stored = read_usage(tx, key)?;
    assert_eq!(stored.input_tokens, total.input_tokens + usage.input_tokens);
    assert_eq!(
        stored.output_tokens,
        total.output_tokens + usage.output_tokens
    );
    assert_eq!(
        stored.cost_usd_micros,
        total.cost_usd_micros + usage.cost_usd_micros
    );
    Ok(())
}

#[derive(Default)]
struct LedgerTotal {
    input_tokens: u64,
    output_tokens: u64,
    cost_usd_micros: u64,
}

fn read_usage(conn: &Connection, key: &str) -> Result<LedgerTotal, CoreError> {
    let row: Option<(i64, i64, i64)> = conn
        .query_row(
            "SELECT input_tokens, output_tokens, cost_usd_micros FROM usage_total \
             WHERE ledger_key = ?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db)?;
    let Some((input, output, cost)) = row else {
        return Ok(LedgerTotal::default());
    };
    Ok(LedgerTotal {
        input_tokens: from_sql_int("input_tokens", input)?,
        output_tokens: from_sql_int("output_tokens", output)?,
        cost_usd_micros: from_sql_int("cost_usd_micros", cost)?,
    })
}

fn add_counter(name: &str, total: u64, more: u64) -> Result<i64, CoreError> {
    let sum = total
        .checked_add(more)
        .ok_or_else(|| CoreError::Store(format!("{name} total would overflow")))?;
    to_sql_int(name, sum)
}

/// Returns the sum of the holds on `key` that expire after `now_ms`, or
/// `CoreError::Store` when it does not fit in `u64`.
fn read_held(conn: &Connection, key: &str, now_ms: i64) -> Result<u64, CoreError> {
    let sum: i64 = conn
        .query_row(
            "SELECT coalesce(sum(h.amount), 0) FROM usage_hold_key k \
             JOIN usage_hold h ON h.id = k.hold \
             WHERE k.ledger_key = ?1 AND h.expires_at_ms > ?2",
            params![key, now_ms],
            |row| row.get(0),
        )
        .map_err(db)?;
    from_sql_int("held", sum)
}

/// How long an expired or released hold row stays before `drop_expired`
/// deletes it: 30 days. `release` stores the negated release time in
/// `expires_at_ms`, so `read_held` never counts a released hold whatever
/// any process's clock reads; the row only tells `record_held` which keys
/// were already recorded.
const HOLD_RETENTION_MS: i64 = 30 * 24 * 3_600_000;

/// Deletes every hold that expired, or was released, at or before
/// `now_ms` minus `HOLD_RETENTION_MS`, with its keys, so a settle retried
/// after its hold ended still finds the hold and never records a key
/// twice.
fn drop_expired(tx: &Transaction<'_>, now_ms: i64) -> Result<(), CoreError> {
    let cutoff = now_ms.saturating_sub(HOLD_RETENTION_MS);
    assert!(cutoff <= now_ms);
    tx.execute(
        "DELETE FROM usage_hold_key WHERE hold IN \
         (SELECT id FROM usage_hold WHERE expires_at_ms BETWEEN -?1 AND ?1)",
        [cutoff],
    )
    .map_err(db)?;
    tx.execute(
        "DELETE FROM usage_hold WHERE expires_at_ms BETWEEN -?1 AND ?1",
        [cutoff],
    )
    .map_err(db)?;
    Ok(())
}

/// Ends hold `id` as `end_hold` does once no key row of it is left, so a
/// debt hold, which expires at `i64::MAX`, is swept after the retention
/// instead of staying for good. A hold with a key left is untouched.
fn end_keyless_hold(tx: &Transaction<'_>, now_ms: i64, id: i64) -> Result<(), CoreError> {
    assert!(now_ms > 0, "a release time is after the epoch");
    tx.execute(
        "UPDATE usage_hold SET expires_at_ms = -min(expires_at_ms, ?2) \
         WHERE id = ?1 AND expires_at_ms > 0 \
         AND NOT EXISTS (SELECT 1 FROM usage_hold_key WHERE hold = ?1)",
        params![id, now_ms],
    )
    .map_err(db)?;
    Ok(())
}

/// Deletes the record-once ops older than `horizon_ms` before `now_ms`, in
/// the caller's transaction, so a repeated record within the horizon still
/// finds its op.
fn drop_old_ops(tx: &Transaction<'_>, now_ms: i64, horizon_ms: i64) -> Result<(), CoreError> {
    assert!(
        horizon_ms >= HOLD_RETENTION_MS,
        "ops outlive the hold retention"
    );
    let cutoff = now_ms.saturating_sub(horizon_ms);
    assert!(cutoff <= now_ms);
    tx.execute("DELETE FROM usage_op WHERE at_ms < ?1", [cutoff])
        .map_err(db)?;
    Ok(())
}

#[async_trait]
impl UsageLedger for SqliteStore {
    fn supports_ingest_replay(&self) -> bool {
        true
    }

    fn instance_id(&self) -> Option<u64> {
        Some(self.ledger_id)
    }

    fn keeps_holds(&self) -> bool {
        true
    }

    /// True: `record_held` counts a key once per hold id, and an ended
    /// hold's row stays `HOLD_RETENTION_MS`, 30 days, before a sweep.
    fn records_held_once(&self) -> bool {
        true
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        let key = key.to_string();
        self.call(move |conn| Ok(read_usage(conn, &key)?.cost_usd_micros))
            .await
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        let key = key.to_string();
        self.call(move |conn| {
            let tx = immediate(conn)?;
            add_usage(&tx, &key, usage)?;
            tx.commit().map_err(db)
        })
        .await
    }

    /// Adds `usage` to `key` and keeps `(op, key)` in one transaction; a
    /// kept pair adds nothing. Ops older than 30 days and older than the
    /// store's `hold_ms` are dropped in the same transaction.
    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        troupekit_core::store::check_record_op(op)?;
        let (key, op) = (key.to_string(), op.to_string());
        let clock = std::sync::Arc::clone(&self.inner.clock);
        let horizon_ms = HOLD_RETENTION_MS.max(self.inner.hold_ms);
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let now_ms = clock.now_ms();
            drop_old_ops(&tx, now_ms, horizon_ms)?;
            let new = tx
                .execute(
                    "INSERT INTO usage_op (op, ledger_key, at_ms) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (op, ledger_key) DO NOTHING",
                    params![op, key, now_ms],
                )
                .map_err(db)?;
            assert!(new <= 1, "an op is kept once per key");
            if new == 1 {
                add_usage(&tx, &key, usage)?;
            }
            tx.commit().map_err(db)
        })
        .await
    }

    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        let Ok(id) = i64::try_from(hold) else {
            return self.record(key, usage).await;
        };
        let key = key.to_string();
        let clock = std::sync::Arc::clone(&self.inner.clock);
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let live: bool = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM usage_hold WHERE id = ?1)",
                    [id],
                    |r| r.get(0),
                )
                .map_err(db)?;
            let ended = tx
                .execute(
                    "DELETE FROM usage_hold_key WHERE hold = ?1 AND ledger_key = ?2",
                    params![id, key],
                )
                .map_err(db)?;
            assert!(ended <= 1, "a hold holds a key once");
            if live && ended == 0 {
                return Ok(());
            }
            add_usage(&tx, &key, usage)?;
            end_keyless_hold(&tx, clock.now_ms(), id)?;
            tx.commit().map_err(db)
        })
        .await
    }

    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        if amount == 0 {
            return Err(CoreError::Store("a hold amount must be above zero".into()));
        }
        let held_amount = to_sql_int("hold amount", amount)?;
        let caps: Vec<(String, u64)> = caps
            .iter()
            .map(|(k, max)| ((*k).to_owned(), *max))
            .collect();
        let clock = std::sync::Arc::clone(&self.inner.clock);
        let hold_ms = self.inner.hold_ms;
        let (sent, answer) = tokio::sync::oneshot::channel();
        let mut answer = Answer {
            answer,
            store: self.clone(),
            scope: troupekit_trace::current(),
        };
        let job = self.spawn(move |conn| {
            let gone = || sent.is_closed();
            let out = take_hold(
                conn,
                clock.as_ref(),
                hold_ms,
                &caps,
                amount,
                held_amount,
                &gone,
            );
            if let Err(Ok(Hold::Held(id))) = sent.send(out) {
                end_abandoned(conn, clock.now_ms(), id)?;
            }
            Ok(())
        });
        match (&mut answer.answer).await {
            Ok(out) => out,
            Err(_) => {
                job.await.unwrap_or_else(crate::join_failed)?;
                Err(CoreError::Store("the hold ended without an answer".into()))
            }
        }
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        let key = key.to_string();
        let now_ms = self.inner.clock.now_ms();
        self.call(move |conn| read_held(conn, &key, now_ms)).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        let clock = std::sync::Arc::clone(&self.inner.clock);
        self.call(move |conn| end_hold(conn, clock.now_ms(), id))
            .await
    }

    /// Reads the keys the hold still holds, checks each against `scope`,
    /// then ends the hold in a transaction that re-reads them. The keys
    /// of a hold only ever shrink, so a hold ends only when the keys left
    /// at the end are among the keys that passed.
    async fn release_within(
        &self,
        id: u64,
        scope: &(dyn for<'a> Fn(&'a str) -> bool + Send + Sync),
    ) -> Result<bool, CoreError> {
        let Ok(id) = i64::try_from(id) else {
            return Ok(false);
        };
        let clock = std::sync::Arc::clone(&self.inner.clock);
        let seen = self
            .call(move |conn| live_hold_keys(conn, id, clock.now_ms()))
            .await?;
        let passes = !seen.is_empty() && seen.iter().map(String::as_str).all(scope);
        if !passes {
            return Ok(false);
        }
        let clock = std::sync::Arc::clone(&self.inner.clock);
        self.call(move |conn| {
            let tx = immediate(conn)?;
            let now_ms = clock.now_ms();
            let left = live_hold_keys(&tx, id, now_ms)?;
            if left.is_empty() || !left.iter().all(|key| seen.contains(key)) {
                return Ok(false);
            }
            let ended = tx
                .execute(
                    "UPDATE usage_hold SET expires_at_ms = -min(expires_at_ms, ?2) \
                     WHERE id = ?1 AND expires_at_ms > ?2",
                    params![id, now_ms],
                )
                .map_err(db)?;
            assert_eq!(ended, 1, "a live hold with keys left ends once");
            tx.commit().map_err(db)?;
            Ok(true)
        })
        .await
    }

    /// Writes the debt as a hold row that expires at `i64::MAX`, so the
    /// expiry sweep never drops it and every process counts it.
    async fn hold_debt(&self, keys: &[&str], amount: u64) -> Result<Option<u64>, CoreError> {
        self.hold_debt_once(random_hold_id(), keys, amount).await
    }

    /// [`hold_debt`](Self::hold_debt) under `id`, in one transaction.
    async fn hold_debt_once(
        &self,
        id: u64,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, CoreError> {
        if amount == 0 {
            return Err(CoreError::Store("a debt amount must be above zero".into()));
        }
        let held_amount = to_sql_int("debt amount", amount)?;
        let row_id = i64::try_from(id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| CoreError::Store("a debt id must be from 1 to i64::MAX".into()))?;
        let mut keys: Vec<String> = keys.iter().map(|k| (*k).to_owned()).collect();
        keys.sort_unstable();
        keys.dedup();
        let clock = std::sync::Arc::clone(&self.inner.clock);
        self.call(move |conn| {
            let tx = immediate(conn)?;
            if insert_hold_as(&tx, row_id, held_amount, i64::MAX, &keys)? {
                let now_ms = clock.now_ms();
                for key in &keys {
                    assert!(read_held(&tx, key, now_ms)? >= amount, "the debt counts");
                }
                tx.commit().map_err(db)?;
            } else if !is_live_debt(&tx, row_id, held_amount, &keys)? {
                return Err(CoreError::Store("the debt id is already taken".into()));
            }
            Ok(Some(id))
        })
        .await
    }
}

/// The receiving end of one `hold`. Dropping it before the answer was
/// read closes the channel, so the store's job rolls back or ends a hold
/// it takes later, and ends here a hold it already sent, so a caller that
/// gives up never keeps a hold it cannot release. `scope` is the trace
/// scope of the `hold` call, where a failed end is reported.
struct Answer {
    answer: tokio::sync::oneshot::Receiver<Result<Hold, CoreError>>,
    store: SqliteStore,
    scope: Option<troupekit_trace::Ctx>,
}

impl Drop for Answer {
    /// Closes the channel and releases an unread `Hold::Held` on the
    /// blocking pool, in the scope of the `hold` call. Without a tokio
    /// runtime it is traced and left to expire.
    fn drop(&mut self) {
        self.answer.close();
        let Ok(Ok(Hold::Held(id))) = self.answer.try_recv() else {
            return;
        };
        let end = || {
            if tokio::runtime::Handle::try_current().is_err() {
                trace!(
                    level: Level::Error,
                    Trace::Store,
                    "usage.hold.end",
                    hold = id,
                    ok = false,
                    reason = "no_runtime"
                );
                return;
            }
            let clock = std::sync::Arc::clone(&self.store.inner.clock);
            drop(
                self.store
                    .spawn(move |conn| end_abandoned(conn, clock.now_ms(), id)),
            );
        };
        match &self.scope {
            Some(scope) => scope.enter(end),
            None => end(),
        }
    }
}

/// Ends hold `id`, taken for a caller that stopped waiting, as `end_hold`
/// does, and traces a failure, since no caller reads the result. The
/// hold then counts until it expires. Returns `end_hold`'s result.
fn end_abandoned(conn: &mut Connection, now_ms: i64, id: u64) -> Result<(), CoreError> {
    let ended = end_hold(conn, now_ms, id);
    if let Err(e) = &ended {
        trace!(
            level: Level::Error,
            Trace::Store,
            "usage.hold.end",
            hold = id,
            ok = false,
            reason = e.code(),
            error = content(e.to_string())
        );
    }
    ended
}

/// Checks `amount` against every `(key, max)` cap and, when all fit,
/// writes one hold expiring `hold_ms` from now under each distinct key,
/// in one transaction. When `gone` says the caller stopped waiting, just
/// before the commit, the transaction rolls back and nothing is held.
/// Returns `Held(id)`, or `Crossed(at)` with `at` the index of the first
/// cap crossed.
fn take_hold(
    conn: &mut Connection,
    clock: &dyn troupekit_core::clock::Clock,
    hold_ms: i64,
    caps: &[(String, u64)],
    amount: u64,
    held_amount: i64,
    gone: &dyn Fn() -> bool,
) -> Result<Hold, CoreError> {
    let tx = immediate(conn)?;
    let now_ms = clock.now_ms();
    let expires_at_ms = now_ms.saturating_add(hold_ms).min(i64::MAX - 1);
    if expires_at_ms <= now_ms {
        return Err(CoreError::Store(format!(
            "hold of {hold_ms} ms overflows the clock"
        )));
    }
    assert!(expires_at_ms > now_ms, "a hold outlives its admission");
    assert!(expires_at_ms < i64::MAX, "only a debt never expires");
    drop_expired(&tx, now_ms)?;
    for (at, (key, max)) in caps.iter().enumerate() {
        let spent = read_usage(&tx, key)?.cost_usd_micros;
        let total = spent
            .checked_add(read_held(&tx, key, now_ms)?)
            .and_then(|t| t.checked_add(amount));
        if total.is_none_or(|t| t > *max) {
            return Ok(Hold::Crossed(at));
        }
    }
    let mut keys: Vec<&str> = caps.iter().map(|(k, _)| k.as_str()).collect();
    keys.sort_unstable();
    keys.dedup();
    let id = insert_hold(&tx, held_amount, expires_at_ms, &keys)?;
    for key in &keys {
        assert!(read_held(&tx, key, now_ms)? >= amount, "the hold counts");
    }
    if gone() {
        return Err(CoreError::Store("the hold's caller stopped waiting".into()));
    }
    tx.commit().map_err(db)?;
    Ok(Hold::Held(from_sql_int("hold id", id)?))
}

/// How many random ids `insert_hold` tries before it gives up.
const HOLD_ID_TRIES: usize = 8;

/// Inserts a hold row under a random id and one key row for each of `keys`,
/// which come sorted and hold no repeats, and returns the id. The id is random so no caller
/// can name the hold of another run by counting. An id already taken is
/// drawn again. A row is deleted only `HOLD_RETENTION_MS` after its end, and
/// a draw of 63 random bits lands on a deleted id with a chance of 2^-63
/// per row, so an id is never reused in practice. Fails after
/// `HOLD_ID_TRIES` taken ids.
fn insert_hold(
    tx: &Transaction<'_>,
    amount: i64,
    expires_at_ms: i64,
    keys: &[impl AsRef<str>],
) -> Result<i64, CoreError> {
    assert!(
        keys.windows(2).all(|w| w[0].as_ref() < w[1].as_ref()),
        "a hold names each key once, in order"
    );
    insert_hold_with(tx, amount, expires_at_ms, keys, || {
        i64::try_from(random_hold_id()).expect("a hold id fits i64")
    })
}

/// [`insert_hold`] with the ids drawn from `next_id`.
fn insert_hold_with(
    tx: &Transaction<'_>,
    amount: i64,
    expires_at_ms: i64,
    keys: &[impl AsRef<str>],
    mut next_id: impl FnMut() -> i64,
) -> Result<i64, CoreError> {
    for _ in 0..HOLD_ID_TRIES {
        let id = next_id();
        if insert_hold_as(tx, id, amount, expires_at_ms, keys)? {
            return Ok(id);
        }
    }
    Err(CoreError::Store(
        "no free hold id after repeated draws".into(),
    ))
}

/// Inserts a hold row under `id` and one key row for each of `keys`.
/// Output: false, with nothing written, when `id` is taken.
fn insert_hold_as(
    tx: &Transaction<'_>,
    id: i64,
    amount: i64,
    expires_at_ms: i64,
    keys: &[impl AsRef<str>],
) -> Result<bool, CoreError> {
    let added = tx
        .execute(
            "INSERT INTO usage_hold (id, amount, expires_at_ms) VALUES (?1, ?2, ?3) \
             ON CONFLICT (id) DO NOTHING",
            params![id, amount, expires_at_ms],
        )
        .map_err(db)?;
    if added != 1 {
        return Ok(false);
    }
    for key in keys {
        tx.execute(
            "INSERT INTO usage_hold_key (hold, ledger_key) VALUES (?1, ?2)",
            params![id, key.as_ref()],
        )
        .map_err(db)?;
    }
    Ok(true)
}

/// Output: true when hold `id` is a debt still held (expiry `i64::MAX`) of
/// `amount` under exactly `keys`, which come sorted and hold no repeats.
fn is_live_debt(
    conn: &Connection,
    id: i64,
    amount: i64,
    keys: &[String],
) -> Result<bool, CoreError> {
    let same_row: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM usage_hold \
             WHERE id = ?1 AND amount = ?2 AND expires_at_ms = ?3)",
            params![id, amount, i64::MAX],
            |row| row.get(0),
        )
        .map_err(db)?;
    if !same_row {
        return Ok(false);
    }
    let mut stmt = conn
        .prepare("SELECT ledger_key FROM usage_hold_key WHERE hold = ?1")
        .map_err(db)?;
    let rows = stmt
        .query_map(params![id], |row| row.get::<_, String>(0))
        .map_err(db)?;
    let mut held: Vec<String> = rows.collect::<Result<_, _>>().map_err(db)?;
    held.sort_unstable();
    Ok(held == keys)
}

/// Returns the keys hold `id` still holds, empty when the hold is unknown,
/// expired or released at `now_ms`, or is a debt hold (expiry `i64::MAX`). Output: the keys, or a store error.
fn live_hold_keys(conn: &Connection, id: i64, now_ms: i64) -> Result<Vec<String>, CoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT k.ledger_key FROM usage_hold_key k JOIN usage_hold h ON h.id = k.hold \
             WHERE k.hold = ?1 AND h.expires_at_ms > ?2 AND h.expires_at_ms < 9223372036854775807",
        )
        .map_err(db)?;
    let rows = stmt
        .query_map(params![id, now_ms], |row| row.get::<_, String>(0))
        .map_err(db)?;
    rows.collect::<Result<_, _>>().map_err(db)
}

/// Ends hold `id` at `now_ms`: stores the negated time in `expires_at_ms`,
/// so it no longer counts whatever any process's clock reads. An unknown,
/// expired or already released id is a no-op.
fn end_hold(conn: &mut Connection, now_ms: i64, id: u64) -> Result<(), CoreError> {
    let Ok(id) = i64::try_from(id) else {
        return Ok(());
    };
    let tx = immediate(conn)?;
    assert!(now_ms > 0, "a release time is after the epoch");
    let ended = tx
        .execute(
            "UPDATE usage_hold SET expires_at_ms = -min(expires_at_ms, ?2) \
             WHERE id = ?1 AND expires_at_ms > 0",
            params![id, now_ms],
        )
        .map_err(db)?;
    assert!(ended <= 1, "a hold id names one hold");
    tx.commit().map_err(db)
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit_trace::{MemorySink, Tracer};

    const PLANTED: &str = "/home/planted/secrets.db sk-planted-0000";

    fn traced() -> (std::sync::Arc<MemorySink>, Tracer) {
        let sink = std::sync::Arc::new(MemorySink::default());
        let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
        (sink, tracer)
    }

    fn hold_end(sink: &MemorySink) -> Value {
        let found: Vec<Value> = sink
            .lines()
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|record| record["name"] == "usage.hold.end")
            .collect();
        assert_eq!(found.len(), 1, "{found:?}");
        found[0].clone()
    }

    #[tokio::test]
    async fn a_hold_that_cannot_end_says_why_without_its_error_text() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE usage_hold (id INTEGER, expires_at_ms INTEGER); \
             INSERT INTO usage_hold VALUES (1, 9); \
             CREATE TRIGGER refuse BEFORE UPDATE ON usage_hold \
             BEGIN SELECT RAISE(ABORT, '{PLANTED}'); END"
        ))
        .unwrap();
        let (sink, tracer) = traced();
        let error = tracer
            .in_scope(async { end_abandoned(&mut conn, 5, 1) })
            .await
            .unwrap_err();
        drop(tracer);
        assert!(error.to_string().contains(PLANTED), "{error}");
        let record = hold_end(&sink);
        assert_eq!(record["level"], "error", "{record}");
        assert_eq!(record["fields"]["ok"], false, "{record}");
        assert_eq!(record["fields"]["reason"], "store", "{record}");
        assert!(!sink.lines().join("\n").contains("planted"), "{record}");
    }

    #[test]
    fn a_hold_dropped_outside_a_runtime_says_why() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = runtime
            .block_on(SqliteStore::open(dir.path().join("store.db")))
            .unwrap();
        let (sink, tracer) = traced();
        let scope = runtime.block_on(tracer.in_scope(async { troupekit_trace::current() }));
        let (send, answer) = tokio::sync::oneshot::channel();
        assert!(send.send(Ok(Hold::Held(1))).is_ok());
        drop(Answer {
            answer,
            store,
            scope,
        });
        drop(tracer);
        let record = hold_end(&sink);
        assert_eq!(record["level"], "error", "{record}");
        assert_eq!(record["fields"]["reason"], "no_runtime", "{record}");
    }

    #[test]
    fn mismatched_ledger_totals_abort_the_transaction() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::schema::migrate(&mut conn, crate::schema::STEPS).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER alter_cost AFTER INSERT ON usage_total BEGIN
                UPDATE usage_total SET cost_usd_micros = 0;
             END;",
        )
        .unwrap();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let tx = immediate(&mut conn).unwrap();
            let usage = Usage {
                cost_usd_micros: 1,
                ..Usage::default()
            };
            add_usage(&tx, "user", usage)?;
            tx.commit().map_err(db)
        }));
        assert!(result.is_err());
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM usage_total", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn a_taken_hold_id_is_drawn_again_and_gets_no_keys() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("s.db")).await.unwrap();
        let (id, draws, holds, keys) = store
            .call(|conn| {
                let tx = immediate(conn)?;
                insert_hold_with(&tx, 30, 1_000, &["taken"], || 1)?;
                let mut ids = [1, 2].into_iter();
                let id = insert_hold_with(&tx, 7, 2_000, &["a", "b"], || ids.next().unwrap())?;
                let holds = tx
                    .prepare("SELECT id, amount, expires_at_ms FROM usage_hold ORDER BY id")
                    .map_err(db)?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map_err(db)?
                    .collect::<Result<Vec<(i64, i64, i64)>, _>>()
                    .map_err(db)?;
                let keys = tx
                    .prepare(
                        "SELECT hold, ledger_key FROM usage_hold_key ORDER BY hold, ledger_key",
                    )
                    .map_err(db)?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(db)?
                    .collect::<Result<Vec<(i64, String)>, _>>()
                    .map_err(db)?;
                Ok((id, ids.len(), holds, keys))
            })
            .await
            .unwrap();
        assert_eq!((id, draws), (2, 0));
        assert_eq!(holds, [(1, 30, 1_000), (2, 7, 2_000)]);
        let expected = [(1, "taken"), (2, "a"), (2, "b")].map(|(h, k)| (h, k.to_owned()));
        assert_eq!(keys, expected);
    }

    #[test]
    #[should_panic(expected = "a hold names each key once, in order")]
    fn a_repeated_key_trips_the_hold_insert() {
        let mut conn = Connection::open_in_memory().unwrap();
        let tx = immediate(&mut conn).unwrap();
        let _ = insert_hold(&tx, 7, 2_000, &["a", "a"]);
    }
}
