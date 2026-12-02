use crate::persona::Budget;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::store::Hold;
pub use troupekit_core::store::PeriodLimit;
use troupekit_providers::{CompletionRequest, Price, RESEND_NOTE_BYTES};
use troupekit_trace::{content, trace_span, Trace};

/// The layered limits a run checks before every model call: one call,
/// the whole run, the scope's period and the user's period. `None` is no
/// limit. Amounts are millionths of a US dollar.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub call: Option<u64>,
    pub run: Option<u64>,
    pub scope: Option<PeriodLimit>,
    pub user: Option<PeriodLimit>,
}

impl Limits {
    /// Applies a persona `budget` on top: each of `call` and `run` becomes
    /// the stricter of the two, so neither side can loosen the other.
    /// Returns the combined limits.
    pub fn with_budget(mut self, budget: &Budget) -> Self {
        let stricter = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };
        self.call = stricter(self.call, budget.call_usd_micros);
        self.run = stricter(self.run, budget.run_usd_micros);
        self
    }

    /// Combines two limit sets, each layer the stricter: the lower `call`
    /// and `run`, and per period the lower amount when both name the same
    /// key. A period whose key differs is replaced by `other`'s, the host's
    /// current ledger (for example a new day): a replacement, not a
    /// tightening. Input: the other set. Output: the combined limits.
    pub fn stricter(self, other: &Limits) -> Limits {
        let lower = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (x, y) => x.or(y),
        };
        let period = |a: Option<PeriodLimit>, b: &Option<PeriodLimit>| match (a, b) {
            (Some(x), Some(y)) if x.key == y.key => Some(PeriodLimit {
                key: x.key,
                max_usd_micros: x.max_usd_micros.min(y.max_usd_micros),
            }),
            (x, None) => x,
            (_, Some(y)) => Some(y.clone()),
        };
        Limits {
            call: lower(self.call, other.call),
            run: lower(self.run, other.run),
            scope: period(self.scope, &other.scope),
            user: period(self.user, &other.user),
        }
    }

    /// Reports whether no layer has a limit.
    /// An empty set skips every budget check, including the
    /// unverified price check.
    pub fn is_empty(&self) -> bool {
        self.call.is_none() && self.run.is_none() && self.scope.is_none() && self.user.is_none()
    }
}

pub use troupekit_core::store::UsageLedger;

/// In-memory `UsageLedger` for tests and examples.
/// It has one period that never ends; `usage` reads a key's totals.
/// `record_once` keeps every op it took for the ledger's life.
/// Safe to share across threads.
#[derive(Debug, Default)]
pub struct InMemoryLedger(
    Mutex<HashMap<String, Usage>>,
    Mutex<HashSet<(String, String)>>,
);

impl InMemoryLedger {
    /// Returns the usage recorded under `key`.
    /// A key never recorded reads as zero usage.
    /// Tests use it to check what a run charged.
    pub fn usage(&self, key: &str) -> Usage {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .copied()
            .unwrap_or_default()
    }
}

/// Adds `more` to the total `total` of counter `name`, refusing a sum above
/// `i64::MAX`, the largest total a SQL store keeps. Output: the sum, or
/// `CoreError::Store` naming the counter; a total is never clamped.
fn add_total(name: &str, total: u64, more: u64) -> Result<u64, CoreError> {
    total
        .checked_add(more)
        .filter(|sum| i64::try_from(*sum).is_ok())
        .ok_or_else(|| CoreError::Store(format!("{name} total would overflow")))
}

#[async_trait]
impl UsageLedger for InMemoryLedger {
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        Ok(self.usage(key).cost_usd_micros)
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.add(key, usage)
    }

    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        troupekit_core::store::check_record_op(op)?;
        let mut ops = self.1.lock().unwrap_or_else(|p| p.into_inner());
        let id = (op.to_string(), key.to_string());
        if ops.contains(&id) {
            return Ok(());
        }
        self.add(key, usage)?;
        ops.insert(id);
        Ok(())
    }
}

impl InMemoryLedger {
    /// Adds `usage` to `key`'s totals, refusing a total above `i64::MAX`.
    /// Output: `Ok`, or `CoreError::Store` naming the counter.
    fn add(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        let mut totals = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let total = totals.get(key).copied().unwrap_or_default();
        let sum = Usage {
            input_tokens: add_total("input_tokens", total.input_tokens, usage.input_tokens)?,
            output_tokens: add_total("output_tokens", total.output_tokens, usage.output_tokens)?,
            cost_usd_micros: add_total(
                "cost_usd_micros",
                total.cost_usd_micros,
                usage.cost_usd_micros,
            )?,
            ..total + usage
        };
        assert!(sum.cost_usd_micros >= total.cost_usd_micros);
        totals.insert(key.to_string(), sum);
        Ok(())
    }
}

/// Cost bound of sending `req` at `price`: `max_input_tokens` input
/// tokens, one per request byte plus the provider overhead, `max_tokens`
/// output tokens and every web search the hosted tools allow. It does not
/// count the search results a hosted search adds to the input. The prompt
/// is priced as a cold cache write.
pub fn estimate(req: &CompletionRequest, price: &Price) -> u64 {
    priced_with(req, price, 0)
}

/// Cost of `req` at `price` with `extra_input` more input tokens:
/// `max_input_tokens` plus `extra_input` in, `max_tokens` out, priced
/// together so a long-context rate applies to the whole call, plus every
/// web search the hosted tools allow. Output: the cost bound.
fn priced_with(req: &CompletionRequest, price: &Price, extra_input: u64) -> u64 {
    let searches = req.max_web_searches();
    price
        .worst_case_cost_usd_micros(&Usage {
            input_tokens: req.max_input_tokens().saturating_add(extra_input),
            output_tokens: u64::from(req.max_tokens),
            cost_usd_micros: 0,
            ..Default::default()
        })
        .saturating_add(searches.saturating_mul(price.search_usd_micros))
}

