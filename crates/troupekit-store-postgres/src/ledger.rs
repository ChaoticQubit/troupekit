use crate::stores::{from_sql_int, to_sql_int};
use crate::{INT8, PgStore, TEXT, pg};
use async_trait::async_trait;
use tokio_postgres::{IsolationLevel, Transaction};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::store::{Hold, UsageLedger, random_hold_id};

/// How many expired holds one `try_hold` deletes at most. It deletes them
/// after taking its key locks and skips rows another transaction holds, so
/// the sweep never waits and never joins a lock cycle with `settle_hold`.
const EXPIRED_SWEEP_MAX: i64 = 1_000;

/// How long an expired or released hold row stays before a `try_hold`
/// sweep deletes it: 30 days. `end_hold` stores the negated end time in
/// `expires_at_ms`, so `held_in` never counts an ended hold whatever any
/// process's clock reads; the row only tells `record_held` which keys
/// were already recorded.
const HOLD_RETENTION_MS: i64 = 30 * 24 * 3_600_000;

/// Ends hold `id` inside `tx` at `now_ms` and keeps its row: the expiry
/// becomes the negated earlier of the expiry and `now_ms`, and a hold
/// already ended keeps its time. Input: the transaction, schema, id and
/// time. Output: `Ok` or the store error.
async fn end_hold(tx: &Transaction<'_>, s: &str, id: i64, now_ms: i64) -> Result<(), CoreError> {
    assert!(now_ms > 0, "an end time is after the epoch");
    let ended = tx
        .execute_typed(
            &format!(
                "UPDATE {s}.usage_hold SET expires_at_ms = -LEAST(expires_at_ms, $2) \
                 WHERE id = $1 AND expires_at_ms > 0"
            ),
            &[(&id, INT8), (&now_ms, INT8)],
        )
        .await
        .map_err(pg)?;
    assert!(ended <= 1, "a hold id names one hold");
    Ok(())
}

/// Locks hold row `id` inside `tx` and says whether the row exists. Input:
/// the transaction, schema and id. Output: whether the row is kept, or the
/// store error.
async fn lock_hold(tx: &Transaction<'_>, s: &str, id: i64) -> Result<bool, CoreError> {
    let rows = tx
        .query_typed(
            &format!("SELECT 1 FROM {s}.usage_hold WHERE id = $1 FOR UPDATE"),
            &[(&id, INT8)],
        )
        .await
        .map_err(pg)?;
    assert!(rows.len() <= 1, "a hold id names one hold");
    Ok(!rows.is_empty())
}

/// Takes `key` off hold `id` inside `tx` and says whether its cost is still
/// to be added. A kept hold row without the key row was recorded before, so
/// the answer is no; an unknown or swept hold, or a key still held, is yes.
/// Input: the transaction, schema, id, key and `kept`, the result of
/// `lock_hold`. Output: whether to add, or the store error.
async fn take_hold_key(
    tx: &Transaction<'_>,
    s: &str,
    id: i64,
    key: &str,
    kept: bool,
) -> Result<bool, CoreError> {
    let taken = tx
        .execute_typed(
            &format!("DELETE FROM {s}.usage_hold_key WHERE hold = $1 AND ledger_key = $2"),
            &[(&id, INT8), (&key, TEXT)],
        )
        .await
        .map_err(pg)?;
    assert!(taken <= 1, "a hold holds a key once");
    Ok(taken == 1 || !kept)
}

/// Ends hold `id` as `end_hold` does once no key row of it is left, so a
/// debt hold, which expires at `i64::MAX`, is swept after the retention
/// instead of staying for good. A hold with a key left is untouched.
async fn end_keyless_hold(
    tx: &Transaction<'_>,
    s: &str,
    id: i64,
    now_ms: i64,
) -> Result<(), CoreError> {
    assert!(now_ms > 0, "an end time is after the epoch");
    tx.execute_typed(
        &format!(
            "UPDATE {s}.usage_hold SET expires_at_ms = -LEAST(expires_at_ms, $2) \
             WHERE id = $1 AND expires_at_ms > 0 \
             AND NOT EXISTS (SELECT 1 FROM {s}.usage_hold_key WHERE hold = $1)"
        ),
        &[(&id, INT8), (&now_ms, INT8)],
    )
    .await
    .map_err(pg)?;
    Ok(())
}

