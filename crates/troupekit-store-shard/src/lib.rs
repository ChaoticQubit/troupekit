//! Sharding for Troupekit stores. `Sharded` holds several named backends
//! and implements the checkpoint, memory log, blob and job queue traits by
//! routing each call to one of them: by a stable hash of the run id, log
//! name or blob path (`Router::Hash`), or by the tenant a run or name
//! belongs to (`Router::Directory`). The usage ledger is not sharded: give
//! the ledger slot one backend. Only the shard name ever reaches errors and
//! traces.
//!
//! # Shared workers
//!
//! A tenant writes its own checkpoints through [`TenantView`], and their
//! money fields (stored limits, owed entries, hold ids) name any ledger key
//! and hold. A shared worker over tenant stores must give each job its
//! tenant's [`TenantLedger`] (`Runner::ledger_for(sharded.tenant_ledgers(ledger))`)
//! and set host limits with `Runner::limits_for`; without them a tenant
//! can charge, read or free another tenant's keys and holds on the one
//! shared ledger. With them, every tenant's ledger keys and holds stay out
//! of other tenants' reach. They do not bind a tenant that writes its own
//! checkpoints to its own period cap: a run's owed spend and hold ids live
//! in its checkpoint, so a tenant can zero or drop its own owed entries.
//!
//! A shared host that resumes tenant runs outside `Runner` builds them on
//! that tenant's [`TenantLedger`]. A tool in the job's registry that carries
//! its own `AgentIo` settles on its own ledger, and a delegated member that
//! restores from a checkpoint store on another ledger than the job's is
//! refused.
//!
//! A ledger hold id is the only thing that lets a holder end that hold, so a
//! host must not show hold ids to tenants: they appear in `budget.handed`
//! trace events and in `KitError::SpendNotRecorded`. The SQLite and Postgres
//! ledgers draw hold ids at random, so a tenant cannot guess another's.

mod ledger;
#[cfg(feature = "sqlite")]
mod sqlite;
mod tenant;
pub use ledger::{LedgerFuture, TenantLedger};
#[cfg(feature = "sqlite")]
pub use sqlite::{DEFAULT_MAX_OPEN, SqliteShards};
pub use tenant::TenantView;

use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::message::{Message, Role};
use troupekit_core::store::{
    BlobStore, BranchWrite, Checkpoint, CheckpointStore, ForkLink, JobQueue, JobState, Lease,
    MemoryLog,
};
use troupekit_trace::{Level, Trace, content, trace};

/// Most shards one `Sharded` holds.
pub const MAX_SHARDS: usize = 1024;

/// Longest shard name or tenant id, in bytes.
pub const NAME_BYTES_MAX: usize = 64;

/// Most run-to-tenant answers kept in memory before the cache is cleared.
const CACHE_MAX: usize = 65_536;

/// Log names starting with this belong to the router, never to callers.
const RESERVED: &str = "troupekit:";

/// The marker log each shard keeps, written once at the first `open`.
const MARKER_LOG: &str = "troupekit:shard";

/// The prefix of the log holding the tenant of one run.
const TENANT_LOG: &str = "troupekit:tenant:";

/// The owner a run's first untenanted write claims in its tenant log under
/// `Router::Directory`: the default shard. It holds `:`, which no tenant id
/// does, so it never names a tenant, and `assign` finding it refuses.
const DEFAULT_OWNER: &str = ":default";

/// The prefix that routes a log name or blob path to a tenant's shard.
const TENANT_PREFIX: &str = "tenant:";

/// The shard token sent for a lease whose token names another shard than
/// its run's. No lease of this store carries it: a mismatch needs at least
/// two shards, and `outer_lease` refuses any shard token above
/// `u64::MAX / 2` then. The shard answers `NotFound` for an unknown job and
/// `Conflict` for a known one, as for any wrong token.
const FOREIGN_TOKEN: u64 = u64::MAX;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a 64 of `bytes`. Fixed forever: a change remaps every key.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(FNV_PRIME)
    })
}

/// The shard index of `bytes` among `n` shards, reduced in u64 so 32-bit
/// targets route the same as 64-bit ones.
fn hash_index(bytes: &[u8], n: usize) -> usize {
    assert!(n > 0 && n <= MAX_SHARDS);
    let index = fnv1a64(bytes) % n as u64;
    usize::try_from(index).expect("index below MAX_SHARDS")
}

