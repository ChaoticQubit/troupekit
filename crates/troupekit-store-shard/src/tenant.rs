use crate::{Sharded, TENANT_PREFIX, check_name, is_derived};
use async_trait::async_trait;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::message::Message;
use troupekit_core::store::{
    BlobStore, BranchWrite, Checkpoint, CheckpointStore, ForkLink, JobQueue, JobState, Lease,
    MemoryLog,
};

/// One tenant's side of a `Router::Directory` store. Every run saved
/// through it is assigned to the tenant at its first write, so runs the
/// engines start or fork while using this view (kit and runner starts,
/// forks) land on the tenant's shard without naming a tenant. A run
/// derived from another run (a child or member run) is bound by
/// `adopt_child` and refused by a direct write. A run of another tenant reads as empty and refuses
/// writes, even on the same shard. Log names and blob paths are kept under `tenant:<id>:`. Use it
/// for every slot where a tenant's runs start, fork or run inline. Its
/// job queue enqueues and settles this tenant's jobs but refuses
/// `claim_due`: workers serve every tenant, so they work the queue on the
/// `Sharded` store, which finds each run's shard from its tenant row.
#[derive(Clone)]
pub struct TenantView {
    store: Sharded,
    tenant: String,
    prefix: String,
    index: usize,
}

impl std::fmt::Debug for TenantView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantView")
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

impl Sharded {
    /// The view of tenant `id`. Output: the view, or `CoreError::Store`
    /// under `Router::Hash` or for a tenant not in the directory.
    pub fn tenant(&self, id: &str) -> Result<TenantView, CoreError> {
        check_name("tenant id", id)?;
        let index = self.tenant_index(id)?;
        Ok(TenantView {
            store: self.clone(),
            tenant: id.to_string(),
            prefix: format!("{TENANT_PREFIX}{id}:"),
            index,
        })
    }
}

impl TenantView {
    /// Returns the tenant id.
    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    /// The tenant row of run `run_id` as this tenant sees it: `None` for a
    /// run with no tenant, `Some(true)` for its own, `Some(false)` for
    /// another tenant's. Output: that, or the store's error.
    async fn tenancy(&self, run_id: RunId) -> Result<Option<bool>, CoreError> {
        Ok(self
            .store
            .tenant_of(run_id)
            .await?
            .map(|t| t == self.tenant))
    }

    /// Whether run `run_id` is this tenant's. Reads of any other run see
    /// an empty run, so they neither confirm that another tenant's run
    /// exists nor name its tenant. Output: the answer, or the store's error.
    async fn owned(&self, run_id: RunId) -> Result<bool, CoreError> {
        Ok(self.tenancy(run_id).await? == Some(true))
    }

    /// The error for a write to run `run_id`, which is not this tenant's.
    /// It names only this tenant.
    fn foreign(&self, run_id: RunId) -> CoreError {
        CoreError::Store(format!(
            "run {run_id} is not a run of tenant `{}`",
            self.tenant
        ))
    }

    /// Assigns run `run_id` to this tenant unless it already is, then
    /// checks the routing agrees. Called before every write. Output: `Ok`,
    /// or `CoreError::Store` for another tenant's run or a run `assign`
    /// refuses.
    async fn claim(&self, run_id: RunId) -> Result<(), CoreError> {
        match self.tenancy(run_id).await? {
            Some(true) => {}
            Some(false) => return Err(self.foreign(run_id)),
            None if is_derived(run_id) => {
                return Err(CoreError::Store(format!(
                    "run {run_id} is derived from another run: only `adopt_child` binds it to tenant `{}`",
                    self.tenant
                )));
            }
            None => self.store.assign(run_id, &self.tenant).await?,
        }
        assert_eq!(self.store.tenant_index(&self.tenant)?, self.index);
        Ok(())
    }

    /// Checks that run `run_id` is this tenant's. Output: `Ok`, or
    /// `CoreError::Store` for a run of another tenant or with none.
    async fn own(&self, run_id: RunId) -> Result<(), CoreError> {
        if self.owned(run_id).await? {
            Ok(())
        } else {
            Err(self.foreign(run_id))
        }
    }

    /// Puts `name` under this tenant's prefix. A name already under it is
    /// kept; another tenant's prefix is refused.
    fn name(&self, name: &str) -> Result<String, CoreError> {
        if name.starts_with(&self.prefix) {
            return Ok(name.to_string());
        }
        if name.starts_with(TENANT_PREFIX) {
            return Err(CoreError::Store(format!(
                "tenant `{}` cannot use another tenant's name",
                self.tenant
            )));
        }
        Ok(format!("{}{name}", self.prefix))
    }
}

