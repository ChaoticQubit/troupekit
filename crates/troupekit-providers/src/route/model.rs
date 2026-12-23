use super::RouteError;
use super::decide::{BoundTarget, RoutePlan, decide};
use super::policy::{NetworkMode, RoutePolicy};
use super::signals::{DeviceState, NetworkProbe, PassiveProbe, RouteTags, Signals};
use crate::catalog::Price;
use crate::model::{FailedCall, Model, RESEND_NOTE_BYTES};
use crate::request::{CompletionRequest, CompletionResponse, Delta};
use async_trait::async_trait;
use std::collections::{BTreeSet, HashMap};
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use troupekit_core::clock::{Clock, SystemClock};
use troupekit_core::error::{CoreError, ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::{Hold, UsageLedger, check_record_op, next_ledger_id};
use troupekit_trace::{Level, Span, Trace, trace, trace_span};

const DAY_MS: i64 = 86_400_000;

/// The router's own spend per key for the current day, used when no
/// ledger is given. A total above `i64::MAX` is refused, never clamped.
struct DayLedger {
    totals: Mutex<HashMap<String, u64>>,
    id: u64,
}

impl Default for DayLedger {
    fn default() -> Self {
        DayLedger {
            totals: Mutex::default(),
            id: next_ledger_id(),
        }
    }
}

#[async_trait]
impl UsageLedger for DayLedger {
    fn instance_id(&self) -> Option<u64> {
        Some(self.id)
    }

    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        let totals = self.totals.lock().unwrap_or_else(|p| p.into_inner());
        Ok(totals.get(key).copied().unwrap_or(0))
    }

    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        let mut totals = self.totals.lock().unwrap_or_else(|p| p.into_inner());
        let total = totals.get(key).copied().unwrap_or(0);
        let sum = total
            .checked_add(usage.cost_usd_micros)
            .filter(|sum| i64::try_from(*sum).is_ok())
            .ok_or_else(|| CoreError::Store("cost_usd_micros total would overflow".into()))?;
        totals.insert(key.to_owned(), sum);
        Ok(())
    }
}

struct Bound {
    target: BoundTarget,
    model: Arc<dyn Model>,
    price: Price,
}

struct Shared {
    policy: RoutePolicy,
    bound: Vec<Bound>,
    targets: Vec<BoundTarget>,
    app_probe: Option<Arc<dyn NetworkProbe>>,
    passive: PassiveProbe,
    device: Option<DeviceState>,
    ledger: Arc<dyn UsageLedger>,
    /// Whether the route has asked the ledger for its key without a cap, and
    /// no refusal of the key or of a write has followed.
    key_asked: AtomicBool,
    pool: Arc<Pool>,
    clock: Arc<dyn Clock>,
}

/// What every route on one ledger shares in this process: spend parked and
/// not yet written, the in-flight reservations of a ledger without holds
/// per day key, and the locks that order admissions and writes. One ledger
/// is one pool, so routes with one policy name admit against one cap. The
/// pool owns its ledger, so a live pool always implies a live ledger and
/// the ledger's address cannot be reused while the pool is reachable.
struct Pool {
    ledger: Arc<dyn UsageLedger>,
    unrecorded: Mutex<Parked>,
    reserved: Mutex<HashMap<String, u64>>,
    admit: tokio::sync::Mutex<()>,
    ledger_io: Arc<tokio::sync::Mutex<()>>,
    drain_waiting: AtomicBool,
}

/// The table identity of a ledger: its own `instance_id`, or its address
/// when it has none. The two never share a space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum LedgerKey {
    Instance(u64),
    Addr(usize),
}

static POOLS: Mutex<Option<HashMap<LedgerKey, std::sync::Weak<Pool>>>> = Mutex::new(None);

/// Returns the pool of `ledger`, shared by every route built on it. A pool
/// keeps its ledger alive, so an address is never reused under a live pool;
/// dead entries are dropped. A found pool must hold the same ledger.
fn pool_of(ledger: &Arc<dyn UsageLedger>) -> Arc<Pool> {
    let key = match ledger.instance_id() {
        Some(n) => LedgerKey::Instance(n),
        None => LedgerKey::Addr(Arc::as_ptr(ledger).cast::<()>() as usize),
    };
    let mut pools = POOLS.lock().unwrap_or_else(|p| p.into_inner());
    let pools = pools.get_or_insert_with(HashMap::new);
    pools.retain(|_, pool| pool.strong_count() > 0);
    if let Some(pool) = pools.get(&key).and_then(std::sync::Weak::upgrade) {
        assert!(
            matches!(key, LedgerKey::Instance(_)) || Arc::ptr_eq(&pool.ledger, ledger),
            "a pool found by address holds that ledger"
        );
        return pool;
    }
    let pool = Arc::new(Pool {
        ledger: ledger.clone(),
        unrecorded: Mutex::default(),
        reserved: Mutex::default(),
        admit: tokio::sync::Mutex::default(),
        ledger_io: Arc::default(),
        drain_waiting: AtomicBool::default(),
    });
    pools.insert(key, Arc::downgrade(&pool));
    pool
}

/// Loose spend set aside to be written with `record_once` under `op`.
/// Neither part changes while the batch waits, so a repeat of a write
/// that landed adds nothing.
#[derive(Clone, Debug, PartialEq)]
struct Batch {
    op: String,
    usage: Usage,
}

/// Spend parked and not yet written. `loose` sums per day key the spend
/// of calls the ledger keeps no hold for; `batches` keeps per day key the
/// loose sum a write was started for, until it succeeds; `held`
/// keeps each held call's spend with its hold id and the day key the hold
/// was taken under, written with `record_held`, so a write retried after
/// it landed records nothing.
#[derive(Debug, Default)]
struct Parked {
    loose: HashMap<String, Usage>,
    batches: HashMap<String, Batch>,
    held: Vec<(u64, String, Usage)>,
}

impl Parked {
    /// Sums the spend parked under `key`: loose, set aside and held.
    fn usage(&self, key: &str) -> Usage {
        let held = self.held.iter().filter(|(_, k, _)| k == key);
        let loose = self.loose.get(key).copied().unwrap_or_default();
        let batch = self.batches.get(key).map(|b| b.usage).unwrap_or_default();
        held.fold(loose + batch, |sum, (_, _, u)| sum + *u)
    }

    /// Reports whether nothing is parked: every part is empty.
    fn is_empty(&self) -> bool {
        self.loose.is_empty() && self.batches.is_empty() && self.held.is_empty()
    }