/// Tells whether `name` is a shard name or tenant id: 1 to 64 bytes of
/// `[a-z0-9_-]`, so it never becomes a path or SQL outside its place.
fn valid_name(name: &str) -> bool {
    (1..=NAME_BYTES_MAX).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn check_name(what: &str, name: &str) -> Result<(), CoreError> {
    if valid_name(name) {
        return Ok(());
    }
    Err(CoreError::Store(format!(
        "{what} must match [a-z0-9_-]{{1,{NAME_BYTES_MAX}}}"
    )))
}

/// One backend of a `Sharded` store: its name and the four stores it
/// keeps. Cheap to clone.
///
/// Shard names appear in the process log and in traces, with content off
/// too, so a name must not hold anything private, such as a customer's name.
#[derive(Clone)]
pub struct Shard {
    name: String,
    checkpoints: Arc<dyn CheckpointStore>,
    memory: Arc<dyn MemoryLog>,
    blobs: Arc<dyn BlobStore>,
    queue: Arc<dyn JobQueue>,
}

impl Shard {
    /// A shard named `name` whose four stores are `store`, such as one
    /// `SqliteStore` or `PgStore`. `Sharded::open` checks the name.
    /// Output: the shard.
    pub fn new<S>(name: impl Into<String>, store: Arc<S>) -> Self
    where
        S: CheckpointStore + MemoryLog + BlobStore + JobQueue + 'static,
    {
        Self {
            name: name.into(),
            checkpoints: store.clone(),
            memory: store.clone(),
            blobs: store.clone(),
            queue: store,
        }
    }

    /// A shard named `name` built from four separate stores.
    /// Output: the shard.
    pub fn from_parts(
        name: impl Into<String>,
        checkpoints: Arc<dyn CheckpointStore>,
        memory: Arc<dyn MemoryLog>,
        blobs: Arc<dyn BlobStore>,
        queue: Arc<dyn JobQueue>,
    ) -> Self {
        Self {
            name: name.into(),
            checkpoints,
            memory,
            blobs,
            queue,
        }
    }

    /// Returns the shard's name.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Tenants and the shard each lives on, plus the shard for everything
/// without a tenant. Never move a tenant to another shard: its runs stay
/// where they were written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directory {
    default: String,
    tenants: BTreeMap<String, String>,
    strict: bool,
}

impl Directory {
    /// A directory whose untenanted runs, logs and blobs go to the shard
    /// named `default_shard`. Output: the directory.
    pub fn new(default_shard: impl Into<String>) -> Self {
        Self {
            default: default_shard.into(),
            tenants: BTreeMap::new(),
            strict: false,
        }
    }

    /// Refuses runs without a tenant and log names or blob paths without
    /// a `tenant:<id>:` prefix instead of placing them on the default
    /// shard, which then holds only the run-to-tenant rows. Use it when
    /// every run belongs to a tenant, so a write that misses its tenant
    /// fails instead of landing in shared storage. Output: the directory.
    pub fn strict(mut self) -> Self {
        self.strict = true;
        self
    }

    /// Places tenant `id` on the shard named `shard`. Output: the
    /// directory.
    pub fn tenant(mut self, id: impl Into<String>, shard: impl Into<String>) -> Self {
        self.tenants.insert(id.into(), shard.into());
        self
    }
}

/// How `Sharded` picks a shard.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Router {
    /// `fnv1a64(key) % n` over the run id's text form, the log name or
    /// the blob path. The shard count and order are fixed at the first
    /// open; another count or order is refused.
    Hash,
    /// Runs go to their tenant's shard after `Sharded::assign`; names
    /// starting with `tenant:<id>:` go to that tenant's shard; everything
    /// else goes to the default shard.
    Directory(Directory),
}

#[derive(Debug)]
enum Route {
    Hash,
    Directory {
        default: usize,
        tenants: BTreeMap<String, usize>,
        strict: bool,
    },
}

/// Opens one shard by name, for `Sharded::open_lazy`. Called on the first
/// use of a shard and again after the shard was closed to stay under the
/// open limit. Output: the shard, or the backend's error.
#[async_trait]
pub trait ShardOpener: Send + Sync {
    async fn open(&self, name: &str) -> Result<Shard, CoreError>;
}

/// The shards open now, with the tick each was last used at.
#[derive(Default)]
struct OpenSet {
    open: HashMap<usize, (Shard, u64)>,
    tick: u64,
}

enum Source {
    Fixed(Vec<Shard>),
    Lazy {
        opener: Arc<dyn ShardOpener>,
        max_open: usize,
        set: Mutex<OpenSet>,
        renews: std::sync::OnceLock<bool>,
    },
}

struct Inner {
    names: Vec<String>,
    source: Source,
    route: Route,
    next: AtomicUsize,
    claim_outages: Vec<Mutex<ClaimOutage>>,
    cache: Mutex<HashMap<RunId, String>>,
}

/// The least time between two records of one reason a shard cannot be
/// claimed.
const CLAIM_LOG_EVERY: Duration = Duration::from_secs(300);

/// What the log was told about claims of one shard, so one that stays down
/// is recorded at a bounded rate.
///
/// A reason is recorded at most once per `CLAIM_LOG_EVERY`, a shard that
/// fails and answers in turn included; a recovery only after a new record of
/// a failure. Reasons are fixed codes, so the list stays short.
#[derive(Default)]
struct ClaimOutage {
    said: Vec<(&'static str, Instant)>,
    open: bool,
}

impl ClaimOutage {
    /// Notes a claim that failed for `reason` at `now`. Returns whether to
    /// record it.
    fn failed(&mut self, reason: &'static str, now: Instant) -> bool {
        self.said
            .retain(|(_, at)| now.saturating_duration_since(*at) < CLAIM_LOG_EVERY);
        if self.said.iter().any(|(said, _)| *said == reason) {
            return false;
        }
        self.said.push((reason, now));
        self.open = true;
        true
    }

    /// Notes a claim that succeeded. Returns whether to record the recovery.
    fn recovered(&mut self) -> bool {
        std::mem::take(&mut self.open)
    }
}

/// Several named stores behind one checkpoint store, memory log, blob
/// store and job queue. Cheap to clone; clones share the routing cache
/// and the open shards. Build it with `Sharded::open` or
/// `Sharded::open_lazy`.
#[derive(Clone)]
pub struct Sharded {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Sharded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sharded")
            .field("shards", &self.inner.names)
            .field("route", &self.inner.route)
            .finish()
    }
}