/// How many random ids `insert_hold` tries before it gives up.
const HOLD_ID_TRIES: usize = 8;

/// Inserts a hold row under a random id and one key row for each of `keys`,
/// which come sorted and hold no repeats, and returns the id. The id is random so no caller
/// can name the hold of another run by counting. The identity column is
/// `GENERATED ALWAYS`, so the insert says `OVERRIDING SYSTEM VALUE`. An id
/// already taken inserts nothing and is drawn again. A row is deleted only
/// 30 days after its end, and a draw of 63 random bits lands on a deleted id
/// with a chance of 2^-63 per row, so an id is never reused in practice.
/// Fails after `HOLD_ID_TRIES` taken ids.
async fn insert_hold(
    tx: &Transaction<'_>,
    s: &str,
    amount: i64,
    expires_at_ms: i64,
    keys: &[&str],
) -> Result<i64, CoreError> {
    assert!(
        keys.windows(2).all(|w| w[0] < w[1]),
        "a hold names each key once, in order"
    );
    insert_hold_with(tx, s, amount, expires_at_ms, keys, || {
        i64::try_from(random_hold_id()).expect("a hold id fits i64")
    })
    .await
}

/// [`insert_hold`] with the ids drawn from `next_id`.
async fn insert_hold_with(
    tx: &Transaction<'_>,
    s: &str,
    amount: i64,
    expires_at_ms: i64,
    keys: &[&str],
    mut next_id: impl FnMut() -> i64 + Send,
) -> Result<i64, CoreError> {
    for _ in 0..HOLD_ID_TRIES {
        let id = next_id();
        if insert_hold_as(tx, s, id, amount, expires_at_ms, keys).await? {
            return Ok(id);
        }
    }
    Err(CoreError::Store(
        "no free hold id after repeated draws".into(),
    ))
}

/// Inserts a hold row under `id` and one key row for each of `keys`. The
/// insert waits for a transaction that is writing the same id.
/// Output: false, with nothing written, when `id` is taken.
async fn insert_hold_as(
    tx: &Transaction<'_>,
    s: &str,
    id: i64,
    amount: i64,
    expires_at_ms: i64,
    keys: &[&str],
) -> Result<bool, CoreError> {
    let sql = format!(
        "INSERT INTO {s}.usage_hold (id, amount, expires_at_ms) OVERRIDING SYSTEM VALUE \
         VALUES ($1, $2, $3) ON CONFLICT (id) DO NOTHING RETURNING id"
    );
    let rows = tx
        .query_typed(
            &sql,
            &[(&id, INT8), (&amount, INT8), (&expires_at_ms, INT8)],
        )
        .await
        .map_err(pg)?;
    if rows.is_empty() {
        return Ok(false);
    }
    for key in keys {
        tx.execute_typed(
            &format!("INSERT INTO {s}.usage_hold_key (hold, ledger_key) VALUES ($1, $2)"),
            &[(&id, INT8), (key, TEXT)],
        )
        .await
        .map_err(pg)?;
    }
    Ok(true)
}

/// Output: true when hold `id` is a debt still held (expiry `i64::MAX`) of
/// `amount` under exactly `keys`, which come in lock order.
async fn is_live_debt(
    tx: &Transaction<'_>,
    s: &str,
    id: i64,
    amount: i64,
    keys: &[&str],
) -> Result<bool, CoreError> {
    let row = tx
        .query_typed(
            &format!(
                "SELECT 1 FROM {s}.usage_hold \
                 WHERE id = $1 AND amount = $2 AND expires_at_ms = $3"
            ),
            &[(&id, INT8), (&amount, INT8), (&i64::MAX, INT8)],
        )
        .await
        .map_err(pg)?;
    if row.is_empty() {
        return Ok(false);
    }
    let rows = tx
        .query_typed(
            &format!("SELECT ledger_key FROM {s}.usage_hold_key WHERE hold = $1"),
            &[(&id, INT8)],
        )
        .await
        .map_err(pg)?;
    let mut held: Vec<String> = rows.iter().map(|r| r.get(0)).collect();
    held.sort_unstable();
    Ok(held == keys)
}