    /// Returns the batch of `key` to write: the one still waiting, else its
    /// loose sum set aside under a new op, else `None`.
    fn next_batch(&mut self, key: &str) -> Option<Batch> {
        if let Some(waiting) = self.batches.get(key) {
            return Some(waiting.clone());
        }
        let op = format!("route:{}", RunId::new());
        assert!(
            check_record_op(&op).is_ok(),
            "a route op fits a record-once op"
        );
        let usage = self.loose.remove(key)?;
        let batch = Batch { op, usage };
        self.batches.insert(key.to_owned(), batch.clone());
        Some(batch)
    }

    /// Ends the batch of `key` after `sent` was written. Panics unless the
    /// waiting batch is still `sent`.
    fn written(&mut self, key: &str, sent: &Batch) {
        let waited = self.batches.remove(key);
        assert_eq!(
            waited.as_ref(),
            Some(sent),
            "a batch keeps its amount and op while it waits"
        );
    }

    /// Asserts each held entry is the one entry of its hold id and carries
    /// spend above zero, as `charge` parks it. Output: none.
    fn check(&self) {
        for (at, (id, _, usage)) in self.held.iter().enumerate() {
            assert!(
                usage.cost_usd_micros > 0,
                "only spend above zero parks held"
            );
            assert!(
                self.held[..at].iter().all(|(other, _, _)| other != id),
                "a hold id is parked once"
            );
        }
    }
}

/// Worst-case spend of one in-flight remote call, held against the daily
/// cap from dispatch until its reply is charged, so concurrent requests
/// see it. `amount` is held in this process; `ledger_hold` names a hold
/// in a ledger that keeps holds, which every process sharing the ledger
/// sees, and the day key it holds. Dropping it releases both. `scope` is
/// the trace scope of the call, kept for a release started by the drop.
struct Reservation<'a> {
    shared: &'a Shared,
    amount: u64,
    slot: String,
    ledger_hold: Option<(u64, String)>,
    scope: Option<troupekit_trace::Ctx>,
}

impl Reservation<'_> {
    /// Releases the ledger hold now, awaited. The id stays set until the
    /// ledger answers, so a caller cancelled during the release leaves
    /// `Drop` to release it. A failed release is traced and leaves the hold
    /// to expire, which only blocks spend.
    async fn release_ledger_hold(&mut self) {
        if let Some((id, _)) = self.ledger_hold {
            release_hold(self.shared.ledger.as_ref(), id).await;
            self.ledger_hold = None;
        }
        assert!(self.ledger_hold.is_none());
    }
}

/// Ends the store hold `id`, tracing a failure; the hold then expires in
/// the store, which refuses more than it must until then.
async fn release_hold(ledger: &dyn UsageLedger, id: u64) {
    if let Err(e) = ledger.release(id).await {
        trace!(
            level: Level::Error,
            Trace::Laws,
            "law.check",
            law = "route_hold_released",
            held = false,
            reason = e.code(),
        );
    }
}

impl Drop for Reservation<'_> {
    /// Releases the in-process amount, and a store hold that `charge` or
    /// `release` did not take, such as a cancelled call's: the release is
    /// spawned on the current runtime, best effort, and traced in the scope
    /// the reservation was made in. Without a runtime, or
    /// when that release fails, the store expires the hold.
    fn drop(&mut self) {
        if let Some((id, _)) = self.ledger_hold.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let ledger = Arc::clone(&self.shared.ledger);
            let scope = self.scope.take();
            runtime.spawn(async move {
                let release = release_hold(ledger.as_ref(), id);
                match scope {
                    Some(scope) => scope.in_scope(release).await,
                    None => release.await,
                }
            });
        }
        if self.amount == 0 {
            return;
        }
        let mut reserved = self
            .shared
            .pool
            .reserved
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let held = reserved.get_mut(&self.slot);
        assert!(
            held.as_ref().is_some_and(|held| **held >= self.amount),
            "a release never exceeds the reservations"
        );
        if let Some(held) = held {
            *held -= self.amount;
            if *held == 0 {
                reserved.remove(&self.slot);
            }
        }
    }
}

/// Builds a [`RoutedModel`]: bind every policy target to a model, on the
/// device or remote, then [`build`](RoutedModelBuilder::build).
///
/// Defaults: a passive network probe, no device state, an in-memory spend
/// ledger per UTC day, the wall clock.
pub struct RoutedModelBuilder {
    policy: RoutePolicy,
    bound: Vec<Bound>,
    app_probe: Option<Arc<dyn NetworkProbe>>,
    device: Option<DeviceState>,
    ledger: Option<Arc<dyn UsageLedger>>,
    clock: Arc<dyn Clock>,
}

impl RoutedModelBuilder {
    /// Binds target `id` to `model`, declared as running on the device.
    ///
    /// `price` prices its replies for views and the spend ledger. A model
    /// metered at another price never bills below it. Private and offline
    /// requests may reach it.
    pub fn on_device(mut self, id: &str, model: Arc<dyn Model>, price: Price) -> Self {
        self.bound.push(Bound {
            target: BoundTarget::on_device(id),
            model,
            price,
        });
        self
    }

    /// Binds target `id` to `model`, declared as remote.
    ///
    /// Its spend counts against the daily cap. `price` bills each reply; a
    /// model metered at another price never bills below it. Private and
    /// offline requests never reach it.
    pub fn remote(mut self, id: &str, model: Arc<dyn Model>, price: Price) -> Self {
        self.bound.push(Bound {
            target: BoundTarget::remote(id),
            model,
            price,
        });
        self
    }

    /// Reads the network state from `probe`, for example the app's
    /// [`NetworkState`](crate::route::NetworkState).
    ///
    /// When it reports unknown, the passive probe decides. Ignored when the
    /// policy pins `[network] mode`.
    pub fn network(mut self, probe: Arc<dyn NetworkProbe>) -> Self {
        self.app_probe = Some(probe);
        self
    }

    /// Reads battery and thermal state from `device` at each call.
    ///
    /// Without it both are unknown and their rules are skipped. Keep a
    /// clone to update it.
    pub fn device(mut self, device: DeviceState) -> Self {
        self.device = Some(device);
        self
    }

