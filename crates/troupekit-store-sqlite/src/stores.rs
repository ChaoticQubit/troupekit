use crate::{db, SqliteStore};
use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::message::Message;
use troupekit_core::store::{BlobStore, Checkpoint, CheckpointStore, Hold, MemoryLog, UsageLedger};
use troupekit_trace::{trace, trace_span, Trace};

/// Starts the write transaction every check-then-write uses. `IMMEDIATE`
/// takes the write lock at once, so two handles never both pass a check.
/// Input: the connection. Output: the transaction guard.
pub(crate) fn immediate(conn: &mut Connection) -> Result<Transaction<'_>, CoreError> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)
}

/// Converts a caller's `u64` to a SQLite integer.
/// Input: the value and its name for the message.
/// Output: the `i64`, or `CoreError::Store` when it does not fit.
pub(crate) fn to_sql_int(name: &str, value: u64) -> Result<i64, CoreError> {
    i64::try_from(value).map_err(|_| CoreError::Store(format!("{name} {value} is above i64::MAX")))
}

/// Converts a stored SQLite integer back to `u64`.
/// Input: the value and its name. Output: the `u64`, or
/// `CoreError::Store("corrupt store: ...")` for a negative value.
pub(crate) fn from_sql_int(name: &str, value: i64) -> Result<u64, CoreError> {
    u64::try_from(value).map_err(|_| corrupt(format!("negative {name} {value}")))
}

/// Builds the error for a value read from the file that cannot be right.
/// Input: what was wrong. Output: `CoreError::Store("corrupt store: ...")`.
pub(crate) fn corrupt(what: String) -> CoreError {
    CoreError::Store(format!("corrupt store: {what}"))
}

const STATE_DEPTH_MAX: usize = 127;

