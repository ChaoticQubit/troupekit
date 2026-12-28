use crate::{Sharded, check_name};
use async_trait::async_trait;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use troupekit_core::error::CoreError;
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::{Hold, LedgerId, UsageLedger, next_ledger_id};

/// A boxed future that resolves to the ledger one job steps on.
pub type LedgerFuture =
    Pin<Box<dyn Future<Output = Result<Arc<dyn UsageLedger>, CoreError>> + Send>>;

type Scope = Arc<dyn Fn(&str) -> bool + Send + Sync>;
type Wrappers = Mutex<HashMap<(LedgerId, String), Weak<TenantLedger>>>;

/// A [`UsageLedger`] that serves only the keys one tenant owns.
///
/// A shared worker restores checkpoints that a tenant wrote itself, so the
/// money fields in them (stored limits, owed entries, hold ids) name
/// whatever the tenant chose. Give each job a `TenantLedger` and a key
/// outside its scope is refused before it reaches the shared ledger: no
/// read, record, hold or release of another tenant's key, and no hold of
/// another tenant ends. The refusal is [`CoreError::InvalidMessage`], not
/// [`CoreError::Store`], so a host that retries store errors fails the job
/// instead of retrying a key that no retry makes valid.
///
/// Every trait method is overridden. A hold ends only when every key still
/// on it is in scope, through [`UsageLedger::release_within`] on the inner
/// ledger, which must implement it (in-memory, SQLite and Postgres do).
/// Over an inner ledger that keeps holds
/// ([`keeps_holds`](UsageLedger::keeps_holds)), a wrapper has its own
/// `instance_id`, so no tenant shares a route's pool, locks or admission
/// turn with another. Over any other ledger the reservations are counted in
/// this process, so `instance_id` forwards the inner id and two wrappers
/// cannot pass a cap together. When the inner ledger then returns `None`,
/// work that can cost money under `Limits.scope` or `Limits.user` is refused,
/// as [`UsageLedger::instance_id`] says. A host's own scoping wrapper does the
/// same: it takes one id from [`next_ledger_id`] when it is built, forwards
/// `keeps_holds`, and returns its own id when that is true, else the inner id.
///
/// This keeps a tenant's ledger keys and holds out of other tenants' reach.
/// It does not bind a tenant that writes its own checkpoints to its own
/// period cap: a run's owed spend and hold ids live in its checkpoint, so a
/// tenant can zero or drop its own owed entries.
pub struct TenantLedger {
    inner: Arc<dyn UsageLedger>,
    scope: Scope,
    id: u64,
}

impl Clone for TenantLedger {
    /// Wraps the same ledger with the same scope under an id of its own, so
    /// over a ledger that keeps holds two clones share no admission turn and
    /// no route pool in this process.
    fn clone(&self) -> TenantLedger {
        TenantLedger {
            inner: Arc::clone(&self.inner),
            scope: Arc::clone(&self.scope),
            id: next_ledger_id(),
        }
    }
}

impl std::fmt::Debug for TenantLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantLedger").finish_non_exhaustive()
    }
}

impl TenantLedger {
    /// Wraps `inner` so that only keys for which `scope` returns true pass.
    /// `scope` must depend on the key alone.
    pub fn new(
        inner: Arc<dyn UsageLedger>,
        scope: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner,
            scope: Arc::new(scope),
            id: next_ledger_id(),
        }
    }

    /// Wraps `inner` for tenant `tenant`: a key passes when it starts with
    /// `"<tenant>:"`. Tenant ids never hold a colon, so no tenant's prefix
    /// covers another's. A route's spend keys start with `route/`, so a
    /// route cannot record its spend in this ledger.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::Store`] when `tenant` is not a valid tenant id
    /// (`[a-z0-9_-]`, 1 to 64 bytes).
    pub fn for_tenant(inner: Arc<dyn UsageLedger>, tenant: &str) -> Result<Self, CoreError> {
        check_name("tenant id", tenant)?;
        let prefix = format!("{tenant}:");
        Ok(Self::new(inner, move |key| key.starts_with(&prefix)))
    }

    /// Returns the one wrapper of `tenant` over `inner` that is alive, or
    /// builds it. The process-wide registry holds only weak entries, so a
    /// wrapper lives exactly as long as some caller keeps its [`Arc`]; a
    /// wrapper dropped and rebuilt has a new address.
    fn shared(inner: Arc<dyn UsageLedger>, tenant: &str) -> Result<Arc<Self>, CoreError> {
        static WRAPPERS: OnceLock<Wrappers> = OnceLock::new();
        let id = LedgerId::of(inner.as_ref());
        let mut wrappers = WRAPPERS
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| CoreError::Store("tenant ledger map poisoned".into()))?;
        let key = (id, tenant.to_owned());
        if let Some(live) = wrappers.get(&key).and_then(Weak::upgrade) {
            assert_eq!(
                LedgerId::of(live.inner.as_ref()),
                id,
                "a live wrapper keeps its inner ledger, so its address is not reused"
            );
            return Ok(live);
        }
        let wrapper = Arc::new(Self::for_tenant(inner, tenant)?);
        wrappers.retain(|_, weak| weak.strong_count() > 0);
        wrappers.insert(key, Arc::downgrade(&wrapper));
        Ok(wrapper)
    }

    fn check(&self, key: &str) -> Result<(), CoreError> {
        if (self.scope)(key) {
            return Ok(());
        }
        Err(CoreError::InvalidMessage(
            "the ledger key is outside this tenant's scope".into(),
        ))
    }
}