/// Returns `keys` sorted by byte and without repeats: the one order every
/// transaction locks ledger rows in, so two writers never wait on each
/// other in a cycle.
fn lock_order<'a>(keys: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut keys: Vec<&str> = keys.into_iter().collect();
    keys.sort_unstable();
    keys.dedup();
    assert!(keys.windows(2).all(|w| w[0] < w[1]));
    keys
}

/// Locks the total row of each of `keys`, in the given order, creating a
/// zero row first when one is missing. Every `record`, `hold` and `settle`
/// on a key holds this lock until commit, so the spent total and the live
/// holds a cap check reads cannot change before the hold is written.
async fn lock_keys(tx: &Transaction<'_>, s: &str, keys: &[&str]) -> Result<(), CoreError> {
    assert!(
        keys.windows(2).all(|w| w[0] < w[1]),
        "keys come in lock order"
    );
    for key in keys {
        tx.execute_typed(
            &format!(
                "INSERT INTO {s}.usage_total (ledger_key, input_tokens, output_tokens, cost_usd_micros) \
                 VALUES ($1, 0, 0, 0) ON CONFLICT (ledger_key) DO NOTHING"
            ),
            &[(key, TEXT)],
        )
        .await
        .map_err(pg)?;
        let locked = tx
            .query_typed(
                &format!("SELECT 1 FROM {s}.usage_total WHERE ledger_key = $1 FOR UPDATE"),
                &[(key, TEXT)],
            )
            .await
            .map_err(pg)?;
        assert_eq!(locked.len(), 1, "the row was just ensured");
    }
    Ok(())
}

/// The cost spent under `key`, in millionths of a US dollar.
async fn spent(tx: &Transaction<'_>, s: &str, key: &str) -> Result<u64, CoreError> {
    let rows = tx
        .query_typed(
            &format!("SELECT cost_usd_micros FROM {s}.usage_total WHERE ledger_key = $1"),
            &[(&key, TEXT)],
        )
        .await
        .map_err(pg)?;
    assert!(rows.len() <= 1);
    match rows.first() {
        Some(row) => from_sql_int("cost_usd_micros", row.try_get(0).map_err(pg)?),
        None => Ok(0),
    }
}

/// The sum of the holds on `key` that expire after `now_ms`.
async fn held_in(tx: &Transaction<'_>, s: &str, key: &str, now_ms: i64) -> Result<u64, CoreError> {
    let sum: i64 = tx
        .query_typed_one(
            &format!(
                "SELECT coalesce(sum(h.amount), 0)::bigint FROM {s}.usage_hold_key k \
                 JOIN {s}.usage_hold h ON h.id = k.hold \
                 WHERE k.ledger_key = $1 AND h.expires_at_ms > $2"
            ),
            &[(&key, TEXT), (&now_ms, INT8)],
        )
        .await
        .map_err(pg)?
        .try_get(0)
        .map_err(pg)?;
    from_sql_int("held", sum)
}