#[async_trait]
impl CheckpointStore for TenantView {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.claim(cp.run_id).await?;
        self.store.save(cp).await
    }

    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        if !self.owned(run_id).await? {
            return Ok(None);
        }
        self.store.latest(run_id).await
    }

    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        if !self.owned(run_id).await? {
            return Ok(Vec::new());
        }
        self.store.history(run_id).await
    }

    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        if !self.owned(run_id).await? {
            return Ok(None);
        }
        self.store.at(run_id, step).await
    }

    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        if keep_last == 0 {
            return Err(CoreError::Store(
                "prune keep_last must be at least 1".into(),
            ));
        }
        if !self.owned(run_id).await? {
            return Ok(0);
        }
        self.store.prune(run_id, keep_last).await
    }

    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.claim(run_id).await?;
        self.store.save_branch(run_id, step, write).await
    }

    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        if !self.owned(run_id).await? {
            return Ok(Vec::new());
        }
        self.store.branch_writes(run_id, step).await
    }

    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        if !self.owned(run_id).await? {
            return Ok(0);
        }
        self.store.drop_branch_writes(run_id, below).await
    }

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
        self.own(parent).await?;
        match self.tenancy(child).await? {
            Some(true) => Ok(()),
            Some(false) => Err(self.foreign(child)),
            None => self.store.adopt_child(parent, key, child).await,
        }
    }

    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        if !self.owned(link.parent()).await? {
            return Err(CoreError::Store(format!(
                "fork parent {} is not a run of tenant `{}`",
                link.parent(),
                self.tenant
            )));
        }
        self.claim(link.child()).await?;
        self.store.link_fork(link).await
    }

    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        if !self.owned(parent).await? {
            return Ok(Vec::new());
        }
        self.store.forks(parent).await
    }
}

#[async_trait]
impl MemoryLog for TenantView {
    async fn append(
        &self,
        log: &str,
        expected_len: u64,
        entries: Vec<Message>,
    ) -> Result<u64, CoreError> {
        self.store
            .append(&self.name(log)?, expected_len, entries)
            .await
    }

    async fn read(&self, log: &str) -> Result<Vec<Message>, CoreError> {
        self.store.read(&self.name(log)?).await
    }
}

#[async_trait]
impl BlobStore for TenantView {
    async fn put(&self, path: &str, bytes: Vec<u8>) -> Result<(), CoreError> {
        self.store.put(&self.name(path)?, bytes).await
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, CoreError> {
        self.store.get(&self.name(path)?).await
    }
}

#[async_trait]
impl JobQueue for TenantView {
    async fn enqueue(&self, run_id: RunId, due_ms: i64) -> Result<(), CoreError> {
        self.own(run_id).await?;
        self.store.enqueue(run_id, due_ms).await
    }

    async fn claim_due(&self, _limit: usize, _lease_ms: i64) -> Result<Vec<Lease>, CoreError> {
        Err(CoreError::Store(format!(
            "tenant view `{}` does not claim jobs; run workers on the Sharded store",
            self.tenant
        )))
    }

    async fn complete(&self, lease: &Lease) -> Result<(), CoreError> {
        self.own(lease.run_id).await?;
        self.store.complete(lease).await
    }

    async fn fail(&self, lease: &Lease, error: &str) -> Result<(), CoreError> {
        self.own(lease.run_id).await?;
        self.store.fail(lease, error).await
    }

    async fn retry(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.own(lease.run_id).await?;
        self.store.retry(lease, due_ms).await
    }

    async fn reschedule(&self, lease: &Lease, due_ms: i64) -> Result<(), CoreError> {
        self.own(lease.run_id).await?;
        self.store.reschedule(lease, due_ms).await
    }

    async fn claim(
        &self,
        run_id: RunId,
        lease_ms: i64,
    ) -> Result<Option<(Lease, Option<JobState>)>, CoreError> {
        self.own(run_id).await?;
        self.store.claim(run_id, lease_ms).await
    }

    fn renews(&self) -> bool {
        self.store.renews()
    }

    async fn renew(&self, lease: &Lease, lease_ms: i64) -> Result<(), CoreError> {
        self.own(lease.run_id).await?;
        self.store.renew(lease, lease_ms).await
    }

    async fn lease_left_ms(&self, run_id: RunId) -> Result<Option<i64>, CoreError> {
        self.own(run_id).await?;
        self.store.lease_left_ms(run_id).await
    }
}