    /// Keeps remote spend in `ledger`, one key per policy and UTC day.
    ///
    /// Default: in memory, one ledger per built model, lost on restart. A
    /// failed read counts as the cap reached. A failed write is kept in
    /// memory and retried at the next remote call or spend read on the same
    /// ledger, not by a timer; it is lost when the last model on that ledger
    /// is dropped. The keys start with `route/`, which a tenant ledger that
    /// admits only `<tenant>:` keys refuses: no remote call is then sent.
    ///
    /// The cap counts the models of one policy name. It stops new remote
    /// calls once the spend and holds it sees reach it, so the last call
    /// started can pass it. The running calls of a model without a cap are
    /// never seen, on any ledger.
    ///
    /// Models built on clones of one `Arc` in this process share unwritten
    /// spend and the capped calls in flight. So do tenant ledgers over one
    /// `InMemoryLedger`. These do not: clones of a store, two stores opened
    /// on one database, tenant ledgers over a store that keeps holds, and
    /// other processes. They see written spend and, when the store keeps
    /// holds, each capped call at its worst-case cost until that call is
    /// written or its hold expires, one hour by default. They never see the
    /// unwritten spend of a model without a cap, which has no upper bound: a
    /// capped model can spend its whole cap on top of it. An in-memory ledger
    /// shares nothing with another process, so each process has the whole
    /// cap to itself.
    ///
    /// A call that outlives its store hold is not counted while it runs, on
    /// one `Arc` either, so up to one more cap can be spent per hold time.
    /// Set the store's `hold_ms` above the longest call.
    ///
    /// To keep one cap, set it on every model of the policy name and build
    /// them on clones of one `Arc`, not on clones of the store. Between
    /// processes, use a store that keeps holds and set the cap in each.
    pub fn ledger(mut self, ledger: Arc<dyn UsageLedger>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// Reads time from `clock` for the UTC day and the passive probe.
    ///
    /// Default: the wall clock. Tests inject a `FixedClock`.
    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Checks the bindings and builds the routed model.
    ///
    /// # Errors
    ///
    /// Returns [`RouteError::Bind`] for an id the policy does not name, an
    /// id bound twice, a policy target left unbound, or a price that breaks
    /// [`Price::check_order`].
    pub fn build(self) -> Result<RoutedModel, RouteError> {
        let bind_error = |target: &str, message: &str| RouteError::Bind {
            target: target.to_owned(),
            message: message.to_owned(),
        };
        for (at, b) in self.bound.iter().enumerate() {
            if self.policy.target(b.target.id()).is_none() {
                return Err(bind_error(b.target.id(), "the policy names no such target"));
            }
            if self.bound[..at]
                .iter()
                .any(|o| o.target.id() == b.target.id())
            {
                return Err(bind_error(b.target.id(), "bound twice"));
            }
            if let Err(problem) = b.price.check_order() {
                return Err(bind_error(b.target.id(), &problem.to_string()));
            }
        }
        for t in self.policy.targets() {
            if !self.bound.iter().any(|b| b.target.id() == t.id()) {
                return Err(bind_error(t.id(), "the policy target is not bound"));
            }
        }
        assert_eq!(
            self.bound.len(),
            self.policy.targets().len(),
            "one binding per target"
        );
        let passive = PassiveProbe::new(self.policy.network()).with_clock(self.clock.clone());
        let id = format!("route/{}", self.policy.name());
        let ledger = self
            .ledger
            .unwrap_or_else(|| Arc::new(DayLedger::default()));
        let shared = Shared {
            targets: self.bound.iter().map(|b| b.target.clone()).collect(),
            policy: self.policy,
            bound: self.bound,
            app_probe: self.app_probe,
            passive,
            device: self.device,
            pool: pool_of(&ledger),
            ledger,
            key_asked: AtomicBool::new(false),
            clock: self.clock,
        };
        Ok(RoutedModel {
            shared: Arc::new(shared),
            tags: RouteTags::default(),
            id,
        })
    }
}

/// A [`Model`] that routes each request by a [`RoutePolicy`].
///
/// It plans the eligible targets with [`decide`](crate::route::decide) and
/// tries them in order. A private request never reaches a remote target,
/// even when every local one fails. A plain `complete` or `stream` returns
/// the reply's own usage, priced at its target; `complete_billed` and the
/// ledger keep the sum with every failed try and target before it, and
/// `complete_split` returns both. With `[fallback] on_error`,
/// `extra_calls` counts a call to every reachable target, each with its own
/// extra calls, when any reachable target is priced, prices its own replies
/// or can fail with billable usage, so a run reserves every target a
/// failure can move the call to, free local ones included: their reply's
/// usage joins the spend of the failed tries before it.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use troupekit_providers::route::{RoutePolicy, RouteTags, RoutedModel};
/// use troupekit_providers::{Model, Price};
///
/// fn route(
///     local: Arc<dyn Model>,
///     cloud: Arc<dyn Model>,
///     cloud_price: Price,
/// ) -> Result<RoutedModel, Box<dyn std::error::Error>> {
///     let text = "name = \"office\"\n[[target]]\nid = \"local\"\n[[target]]\nid = \"cloud\"\n[budget]\ncloud_usd_per_day = 1.0\n";
///     let policy = RoutePolicy::parse("route.toml", text)?;
///     let model = RoutedModel::builder(policy)
///         .on_device("local", local, Price::FREE)
///         .remote("cloud", cloud, cloud_price)
///         .build()?;
///     Ok(model.view(RouteTags::default().with_private(true)))
/// }
/// ```
#[derive(Clone)]
pub struct RoutedModel {
    shared: Arc<Shared>,
    tags: RouteTags,
    id: String,
}

fn estimate_prompt_tokens(req: &CompletionRequest) -> u64 {
    let bytes = req.system.as_ref().map_or(0, String::len)
        + serde_json::to_string(&req.messages).map_or(0, |s| s.len())
        + serde_json::to_string(&req.tools).map_or(0, |s| s.len());
    u64::try_from(bytes.div_ceil(4)).unwrap_or(u64::MAX)
}

/// Usage of one call with `req` that makes `extra` more provider calls:
/// `max_input_tokens` in for the first, and for each extra one the same
/// input plus the previous reply (`max_tokens`) and `RESEND_NOTE_BYTES` of
/// note, one token per note byte. The input and output tokens are summed,
/// so its cost never prices fewer calls or a smaller prompt.
fn worst_usage(req: &CompletionRequest, extra: u32) -> Usage {
    let prompt = req.max_input_tokens();
    let reply = u64::from(req.max_tokens);
    let note = u64::try_from(RESEND_NOTE_BYTES).expect("note bytes fit in u64");
    let calls = u64::from(extra).saturating_add(1);
    let resent = prompt.saturating_add(reply).saturating_add(note);
    let usage = Usage {
        input_tokens: prompt.saturating_add(resent.saturating_mul(u64::from(extra))),
        output_tokens: reply.saturating_mul(calls),
        cost_usd_micros: 0,
        ..Default::default()
    };
    assert!(usage.input_tokens >= prompt && usage.output_tokens >= reply);
    usage
}

impl RoutedModel {
    /// Starts a builder for `policy`.
    ///
    /// Every policy target must be bound with
    /// [`on_device`](RoutedModelBuilder::on_device) or
    /// [`remote`](RoutedModelBuilder::remote) before
    /// [`build`](RoutedModelBuilder::build).
    pub fn builder(policy: RoutePolicy) -> RoutedModelBuilder {
        RoutedModelBuilder {
            policy,
            bound: Vec::new(),
            app_probe: None,
            device: None,
            ledger: None,
            clock: Arc::new(SystemClock),
        }
    }