/// Adds `usage` to the total of the locked `key`. Postgres refuses a total
/// past `i64::MAX` with SQLSTATE 22003, which rolls the whole step back.
async fn add_usage(
    tx: &Transaction<'_>,
    s: &str,
    key: &str,
    usage: Usage,
) -> Result<(), CoreError> {
    let input = to_sql_int("input_tokens", usage.input_tokens)?;
    let output = to_sql_int("output_tokens", usage.output_tokens)?;
    let cost = to_sql_int("cost_usd_micros", usage.cost_usd_micros)?;
    let updated = tx
        .execute_typed(
            &format!(
                "INSERT INTO {s}.usage_total AS t (ledger_key, input_tokens, output_tokens, cost_usd_micros) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT (ledger_key) DO UPDATE SET \
                 input_tokens = t.input_tokens + excluded.input_tokens, \
                 output_tokens = t.output_tokens + excluded.output_tokens, \
                 cost_usd_micros = t.cost_usd_micros + excluded.cost_usd_micros"
            ),
            &[(&key, TEXT), (&input, INT8), (&output, INT8), (&cost, INT8)],
        )
        .await
        .map_err(pg)?;
    assert_eq!(updated, 1);
    Ok(())
}

impl PgStore {
    /// Holds `amount`, above zero, against each `(key, max)` cap when the
    /// period total plus the live holds on the key plus `amount` stays at
    /// or under `max` for every cap; the hold then counts once under each
    /// distinct key until `release_hold`, `settle_hold` or `hold_ms`
    /// passes. Every host sees it at once, so no two hosts pass a cap.
    /// Output: `Ok(Ok(id))` when held, `Ok(Err(i))` with the index of the
    /// first cap it would cross; `UsageLedger::hold` returns them as
    /// `Hold::Held` and `Hold::Crossed`.
    pub async fn try_hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<Result<u64, usize>, CoreError> {
        if amount == 0 {
            return Err(CoreError::Store("a hold amount must be above zero".into()));
        }
        let amount_sql = to_sql_int("hold amount", amount)?;
        let s = self.schema();
        let keys = lock_order(caps.iter().map(|(k, _)| *k));
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        let expires_at_ms = now
            .checked_add(self.hold_ms())
            .map(|at| at.min(i64::MAX - 1))
            .filter(|at| *at > now)
            .ok_or_else(|| {
                CoreError::Store(format!("hold of {} ms overflows the clock", self.hold_ms()))
            })?;
        assert!(expires_at_ms > now, "a hold outlives its admission");
        assert!(expires_at_ms < i64::MAX, "only a debt never expires");
        lock_keys(&tx, s, &keys).await?;
        let cutoff = now.saturating_sub(HOLD_RETENTION_MS);
        assert!(cutoff <= now);
        tx.execute_typed(
            &format!(
                "DELETE FROM {s}.usage_hold WHERE id IN (SELECT id FROM {s}.usage_hold \
                 WHERE expires_at_ms BETWEEN -$1 AND $1 ORDER BY id LIMIT $2 FOR UPDATE SKIP LOCKED)"
            ),
            &[(&cutoff, INT8), (&EXPIRED_SWEEP_MAX, INT8)],
        )
        .await
        .map_err(pg)?;
        for (at, (key, max)) in caps.iter().enumerate() {
            let total = spent(&tx, s, key)
                .await?
                .checked_add(held_in(&tx, s, key, now).await?)
                .and_then(|t| t.checked_add(amount));
            if total.is_none_or(|t| t > *max) {
                tx.rollback().await.map_err(pg)?;
                return Ok(Err(at));
            }
        }
        let id = insert_hold(&tx, s, amount_sql, expires_at_ms, &keys).await?;
        for key in &keys {
            assert!(
                held_in(&tx, s, key, now).await? >= amount,
                "the hold counts"
            );
        }
        tx.commit().await.map_err(pg)?;
        Ok(Ok(from_sql_int("hold id", id)?))
    }