/// Appends `text` to the empty log `log` of `memory`, or, when the log
/// already has entries, compares its first entry with `text`.
/// Output: `Ok(None)` when they match or the append won, `Ok(Some(found))`
/// with the stored text when they differ.
async fn write_once(
    memory: &dyn MemoryLog,
    log: &str,
    text: &str,
) -> Result<Option<String>, CoreError> {
    match memory
        .append(log, 0, vec![Message::text(Role::System, text)])
        .await
    {
        Ok(len) => {
            assert_eq!(len, 1, "an append at length 0 leaves one entry");
            Ok(None)
        }
        Err(CoreError::Conflict { .. }) => {
            let found = read_once(memory, log).await?.ok_or_else(|| {
                CoreError::Store(format!("log {log} refused an append yet is empty"))
            })?;
            Ok((found != text).then_some(found))
        }
        Err(e) => Err(e),
    }
}

/// Returns the first entry of `log` as text, or `None` for an empty log.
async fn read_once(memory: &dyn MemoryLog, log: &str) -> Result<Option<String>, CoreError> {
    Ok(memory.read(log).await?.first().map(Message::text_content))
}

/// Steps a run can hold branch writes at before its first checkpoint:
/// step 0 has no checkpoint before it, and a run's first step is 1.
const FIRST_STEPS: [u64; 2] = [0, 1];

/// The version nibble of a run id the engine derived from a parent and a key.
const DERIVED_VERSION: u8 = 8;

/// Whether run `run_id` already holds data in `checkpoints`: a
/// checkpoint, a fork link from it, or a branch write at one of
/// `FIRST_STEPS`. Output: the answer, or the store's error.
/// Whether `run_id` carries the version byte of a derived run id. Output: the
/// answer, which names no owner: only a store that holds the owners trusts a
/// run id.
pub(crate) fn is_derived(run_id: RunId) -> bool {
    run_id.to_bytes()[6] >> 4 == DERIVED_VERSION
}