/// Cost bound of one call with `req` at `price` that makes `extra` more
/// provider calls: `estimate` for the first, and for each extra one the
/// same request with the previous reply (`max_tokens`) and
/// `RESEND_NOTE_BYTES` of note added to its input, one token per byte.
/// Equals `estimate` when `extra` is 0.
pub fn estimate_calls(req: &CompletionRequest, price: &Price, extra: u32) -> u64 {
    let first = estimate(req, price);
    if extra == 0 {
        return first;
    }
    let resent = u64::from(req.max_tokens)
        + u64::try_from(RESEND_NOTE_BYTES).expect("note bytes fit in u64");
    let each = priced_with(req, price, resent);
    let total = first.saturating_add(each.saturating_mul(u64::from(extra)));
    assert!(total >= first);
    total
}

static TURNS: Mutex<BTreeMap<usize, Arc<tokio::sync::Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// One admission's turn on one ledger: it waits for and then holds that
/// ledger's admission lock, so admissions on other ledgers never queue
/// behind it. Dropping it, also while still waiting, removes the lock
/// from the table once no other admission holds or waits for it.
struct Turn {
    id: usize,
    lock: Arc<tokio::sync::Mutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Turn {
    /// Waits for the admission lock of the ledger `id`. Output: the held turn.
    async fn take(id: usize) -> Turn {
        let lock = TURNS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(id)
            .or_default()
            .clone();
        let mut turn = Turn {
            id,
            lock,
            guard: None,
        };
        turn.guard = Some(Arc::clone(&turn.lock).lock_owned().await);
        turn
    }
}

impl Drop for Turn {
    /// Releases the lock and drops the table entry when this turn was its
    /// last user. Output: none.
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut turns = TURNS.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            Arc::strong_count(&self.lock) >= 2,
            "the table and this turn hold the lock"
        );
        if Arc::strong_count(&self.lock) == 2 {
            turns.remove(&self.id);
        }
    }
}
static RESERVED: Mutex<BTreeMap<(usize, String), u64>> = Mutex::new(BTreeMap::new());

/// The cost estimate of one admitted call, held against the scope and
/// user totals of its ledger from admission until the call's cost is
/// recorded, so concurrent runs see it. The hold is the estimate, so a
/// call that costs more than its estimate can still pass the cap.
/// A ledger that keeps holds (`UsageLedger::hold`) holds it in the store,
/// where other ledger values and other processes see it; `release` ends
/// that hold, and one dropped without `release` lasts until the store
/// expires it. Any other ledger is held in this process, by ledger value,
/// and dropping releases it.
#[must_use = "dropping the reservation releases it before the call is recorded"]
#[derive(Debug)]
pub(crate) struct Reservation {
    slots: Vec<(usize, String)>,
    amount: u64,
    stored: Option<u64>,
}

impl Reservation {
    /// Returns the id of the store's hold, `None` for an in-process one.
    /// A checkpoint saves it, so a restored run can still end the hold.
    pub(crate) fn stored(&self) -> Option<u64> {
        self.stored
    }

    /// Ends the hold: the store's hold when the ledger keeps it, else the
    /// in-process one, on drop. Call it after the call's cost is recorded,
    /// so the cost is counted twice for a moment and never zero times.
    /// Input: the ledger it was admitted on. Output: the store's error.
    pub(crate) async fn release(mut self, ledger: &dyn UsageLedger) -> Result<(), CoreError> {
        match self.stored.take() {
            Some(id) => ledger.release(id).await,
            None => Ok(()),
        }
    }

    /// Moves this in-process hold's slots for `keys` into a new hold of
    /// the same amount, so a caller can keep that room after this run
    /// hands the keys' debt over. A store hold has no slots to move.
    /// Output: the moved part, or None when no slot names a key.
    pub(crate) fn split_off(&mut self, keys: &[String]) -> Option<Reservation> {
        let before = self.slots.len();
        let (moved, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.slots)
            .into_iter()
            .partition(|(_, k)| keys.contains(k));
        self.slots = kept;
        assert_eq!(
            moved.len() + self.slots.len(),
            before,
            "a split loses no slot"
        );
        if moved.is_empty() {
            return None;
        }
        assert!(self.stored.is_none(), "a store hold has no slots");
        Some(Reservation {
            slots: moved,
            amount: self.amount,
            stored: None,
        })
    }
}

/// In-process holds a member hands its caller with its debt, carried in
/// `ToolOutput::room`. The caller takes them once into its own kept
/// holds; any still here are freed when the last handle drops, so each
/// slot is freed exactly once.
pub(crate) struct HandedRoom(Mutex<Vec<Reservation>>);

impl HandedRoom {
    /// Wraps `room` for the hand-over. Output: the wrapper.
    pub(crate) fn new(room: Vec<Reservation>) -> HandedRoom {
        HandedRoom(Mutex::new(room))
    }

    /// Removes and returns the holds, leaving none for a clone of the
    /// handle to take or free again. Output: the holds.
    pub(crate) fn take(&self) -> Vec<Reservation> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|p| p.into_inner()))
    }
}

impl Drop for Reservation {
    /// Subtracts the amount from every key it holds and removes a key
    /// whose reservations reach zero. Output: none.
    fn drop(&mut self) {
        let mut table = RESERVED.lock().unwrap_or_else(|p| p.into_inner());
        for slot in &self.slots {
            let held = table.get_mut(slot).expect("a held slot is in the table");
            assert!(
                *held >= self.amount,
                "a release never exceeds the reservations"
            );
            *held -= self.amount;
            if *held == 0 {
                table.remove(slot);
            }
        }
    }
}