    /// The sum of the live holds on `key`, in millionths of a US dollar,
    /// by the database clock. Read only.
    pub async fn held_total(&self, key: &str) -> Result<u64, CoreError> {
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, true)
            .await?;
        let now = self.now_in(&tx).await?;
        let held = held_in(&tx, self.schema(), key, now).await?;
        tx.commit().await.map_err(pg)?;
        Ok(held)
    }

    /// Ends the hold `id` that `try_hold` returned and keeps its row for
    /// the retention, so a settle restored from before the release still
    /// finds the keys it recorded. An unknown, expired or ended id is a
    /// no-op. Output: `Ok` or a store error.
    pub async fn release_hold(&self, id: u64) -> Result<(), CoreError> {
        let Ok(id) = i64::try_from(id) else {
            return Ok(());
        };
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        end_hold(&tx, self.schema(), id, now).await?;
        tx.commit().await.map_err(pg)
    }

    /// Adds `usage` under each of `keys` the hold `id` still holds and ends
    /// the hold in one transaction, so no reader sees the cost both recorded
    /// and held. The hold's row is kept, ended, as `release_hold` keeps it.
    ///
    /// Each key the hold held is recorded once, however often the call is
    /// retried: settling takes the key's row off the hold, so a retry, or a
    /// later `record_held` of the same id and key, finds the row gone and adds
    /// nothing. `keys` must be among the hold's keys. A key a kept hold never
    /// had looks the same as one already taken, since taken rows are deleted,
    /// so it records nothing. An unknown, expired-and-swept or out-of-range id
    /// has no row to compare with and records under every key in `keys`.
    ///
    /// It locks the key totals, then the hold row, then deletes the key rows,
    /// the order of `record_held` and of the expired-hold sweep, so none of
    /// them waits in a cycle.
    ///
    /// # Errors
    ///
    /// Returns a store error when the pool, a connection or a statement
    /// fails, when a token or cost count does not fit an `i64`, or when a total
    /// would pass `i64::MAX`. Nothing is recorded and the hold stays until it
    /// expires.
    pub async fn settle_hold(&self, id: u64, keys: &[&str], usage: Usage) -> Result<(), CoreError> {
        let s = self.schema();
        let keys = lock_order(keys.iter().copied());
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        lock_keys(&tx, s, &keys).await?;
        let id = i64::try_from(id).ok();
        let kept = match id {
            Some(id) => lock_hold(&tx, s, id).await?,
            None => false,
        };
        for key in &keys {
            let add = match id {
                Some(id) => take_hold_key(&tx, s, id, key, kept).await?,
                None => true,
            };
            if add {
                add_usage(&tx, s, key, usage).await?;
            }
        }
        if let Some(id) = id {
            let now = self.now_in(&tx).await?;
            end_hold(&tx, s, id, now).await?;
        }
        tx.commit().await.map_err(pg)
    }
}