async fn has_data(checkpoints: &dyn CheckpointStore, run_id: RunId) -> Result<bool, CoreError> {
    if checkpoints.latest(run_id).await?.is_some() {
        return Ok(true);
    }
    if !checkpoints.forks(run_id).await?.is_empty() {
        return Ok(true);
    }
    for step in FIRST_STEPS {
        if !checkpoints.branch_writes(run_id, step).await?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Checks the shard names and builds the route of `router` over them.
/// Output: the route, or `CoreError::Store` naming the first bad shard or
/// tenant.
fn build_route(names: &[String], router: Router) -> Result<Route, CoreError> {
    let n = names.len();
    if n == 0 || n > MAX_SHARDS {
        return Err(CoreError::Store(format!(
            "a sharded store holds 1 to {MAX_SHARDS} shards, got {n}"
        )));
    }
    let mut by_name = HashMap::with_capacity(n);
    for (index, name) in names.iter().enumerate() {
        check_name("shard name", name)?;
        if by_name.insert(name.as_str(), index).is_some() {
            return Err(CoreError::Store(format!("shard `{name}` is listed twice")));
        }
    }
    Ok(match router {
        Router::Hash => Route::Hash,
        Router::Directory(dir) => {
            let find = |shard: &str| {
                by_name.get(shard).copied().ok_or_else(|| {
                    CoreError::Store(format!(
                        "the directory names shard `{shard}`, which is not listed"
                    ))
                })
            };
            let default = find(&dir.default)?;
            let mut tenants = BTreeMap::new();
            for (id, shard) in &dir.tenants {
                check_name("tenant id", id)?;
                tenants.insert(id.clone(), find(shard)?);
            }
            Route::Directory {
                default,
                tenants,
                strict: dir.strict,
            }
        }
    })
}

impl Sharded {
    /// Opens a sharded store over `shards` with `router`. Writes each
    /// shard's marker the first time and refuses a shard whose marker
    /// names another router, count, index or name. Output: the store, or
    /// `CoreError::Store` naming the first bad shard or tenant.
    pub async fn open(shards: Vec<Shard>, router: Router) -> Result<Sharded, CoreError> {
        let names: Vec<String> = shards.iter().map(|s| s.name.clone()).collect();
        let route = build_route(&names, router)?;
        let store = Sharded::build(names, Source::Fixed(shards), route);
        if let Source::Fixed(shards) = &store.inner.source {
            for (index, shard) in shards.iter().enumerate() {
                store.check_marker(index, shard).await?;
            }
        }
        Ok(store)
    }

    /// Opens a sharded store over the shards named `names`, each opened by
    /// `opener` on first use and closed, least recently used first, to keep
    /// at most `max_open` open. A shard's marker is checked each time it
    /// opens; the shard the router reads first (index 0 for `Hash`, the
    /// default for `Directory`) is opened and checked now. Output: the
    /// store, or `CoreError::Store`.
    pub async fn open_lazy(
        names: Vec<String>,
        opener: Arc<dyn ShardOpener>,
        max_open: usize,
        router: Router,
    ) -> Result<Sharded, CoreError> {
        if max_open == 0 {
            return Err(CoreError::Store("max_open must be at least 1".into()));
        }
        let route = build_route(&names, router)?;
        let first = match &route {
            Route::Hash => 0,
            Route::Directory { default, .. } => *default,
        };
        let source = Source::Lazy {
            opener,
            max_open,
            set: Mutex::new(OpenSet::default()),
            renews: std::sync::OnceLock::new(),
        };
        let store = Sharded::build(names, source, route);
        store.shard(first).await?;
        Ok(store)
    }

    fn build(names: Vec<String>, source: Source, route: Route) -> Sharded {
        Sharded {
            inner: Arc::new(Inner {
                claim_outages: names.iter().map(|_| Mutex::default()).collect(),
                names,
                source,
                route,
                next: AtomicUsize::new(0),
                cache: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn n(&self) -> usize {
        self.inner.names.len()
    }

    fn name(&self, index: usize) -> &str {
        &self.inner.names[index]
    }

    /// Returns how many shards are open now. Read only.
    pub fn open_count(&self) -> usize {
        match &self.inner.source {
            Source::Fixed(shards) => shards.len(),
            Source::Lazy { set, .. } => set.lock().expect("open set lock").open.len(),
        }
    }

    /// `JobQueue::claim_due`, at the time `now`.
    async fn claim_at(
        &self,
        limit: usize,
        lease_ms: i64,
        now: Instant,
    ) -> Result<Vec<Lease>, CoreError> {
        let n = self.n();
        let start = self.inner.next.fetch_add(1, Ordering::Relaxed) % n;
        let mut leases = Vec::new();
        let mut first_error = None;
        for step in 0..n {
            let missing = limit - leases.len();
            if missing == 0 {
                break;
            }
            let index = (start + step) % n;
            let claimed = match self.shard(index).await {
                Ok(shard) => shard.queue.claim_due(missing, lease_ms).await,
                Err(e) => Err(e),
            };
            self.note_claim(index, claimed.as_ref().err(), now);
            match claimed {
                Ok(got) => {
                    assert!(got.len() <= missing, "a shard claimed more than asked");
                    for lease in got {
                        leases.push(self.outer_lease(lease, index)?);
                    }
                }
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
        assert!(leases.len() <= limit);
        match first_error {
            Some(e) if leases.is_empty() => Err(e),
            _ => Ok(leases),
        }
    }

    /// Traces that claims of shard `index` started or kept failing with
    /// `error`, or succeed again when `None`, as `ClaimOutage` allows.
    fn note_claim(&self, index: usize, error: Option<&CoreError>, now: Instant) {
        let say = {
            let mut outage = self.inner.claim_outages[index]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match error {
                Some(e) => outage.failed(e.code(), now),
                None => outage.recovered(),
            }
        };
        match error {
            _ if !say => {}
            Some(e) => trace!(
                level: Level::Error,
                Trace::Store,
                "shard_claim_failed",
                shard = self.name(index),
                reason = e.code(),
                error = content(e.to_string()),
            ),
            None => trace!(
                level: Level::Warn,
                Trace::Store,
                "shard_claim_recovered",
                shard = self.name(index),
            ),
        }
    }

    /// Writes or checks the marker of shard `index` in `shard`.
    async fn check_marker(&self, index: usize, shard: &Shard) -> Result<(), CoreError> {
        assert_eq!(
            shard.name,
            self.name(index),
            "the opener returned another shard"
        );
        let marker = match &self.inner.route {
            Route::Hash => format!("router=hash count={} index={index}", self.n()),
            Route::Directory { .. } => format!("router=directory name={}", shard.name),
        };
        match write_once(shard.memory.as_ref(), MARKER_LOG, &marker).await? {
            None => Ok(()),
            Some(found) => Err(CoreError::Store(format!(
                "shard `{}` was opened as `{found}`, not `{marker}`: shard count, order and router are fixed once written",
                shard.name
            ))),
        }
    }

    /// Returns shard `index`, opening it first when it is lazy and closed.
    /// The least recently used open shard is closed when the limit is
    /// reached; callers still holding it finish their call.
    async fn shard(&self, index: usize) -> Result<Shard, CoreError> {
        assert!(index < self.n());
        let (opener, max_open, set, renews) = match &self.inner.source {
            Source::Fixed(shards) => return Ok(shards[index].clone()),
            Source::Lazy {
                opener,
                max_open,
                set,
                renews,
            } => (opener, *max_open, set, renews),
        };
        {
            let mut set = set.lock().expect("open set lock");
            set.tick += 1;
            let tick = set.tick;
            if let Some((shard, used)) = set.open.get_mut(&index) {
                *used = tick;
                return Ok(shard.clone());
            }
        }
        let shard = opener.open(self.name(index)).await?;
        let first = *renews.get_or_init(|| shard.queue.renews());
        if shard.queue.renews() != first {
            return Err(CoreError::Store(format!(
                "shard `{}`'s job queue {} leases, unlike the first shard opened",
                self.name(index),
                if first { "does not renew" } else { "renews" }
            )));
        }
        self.check_marker(index, &shard).await?;
        let mut set = set.lock().expect("open set lock");
        set.tick += 1;
        let tick = set.tick;
        if let Some((existing, used)) = set.open.get_mut(&index) {
            *used = tick;
            return Ok(existing.clone());
        }
        if set.open.len() >= max_open {
            let oldest = set
                .open
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(i, _)| *i)
                .expect("a full set has an entry");
            set.open.remove(&oldest);
        }
        set.open.insert(index, (shard.clone(), tick));
        assert!(set.open.len() <= max_open);
        Ok(shard)
    }

    /// Records that run `run_id` belongs to `tenant`, once, on the default
    /// shard, before the run's first write. Assigning the same tenant again
    /// is a no-op until the run holds data on the default shard. Output: `Ok`, or `CoreError::Store` under `Router::Hash`,
    /// for an unknown tenant, for a run already given another tenant
    /// (the error names only `tenant`), or for a run that already has a
    /// checkpoint, fork link or first-step branch write, for every tenant.
    pub async fn assign(&self, run_id: RunId, tenant: &str) -> Result<(), CoreError> {
        let Route::Directory {
            default, tenants, ..
        } = &self.inner.route
        else {
            return Err(CoreError::Store("the hash router has no tenants".into()));
        };
        check_name("tenant id", tenant)?;
        if !tenants.contains_key(tenant) {
            return Err(CoreError::Store(format!(
                "tenant `{tenant}` is not in the directory"
            )));
        }
        let home = self.shard(*default).await?;
        if has_data(home.checkpoints.as_ref(), run_id).await? {
            return Err(CoreError::Store(format!(
                "run {run_id} already has data on the default shard; assign a tenant before the first save"
            )));
        }
        let log = format!("{TENANT_LOG}{run_id}");
        if let Some(found) = write_once(home.memory.as_ref(), &log, tenant).await? {
            assert_ne!(found, tenant, "write_once returns only another value");
            if found == DEFAULT_OWNER {
                return Err(CoreError::Store(format!(
                    "run {run_id} already has data on the default shard; assign a tenant before the first save"
                )));
            }
            return Err(CoreError::Store(format!(
                "run {run_id} is not a run of tenant `{tenant}`"
            )));
        }
        self.remember(run_id, tenant);
        Ok(())
    }

    fn remember(&self, run_id: RunId, tenant: &str) {
        let mut cache = self.inner.cache.lock().expect("cache lock");
        if cache.len() >= CACHE_MAX {
            cache.clear();
        }
        cache.insert(run_id, tenant.to_string());
        assert!(cache.len() <= CACHE_MAX);
    }

    /// The tenant run `run_id` was assigned to, or `None` when it has
    /// none, its first write claimed the default shard, or the router is
    /// `Hash`. Output: that, or the store's error.
    pub async fn tenant_of(&self, run_id: RunId) -> Result<Option<String>, CoreError> {
        Ok(self
            .owner_of(run_id)
            .await?
            .filter(|owner| owner != DEFAULT_OWNER))
    }

    /// The owner in run `run_id`'s tenant log: a tenant, `DEFAULT_OWNER`,
    /// or `None` when nothing claimed it or the router is `Hash`. A found
    /// owner is cached; a miss is read again next time.
    async fn owner_of(&self, run_id: RunId) -> Result<Option<String>, CoreError> {
        let Route::Directory { default, .. } = &self.inner.route else {
            return Ok(None);
        };
        let cached = self
            .inner
            .cache
            .lock()
            .expect("cache lock")
            .get(&run_id)
            .cloned();
        if cached.is_some() {
            return Ok(cached);
        }
        let log = format!("{TENANT_LOG}{run_id}");
        let found = read_once(self.shard(*default).await?.memory.as_ref(), &log).await?;
        if let Some(tenant) = &found {
            self.remember(run_id, tenant);
        }
        Ok(found)
    }

    /// The shard index of tenant `tenant`. Output: the index, or
    /// `CoreError::Store` for a tenant not in the directory or the hash
    /// router.
    pub(crate) fn tenant_index(&self, tenant: &str) -> Result<usize, CoreError> {
        let Route::Directory { tenants, .. } = &self.inner.route else {
            return Err(CoreError::Store("the hash router has no tenants".into()));
        };
        tenants
            .get(tenant)
            .copied()
            .ok_or_else(|| CoreError::Store(format!("tenant `{tenant}` is not in the directory")))
    }

    /// The shard index of owner `owner` of run `run_id`: the default
    /// shard for `DEFAULT_OWNER`, else the tenant's. Output: the index, or
    /// `CoreError::Store` for a tenant not in the directory.
    fn owner_index(&self, run_id: RunId, owner: &str) -> Result<usize, CoreError> {
        match &self.inner.route {
            Route::Directory { default, .. } if owner == DEFAULT_OWNER => Ok(*default),
            _ => self.tenant_index(owner).map_err(|_| {
                CoreError::Store(format!(
                    "run {run_id} belongs to tenant `{owner}`, which is not in the directory"
                ))
            }),
        }
    }

    /// The shard index of run `run_id` for a write. Under a non-strict
    /// `Router::Directory` a run with no owner claims `DEFAULT_OWNER` in
    /// one length-0 append, so a racing `assign` either wins first and the
    /// write follows its tenant, or finds the claim and refuses. Every
    /// other case routes as `route_run`. Output: the index, or the error.
    async fn claim_run(&self, run_id: RunId) -> Result<usize, CoreError> {
        let Route::Directory {
            default,
            strict: false,
            ..
        } = &self.inner.route
        else {
            return self.route_run(run_id).await;
        };
        if let Some(owner) = self.owner_of(run_id).await? {
            return self.owner_index(run_id, &owner);
        }
        let owner = self.take_owner(run_id, DEFAULT_OWNER).await?;
        let index = self.owner_index(run_id, &owner)?;
        assert!(owner != DEFAULT_OWNER || index == *default);
        Ok(index)
    }

    /// Writes `owner` as run `run_id`'s owner once on the default shard
    /// and caches the owner that holds. Output: `owner` when the append
    /// won or matched, else the owner found, or the store's error.
    async fn take_owner(&self, run_id: RunId, owner: &str) -> Result<String, CoreError> {
        let Route::Directory { default, .. } = &self.inner.route else {
            unreachable!("only a directory keeps owners");
        };
        let log = format!("{TENANT_LOG}{run_id}");
        let home = self.shard(*default).await?;
        let held = write_once(home.memory.as_ref(), &log, owner)
            .await?
            .unwrap_or_else(|| owner.to_string());
        self.remember(run_id, &held);
        Ok(held)
    }

    /// The shard index of run `run_id`. A run with no tenant, or whose
    /// first write claimed the default shard, goes to the default shard;
    /// one with no owner is refused by a strict directory; the miss is not
    /// cached, so a later `assign` takes effect.
    async fn route_run(&self, run_id: RunId) -> Result<usize, CoreError> {
        let index = match &self.inner.route {
            Route::Hash => hash_index(run_id.to_string().as_bytes(), self.n()),
            Route::Directory {
                default, strict, ..
            } => match self.owner_of(run_id).await? {
                Some(owner) => self.owner_index(run_id, &owner)?,
                None if *strict => {
                    return Err(CoreError::Store(format!(
                        "run {run_id} has no tenant and the directory is strict"
                    )));
                }
                None => *default,
            },
        };
        assert!(index < self.n());
        Ok(index)
    }

    /// The shard index of a log name or blob path. A `tenant:<id>:` name
    /// under `Router::Directory` needs a known tenant; a strict directory
    /// refuses a name without one.
    fn route_name(&self, name: &str) -> Result<usize, CoreError> {
        let index = match &self.inner.route {
            Route::Hash => hash_index(name.as_bytes(), self.n()),
            Route::Directory {
                default, strict, ..
            } => match name.strip_prefix(TENANT_PREFIX) {
                None if *strict => {
                    return Err(CoreError::Store(
                        "the directory is strict: name a tenant with `tenant:<id>:`".into(),
                    ));
                }
                None => *default,
                Some(rest) => {
                    let id = rest.split_once(':').map(|(id, _)| id).ok_or_else(|| {
                        CoreError::Store("a tenant name is `tenant:<id>:<rest>`".into())
                    })?;
                    check_name("tenant id", id)?;
                    self.tenant_index(id)?
                }
            },
        };
        assert!(index < self.n());
        Ok(index)
    }

    fn route_log(&self, log: &str) -> Result<usize, CoreError> {
        if log.starts_with(RESERVED) {
            return Err(CoreError::Store(format!(
                "log names starting with `{RESERVED}` belong to the shard router"
            )));
        }
        self.route_name(log)
    }

    /// Turns a shard's lease into one whose token also names the shard:
    /// `token * n + index`. Output: the lease, or `CoreError::Store` when
    /// the token would overflow.
    fn outer_lease(&self, mut lease: Lease, index: usize) -> Result<Lease, CoreError> {
        let n = self.n() as u64;
        lease.token = lease
            .token
            .checked_mul(n)
            .and_then(|t| t.checked_add(index as u64))
            .ok_or_else(|| {
                CoreError::Store(format!(
                    "lease token of shard `{}` overflows",
                    self.name(index)
                ))
            })?;
        Ok(lease)
    }

    /// Finds the shard of `lease` and the shard's own lease. A token
    /// naming another shard than the run's comes from no lease of this
    /// store; it is sent on as `FOREIGN_TOKEN`, so the run's shard still
    /// tells an unknown job (`NotFound`) from a known one (`Conflict`).
    /// Output: both, or the routing error.
    async fn inner_lease(&self, lease: &Lease) -> Result<(usize, Lease), CoreError> {
        let index = self.route_run(lease.run_id).await?;
        let n = self.n() as u64;
        let token = if lease.token % n == index as u64 {
            lease.token / n
        } else {
            assert!(n >= 2, "one shard names every token");
            assert!(FOREIGN_TOKEN.checked_mul(n).is_none());
            FOREIGN_TOKEN
        };
        let inner = Lease {
            run_id: lease.run_id,
            token,
            attempts: lease.attempts,
        };
        Ok((index, inner))
    }
}

#[async_trait]
impl CheckpointStore for Sharded {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        let index = self.claim_run(cp.run_id).await?;
        self.shard(index).await?.checkpoints.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        let index = self.route_run(run_id).await?;
        self.shard(index).await?.checkpoints.latest(run_id).await
    }

    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        let index = self.route_run(run_id).await?;
        self.shard(index).await?.checkpoints.history(run_id).await
    }

    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        let index = self.route_run(run_id).await?;
        self.shard(index).await?.checkpoints.at(run_id, step).await
    }

    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        let index = self.route_run(run_id).await?;
        self.shard(index)
            .await?
            .checkpoints
            .prune(run_id, keep_last)
            .await
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        let index = self.claim_run(run_id).await?;
        self.shard(index)
            .await?
            .checkpoints
            .save_branch(run_id, step, write)
            .await
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        let index = self.route_run(run_id).await?;
        self.shard(index)
            .await?
            .checkpoints
            .branch_writes(run_id, step)
            .await
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        let index = self.route_run(run_id).await?;
        self.shard(index)
            .await?
            .checkpoints
            .drop_branch_writes(run_id, below)
            .await
    }

    /// Records `child` under the owner of `parent` in a directory, so the
    /// child run's first write lands on the parent's shard. With a key it
    /// refuses a child that is not `RunId::derived(parent, key)`. Without
    /// one, a run id from a checkpoint written before 0.5, it refuses a
    /// derived child. Either way it refuses a child that already has data
    /// on the default shard under no owner, and one that already names
    /// another owner, including the default shard. Under
    /// `Router::Hash` it checks the derivation and does nothing more.
    async fn adopt_child(
        &self,
        parent: RunId,
        key: Option<&str>,
        child: RunId,
    ) -> Result<(), CoreError> {
        match key {
            Some(key) if child != RunId::derived(parent, key) => {
                return Err(CoreError::Store(format!(
                    "run {child} is not derived from run {parent} with key `{key}`"
                )));
            }
            None if is_derived(child) => {
                return Err(CoreError::Store(format!(
                    "run {child} is derived but names no key to derive it from run {parent}"
                )));
            }
            _ => {}
        }
        if !matches!(self.inner.route, Route::Directory { .. }) {
            return Ok(());
        }
        let owner = match self.owner_of(parent).await? {
            Some(owner) => owner,
            None => {
                self.claim_run(parent).await?;
                self.owner_of(parent).await?.ok_or_else(|| {
                    CoreError::Store(format!("run {parent} has no owner after its claim"))
                })?
            }
        };
        let held = match self.owner_of(child).await? {
            Some(held) => held,
            None => {
                if owner != DEFAULT_OWNER {
                    let Route::Directory { default, .. } = &self.inner.route else {
                        unreachable!("only a directory keeps owners");
                    };
                    let home = self.shard(*default).await?;
                    if has_data(home.checkpoints.as_ref(), child).await? {
                        return Err(CoreError::Store(format!(
                            "run {child} already has data on the default shard under no owner"
                        )));
                    }
                }
                self.take_owner(child, &owner).await?
            }
        };
        if held != owner {
            return Err(CoreError::Store(format!(
                "run {child} already belongs to another owner than its parent {parent}"
            )));
        }
        Ok(())
    }

    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        let index = self.claim_run(link.parent()).await?;
        if matches!(self.inner.route, Route::Directory { .. }) {
            let child = match (
                self.owner_of(link.child()).await?,
                self.owner_of(link.parent()).await?,
            ) {
                (Some(owner), _) => self.owner_index(link.child(), &owner)?,
                (None, Some(parent)) => {
                    let owner = self.take_owner(link.child(), &parent).await?;
                    self.owner_index(link.child(), &owner)?
                }
                (None, None) => self.route_run(link.child()).await?,
            };
            if child != index {
                return Err(CoreError::Store(format!(
                    "fork {} lives on shard `{}` but its parent on `{}`: link the fork before its first save",
                    link.child(),
                    self.name(child),
                    self.name(index)
                )));
            }
        }
        self.shard(index).await?.checkpoints.link_fork(link).await
    }

    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        let index = self.route_run(parent).await?;
        self.shard(index).await?.checkpoints.forks(parent).await
    }
}

#[async_trait]
impl MemoryLog for Sharded {
    async fn append(
        &self,
        log: &str,
        expected_len: u64,
        entries: Vec<Message>,
    ) -> Result<u64, CoreError> {
        let index = self.route_log(log)?;
        self.shard(index)
            .await?
            .memory
            .append(log, expected_len, entries)
            .await
    }

    async fn read(&self, log: &str) -> Result<Vec<Message>, CoreError> {
        let index = self.route_log(log)?;
        self.shard(index).await?.memory.read(log).await
    }
}

#[async_trait]
impl BlobStore for Sharded {
    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<(), CoreError> {
        let index = self.route_name(path)?;
        self.shard(index).await?.blobs.put(path, bytes).await
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, CoreError> {
        let index = self.route_name(path)?;
        self.shard(index).await?.blobs.get(path).await
    }
}

#[async_trait]
impl JobQueue for Sharded {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        let index = self.claim_run(run_id).await?;
        self.shard(index).await?.queue.enqueue(run_id, due_ms).await
    }

    /// Visits the shards in turn, starting one further along on each call:
    /// the first is asked for `limit`, the next for what is still missing.
    /// Each shard is earliest-first; across shards the order is the
    /// rotation. A failing shard is traced by name and skipped; its error
    /// is returned only when no shard gave a lease. A shard that stays down
    /// is traced when it starts to fail, when its reason changes and then
    /// at most every five minutes; its recovery is traced too.
    async fn claim_due(&self, limit: usize, lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        self.claim_at(limit, lease_ms, Instant::now()).await
    }

    async fn complete(&self, lease: &Lease) -> Result<(), CoreError> {
        let (index, inner) = self.inner_lease(lease).await?;
        self.shard(index).await?.queue.complete(&inner).await
    }

    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError> {
        let (index, inner) = self.inner_lease(lease).await?;
        self.shard(index).await?.queue.fail(&inner, error).await
    }

    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        let (index, inner) = self.inner_lease(lease).await?;
        self.shard(index).await?.queue.retry(&inner, due_ms).await
    }

    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        let (index, inner) = self.inner_lease(lease).await?;
        self.shard(index)
            .await?
            .queue
            .reschedule(&inner, due_ms)
            .await
    }

    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        let index = self.route_run(run_id).await?;
        match self
            .shard(index)
            .await?
            .queue
            .claim(run_id, lease_ms)
            .await?
        {
            Some((lease, prior)) => Ok(Some((self.outer_lease(lease, index)?, prior))),
            None => Ok(None),
        }
    }

    /// Reports whether every shard's queue renews. A lazy store reports
    /// the first shard it opened, at `open_lazy`, and refuses to open a
    /// later shard whose queue differs.
    fn renews(&self) -> bool {
        match &self.inner.source {
            Source::Fixed(shards) => shards.iter().all(|s| s.queue.renews()),
            Source::Lazy { renews, .. } => *renews
                .get()
                .expect("open_lazy opens its first shard before it returns"),
        }
    }

    async fn renew(&self, lease: &Lease, lease_ms: i64) -> Result<(), CoreError> {
        let (index, inner) = self.inner_lease(lease).await?;
        self.shard(index).await?.queue.renew(&inner, lease_ms).await
    }

    async fn lease_left_ms(&self, run_id: RunId) -> Result<Option<i64>, CoreError> {
        let index = self.route_run(run_id).await?;
        self.shard(index).await?.queue.lease_left_ms(run_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use troupekit_core::clock::FixedClock;
    use troupekit_core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory};
    use troupekit_host::InMemQueue;
    use troupekit_trace::{MemorySink, Tracer};

    #[test]
    fn fnv_matches_the_reference_vectors_and_the_shard_table() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
        let zero: RunId = "00000000-0000-0000-0000-000000000000".parse().unwrap();
        assert_eq!(zero.to_string(), "00000000-0000-0000-0000-000000000000");
        assert_eq!(hash_index(zero.to_string().as_bytes(), 16), 1);
        assert_eq!(hash_index(b"", 16), 5);
        assert_eq!(hash_index(b"a", 16), 12);
        assert_eq!(hash_index(b"foobar", 16), 8);
        assert_eq!(hash_index(b"a", 1), 0);
    }

    #[test]
    fn names_allow_only_the_safe_charset() {
        assert!(valid_name("acme-eu_1"));
        for bad in ["", "Acme", "a/b", "a:b", "a.b", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    const DOWN: [&str; 3] = ["", "store", "not_found"];

    /// Opens a shard in memory, except `s1` while `down` indexes a failure
    /// of `DOWN`.
    struct Flaky(Arc<AtomicUsize>);

    #[async_trait]
    impl ShardOpener for Flaky {
        async fn open(&self, name: &str) -> Result<Shard, CoreError> {
            match (name, DOWN[self.0.load(Ordering::SeqCst)]) {
                ("s1", "store") => Err(CoreError::Store("planted".into())),
                ("s1", "not_found") => Err(CoreError::NotFound("planted".into())),
                _ => Ok(Shard::from_parts(
                    name,
                    Arc::new(InMemCheckpoints::with_history()),
                    Arc::new(InMemMemory::default()),
                    Arc::new(InMemBlobs::default()),
                    Arc::new(InMemQueue::new(Arc::new(FixedClock::new(0)))),
                )),
            }
        }
    }

    /// The claim records in `sink` as name, level, shard and reason.
    fn said(sink: &MemorySink) -> Vec<String> {
        sink.lines()
            .iter()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .filter(|r| {
                r["name"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("shard_claim")
            })
            .map(|r| {
                let fields = &r["fields"];
                [&r["name"], &r["level"], &fields["shard"], &fields["reason"]]
                    .map(|v| v.as_str().unwrap_or("-"))
                    .join(" ")
            })
            .collect()
    }

    #[tokio::test]
    async fn a_shard_that_stays_down_is_recorded_at_a_bounded_rate() {
        let down = Arc::new(AtomicUsize::new(1));
        let names = vec!["s0".to_string(), "s1".to_string()];
        let opener = Arc::new(Flaky(down.clone()));
        let store = Sharded::open_lazy(names, opener, 1, Router::Hash)
            .await
            .unwrap();
        let sink = Arc::new(MemorySink::default());
        let tracer = Tracer::builder().sink(sink.clone()).build().unwrap();
        let start = Instant::now();
        let claims = |state: usize, at_s: u64, count: u32| {
            down.store(state, Ordering::SeqCst);
            let at = start + Duration::from_secs(at_s);
            let store = &store;
            let claim = async move {
                for _ in 0..count {
                    let _ = store.claim_at(10, 1_000, at).await;
                }
            };
            tracer.in_scope(claim)
        };
        let failed = |why: &str| format!("shard_claim_failed error s1 {why}");
        let recovered = "shard_claim_recovered warn s1 -".to_string();
        let mut expected = vec![failed("store")];
        claims(1, 0, 500).await;
        claims(1, 299, 500).await;
        assert_eq!(said(&sink), expected);
        claims(1, 300, 500).await;
        expected.push(failed("store"));
        assert_eq!(said(&sink), expected);
        claims(2, 301, 500).await;
        expected.push(failed("not_found"));
        assert_eq!(said(&sink), expected);
        claims(0, 302, 500).await;
        expected.push(recovered.clone());
        assert_eq!(said(&sink), expected);
        for _ in 0..50 {
            claims(1, 303, 1).await;
            claims(0, 303, 1).await;
        }
        assert_eq!(said(&sink), expected, "a shard that flaps stays quiet");
        claims(1, 700, 500).await;
        claims(0, 701, 500).await;
        expected.extend([failed("store"), recovered]);
        assert_eq!(said(&sink), expected);
    }
}