/// Tells whether `value` nests arrays and objects at most `levels_left`
/// deep. Recursion stops one level past the limit, so it is bounded.
/// Input: the value and the levels it may still use. Output: true when
/// the value fits, which is what `decode_state` can read back.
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
/// when it fits, `CoreError::Store` naming the limit otherwise.
fn check_depth(value: &Value, what: &str) -> Result<(), CoreError> {
    if fits_depth(value, STATE_DEPTH_MAX) {
        return Ok(());
    }
    Err(CoreError::Store(format!(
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
            return Err(CoreError::Store(format!(
                "checkpoint state is {} bytes, above max_state_bytes {max}",
                bytes.len()
            )));
        }
        let run = cp.run_id.to_string();
        let actual = cp.step;
        let mut span = trace_span!(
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
            span.fail(e.to_string());
        }
        result
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let run = run_id.to_string();
        let mut span = trace_span!(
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
            Err(e) => span.fail(e.to_string()),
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
                return Err(CoreError::Store(format!(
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
            let deleted = tx
                .execute(
                    "DELETE FROM checkpoint WHERE run_id = ?1 AND step < ?2",
                    params![run, to_sql_int("step", cutoff)?],
                )
                .map_err(db)?;
            assert_eq!(max_step(&tx, &run)?, Some(max));
            tx.commit().map_err(db)?;
            Ok(deleted as u64)
        })
        .await
    }
}

/// Returns the length of `log` as its last index plus one, one primary
/// key seek instead of a count over the whole log. `append` keeps the
/// indexes gapless and `read` refuses a gap. Input: the transaction and
/// the log name. Output: the length, 0 for an empty log.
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
            return Err(CoreError::Store(format!(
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

/// Adds `usage` to the total of `key` inside `tx`, refusing a counter
/// that would pass `i64::MAX`. Input: the open write. Output: the error.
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
    assert_eq!(read_usage(tx, key)?, total + usage);
    Ok(())
}

fn read_usage(conn: &Connection, key: &str) -> Result<Usage, CoreError> {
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
        return Ok(Usage::default());
    };
    Ok(Usage {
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

/// The sum of the holds on `key` that expire after `now_ms`.
/// Input: the connection, the key and the time. Output: the sum, or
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
/// twice. Input: the open transaction and the time. Output: `Ok` or the
/// error.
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

/// How long a record-once op is kept at least: 30 days, so a record
/// retried from a restored checkpoint within that time still finds it.
const OP_RETENTION_MS: i64 = 30 * 24 * 3_600_000;

/// Deletes the record-once ops older than `horizon_ms` before `now_ms`, in
/// the caller's transaction, so a repeated record within the horizon still
/// finds its op. Output: `Ok` or the database error.
fn drop_old_ops(tx: &Transaction<'_>, now_ms: i64, horizon_ms: i64) -> Result<(), CoreError> {
    assert!(
        horizon_ms >= OP_RETENTION_MS,
        "ops outlive the op retention"
    );
    let cutoff = now_ms.saturating_sub(horizon_ms);
    assert!(cutoff <= now_ms);
    tx.execute("DELETE FROM usage_op WHERE at_ms < ?1", [cutoff])
        .map_err(db)?;
    Ok(())
}

#[async_trait]
impl UsageLedger for SqliteStore {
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
        let horizon_ms = OP_RETENTION_MS.max(self.inner.hold_ms);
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
            tx.commit().map_err(db)
        })
        .await
    }

    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        if amount == 0 {
            return Err(CoreError::Store("a hold amount must be above zero".into()));
        }
        let held_amount = to_sql_int("hold amount", amount)?;
        let caps: Vec<(String, u64)> = caps.iter().map(|(k, max)| ((*k).to_owned(), *max)).collect();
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
    /// runtime it is traced and left to expire. Output: none.
    fn drop(&mut self) {
        self.answer.close();
        let Ok(Ok(Hold::Held(id))) = self.answer.try_recv() else {
            return;
        };
        let end = || {
            if tokio::runtime::Handle::try_current().is_err() {
                trace!(
                    Trace::Store,
                    "usage.hold.end",
                    hold = id,
                    ok = false,
                    error = "no tokio runtime"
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
/// hold then counts until it expires. Input: the connection, the time
/// and the id. Output: `end_hold`'s result.
fn end_abandoned(conn: &mut Connection, now_ms: i64, id: u64) -> Result<(), CoreError> {
    let ended = end_hold(conn, now_ms, id);
    if let Err(e) = &ended {
        trace!(
            Trace::Store,
            "usage.hold.end",
            hold = id,
            ok = false,
            error = e.to_string()
        );
    }
    ended
}

/// Checks `amount` against every `(key, max)` cap and, when all fit,
/// writes one hold expiring `hold_ms` from now under each distinct key,
/// in one transaction. When `gone` says the caller stopped waiting, just
/// before the commit, the transaction rolls back and nothing is held.
/// Output: `Held(id)`, `Crossed(at)` or the error.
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
    let expires_at_ms = now_ms.saturating_add(hold_ms);
    assert!(expires_at_ms > now_ms, "a hold outlives its admission");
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
    tx.execute(
        "INSERT INTO usage_hold (amount, expires_at_ms) VALUES (?1, ?2)",
        params![held_amount, expires_at_ms],
    )
    .map_err(db)?;
    let id = tx.last_insert_rowid();
    let mut keys: Vec<&str> = caps.iter().map(|(k, _)| k.as_str()).collect();
    keys.sort_unstable();
    keys.dedup();
    for key in &keys {
        tx.execute(
            "INSERT INTO usage_hold_key (hold, ledger_key) VALUES (?1, ?2)",
            params![id, key],
        )
        .map_err(db)?;
    }
    for key in &keys {
        assert!(read_held(&tx, key, now_ms)? >= amount, "the hold counts");
    }
    if gone() {
        return Err(CoreError::Store("the hold's caller stopped waiting".into()));
    }
    tx.commit().map_err(db)?;
    Ok(Hold::Held(from_sql_int("hold id", id)?))
}

/// Ends hold `id` at `now_ms`: stores the negated time in `expires_at_ms`,
/// so it no longer counts whatever any process's clock reads. An unknown,
/// expired or already released id is a no-op. Input: the connection, the
/// time and the id. Output: `Ok` or the error.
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