    /// Returns the policy this model routes by.
    ///
    /// Never changes after `build`. Shared by every view.
    pub fn policy(&self) -> &RoutePolicy {
        &self.shared.policy
    }

    /// Returns a view of this model with `tags` added: a cheap clone that
    /// shares targets, probe and ledger.
    ///
    /// `private` is sticky, so a view of a private view stays private; a
    /// missing tier keeps the current one.
    pub fn view(&self, tags: RouteTags) -> RoutedModel {
        let private = self.tags.private || tags.private;
        let tier = tags.tier.or_else(|| self.tags.tier.clone());
        let mut id = format!("route/{}", self.shared.policy.name());
        if private {
            id.push_str(":private");
        }
        if let Some(t) = &tier {
            id.push(':');
            id.push_str(t);
        }
        let tags = RouteTags { private, tier };
        assert!(
            !self.tags.private || tags.private,
            "a view never clears private"
        );
        RoutedModel {
            shared: self.shared.clone(),
            tags,
            id,
        }
    }

    /// Lists the views to register under `prefix`: `prefix`,
    /// `prefix:private` and `prefix:<tier>` per policy tier.
    ///
    /// Each comes with the highest price among the targets it can reach,
    /// so budgets stay safe.
    pub fn views(&self, prefix: &str) -> Vec<(String, Arc<dyn Model>, Price)> {
        let base = self.view(RouteTags::default());
        let mut tagged = vec![
            (String::new(), base.clone()),
            (
                ":private".to_owned(),
                base.view(RouteTags::default().with_private(true)),
            ),
        ];
        for tier in self.shared.policy.tiers() {
            let view = base.view(RouteTags::default().with_tier(tier.clone()));
            tagged.push((format!(":{tier}"), view));
        }
        let out: Vec<(String, Arc<dyn Model>, Price)> = tagged
            .into_iter()
            .map(|(suffix, view)| {
                let name = format!("{prefix}{suffix}");
                let price = view.price();
                let view = RoutedModel {
                    id: name.clone(),
                    ..view
                };
                (name, Arc::new(view) as Arc<dyn Model>, price)
            })
            .collect();
        assert_eq!(
            out.len(),
            2 + self.shared.policy.tiers().len(),
            "one view per name"
        );
        out
    }

    /// Returns the highest price among the targets this view can reach, per
    /// rate, cache writes and long-context tiers included:
    /// on-device only when private, only targets serving the tier when one
    /// is set.
    ///
    /// Budgets charge it, so they never under-count.
    pub fn price(&self) -> Price {
        Price::ceiling(self.reachable().map(|b| b.price))
    }

    /// The bound targets this view can plan: on-device only when private,
    /// only targets serving the tier when one is set, as `decide` drops
    /// the rest. The targets come in binding order.
    fn reachable(&self) -> impl Iterator<Item = &Bound> {
        let shared = &self.shared;
        shared.bound.iter().filter(move |b| {
            let serves = self.tags.tier.as_ref().is_none_or(|tier| {
                shared
                    .policy
                    .target(b.target.id())
                    .is_some_and(|t| t.tiers().contains(tier))
            });
            serves && (!self.tags.private || b.target.is_on_device())
        })
    }

    fn day_key(&self) -> String {
        let day = self.shared.clock.now_ms().div_euclid(DAY_MS);
        format!("route/{}/remote/{day}", self.shared.policy.name())
    }

    /// Reads today's remote spend: the ledger total plus spend parked for
    /// today. Both are read under the ledger lock every write holds, so an
    /// amount is counted parked or written, once. Returns the total, or
    /// the error of the ledger read.
    async fn spent_today(&self) -> Result<u64, CoreError> {
        let (spent, key, _io) = self.ledger_today().await;
        spent.map(|s| s.saturating_add(self.unrecorded(&key).cost_usd_micros))
    }

    /// Reads today's ledger total, after starting a write of parked spend,
    /// and keeps the ledger lock so no write moves parked spend into the
    /// ledger before the caller reads it. When the UTC day changes during
    /// the read the new day is read, so yesterday's spend never routes
    /// today. Returns the total or the read's error, the day key and the
    /// lock.
    async fn ledger_today(
        &self,
    ) -> (
        Result<u64, CoreError>,
        String,
        tokio::sync::OwnedMutexGuard<()>,
    ) {
        let parked = !self
            .shared
            .pool
            .unrecorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty();
        if parked {
            self.flush().await;
        }
        let io = Arc::clone(&self.shared.pool.ledger_io).lock_owned().await;
        let ledger = &self.shared.ledger;
        let key = self.day_key();
        let spent = ledger.period_total(&key).await;
        let now = self.day_key();
        if now == key {
            return (spent, key, io);
        }
        let spent = ledger.period_total(&now).await;
        (spent, now, io)
    }

    fn unrecorded(&self, key: &str) -> Usage {
        let owed = self
            .shared
            .pool
            .unrecorded
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        owed.usage(key)
    }

    /// Parks `usage` before any await, so a cancelled call never drops it:
    /// spend above zero with `held`'s ledger hold under the hold's day key,
    /// else under the day key `held` was admitted and reserved under, or
    /// today's key when it holds none.
    /// Then writes it in its own task under the admission lock; a cost-0
    /// charge releases its hold, unless that id is parked, whose write ends it.
    async fn charge(&self, usage: Usage, mut held: Reservation<'_>) {
        let hold = held.ledger_hold.take();
        let cost = usage.cost_usd_micros;
        let free = {
            let mut owed = self
                .shared
                .pool
                .unrecorded
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let parked = hold
                .as_ref()
                .is_some_and(|(id, _)| owed.held.iter().any(|(at, _, _)| at == id));
            match &hold {
                Some((id, key)) if cost > 0 && !parked => {
                    owed.held.push((*id, key.clone(), usage));
                }
                _ => {
                    let key = match held.slot.as_str() {
                        "" => self.day_key(),
                        admitted => admitted.to_string(),
                    };
                    *owed.loose.entry(key).or_default() += usage;
                }
            }
            owed.check();
            cost == 0 && !parked
        };
        let _admit = self.shared.pool.admit.lock().await;
        let Some((id, _)) = hold else {
            self.flush().await;
            drop(held);
            return;
        };
        let shared = Arc::clone(&self.shared);
        let scope = troupekit_trace::current();
        let write = tokio::spawn(async move {
            let settle = async move {
                let io = Arc::clone(&shared.pool.ledger_io).lock_owned().await;
                write_parked(&shared).await;
                drop(io);
                if free {
                    release_hold(shared.ledger.as_ref(), id).await;
                }
            };
            match scope {
                Some(scope) => scope.in_scope(settle).await,
                None => settle.await,
            }
        });
        drop(held);
        if let Err(e) = write.await
            && e.is_panic()
        {
            std::panic::resume_unwind(e.into_panic());
        }
    }