#[async_trait]
impl UsageLedger for PgStore {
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
        let rows = self
            .one(
                &format!(
                    "SELECT cost_usd_micros FROM {}.usage_total WHERE ledger_key = $1",
                    self.schema()
                ),
                &[(&key, TEXT)],
                true,
            )
            .await?;
        assert!(rows.len() <= 1);
        match rows.first() {
            Some(row) => from_sql_int("cost_usd_micros", row.try_get(0).map_err(pg)?),
            None => Ok(0),
        }
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        add_usage(&tx, self.schema(), key, usage).await?;
        tx.commit().await.map_err(pg)
    }

    /// Adds `usage` to `key` and keeps `(op, key)` in one transaction; a
    /// kept pair adds nothing. Ops older than 30 days and older than the
    /// store's `hold_ms` are dropped in the same transaction, a bounded
    /// batch at a time. Output: `Ok` or a store error.
    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        troupekit_core::store::check_record_op(op)?;
        let s = self.schema();
        let horizon = HOLD_RETENTION_MS.max(self.hold_ms());
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        let cutoff = now.saturating_sub(horizon);
        assert!(cutoff <= now && horizon >= HOLD_RETENTION_MS);
        tx.execute_typed(
            &format!(
                "DELETE FROM {s}.usage_op WHERE (op, ledger_key) IN (SELECT op, ledger_key FROM {s}.usage_op \
                 WHERE at_ms < $1 ORDER BY at_ms LIMIT $2 FOR UPDATE SKIP LOCKED)"
            ),
            &[(&cutoff, INT8), (&EXPIRED_SWEEP_MAX, INT8)],
        )
        .await
        .map_err(pg)?;
        lock_keys(&tx, s, &[key]).await?;
        let new = tx
            .execute_typed(
                &format!(
                    "INSERT INTO {s}.usage_op (op, ledger_key, at_ms) VALUES ($1, $2, $3) \
                     ON CONFLICT (op, ledger_key) DO NOTHING"
                ),
                &[(&op, TEXT), (&key, TEXT), (&now, INT8)],
            )
            .await
            .map_err(pg)?;
        assert!(new <= 1, "an op is kept once per key");
        if new == 1 {
            add_usage(&tx, s, key, usage).await?;
        }
        tx.commit().await.map_err(pg)
    }

    /// Ends hold `hold` on `key` and adds `usage` to `key` in one
    /// transaction. It locks the key total, then the hold row, so the last
    /// of concurrent calls on one hold sees no key left and ends it. A hold whose row is kept, live, expired or released,
    /// but no longer holds `key` was recorded before, so nothing is added;
    /// an unknown or swept hold records as `record` does.
    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        let Ok(id) = i64::try_from(hold) else {
            return self.record(key, usage).await;
        };
        let s = self.schema();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        lock_keys(&tx, s, &[key]).await?;
        let kept = lock_hold(&tx, s, id).await?;
        if !take_hold_key(&tx, s, id, key, kept).await? {
            return tx.commit().await.map_err(pg);
        }
        add_usage(&tx, s, key, usage).await?;
        let now = self.now_in(&tx).await?;
        end_keyless_hold(&tx, s, id, now).await?;
        tx.commit().await.map_err(pg)
    }

    /// Holds `amount` in the database through `try_hold`, so every host
    /// that shares the schema sees the hold before its own cap check.
    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        let hold = match self.try_hold(caps, amount).await? {
            Ok(id) => Hold::Held(id),
            Err(at) => {
                assert!(at < caps.len(), "the crossed cap is one of the caps");
                Hold::Crossed(at)
            }
        };
        Ok(hold)
    }

    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.held_total(key).await
    }

    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.release_hold(id).await
    }

    /// Locks the hold row, reads the keys it still holds and ends it, all
    /// in one transaction, only when it is live and every key passes
    /// `scope`. `record_held` takes the same row lock before it deletes a
    /// key row, so the keys cannot change between the check and the end.
    async fn release_within(
        &self,
        id: u64,
        scope: &(dyn for<'a> Fn(&'a str) -> bool + Send + Sync),
    ) -> Result<bool, CoreError> {
        let Ok(id) = i64::try_from(id) else {
            return Ok(false);
        };
        let s = self.schema();
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        let now = self.now_in(&tx).await?;
        let live = tx
            .query_typed(
                &format!(
                    "SELECT 1 FROM {s}.usage_hold WHERE id = $1 AND expires_at_ms > $2 \
                     AND expires_at_ms < 9223372036854775807 FOR UPDATE"
                ),
                &[(&id, INT8), (&now, INT8)],
            )
            .await
            .map_err(pg)?;
        assert!(live.len() <= 1, "a hold id names one hold");
        if live.is_empty() {
            return Ok(false);
        }
        let rows = tx
            .query_typed(
                &format!("SELECT ledger_key FROM {s}.usage_hold_key WHERE hold = $1"),
                &[(&id, INT8)],
            )
            .await
            .map_err(pg)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in &rows {
            keys.push(row.try_get::<_, String>(0).map_err(pg)?);
        }
        if keys.is_empty() || !keys.iter().map(String::as_str).all(scope) {
            return Ok(false);
        }
        end_hold(&tx, s, id, now).await?;
        tx.commit().await.map_err(pg)?;
        Ok(true)
    }

    /// Writes the debt as a hold row that expires at `i64::MAX`, so the
    /// expiry sweep never deletes it and every host counts it.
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
        let amount_sql = to_sql_int("debt amount", amount)?;
        let row_id = i64::try_from(id)
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| CoreError::Store("a debt id must be from 1 to i64::MAX".into()))?;
        let s = self.schema();
        let keys = lock_order(keys.iter().copied());
        let mut client = self.client().await?;
        let tx = self
            .begin(&mut client, IsolationLevel::ReadCommitted, false)
            .await?;
        lock_keys(&tx, s, &keys).await?;
        if insert_hold_as(&tx, s, row_id, amount_sql, i64::MAX, &keys).await? {
            tx.commit().await.map_err(pg)?;
        } else if !is_live_debt(&tx, s, row_id, amount_sql, &keys).await? {
            return Err(CoreError::Store("the debt id is already taken".into()));
        }
        Ok(Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::{PgStore, insert_hold, insert_hold_with, lock_order};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio_postgres::IsolationLevel;
    use troupekit_core::secret::Secret;

    /// Opens a store over a new schema of the test server, or `None` with a
    /// `SKIP` line when no server is set and none is required.
    async fn fresh(case: &str) -> Option<PgStore> {
        let Ok(url) = std::env::var("TROUPEKIT_PG_URL") else {
            assert!(
                std::env::var_os("TROUPEKIT_PG_REQUIRED").is_none(),
                "{case}: TROUPEKIT_PG_REQUIRED is set but TROUPEKIT_PG_URL is not"
            );
            let line = format!("SKIP {case}: TROUPEKIT_PG_URL is not set\n");
            std::io::stderr().write_all(line.as_bytes()).unwrap();
            return None;
        };
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let schema = format!("t_{}_{nanos}", std::process::id());
        let builder = PgStore::builder().url(Secret::new(url).unwrap());
        Some(builder.schema(schema).open().await.unwrap())
    }

    #[tokio::test]
    async fn a_repeated_key_trips_the_hold_insert() {
        let Some(store) = fresh("a_repeated_key_trips_the_hold_insert").await else {
            return;
        };
        let call = tokio::spawn(async move {
            let mut client = store.client().await.unwrap();
            let level = IsolationLevel::ReadCommitted;
            let tx = store.begin(&mut client, level, false).await.unwrap();
            let _ = insert_hold(&tx, store.schema(), 7, 2_000, &["a", "a"]).await;
        });
        let panic = call.await.unwrap_err().into_panic();
        let text = panic.downcast_ref::<&str>().copied();
        assert_eq!(text, Some("a hold names each key once, in order"));
    }

    #[tokio::test]
    async fn a_taken_hold_id_is_drawn_again_and_gets_no_keys() {
        let Some(store) = fresh("a_taken_hold_id_is_drawn_again_and_gets_no_keys").await else {
            return;
        };
        let s = store.schema();
        let mut client = store.client().await.unwrap();
        let level = IsolationLevel::ReadCommitted;
        let tx = store.begin(&mut client, level, false).await.unwrap();
        let taken = insert_hold_with(&tx, s, 30, 1_000, &["taken"], || 1).await;
        assert_eq!(taken.unwrap(), 1);
        let mut ids = [1, 2].into_iter();
        let id = insert_hold_with(&tx, s, 7, 2_000, &["a", "b"], || ids.next().unwrap()).await;
        assert_eq!((id.unwrap(), ids.len()), (2, 0));
        let sql = format!("SELECT id, amount, expires_at_ms FROM {s}.usage_hold ORDER BY id");
        let holds: Vec<(i64, i64, i64)> = tx
            .query(&sql, &[])
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
        assert_eq!(holds, [(1, 30, 1_000), (2, 7, 2_000)]);
        let sql = format!(
            "SELECT hold, ledger_key FROM {s}.usage_hold_key ORDER BY hold, ledger_key COLLATE \"C\""
        );
        let keys: Vec<(i64, String)> = tx
            .query(&sql, &[])
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        let expected = [(1, "taken"), (2, "a"), (2, "b")].map(|(h, k)| (h, k.to_owned()));
        assert_eq!(keys, expected);
    }

    #[test]
    fn keys_lock_in_one_byte_order_without_repeats() {
        assert_eq!(
            lock_order(["user:b", "scope:a", "user:b", "Z"]),
            ["Z", "scope:a", "user:b"]
        );
        assert!(lock_order([]).is_empty());
    }
}