/// The table identity of `ledger`: its address, stable while any run
/// holds it. Input: the ledger. Output: the address.
fn ledger_id(ledger: &dyn UsageLedger) -> usize {
    std::ptr::from_ref(ledger).cast::<()>() as usize
}

/// The in-flight reservations on `key` of the ledger `id`. Output: the sum.
fn reserved(id: usize, key: &str) -> u64 {
    RESERVED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(id, key.to_string()))
        .copied()
        .unwrap_or(0)
}

/// Returns the in-process reservations on `key` of `ledger`: the
/// estimates of calls admitted in this process whose cost is not recorded
/// yet, for a ledger that keeps no holds of its own. Read only.
pub fn reserved_in_process(ledger: &dyn UsageLedger, key: &str) -> u64 {
    reserved(ledger_id(ledger), key)
}

/// Checks a call costing up to `estimate` against every layer of `limits`,
/// given `run_spent` so far and the ledger's period totals plus in-flight
/// holds, in this process and in the store, and reserves nothing. Returns
/// the first crossed layer: `unverified_price`, `call`, `run`, `scope`,
/// `user`.
pub async fn check(
    limits: &Limits,
    price: &Price,
    run_spent: u64,
    estimate: u64,
    ledger: &dyn UsageLedger,
) -> Result<Option<&'static str>, CoreError> {
    let mut span = trace_span!(
        Trace::Budget,
        "budget.check",
        estimate = estimate,
        run_spent = run_spent,
    );
    let id = ledger_id(ledger);
    let result = span
        .instrument(crossed(limits, price, run_spent, estimate, ledger, id))
        .await;
    traced(&mut span, &result);
    result
}

/// Records on `span` the layer a check crossed, or the ledger's failure.
/// Input: the span and the result. Output: none.
fn traced<T>(span: &mut troupekit_trace::Span, result: &Result<Option<&'static str>, T>)
where
    T: std::fmt::Display,
{
    match result {
        Ok(layer) => span.record("crossed", layer.unwrap_or("none")),
        Err(e) => {
            span.fail("usage ledger failed");
            span.record("error", content(e.to_string()));
        }
    }
}

/// Checks a call like `check` and, when it fits, reserves `estimate`
/// under the scope and user keys in the same step. A ledger that keeps
/// holds checks and holds in one store step, so runs in other processes
/// on the same store can never both take the last room. Any other ledger
/// is checked and held in this process, one admission per ledger at a
/// time, so runs that share the ledger value cannot either, and
/// admissions on other ledgers do not wait. Keep the reservation until
/// the call's cost is recorded, then `release` it. Output: the
/// reservation, or the first crossed layer.
pub(crate) async fn admit(
    limits: &Limits,
    price: &Price,
    run_spent: u64,
    estimate: u64,
    ledger: &dyn UsageLedger,
) -> Result<Result<Reservation, &'static str>, CoreError> {
    let mut span = trace_span!(
        Trace::Budget,
        "budget.check",
        estimate = estimate,
        run_spent = run_spent,
    );
    let periodic = limits.scope.is_some() || limits.user.is_some();
    let id = ledger_id(ledger);
    let _turn = if periodic {
        Some(Turn::take(id).await)
    } else {
        None
    };
    let result = span
        .instrument(admit_in_turn(
            limits, price, run_spent, estimate, ledger, id,
        ))
        .await;
    let layer = result.as_ref().map(|r| r.as_ref().err().copied());
    traced(&mut span, &layer);
    result
}

/// The body of `admit`, run while holding the ledger's turn when a period
/// layer is set. Flat layers first; then the store's hold when the ledger
/// keeps holds and the estimate is above zero, else the in-process check
/// and reservation. Output: the reservation, or the first crossed layer.
async fn admit_in_turn(
    limits: &Limits,
    price: &Price,
    run_spent: u64,
    estimate: u64,
    ledger: &dyn UsageLedger,
    id: usize,
) -> Result<Result<Reservation, &'static str>, CoreError> {
    if let Some(layer) = flat_crossed(limits, price, run_spent, estimate) {
        return Ok(Err(layer));
    }
    let named: Vec<(&'static str, &PeriodLimit)> =
        [("scope", &limits.scope), ("user", &limits.user)]
            .into_iter()
            .filter_map(|(name, l)| l.as_ref().map(|l| (name, l)))
            .collect();
    if !named.is_empty() && estimate > 0 {
        let caps: Vec<(&str, u64)> = named
            .iter()
            .map(|(_, l)| (l.key.as_str(), l.max_usd_micros))
            .collect();
        match ledger.hold(&caps, estimate).await? {
            Hold::Held(stored) => {
                return Ok(Ok(Reservation {
                    slots: Vec::new(),
                    amount: estimate,
                    stored: Some(stored),
                }))
            }
            Hold::Crossed(at) => {
                let (name, _) = named
                    .get(at)
                    .expect("the store names one of the caps it was given");
                return Ok(Err(name));
            }
            Hold::Unsupported => {}
        }
    }
    Ok(match period_crossed(limits, estimate, ledger, id).await? {
        Some(layer) => Err(layer),
        None => Ok(reserve(limits, id, estimate)),
    })
}

/// Adds `estimate` under each distinct period key of `limits` for the
/// ledger `id`. A zero estimate holds nothing and takes no slot, so its
/// release never looks for a key another release already removed.
/// Output: the reservation that gives it back.
fn reserve(limits: &Limits, id: usize, estimate: u64) -> Reservation {
    if estimate == 0 {
        return Reservation {
            slots: Vec::new(),
            amount: 0,
            stored: None,
        };
    }
    let mut slots: Vec<(usize, String)> = [&limits.scope, &limits.user]
        .into_iter()
        .flatten()
        .map(|l| (id, l.key.clone()))
        .collect();
    slots.dedup();
    let mut table = RESERVED.lock().unwrap_or_else(|p| p.into_inner());
    for slot in &slots {
        let held = table.entry(slot.clone()).or_insert(0);
        *held = held.saturating_add(estimate);
    }
    Reservation {
        slots,
        amount: estimate,
        stored: None,
    }
}