    /// Writes every parked total to the ledger under the ledger lock. The
    /// writes run in their own task, so a cancelled caller never leaves a
    /// written amount parked to be written again. While a write or a read
    /// holds the lock it returns at once and leaves one task waiting for
    /// the lock to write, so parked spend never waits for another request.
    async fn flush(&self) {
        let lock = Arc::clone(&self.shared.pool.ledger_io);
        let held = lock.clone().try_lock_owned().ok();
        let waits = held.is_none();
        if waits && self.shared.pool.drain_waiting.swap(true, Ordering::SeqCst) {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let scope = troupekit_trace::current();
        let write = tokio::spawn(async move {
            let busy = match held {
                Some(busy) => busy,
                None => {
                    let busy = lock.lock_owned().await;
                    shared.pool.drain_waiting.store(false, Ordering::SeqCst);
                    busy
                }
            };
            let parked = write_parked(&shared);
            match scope {
                Some(scope) => scope.in_scope(parked).await,
                None => parked.await,
            }
            drop(busy);
        });
        if waits {
            return;
        }
        if let Err(e) = write.await
            && e.is_panic()
        {
            std::panic::resume_unwind(e.into_panic());
        }
    }
}

/// A copy of the parked spend, taken under the lock so `write_parked`
/// writes without it: each day key with loose or set-aside spend, then each
/// held call's hold id, hold key and spend.
type ParkedSnapshot = (BTreeSet<String>, Vec<(u64, String, Usage)>);

/// The parked writes that failed in one pass of `write_parked`: their
/// number, the spend they hold and the reason of the first.
#[derive(Default)]
struct Unwritten {
    failed: u64,
    owed_usd_micros: u64,
    reason: Option<&'static str>,
}

impl Unwritten {
    /// Counts one failed write of `usage`, which stays parked.
    fn add(&mut self, usage: Usage, error: &CoreError) {
        self.failed += 1;
        self.owed_usd_micros = self.owed_usd_micros.saturating_add(usage.cost_usd_micros);
        self.reason.get_or_insert(error.code());
    }

    /// Traces the pass, when a write of it failed:
    /// `law.check route_spend_recorded held=false`.
    fn trace(self) {
        let Some(reason) = self.reason else { return };
        trace!(
            level: Level::Error,
            Trace::Laws,
            "law.check",
            law = "route_spend_recorded",
            held = false,
            failed = self.failed,
            owed_usd_micros = self.owed_usd_micros,
            reason = reason,
        );
    }
}

/// Makes the route ask for its key before its next remote call without a
/// cap, when the ledger refused a write of its spend.
fn ask_again_if_refused(shared: &Shared, error: &CoreError) {
    if matches!(error, CoreError::InvalidMessage(_)) {
        shared.key_asked.store(false, Ordering::Relaxed);
    }
}

/// Writes every parked amount in `shared` to its ledger, under the ledger
/// lock. An amount leaves only after its write succeeds; a failed write
/// stays parked for the next read or charge, and a pass with failures is
/// traced once. Held spend is
/// written with `record_held` under its hold's key, at most once, then its
/// hold is released; loose spend with `record_once` per key, a waiting
/// batch before what gathered behind it. Output: none.
async fn write_parked(shared: &Shared) {
    let (keys, held): ParkedSnapshot = {
        let owed = shared
            .pool
            .unrecorded
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let keys = owed.loose.keys().chain(owed.batches.keys()).cloned();
        (keys.collect(), owed.held.clone())
    };
    let mut unwritten = Unwritten::default();
    for (id, key, usage) in held {
        if let Err(e) = shared.ledger.record_held(&key, usage, id).await {
            ask_again_if_refused(shared, &e);
            unwritten.add(usage, &e);
            continue;
        }
        {
            let mut owed = shared
                .pool
                .unrecorded
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let before = owed.held.len();
            owed.held.retain(|(at, _, _)| *at != id);
            assert_eq!(
                owed.held.len() + 1,
                before,
                "only the write under the ledger lock removes held spend"
            );
            owed.check();
        }
        release_hold(shared.ledger.as_ref(), id).await;
    }
    for key in keys {
        let waited = shared
            .pool
            .unrecorded
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .batches
            .contains_key(&key);
        if write_batch(shared, &key, &mut unwritten).await && waited {
            write_batch(shared, &key, &mut unwritten).await;
        }
    }
    unwritten.trace();
}

/// Writes the next batch of `key` under its op, under the ledger lock the
/// caller holds. A failed write leaves the batch waiting and is added to
/// `unwritten` with the loose spend behind it. Output: false when the write
/// failed.
async fn write_batch(shared: &Shared, key: &str, unwritten: &mut Unwritten) -> bool {
    let next = shared
        .pool
        .unrecorded
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .next_batch(key);
    let Some(batch) = next else { return true };
    let write = shared.ledger.record_once(key, batch.usage, &batch.op);
    if let Err(e) = write.await {
        let owed = shared
            .pool
            .unrecorded
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let behind = owed.loose.get(key).copied().unwrap_or_default();
        ask_again_if_refused(shared, &e);
        unwritten.add(batch.usage + behind, &e);
        return false;
    }
    shared
        .pool
        .unrecorded
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .written(key, &batch);
    true
}

/// Runs `work` until it ends or `limit` passes, and returns its result, or
/// `None` past `limit`. The timer starts only once `work` pends, so a read
/// that ends on its first poll needs no Tokio timers.
async fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    let mut work = pin!(work);
    if let Poll::Ready(done) = poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx))).await {
        return Some(done);
    }
    tokio::time::timeout(limit, work).await.ok()
}

impl RoutedModel {
    /// Whether the ledger refuses the route's key, asked before a remote call
    /// without a cap: once, then again only after a refusal of the key or of
    /// a write of the route's spend. A read that fails or takes longer than
    /// the ledger's admission timeout does not hold up the call.
    async fn key_refused(&self) -> bool {
        let shared = &self.shared;
        if shared.key_asked.load(Ordering::Relaxed) {
            return false;
        }
        let key = self.day_key();
        let read = shared.ledger.period_total(&key);
        let answer = within(shared.ledger.admission_timeout(), read).await;
        let refused = matches!(answer, Some(Err(CoreError::InvalidMessage(_))));
        if !refused {
            shared.key_asked.store(true, Ordering::Relaxed);
        }
        refused
    }