impl Sharded {
    /// Returns a function that maps a run id to the [`TenantLedger`] of the
    /// run's tenant over `inner`, for `Runner::ledger_for`. Every job of one
    /// tenant over one inner ledger gets the same ledger object, also across
    /// functions this method returned, so they share admission turns and
    /// route pools. The returned function keeps every wrapper it hands out
    /// for as long as it lives, and two functions over one inner ledger
    /// share one wrapper while either lives. The future resolves to [`CoreError::NotFound`] for a run with
    /// no tenant, so a job that belongs to nobody is failed instead of
    /// stepped on the shared ledger, and to the store's error when the
    /// lookup fails.
    pub fn tenant_ledgers(
        &self,
        inner: Arc<dyn UsageLedger>,
    ) -> impl Fn(RunId) -> LedgerFuture + Send + Sync + 'static {
        let store = self.clone();
        let kept: Arc<Mutex<HashMap<String, Arc<TenantLedger>>>> = Arc::default();
        move |run_id| {
            let store = store.clone();
            let inner = inner.clone();
            let kept = kept.clone();
            Box::pin(async move {
                let Some(tenant) = store.tenant_of(run_id).await? else {
                    return Err(CoreError::NotFound(format!(
                        "run {run_id} belongs to no tenant"
                    )));
                };
                let wrapper = TenantLedger::shared(inner, &tenant)?;
                kept.lock()
                    .map_err(|_| CoreError::Store("tenant ledger map poisoned".into()))?
                    .insert(tenant, wrapper.clone());
                let ledger: Arc<dyn UsageLedger> = wrapper;
                Ok(ledger)
            })
        }
    }
}

#[async_trait]
impl UsageLedger for TenantLedger {
    fn supports_ingest_replay(&self) -> bool {
        self.inner.supports_ingest_replay()
    }

    /// # Errors
    ///
    /// Returns an error for a key outside the scope, or when the inner
    /// ledger fails.
    async fn period_total(&self, key: &str) -> Result<u64, CoreError> {
        self.check(key)?;
        self.inner.period_total(key).await
    }

    /// # Errors
    ///
    /// Returns an error for a key outside the scope, or when the inner
    /// ledger fails.
    async fn record(&self, key: &str, usage: Usage) -> Result<(), CoreError> {
        self.check(key)?;
        self.inner.record(key, usage).await
    }

    /// Returns this wrapper's own id, which no clone shares, over an inner
    /// ledger that keeps holds, else the inner ledger's id.
    fn instance_id(&self) -> Option<u64> {
        if self.inner.keeps_holds() {
            Some(self.id)
        } else {
            self.inner.instance_id()
        }
    }

    fn keeps_holds(&self) -> bool {
        self.inner.keeps_holds()
    }

    fn admission_timeout(&self) -> Duration {
        self.inner.admission_timeout()
    }

    /// # Errors
    ///
    /// Returns an error when any cap key is outside the scope, holding
    /// nothing, or when the inner ledger fails.
    async fn hold(&self, caps: &[(&str, u64)], amount: u64) -> Result<Hold, CoreError> {
        for (key, _) in caps {
            self.check(key)?;
        }
        self.inner.hold(caps, amount).await
    }

    /// # Errors
    ///
    /// Returns an error for a key outside the scope, or when the inner
    /// ledger fails.
    async fn held(&self, key: &str) -> Result<u64, CoreError> {
        self.check(key)?;
        self.inner.held(key).await
    }

    /// Ends hold `id` only when every key still on it is in scope; a hold of
    /// another tenant, or an unknown one, is a no-op.
    ///
    /// # Errors
    ///
    /// Returns an error when the inner ledger cannot check a hold's keys or
    /// fails.
    async fn release(&self, id: u64) -> Result<(), CoreError> {
        self.inner
            .release_within(id, &*self.scope)
            .await
            .map(|_| ())
    }

    /// Ends hold `id` only when every key still on it passes both this
    /// ledger's scope and `scope`.
    ///
    /// # Errors
    ///
    /// Returns an error when the inner ledger cannot check a hold's keys or
    /// fails.
    async fn release_within(
        &self,
        id: u64,
        scope: &(dyn for<'a> Fn(&'a str) -> bool + Send + Sync),
    ) -> Result<bool, CoreError> {
        let own = &self.scope;
        self.inner
            .release_within(id, &|key: &str| own(key) && scope(key))
            .await
    }

    /// # Errors
    ///
    /// Returns an error for a key outside the scope, or when the inner
    /// ledger fails. A hold of another tenant is not ended: the inner ledger
    /// ends only `key` on the hold, and `key` must be in scope.
    async fn record_held(&self, key: &str, usage: Usage, hold: u64) -> Result<(), CoreError> {
        self.check(key)?;
        self.inner.record_held(key, usage, hold).await
    }

    /// # Errors
    ///
    /// Returns an error for a key outside the scope, or when the inner
    /// ledger fails.
    async fn record_once(&self, key: &str, usage: Usage, op: &str) -> Result<(), CoreError> {
        self.check(key)?;
        self.inner.record_once(key, usage, op).await
    }

    /// # Errors
    ///
    /// Returns an error when any key is outside the scope, holding nothing,
    /// or when the inner ledger fails.
    async fn hold_debt(&self, keys: &[&str], amount: u64) -> Result<Option<u64>, CoreError> {
        for key in keys {
            self.check(key)?;
        }
        self.inner.hold_debt(keys, amount).await
    }

    /// # Errors
    ///
    /// Returns an error for a key outside the scope, or when the inner
    /// ledger fails or refuses `id`.
    async fn hold_debt_once(
        &self,
        id: u64,
        keys: &[&str],
        amount: u64,
    ) -> Result<Option<u64>, CoreError> {
        for key in keys {
            self.check(key)?;
        }
        self.inner.hold_debt_once(id, keys, amount).await
    }

    fn records_held_once(&self) -> bool {
        self.inner.records_held_once()
    }
}