/// The first crossed layer for a call costing up to `estimate`: the flat
/// layers, then the period layers. Output: the layer, or None when the
/// call fits.
async fn crossed(
    limits: &Limits,
    price: &Price,
    run_spent: u64,
    estimate: u64,
    ledger: &dyn UsageLedger,
    id: usize,
) -> Result<Option<&'static str>, CoreError> {
    if let Some(layer) = flat_crossed(limits, price, run_spent, estimate) {
        return Ok(Some(layer));
    }
    period_crossed(limits, estimate, ledger, id).await
}

/// The first crossed layer that needs no ledger: `unverified_price`,
/// `call`, `run`. An empty set crosses nothing. Output: the layer, or None.
fn flat_crossed(
    limits: &Limits,
    price: &Price,
    run_spent: u64,
    estimate: u64,
) -> Option<&'static str> {
    if limits.is_empty() {
        return None;
    }
    if !price.verified {
        return Some("unverified_price");
    }
    if limits.call.is_some_and(|max| estimate > max) {
        return Some("call");
    }
    if limits
        .run
        .is_some_and(|max| run_spent.saturating_add(estimate) > max)
    {
        return Some("run");
    }
    None
}

/// The first crossed period layer, `scope` then `user`. Each key's holds,
/// in this process and in the store, are read before its ledger total, so
/// a call recorded and released between the reads counts twice, never zero
/// times. A key whose holds plus `estimate` would overflow is crossed.
/// Output: the layer, or None when the call fits.
async fn period_crossed(
    limits: &Limits,
    estimate: u64,
    ledger: &dyn UsageLedger,
    id: usize,
) -> Result<Option<&'static str>, CoreError> {
    for (name, limit) in [("scope", &limits.scope), ("user", &limits.user)] {
        if let Some(l) = limit {
            let held = reserved(id, &l.key).checked_add(ledger.held(&l.key).await?);
            let Some(holding) = held.and_then(|h| h.checked_add(estimate)) else {
                return Ok(Some(name));
            };
            let total = ledger.period_total(&l.key).await?.saturating_add(holding);
            if total > l.max_usd_micros {
                return Ok(Some(name));
            }
        }
    }
    Ok(None)
}

/// The room left under the scope and user caps of `limits`: each cap
/// minus its ledger total and its holds, in this process and in the
/// store, and the smaller of the two. Read only, so a caller that spends
/// it must still record what it spent. Output: the room, or `None` when
/// no period cap is set.
pub async fn period_room(
    limits: &Limits,
    ledger: &dyn UsageLedger,
) -> Result<Option<u64>, CoreError> {
    let id = ledger_id(ledger);
    let mut room: Option<u64> = None;
    for cap in [&limits.scope, &limits.user].into_iter().flatten() {
        let held = reserved(id, &cap.key).saturating_add(ledger.held(&cap.key).await?);
        let used = ledger.period_total(&cap.key).await?.saturating_add(held);
        let left = cap.max_usd_micros.saturating_sub(used);
        room = Some(room.map_or(left, |r| r.min(left)));
    }
    assert!(room.is_some() == (limits.scope.is_some() || limits.user.is_some()));
    Ok(room)
}

/// A hold on the room left under the period caps of some limits, from
/// `hold_period_room`. `release` ends it once the spend it covered is
/// recorded. Dropping it keeps a store hold until the store expires it,
/// and ends a hold kept in this process at once.
#[must_use = "dropping the hold ends an in-process hold before the spend is recorded"]
#[derive(Debug)]
pub struct PeriodHold(Reservation);

impl PeriodHold {
    /// The amount held in USD micros: the most its holder may spend.
    pub fn amount(&self) -> u64 {
        self.0.amount
    }

    /// The id of the store's hold, `None` for one kept in this process.
    /// Spend recorded with `UsageLedger::record_held` under this id ends
    /// the hold on each key it records.
    pub fn stored(&self) -> Option<u64> {
        self.0.stored()
    }

    /// Ends the hold after the spend it covered is recorded.
    /// Input: the ledger it was taken on. Output: the store's error.
    pub async fn release(self, ledger: &dyn UsageLedger) -> Result<(), CoreError> {
        self.0.release(ledger).await
    }
}

/// Holds all the room left under the scope and user caps of `limits` on
/// `ledger`, in the store when it keeps holds, else in this process, so
/// a concurrent spender sees none of it until it is released; a room
/// above `i64::MAX`, more than a SQL store holds, is held as `i64::MAX`.
/// Output: `None` with no period cap, else the hold, of 0 when the room
/// is gone or another admission took it between the read and the hold.
pub async fn hold_period_room(
    limits: &Limits,
    ledger: &dyn UsageLedger,
) -> Result<Option<PeriodHold>, CoreError> {
    let Some(room) = period_room(limits, ledger).await? else {
        return Ok(None);
    };
    let room = room.min(i64::MAX as u64);
    let periods = Limits {
        scope: limits.scope.clone(),
        user: limits.user.clone(),
        ..Limits::default()
    };
    let held = match admit(&periods, &Price::FREE, 0, room, ledger).await? {
        Ok(reservation) => reservation,
        Err(_) => reserve(&periods, ledger_id(ledger), 0),
    };
    assert!(held.amount <= room, "a hold never passes the room it read");
    Ok(Some(PeriodHold(held)))
}