    /// Admits planned target `at`. Without a cap, a remote target is refused
    /// when the ledger refuses the route's key. Under a cap, a remote target is skipped
    /// when today's spend plus in-flight reservations reached it, and else
    /// reserves its worst-case cost: the token bound of the call and of each
    /// of the target's extra calls, plus the fee of every hosted web search
    /// the request allows on each of those calls. A ledger that keeps holds
    /// checks and holds that cost in one store step, with the limit set so
    /// the call starts while written, parked and held spend stay under the
    /// cap, so a request in another process on the store sees it; any other
    /// ledger reserves it in this process. A failed ledger hold refuses the
    /// target. The spend is read under the admission lock `charge` holds and
    /// the ledger lock, and parked spend is read after the reservations are
    /// locked: a charge parks before it releases its reservation, so a
    /// cancelled charge is seen as one or the other.
    /// Emits `route.fallback` after a failure.
    /// Returns the reservation to hold until the reply is charged, or the
    /// refusal: `over_cap` when today's spend reached the cap, `held_cap`
    /// when in-flight reservations fill the rest, `unread_cap` when the
    /// ledger read failed, `refused_key` when the ledger refuses the key.
    async fn starts(
        &self,
        at: usize,
        b: &Bound,
        req: &CompletionRequest,
        failed: Option<&(&BoundTarget, ProviderError)>,
    ) -> Result<Reservation<'_>, ProviderError> {
        assert!(
            at > 0 || failed.is_none(),
            "only a fallback follows a failure"
        );
        let shared = &self.shared;
        let mut amount = 0;
        let mut slot = String::new();
        let mut ledger_hold = None;
        let cap = shared.policy.budget().cloud_usd_micros_per_day();
        if cap.is_none() && !b.target.is_on_device() && self.key_refused().await {
            return Err(refused_key());
        }
        if let (false, Some(cap)) = (b.target.is_on_device(), cap) {
            let _admit = shared.pool.admit.lock().await;
            let (spent, key, _io) = self.ledger_today().await;
            let extra = b.model.extra_calls(req);
            let worst = worst_usage(req, extra);
            let written = match spent {
                Ok(written) => written,
                Err(CoreError::InvalidMessage(_)) => return Err(refused_key()),
                Err(_) => return Err(unread_cap()),
            };
            let parked = self.unrecorded(&key).cost_usd_micros;
            let spent = written.saturating_add(parked);
            if spent >= cap {
                return Err(over_cap());
            }
            let fees = req
                .max_web_searches()
                .saturating_mul(b.price.search_usd_micros)
                .saturating_mul(u64::from(extra).saturating_add(1));
            let worst = b
                .price
                .worst_case_cost_usd_micros(&worst)
                .saturating_add(fees)
                .min(cap);
            let local = shared
                .pool
                .reserved
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&key)
                .copied()
                .unwrap_or(0);
            if spent.saturating_add(local) >= cap {
                return Err(held_cap());
            }
            let parked = self.unrecorded(&key).cost_usd_micros;
            let room = cap
                .saturating_sub(parked)
                .saturating_add(worst)
                .saturating_sub(1);
            let held = match worst {
                0 => Hold::Unsupported,
                _ => shared
                    .ledger
                    .hold(&[(key.as_str(), room)], worst)
                    .await
                    .map_err(|_| unread_cap())?,
            };
            match held {
                Hold::Held(id) => ledger_hold = Some((id, key)),
                Hold::Crossed(_) => return Err(held_cap()),
                Hold::Unsupported if worst > 0 && shared.ledger.keeps_holds() => {
                    return Err(unread_cap());
                }
                Hold::Unsupported => {
                    let Ok(stored) = shared.ledger.held(&key).await else {
                        return Err(unread_cap());
                    };
                    let mut table = shared
                        .pool
                        .reserved
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let reserved = table.get(&key).copied().unwrap_or(0);
                    let spent = written.saturating_add(self.unrecorded(&key).cost_usd_micros);
                    if spent >= cap {
                        return Err(over_cap());
                    }
                    if spent.saturating_add(stored).saturating_add(reserved) >= cap {
                        return Err(held_cap());
                    }
                    amount = worst;
                    if amount > 0 {
                        table.insert(key.clone(), reserved.saturating_add(amount));
                    }
                    slot = key;
                }
            }
        }
        if let Some((from, err)) = failed {
            trace_fallback(from, err);
        }
        Ok(Reservation {
            shared,
            amount,
            slot,
            ledger_hold,
            scope: troupekit_trace::current(),
        })
    }

    fn online(&self) -> Option<bool> {
        let shared = &self.shared;
        match shared.policy.network().mode() {
            NetworkMode::Online => Some(true),
            NetworkMode::Offline => Some(false),
            _ => shared
                .app_probe
                .as_ref()
                .and_then(|p| p.online())
                .or_else(|| shared.passive.online()),
        }
    }

    async fn plan(
        &self,
        req: &CompletionRequest,
        stats: &mut RouteStats,
    ) -> Result<RoutePlan, ProviderError> {
        let shared = &self.shared;
        let spent = match shared.policy.budget().cloud_usd_micros_per_day() {
            Some(_) if !self.tags.private => Some(self.spent_today().await),
            _ => None,
        };
        stats.spent_read = spent.is_some();
        let unread = matches!(spent, Some(Err(_)));
        let refused = matches!(spent, Some(Err(CoreError::InvalidMessage(_))));
        let mut signals = Signals::default()
            .with_online(self.online())
            .with_cloud_spent_today_usd_micros(spent.map_or(0, |s| s.unwrap_or(u64::MAX)))
            .with_prompt_tokens(estimate_prompt_tokens(req))
            .with_max_tokens(u64::from(req.max_tokens));
        if let Some(device) = &shared.device {
            signals = signals
                .with_battery_percent(device.battery_percent())
                .with_thermal(device.thermal());
        }
        let plan = decide(&shared.policy, &shared.targets, &self.tags, &signals);
        let held = !self.tags.private || plan.targets().iter().all(BoundTarget::is_on_device);
        trace!(
            Trace::Laws,
            "law.check",
            law = "private_plan_has_only_on_device_targets",
            held = held,
            private = self.tags.private,
            targets = plan.targets().len(),
        );
        plan.assert_lawful(&self.tags);
        stats.planned(&plan, signals);
        if plan.is_empty() {
            if refused && plan.over_budget() {
                return Err(refused_key());
            }
            let message = format!("no route: {}", plan.reason());
            let kind = if plan.over_budget() && !unread {
                ProviderErrorKind::BadRequest
            } else {
                ProviderErrorKind::Network
            };
            return Err(ProviderError::new(kind, message));
        }
        Ok(plan)
    }

    fn decide_span(&self) -> Span {
        let mut span = trace_span!(
            Trace::Routing,
            "route.decide",
            model = self.id.as_str(),
            private = self.tags.private,
        );
        if let Some(tier) = &self.tags.tier {
            span.record("tier", tier.as_str());
        }
        span
    }

    async fn complete_routed(
        &self,
        req: &CompletionRequest,
        stats: &mut RouteStats,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let plan = self.plan(req, stats).await?;
        let fallback = self.shared.policy.fallback().on_error();
        let mut spent = Usage::default();
        let mut last = None;
        let mut refused = None;
        for (at, target) in plan.targets().iter().enumerate() {
            let b = self.bound(target);
            let held = match self.starts(at, b, req, last.as_ref()).await {
                Ok(held) => held,
                Err(refusal) => {
                    refused = Some(refusal);
                    continue;
                }
            };
            let result = b.model.complete_split(req).await;
            let result = self.settle(b, req, held, result).await;
            match result {
                Ok((reply, more)) => {
                    stats.chosen = Some(target.id().to_owned());
                    spent += more;
                    return Ok((reply, spent));
                }
                Err(failed) => {
                    spent += failed.usage;
                    if !fallback {
                        return Err(FailedCall {
                            error: failed.error,
                            usage: spent,
                        });
                    }
                    last = Some((target, failed.error));
                }
            }
        }
        let error = last
            .map(|(_, err)| err)
            .or(refused)
            .expect("a planned target either ran or was refused");
        Err(FailedCall {
            error,
            usage: spent,
        })
    }

    async fn stream_routed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
        stats: &mut RouteStats,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let plan = self.plan(req, stats).await?;
        let fallback = self.shared.policy.fallback().on_error();
        let mut spent = Usage::default();
        let mut last = None;
        let mut refused = None;
        for (at, target) in plan.targets().iter().enumerate() {
            let b = self.bound(target);
            let held = match self.starts(at, b, req, last.as_ref()).await {
                Ok(held) => held,
                Err(refusal) => {
                    refused = Some(refusal);
                    continue;
                }
            };
            let mut emitted = false;
            let result = b
                .model
                .stream_split(req, &mut |d: &Delta| {
                    emitted = true;
                    on_delta(d);
                })
                .await;
            let result = self.settle(b, req, held, result).await;
            match result {
                Ok((reply, more)) => {
                    stats.chosen = Some(target.id().to_owned());
                    spent += more;
                    return Ok((reply, spent));
                }
                Err(failed) => {
                    spent += failed.usage;
                    if emitted || !fallback {
                        return Err(FailedCall {
                            error: failed.error,
                            usage: spent,
                        });
                    }
                    last = Some((target, failed.error));
                }
            }
        }
        let error = last
            .map(|(_, err)| err)
            .or(refused)
            .expect("a planned target either ran or was refused");
        Err(FailedCall {
            error,
            usage: spent,
        })
    }

    fn bound(&self, target: &BoundTarget) -> &Bound {
        assert!(
            !self.tags.private || target.is_on_device(),
            "private request about to call a remote target"
        );
        let b = self
            .shared
            .bound
            .iter()
            .find(|b| b.target.id() == target.id());
        let b = b.expect("a planned target is bound");
        assert_eq!(
            b.target.is_on_device(),
            target.is_on_device(),
            "plan keeps locality"
        );
        b
    }

    /// Prices a reply, or a failed call to `req` (its usage plus the
    /// search allowance of `req`), at the target that served it, so the
    /// run bills that target and not the view's highest price, then
    /// charges remote spend and tells the probes. A
    /// target metered at its declared price keeps its cost, so a retried
    /// target is billed the sum of its tries at that price; any other
    /// target is never billed below its declared price. A failed call that
    /// carries usage also bills the fee of every hosted web search `req`
    /// allows. `held` is released with the charge. A reply comes with
    /// `spent`, its target's failed tries: the sum is priced and charged as
    /// one billed reply, then split back into the reply at its own usage and
    /// price and the rest as spent. Output: `result` with the cost set.
    async fn settle(
        &self,
        b: &Bound,
        req: &CompletionRequest,
        held: Reservation<'_>,
        result: Result<(CompletionResponse, Usage), FailedCall>,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let shared = &self.shared;
        let remote = !b.target.is_on_device();
        let metered = b.model.meter_price() == Some(b.price);
        let (mut own, spent) = match result {
            Ok(split) => split,
            Err(mut failed) => {
                if remote && failed.error.kind == ProviderErrorKind::Network {
                    shared.passive.record_remote(true);
                    if let Some(p) = &shared.app_probe {
                        p.record_remote(true);
                    }
                }
                if !metered {
                    let cost = b.price.failure_cost_usd_micros(req, &failed.usage);
                    failed.usage.cost_usd_micros = failed.usage.cost_usd_micros.max(cost);
                    assert!(
                        failed.usage.cost_usd_micros >= cost,
                        "never bill a failed call below the target's price"
                    );
                }
                if remote && failed.usage != Usage::default() {
                    self.charge(failed.usage, held).await;
                } else {
                    let mut held = held;
                    held.release_ledger_hold().await;
                }
                return Err(failed);
            }
        };
        let mut billed = own.clone();
        billed.usage += spent;
        if !metered {
            let cost = b.price.reply_cost_usd_micros(&billed);
            billed.usage.cost_usd_micros = billed.usage.cost_usd_micros.max(cost);
            assert!(
                billed.usage.cost_usd_micros >= cost,
                "never bill below the target's price"
            );
            let cost = b.price.reply_cost_usd_micros(&own);
            own.usage.cost_usd_micros = own.usage.cost_usd_micros.max(cost);
            billed.usage.cost_usd_micros =
                billed.usage.cost_usd_micros.max(own.usage.cost_usd_micros);
        }
        if remote {
            shared.passive.record_remote(false);
            if let Some(p) = &shared.app_probe {
                p.record_remote(false);
            }
            self.charge(billed.usage, held).await;
        }
        assert!(
            billed.usage.cost_usd_micros >= own.usage.cost_usd_micros,
            "the billed sum is never below the reply's own cost"
        );
        let rest = billed.usage.cost_usd_micros - own.usage.cost_usd_micros;
        let spent = Usage {
            cost_usd_micros: rest,
            ..spent
        };
        Ok((own, spent))
    }
}

/// The refusal when today's remote spend has reached the daily cloud
/// budget. `BadRequest`, so no retry spends the run's retries on a cap
/// that holds until the next UTC day.
fn over_cap() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::BadRequest,
        "no route: budget, today's remote spend has reached cloud_usd_per_day",
    )
}

/// The refusal when today's remote spend could not be read. `Network`,
/// as before, so a run retries once the ledger answers.
fn unread_cap() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::Network,
        "no route: budget, today's remote spend could not be read",
    )
}

/// The refusal when the ledger refuses the route's key, so the call's
/// spend could not be recorded. `BadRequest`, since no retry makes the key
/// valid.
fn refused_key() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::BadRequest,
        "no route: budget, the ledger refuses the route's key, so its spend cannot be recorded",
    )
}

/// The refusal when only in-flight remote calls hold the rest of the
/// daily cloud budget. Their room can come back once they are billed, so
/// it is `RateLimited`, which a run retries, not `Network`, which would
/// mark the network as down.
fn held_cap() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::RateLimited,
        "no route: budget, in-flight remote calls hold the rest of cloud_usd_per_day",
    )
}

fn trace_fallback(target: &BoundTarget, err: &ProviderError) {
    trace!(
        level: Level::Warn,
        Trace::Routing,
        "route.fallback",
        from = target.id(),
        on_device = target.is_on_device(),
        reason = err.kind.code(),
        kind = format!("{:?}", err.kind),
    );
}