/// Holds `amount` under the scope and user caps of `limits` on `ledger`,
/// as `admit` holds a call, for a spender outside a run such as a graph
/// tool node. Input: limits, amount (clamped to `i64::MAX`), ledger.
/// Output: `None` with no period cap or an amount of 0, else the hold or
/// the crossed layer.
pub async fn hold_room(
    limits: &Limits,
    amount: u64,
    ledger: &dyn UsageLedger,
) -> Result<Option<Result<PeriodHold, &'static str>>, CoreError> {
    if (limits.scope.is_none() && limits.user.is_none()) || amount == 0 {
        return Ok(None);
    }
    let periods = Limits {
        scope: limits.scope.clone(),
        user: limits.user.clone(),
        ..Limits::default()
    };
    let amount = amount.min(i64::MAX as u64);
    let held = admit(&periods, &Price::FREE, 0, amount, ledger).await?;
    assert!(
        held.as_ref().is_ok_and(|r| r.amount == amount) || held.is_err(),
        "a hold is the amount asked"
    );
    Ok(Some(held.map(PeriodHold)))
}

/// Adds one call's `usage` to the ledger under the scope and user keys of
/// `limits`, when they are set, once per distinct key, so scope and user
/// caps on one key charge it once. Returns the first ledger failure.
pub async fn record(
    limits: &Limits,
    ledger: &dyn UsageLedger,
    usage: Usage,
) -> Result<(), CoreError> {
    record_except(limits, ledger, usage, &[]).await
}

/// Adds `usage` to the ledger under the scope and user keys of `limits`,
/// except the keys in `skip`, which already hold it in this ledger.
/// Returns the first ledger failure.
pub async fn record_except(
    limits: &Limits,
    ledger: &dyn UsageLedger,
    usage: Usage,
    skip: &[String],
) -> Result<(), CoreError> {
    for key in period_keys(limits) {
        if !skip.contains(&key) {
            ledger.record(&key, usage).await?;
        }
    }
    Ok(())
}

/// Returns the scope and user keys of `limits`, in that order, once per
/// distinct key, so scope and user caps on one key charge it once.
/// Empty when neither period limit is set. The keys a run records its
/// spend under.
pub fn period_keys(limits: &Limits) -> Vec<String> {
    let mut keys: Vec<String> = [&limits.scope, &limits.user]
        .into_iter()
        .flatten()
        .map(|l| l.key.clone())
        .collect();
    keys.dedup();
    assert!(keys.len() <= 2, "at most a scope and a user key");
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit_providers::request::{IMAGE_URL_TOKENS, REQUEST_OVERHEAD_TOKENS};

    /// A ledger whose `period_total` reads its total, signals `read` and
    /// then yields once before returning, like a store whose read is a
    /// snapshot taken before an await.
    #[derive(Default)]
    struct YieldingLedger {
        inner: InMemoryLedger,
        read: tokio::sync::Notify,
    }

    #[async_trait]
    impl UsageLedger for YieldingLedger {
        async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
            let total = self.inner.period_total(key).await?;
            self.read.notify_one();
            tokio::task::yield_now().await;
            Ok(total)
        }

        async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
            self.inner.record(key, usage).await
        }
    }

    fn capped(key: &str, max_usd_micros: u64) -> Limits {
        Limits {
            scope: Some(PeriodLimit {
                key: key.into(),
                max_usd_micros,
            }),
            ..Limits::default()
        }
    }

    #[tokio::test]
    async fn a_release_during_a_pending_read_still_counts() {
        let ledger = YieldingLedger::default();
        let limits = capped("goal:race", 150);
        let first = admit(&limits, &PRICE, 0, 100, &ledger)
            .await
            .unwrap()
            .unwrap();
        let settle = async {
            ledger.read.notified().await;
            record(
                &limits,
                &ledger,
                Usage {
                    cost_usd_micros: 100,
                    ..Usage::default()
                },
            )
            .await
            .unwrap();
            drop(first);
        };
        let (second, ()) = tokio::join!(admit(&limits, &PRICE, 0, 100, &ledger), settle);
        assert_eq!(
            second.unwrap().err(),
            Some("scope"),
            "a call recorded and released during the read was counted zero times"
        );
        assert_eq!(ledger.inner.usage("goal:race").cost_usd_micros, 100);
    }

    #[tokio::test]
    async fn a_busy_ledger_never_holds_up_another() {
        let busy = InMemoryLedger::default();
        let other = InMemoryLedger::default();
        let held = Turn::take(ledger_id(&busy)).await;
        let admitted = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            admit(&capped("goal:other", 150), &PRICE, 0, 100, &other),
        )
        .await
        .expect("an admission on another ledger waited for the busy one");
        assert!(admitted.unwrap().is_ok());
        let id = ledger_id(&busy);
        drop(held);
        assert!(
            !TURNS.lock().unwrap().contains_key(&id),
            "an unused lock stayed in the table"
        );
    }

    #[tokio::test]
    async fn reservations_near_u64_max_refuse_instead_of_overflowing() {
        let ledger = InMemoryLedger::default();
        let limits = capped("goal:max", u64::MAX);
        let first = admit(&limits, &PRICE, 0, u64::MAX - 1, &ledger)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            check(&limits, &PRICE, 0, 2, &ledger).await.unwrap(),
            Some("scope")
        );
        drop(first);
        assert_eq!(reserved(ledger_id(&ledger), "goal:max"), 0);
    }

    #[tokio::test]
    async fn admissions_on_a_yielding_ledger_take_turns() {
        let ledger = YieldingLedger::default();
        let limits = capped("goal:turns", 150);
        let (a, b) = tokio::join!(
            admit(&limits, &PRICE, 0, 100, &ledger),
            admit(&limits, &PRICE, 0, 100, &ledger)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "two admissions read the same total and both took the last room"
        );
    }

    /// The shared state of a store that keeps holds: totals and live holds
    /// per key, as several processes on one file would see them.
    #[derive(Default)]
    struct HoldStore {
        totals: HashMap<String, u64>,
        holds: BTreeMap<u64, (Vec<String>, u64)>,
        next: u64,
    }

    /// One handle on a `HoldStore`. Two handles are two ledger values, so
    /// the in-process table, keyed by ledger address, never joins them.
    #[derive(Clone, Default)]
    struct StoreHandle(Arc<Mutex<HoldStore>>);

    impl HoldStore {
        fn held(&self, key: &str) -> u64 {
            self.holds
                .values()
                .filter(|(keys, _)| keys.iter().any(|k| k == key))
                .map(|(_, amount)| amount)
                .sum()
        }
    }

    #[async_trait]
    impl UsageLedger for StoreHandle {
        async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
            Ok(self.0.lock().unwrap().totals.get(key).copied().unwrap_or(0))
        }

        async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
            *self.0.lock().unwrap().totals.entry(key.into()).or_default() += usage.cost_usd_micros;
            Ok(())
        }

        async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
            assert!(amount > 0);
            let mut store = self.0.lock().unwrap();
            for (at, (key, max)) in caps.iter().enumerate() {
                let total = store.totals.get(*key).copied().unwrap_or(0) + store.held(key) + amount;
                if total > *max {
                    return Ok(Hold::Crossed(at));
                }
            }
            let mut keys: Vec<String> = caps.iter().map(|(k, _)| (*k).to_owned()).collect();
            keys.dedup();
            store.next += 1;
            let id = store.next;
            store.holds.insert(id, (keys, amount));
            Ok(Hold::Held(id))
        }

        async fn held(&self, key: &str) -> Result<u64, CoreError> {
            Ok(self.0.lock().unwrap().held(key))
        }

        async fn release(&self, id: u64) -> Result<(), CoreError> {
            self.0.lock().unwrap().holds.remove(&id);
            Ok(())
        }
    }

    #[tokio::test]
    async fn two_ledger_values_over_one_store_share_the_hold() {
        let first = StoreHandle::default();
        let second = first.clone();
        let limits = Limits {
            user: Some(PeriodLimit {
                key: "user:7".into(),
                max_usd_micros: 150,
            }),
            ..Limits::default()
        };
        let held = admit(&limits, &PRICE, 0, 100, &first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            admit(&limits, &PRICE, 0, 100, &second).await.unwrap().err(),
            Some("user"),
            "another handle on the store took the last room"
        );
        assert_eq!(
            check(&limits, &PRICE, 0, 100, &second).await.unwrap(),
            Some("user")
        );
        assert_eq!(check(&limits, &PRICE, 0, 50, &second).await.unwrap(), None);
        assert!(RESERVED
            .lock()
            .unwrap()
            .keys()
            .all(|(_, key)| key != "user:7"));
        held.release(&first).await.unwrap();
        let again = admit(&limits, &PRICE, 0, 100, &second).await.unwrap();
        assert!(again.is_ok(), "the released hold freed the room");
        again.unwrap().release(&second).await.unwrap();
        assert_eq!(second.held("user:7").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_store_refusal_names_the_cap_it_crossed() {
        let store = StoreHandle::default();
        store
            .record(
                "user:8",
                Usage {
                    cost_usd_micros: 90,
                    ..Usage::default()
                },
            )
            .await
            .unwrap();
        let limits = Limits {
            scope: Some(PeriodLimit {
                key: "team:8".into(),
                max_usd_micros: 1_000,
            }),
            user: Some(PeriodLimit {
                key: "user:8".into(),
                max_usd_micros: 100,
            }),
            ..Limits::default()
        };
        assert_eq!(
            admit(&limits, &PRICE, 0, 20, &store).await.unwrap().err(),
            Some("user")
        );
        assert_eq!(
            store.held("team:8").await.unwrap(),
            0,
            "a refusal holds nothing"
        );
    }

    const PRICE: Price = Price {
        input_usd_micros_per_mtok: 1_000_000,
        output_usd_micros_per_mtok: 2_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };

    #[test]
    fn estimate_prices_the_prompt_as_a_cold_cache_write() {
        let cached = Price {
            cache_write_usd_micros_per_mtok: Some(1_250_000),
            ..PRICE
        };
        let r = req();
        let bytes = serde_json::to_string(&r.messages).unwrap().len() + 2;
        let input = bytes as u64 + REQUEST_OVERHEAD_TOKENS;
        assert_eq!(
            estimate(&r, &cached),
            input * 2 + 2_000,
            "a cold 1-hour write costs twice the input"
        );
        assert_eq!(
            estimate(&r, &PRICE),
            input * 2 + 2_000,
            "an unset write price bills a cold write at twice the input, so the bound does too"
        );
        assert_eq!(
            estimate_calls(&r, &cached, 1),
            estimate_calls(&r, &PRICE, 1)
        );
    }

    fn req() -> CompletionRequest {
        CompletionRequest::user("x".repeat(400), 1000)
    }

    #[test]
    fn estimate_calls_adds_each_resend() {
        let r = req();
        let one = estimate(&r, &PRICE);
        assert_eq!(estimate_calls(&r, &PRICE, 0), one);
        let resend = (1000 + RESEND_NOTE_BYTES) as u64;
        assert_eq!(estimate_calls(&r, &PRICE, 1), one + one + 2 * resend);
        assert_eq!(estimate_calls(&r, &PRICE, 2), one + 2 * (one + 2 * resend));
        assert_eq!(estimate_calls(&r, &Price::FREE, 3), 0);
    }

    #[test]
    fn estimate_is_worst_case() {
        let r = req();
        let bytes = serde_json::to_string(&r.messages).unwrap().len() + 2;
        let input = bytes as u64 + REQUEST_OVERHEAD_TOKENS;
        assert_eq!(
            estimate(&r, &PRICE),
            PRICE.cost_usd_micros(&Usage {
                input_tokens: input,
                output_tokens: 1000,
                cost_usd_micros: 0,
                cache_write_tokens: input,
                ..Default::default()
            })
        );
        assert!(estimate(&r, &PRICE) >= 2000 + 100);
        assert_eq!(estimate(&r, &Price::FREE), 0);
    }

    #[test]
    fn estimate_adds_every_allowed_search() {
        use troupekit_core::tool::{HostedTool, ToolSpec};
        let mut r = req();
        let priced = Price {
            search_usd_micros: 10_000,
            ..PRICE
        };
        let base = estimate(&r, &priced);
        r.tools.push(ToolSpec {
            name: "web_search".into(),
            description: String::new(),
            schema: serde_json::json!({}),
            hosted: Some(HostedTool::WebSearch { max_uses: 3 }),
        });
        let tools = serde_json::to_string(&r.tools).unwrap().len() as u64;
        assert!(estimate(&r, &priced) >= base + 30_000);
        assert!(estimate(&r, &priced) <= base + 30_000 + 2 * tools);
    }

    #[test]
    fn dense_script_input_is_counted_at_one_token_per_byte() {
        let text = "漢字かな".repeat(250);
        let r = CompletionRequest::user(text.clone(), 1);
        let floor = PRICE.cost_usd_micros(&Usage {
            input_tokens: text.len() as u64 + REQUEST_OVERHEAD_TOKENS,
            output_tokens: 1,
            cost_usd_micros: 0,
            ..Default::default()
        });
        assert!(
            estimate(&r, &PRICE) >= floor,
            "a token-dense input was estimated below one token per byte"
        );
    }

    #[test]
    fn output_schema_and_url_images_are_counted() {
        use troupekit_core::message::{ContentPart, MediaSource, Message, Role};
        let mut r = req();
        let base = estimate(&r, &PRICE);
        let schema = serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}});
        let schema_bytes = serde_json::to_string(&schema).unwrap().len() as u64;
        r.output_schema = Some(schema);
        assert_eq!(estimate(&r, &PRICE), base + 2 * schema_bytes);
        let with_schema = estimate(&r, &PRICE);
        r.messages.push(
            Message::new(
                Role::User,
                vec![ContentPart::Image {
                    media_type: "image/png".into(),
                    source: MediaSource::Url {
                        url: "https://x.test/a.png".into(),
                    },
                }],
            )
            .unwrap(),
        );
        assert!(estimate(&r, &PRICE) >= with_schema + IMAGE_URL_TOKENS);
    }

    #[tokio::test]
    async fn each_layer_pauses_by_name() {
        let ledger = InMemoryLedger::default();
        ledger
            .record(
                "goal:1",
                Usage {
                    cost_usd_micros: 900,
                    ..Usage::default()
                },
            )
            .await
            .unwrap();
        ledger
            .record(
                "user:1",
                Usage {
                    cost_usd_micros: 5_000,
                    ..Usage::default()
                },
            )
            .await
            .unwrap();
        let scope = Some(PeriodLimit {
            key: "goal:1".into(),
            max_usd_micros: 1_000,
        });
        let user = Some(PeriodLimit {
            key: "user:1".into(),
            max_usd_micros: 5_050,
        });
        let cases = [
            (
                Limits {
                    call: Some(99),
                    ..Limits::default()
                },
                0,
                Some("call"),
            ),
            (
                Limits {
                    call: Some(100),
                    ..Limits::default()
                },
                0,
                None,
            ),
            (
                Limits {
                    run: Some(150),
                    ..Limits::default()
                },
                60,
                Some("run"),
            ),
            (
                Limits {
                    run: Some(150),
                    ..Limits::default()
                },
                50,
                None,
            ),
            (
                Limits {
                    scope: scope.clone(),
                    ..Limits::default()
                },
                0,
                None,
            ),
            (
                Limits {
                    scope: Some(PeriodLimit {
                        key: "goal:1".into(),
                        max_usd_micros: 999,
                    }),
                    ..Limits::default()
                },
                0,
                Some("scope"),
            ),
            (
                Limits {
                    scope,
                    user,
                    ..Limits::default()
                },
                0,
                Some("user"),
            ),
        ];
        for (limits, spent, want) in cases {
            assert_eq!(
                check(&limits, &PRICE, spent, 100, &ledger).await.unwrap(),
                want,
                "{limits:?}"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_checks_never_share_the_last_room() {
        let ledger = InMemoryLedger::default();
        let limits = Limits {
            scope: Some(PeriodLimit {
                key: "goal:cap".into(),
                max_usd_micros: 150,
            }),
            user: Some(PeriodLimit {
                key: "goal:cap".into(),
                max_usd_micros: 150,
            }),
            ..Limits::default()
        };
        let (a, b) = tokio::join!(
            admit(&limits, &PRICE, 0, 100, &ledger),
            admit(&limits, &PRICE, 0, 100, &ledger)
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(
            usize::from(a.is_ok()) + usize::from(b.is_ok()),
            1,
            "both runs took the last room: {a:?} {b:?}"
        );
        let held = if a.is_ok() { a } else { b }.unwrap();
        assert_eq!(
            check(&limits, &PRICE, 0, 100, &ledger).await.unwrap(),
            Some("scope"),
            "a third check passed while the first call was in flight"
        );
        record(
            &limits,
            &ledger,
            Usage {
                cost_usd_micros: 40,
                ..Usage::default()
            },
        )
        .await
        .unwrap();
        drop(held);
        assert_eq!(reserved(ledger_id(&ledger), "goal:cap"), 0);
        let next = admit(&limits, &PRICE, 0, 100, &ledger).await.unwrap();
        assert!(next.is_ok(), "the recorded cost left room: {next:?}");
    }

    #[tokio::test]
    async fn a_zero_estimate_releases_in_any_order() {
        let ledger = InMemoryLedger::default();
        let limits = Limits {
            scope: Some(PeriodLimit {
                key: "goal:free".into(),
                max_usd_micros: 1_000,
            }),
            ..Limits::default()
        };
        let id = ledger_id(&ledger);
        let free = admit(&limits, &Price::FREE, 0, 0, &ledger)
            .await
            .unwrap()
            .unwrap();
        let paid = admit(&limits, &PRICE, 0, 100, &ledger)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reserved(id, "goal:free"), 100);
        drop(paid);
        drop(free);
        assert_eq!(reserved(id, "goal:free"), 0);
        for first_out in [true, false] {
            let a = admit(&limits, &Price::FREE, 0, 0, &ledger)
                .await
                .unwrap()
                .unwrap();
            let b = admit(&limits, &Price::FREE, 0, 0, &ledger)
                .await
                .unwrap()
                .unwrap();
            if first_out {
                drop(a);
                drop(b);
            } else {
                drop(b);
                drop(a);
            }
            assert_eq!(reserved(id, "goal:free"), 0);
        }
    }

    #[tokio::test]
    async fn one_key_for_both_caps_is_charged_once() {
        let ledger = InMemoryLedger::default();
        let cap = Some(PeriodLimit {
            key: "goal:shared".into(),
            max_usd_micros: 1_000,
        });
        let limits = Limits {
            scope: cap.clone(),
            user: cap,
            ..Limits::default()
        };
        record(
            &limits,
            &ledger,
            Usage {
                cost_usd_micros: 40,
                ..Usage::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(ledger.usage("goal:shared").cost_usd_micros, 40);
    }

    #[test]
    fn persona_budget_only_tightens() {
        let b = Budget {
            call_usd_micros: Some(10),
            run_usd_micros: None,
        };
        let host = Limits {
            call: Some(20),
            run: Some(30),
            ..Limits::default()
        };
        assert_eq!(
            host.clone().with_budget(&b),
            Limits {
                call: Some(10),
                run: Some(30),
                ..Limits::default()
            }
        );
        let tight = Limits {
            call: Some(5),
            ..Limits::default()
        };
        assert_eq!(tight.with_budget(&b).call, Some(5));
        assert_eq!(Limits::default().with_budget(&b).call, Some(10));
    }

    #[tokio::test]
    async fn unverified_price_pauses_only_with_limits() {
        let ledger = InMemoryLedger::default();
        let unverified = Price {
            verified: false,
            ..Price::FREE
        };
        assert_eq!(
            check(&Limits::default(), &unverified, 0, 0, &ledger)
                .await
                .unwrap(),
            None
        );
        let limits = Limits {
            run: Some(1),
            ..Limits::default()
        };
        assert_eq!(
            check(&limits, &unverified, 0, 0, &ledger).await.unwrap(),
            Some("unverified_price")
        );
        assert_eq!(
            check(&limits, &Price::FREE, 0, 0, &ledger).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn ledger_sums_per_key() {
        let ledger = InMemoryLedger::default();
        let limits = Limits {
            scope: Some(PeriodLimit {
                key: "goal:1".into(),
                max_usd_micros: 10,
            }),
            user: Some(PeriodLimit {
                key: "user:1".into(),
                max_usd_micros: 10,
            }),
            ..Limits::default()
        };
        let u = Usage {
            input_tokens: 3,
            output_tokens: 4,
            cost_usd_micros: 7,
            ..Default::default()
        };
        record(&limits, &ledger, u).await.unwrap();
        record(&limits, &ledger, u).await.unwrap();
        record(&Limits::default(), &ledger, u).await.unwrap();
        assert_eq!(ledger.usage("goal:1"), u + u);
        assert_eq!(ledger.period_total("user:1").await.unwrap(), 14);
        assert_eq!(ledger.usage("other"), Usage::default());
    }

    #[test]
    fn a_split_hold_frees_each_slot_once_wherever_it_ends() {
        let limits = Limits {
            scope: Some(PeriodLimit {
                key: "split:scope".into(),
                max_usd_micros: 100,
            }),
            user: Some(PeriodLimit {
                key: "split:user".into(),
                max_usd_micros: 100,
            }),
            ..Limits::default()
        };
        let id = 0x5911_7001;
        let mut r = reserve(&limits, id, 7);
        assert_eq!(reserved(id, "split:scope"), 7);
        assert_eq!(reserved(id, "split:user"), 7);
        let part = r.split_off(&["split:user".into()]).unwrap();
        assert!(r.split_off(&["split:user".into()]).is_none());
        drop(r);
        assert_eq!(reserved(id, "split:scope"), 0);
        assert_eq!(reserved(id, "split:user"), 7, "the split part still holds");
        let room = Arc::new(HandedRoom::new(vec![part]));
        let copy = room.clone();
        let taken = copy.take();
        assert!(room.take().is_empty(), "a hold was taken twice");
        drop((room, copy));
        assert_eq!(
            reserved(id, "split:user"),
            7,
            "the taker's hold was freed early"
        );
        drop(taken);
        assert_eq!(reserved(id, "split:user"), 0);
        let mut r = reserve(&limits, id, 5);
        let part = r.split_off(&["split:scope".into()]).unwrap();
        drop(Arc::new(HandedRoom::new(vec![part])));
        assert_eq!(
            reserved(id, "split:scope"),
            0,
            "a dropped hand-over leaked its room"
        );
        assert_eq!(reserved(id, "split:user"), 5);
        drop(r);
        assert_eq!(reserved(id, "split:user"), 0);
    }
}