#[derive(Default)]
struct RouteStats {
    plan: String,
    reason: String,
    signals: Option<Signals>,
    spent_read: bool,
    chosen: Option<String>,
}

impl RouteStats {
    fn planned(&mut self, plan: &RoutePlan, signals: Signals) {
        let ids: Vec<&str> = plan.targets().iter().map(BoundTarget::id).collect();
        self.plan = ids.join(",");
        self.reason = plan.reason().to_owned();
        self.signals = Some(signals);
    }

    fn finish(&self, span: &mut Span, error: Option<&ProviderError>) {
        if !span.is_enabled() {
            return;
        }
        span.record("plan", self.plan.as_str());
        let chose_by = if error.is_some() {
            "plan_reason"
        } else {
            "reason"
        };
        span.record(chose_by, self.reason.as_str());
        if let Some(signals) = &self.signals {
            if let Some(online) = signals.online {
                span.record("online", online);
            }
            if let Some(battery) = signals.battery_percent {
                span.record("battery_percent", battery);
            }
            if let Some(thermal) = signals.thermal {
                span.record("thermal", format!("{thermal:?}").to_ascii_lowercase());
            }
            if self.spent_read {
                span.record(
                    "spent_today_usd_micros",
                    signals.cloud_spent_today_usd_micros,
                );
            }
            span.record("prompt_tokens", signals.prompt_tokens);
            span.record("max_tokens", signals.max_tokens);
        }
        if let Some(chosen) = &self.chosen {
            span.record("chosen", chosen.as_str());
        }
        if let Some(e) = error {
            span.fail("no route target answered");
            span.record("reason", e.kind.code());
            span.record("kind", format!("{:?}", e.kind));
        }
    }
}

#[async_trait]
impl Model for RoutedModel {
    fn id(&self) -> &str {
        &self.id
    }

    fn prices_replies(&self) -> bool {
        true
    }

    fn failures_carry_usage(&self) -> bool {
        self.reachable().any(|b| b.model.failures_carry_usage())
    }

    fn extra_calls(&self, req: &CompletionRequest) -> u32 {
        let extra = |b: &Bound| b.model.extra_calls(req);
        let most = self.reachable().map(extra).max().unwrap_or(0);
        if !self.shared.policy.fallback().on_error() {
            return most;
        }
        let bills = |b: &Bound| {
            b.price != Price::FREE || b.model.prices_replies() || b.model.failures_carry_usage()
        };
        let reaches_billing = self.reachable().any(bills);
        let calls = self
            .reachable()
            .filter(|b| reaches_billing || bills(b))
            .fold(0u32, |sum, b| {
                sum.saturating_add(extra(b).saturating_add(1))
            });
        calls.saturating_sub(1).max(most)
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.complete_split(req)
            .await
            .map(|(reply, _)| reply)
            .map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.stream_split(req, on_delta)
            .await
            .map(|(reply, _)| reply)
            .map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        req: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.complete_split(req).await.map(|(mut reply, spent)| {
            reply.usage += spent;
            reply
        })
    }

    async fn stream_billed(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.stream_split(req, on_delta)
            .await
            .map(|(mut reply, spent)| {
                reply.usage += spent;
                reply
            })
    }

    async fn complete_split(
        &self,
        req: &CompletionRequest,
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let mut span = self.decide_span();
        let mut stats = RouteStats::default();
        let result = span.instrument(self.complete_routed(req, &mut stats)).await;
        stats.finish(&mut span, result.as_ref().err().map(|f| &f.error));
        result
    }

    async fn stream_split(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<(CompletionResponse, Usage), FailedCall> {
        let mut span = self.decide_span();
        let mut stats = RouteStats::default();
        let result = span
            .instrument(self.stream_routed(req, on_delta, &mut stats))
            .await;
        stats.finish(&mut span, result.as_ref().err().map(|f| &f.error));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn day_ledger_refuses_a_total_above_i64_max() {
        let ledger = DayLedger::default();
        let most = u64::try_from(i64::MAX).unwrap();
        let spend = |cost_usd_micros| Usage {
            input_tokens: 0,
            output_tokens: 0,
            cost_usd_micros,
            ..Default::default()
        };
        ledger.record("day", spend(most)).await.unwrap();
        let refused = ledger.record("day", spend(1)).await;
        assert!(matches!(refused, Err(CoreError::Store(_))), "{refused:?}");
        assert_eq!(ledger.period_total("day").await.unwrap(), most);
    }

    #[test]
    fn each_day_ledger_has_its_own_id() {
        let (first, second) = (DayLedger::default(), DayLedger::default());
        assert!(first.instance_id().is_some());
        assert_ne!(first.instance_id(), second.instance_id());
    }

    #[test]
    fn a_pool_keeps_its_ledger_alive_and_is_found_for_that_ledger() {
        let ledger: Arc<dyn UsageLedger> = Arc::new(DayLedger::default());
        let weak = Arc::downgrade(&ledger);
        let pool = pool_of(&ledger);
        assert!(Arc::ptr_eq(&pool.ledger, &ledger));
        drop(ledger);
        let held = weak.upgrade().expect("the pool keeps its ledger alive");
        assert!(Arc::ptr_eq(&pool_of(&held), &pool));
        drop(held);
        drop(pool);
        assert!(weak.upgrade().is_none());
    }
}

#[cfg(test)]
mod once_tests;
