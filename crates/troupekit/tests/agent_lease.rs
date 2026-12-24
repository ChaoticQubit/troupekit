use crate::lease::{Flaky, LEASE_MS, NoRenew, START_MS, Shaky, lease_wait};
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use troupekit::agent::{AgentRun, Limits, PeriodLimit};
use troupekit::core::clock::FixedClock;
use troupekit::core::error::{CoreError, ProviderError};
use troupekit::core::event::Usage;
use troupekit::core::ids::RunId;
use troupekit::core::inmem::InMemCheckpoints;
use troupekit::core::message::{ContentPart, Message, Role};
use troupekit::core::store::{
    BranchWrite, Checkpoint, CheckpointStore, ForkLink, JobQueue, UsageLedger,
};
use troupekit::graph::testing::text_reply;
use troupekit::host::InMemQueue;
use troupekit::providers::{
    CompletionRequest, CompletionResponse, Delta, Model, Price, StopReason,
};
use troupekit::{Agent, Crew, Graph, KitError, Progress, Storage, Task};
use troupekit_kit::TeamMode;

/// What one call costs at `PRICE`: 10 input tokens at 1 micro-USD and 5
/// output tokens at 2.
const CALL_COST: u64 = 20;

const PRICE: Price = Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

/// A model that answers `reply`; while `hold` is set a call notifies
/// `entered` and waits for `open`, so a test acts mid call. Counts calls.
struct Gated {
    reply: String,
    hold: AtomicBool,
    entered: Notify,
    open: Notify,
    calls: AtomicUsize,
}

impl Gated {
    fn new(reply: &str, hold: bool) -> Arc<Gated> {
        Arc::new(Gated {
            reply: reply.to_string(),
            hold: AtomicBool::new(hold),
            entered: Notify::new(),
            open: Notify::new(),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> u64 {
        u64::try_from(self.calls.load(Ordering::SeqCst)).unwrap()
    }

    async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("the model call started");
    }
}

#[async_trait]
impl Model for Gated {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(
        &self,
        _req: &CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.hold.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.open.notified().await;
        }
        text_reply(&self.reply, 10)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

/// An in-memory store that keeps the ids of the runs saved, in the order
/// first saved, so a test learns a team run's and its members' ids.
#[derive(Default)]
struct Seen {
    inner: InMemCheckpoints,
    ids: Mutex<Vec<RunId>>,
}

impl Seen {
    fn first(&self) -> RunId {
        self.nth(0).expect("a run was saved")
    }

    fn nth(&self, n: usize) -> Option<RunId> {
        self.ids.lock().unwrap().get(n).copied()
    }

    /// Returns the latest checkpoint of the run agent `name` saved, if
    /// one is an agent run of that persona.
    async fn agent_run(&self, name: &str) -> Option<Checkpoint> {
        let ids = self.ids.lock().unwrap().clone();
        for id in ids {
            let Some(saved) = self.inner.latest(id).await.unwrap() else {
                continue;
            };
            if AgentRun::from_checkpoint(&saved).is_ok_and(|run| run.persona() == name) {
                return Some(saved);
            }
        }
        None
    }
}

#[async_trait]
impl CheckpointStore for Seen {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        {
            let mut ids = self.ids.lock().unwrap();
            if !ids.contains(&cp.run_id) {
                ids.push(cp.run_id);
            }
        }
        self.inner.save(cp).await
    }
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.latest(run_id).await
    }
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.inner.history(run_id).await
    }
    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        self.inner.at(run_id, step).await
    }
    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        self.inner.prune(run_id, keep_last).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.inner.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.inner.branch_writes(run_id, step).await
    }
    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.inner.drop_branch_writes(run_id, below).await
    }
    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        self.inner.link_fork(link).await
    }
    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        self.inner.forks(parent).await
    }
}

/// One store, one queue on a fixed clock and one ledger, as one database
/// serves kit agents in several processes.
struct Shared {
    clock: Arc<FixedClock>,
    store: Arc<Seen>,
    queue: Arc<InMemQueue>,
    ledger: Arc<Shaky>,
}

impl Shared {
    fn new() -> Self {
        let clock = Arc::new(FixedClock::new(START_MS));
        Shared {
            queue: Arc::new(InMemQueue::new(clock.clone())),
            clock,
            store: Arc::new(Seen {
                inner: InMemCheckpoints::with_history(),
                ..Default::default()
            }),
            ledger: Arc::new(Shaky::default()),
        }
    }

    /// Returns an agent on `model` over this store and `queue`, recording
    /// spend under `user-1`, with no retries and the test lease length.
    fn agent(&self, name: &str, model: Arc<Gated>, queue: Arc<dyn JobQueue>) -> Agent {
        self.plain(name, model, queue).lease_ms(LEASE_MS)
    }

    /// Returns the agent `agent` returns with the default lease length.
    fn plain(&self, name: &str, model: Arc<Gated>, queue: Arc<dyn JobQueue>) -> Agent {
        Agent::new(name)
            .instructions("Answer.")
            .model("fake/m")
            .model_client(model)
            .price(PRICE)
            .retries(0)
            .limits(Limits {
                user: Some(PeriodLimit {
                    key: "user-1".into(),
                    max_usd_micros: 1_000_000,
                }),
                ..Default::default()
            })
            .ledger(self.ledger.clone())
            .checkpoints(Storage::custom_with_queue(self.store.clone(), queue))
    }

    /// Returns member `a` on `member`, priced and on no storage of its own.
    fn member(&self, member: Arc<Gated>) -> Agent {
        Agent::new("a")
            .instructions("Answer the task.")
            .role("A researcher.")
            .goal("Find facts.")
            .model("fake/m")
            .model_client(member)
            .price(PRICE)
    }

    /// Returns a route team over this store and queue: its leader `lead`
    /// sends every task to the one member `a`.
    fn team(&self, lead: Arc<Gated>, member: Arc<Gated>) -> Agent {
        self.crew(lead, member, TeamMode::Route, self.queue.clone())
    }

    /// Returns a team over this store and `queue` in `mode`: its leader on
    /// `lead` and the one member `a` on `member`.
    fn crew(
        &self,
        lead: Arc<dyn Model>,
        member: Arc<Gated>,
        mode: TeamMode,
        queue: Arc<dyn JobQueue>,
    ) -> Agent {
        let a = Agent::new("a")
            .instructions("Answer the task.")
            .role("A researcher.")
            .goal("Find facts.")
            .model("fake/m")
            .model_client(member)
            .price(PRICE);
        Agent::new("lead")
            .instructions("Answer.")
            .model("fake/m")
            .model_client(lead)
            .price(PRICE)
            .retries(0)
            .limits(Limits {
                user: Some(PeriodLimit {
                    key: "user-1".into(),
                    max_usd_micros: 1_000_000,
                }),
                ..Default::default()
            })
            .ledger(self.ledger.clone())
            .checkpoints(Storage::custom_with_queue(self.store.clone(), queue))
            .lease_ms(LEASE_MS)
            .members([a], mode)
    }

    /// Waits until run `id` has no job, as once its lease ended.
    async fn freed(&self, id: RunId) {
        let freed = tokio::time::timeout(Duration::from_secs(5), async {
            while self.queue.job(id).is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            freed.is_ok(),
            "the lease outlived its run: {:?}",
            self.queue.job(id)
        );
    }

    async fn spent(&self) -> u64 {
        self.ledger.period_total("user-1").await.unwrap()
    }
}

/// A leader model that hands the task to member `a` with
/// `delegate_work`, then answers with the member's reply. Counts calls.
#[derive(Default)]
struct Manager {
    calls: AtomicUsize,
}

impl Manager {
    fn calls(&self) -> u64 {
        u64::try_from(self.calls.load(Ordering::SeqCst)).unwrap()
    }
}

#[async_trait]
impl Model for Manager {
    fn id(&self) -> &str {
        "fake/m"
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let answered = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|p| matches!(p, ContentPart::ToolResult { .. }));
        if answered {
            return text_reply("managed", 10);
        }
        let call = ContentPart::ToolCall {
            id: "c1".into(),
            name: "delegate_work".into(),
            arguments: serde_json::json!({"coworker": "a", "task": "find it"}),
        };
        Ok(CompletionResponse {
            message: Message::new(Role::Assistant, vec![call]).unwrap(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            },
            stop: StopReason::ToolUse,
        })
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

fn route() -> Arc<Gated> {
    Gated::new(r#"{"next":"a","reason":"research"}"#, false)
}

/// Dropping a resume while its model call runs leaves the call running
/// under the run's lease: no other holder takes the run meanwhile, the
/// call is recorded once, and the lease ends after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_agent_call_keeps_its_lease_until_the_call_ends() {
    let shared = Shared::new();
    let model = Gated::new("done", true);
    let built = shared
        .agent("solo", model.clone(), shared.queue.clone())
        .build()
        .await
        .unwrap();
    let id = built.start("hi").await.unwrap();
    let kit = built.clone();
    let stepping = tokio::spawn(async move { kit.resume(id).await });
    model.entered().await;
    stepping.abort();
    assert!(stepping.await.unwrap_err().is_cancelled());
    assert!(
        shared.queue.claim(id, LEASE_MS).await.unwrap().is_none(),
        "another holder took a run whose dropped call still runs"
    );
    model.open.notify_one();
    shared.freed(id).await;
    assert_eq!(model.calls(), 1);
    assert_eq!(shared.spent().await, CALL_COST);
}

/// An agent call that runs past its lease length keeps the run's job, and
/// once it ends its spend is in the saved run's usage and the ledger once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_call_longer_than_its_lease_keeps_the_job_and_its_spend() {
    let shared = Shared::new();
    let model = Gated::new("done", true);
    let built = shared
        .agent("solo", model.clone(), shared.queue.clone())
        .build()
        .await
        .unwrap();
    let id = built.start("hi").await.unwrap();
    let kit = built.clone();
    let stepping = tokio::spawn(async move { kit.resume(id).await });
    model.entered().await;
    for _ in 0..3 {
        shared.clock.advance(LEASE_MS - 1);
        tokio::time::sleep(lease_wait()).await;
    }
    assert!(
        shared
            .queue
            .claim_due(10, LEASE_MS)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        shared.queue.claim(id, LEASE_MS).await.unwrap().is_none(),
        "another holder took a run whose call outlasted one lease"
    );
    model.open.notify_one();
    assert_eq!(stepping.await.unwrap().unwrap(), "done");
    let saved = shared.store.latest(id).await.unwrap().unwrap();
    let run = AgentRun::from_checkpoint(&saved).unwrap();
    assert_eq!(
        run.usage().cost_usd_micros,
        CALL_COST,
        "the run cap counts the call"
    );
    assert_eq!(shared.spent().await, CALL_COST);
    assert_eq!(shared.queue.job(id), None);
}

/// A renew that fails while an agent call runs ends the run as lost
/// before the call is saved: the run stays at its start, and the call is
/// in the ledger once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_renew_mid_agent_call_saves_nothing_and_records_once() {
    let shared = Shared::new();
    let model = Gated::new("done", true);
    let flaky = Arc::new(Flaky {
        inner: shared.queue.clone(),
        refuse: AtomicBool::new(false),
    });
    let built = shared
        .agent("solo", model.clone(), flaky.clone())
        .build()
        .await
        .unwrap();
    let id = built.start("hi").await.unwrap();
    let kit = built.clone();
    let stepping = tokio::spawn(async move { kit.resume(id).await });
    model.entered().await;
    flaky.refuse.store(true, Ordering::SeqCst);
    tokio::time::sleep(lease_wait()).await;
    model.open.notify_one();
    let ran = stepping.await.unwrap();
    assert!(
        matches!(&ran, Err(KitError::LeaseLost { run_id, .. }) if *run_id == id),
        "{ran:?}"
    );
    assert_eq!(shared.store.latest(id).await.unwrap().unwrap().step, 0);
    assert_eq!(shared.spent().await, CALL_COST);
}

/// An agent on a queue that cannot renew leases is refused before its
/// first call, with an error naming the queue type.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_on_a_queue_that_cannot_renew_is_refused() {
    let shared = Shared::new();
    let model = Gated::new("done", false);
    let built = shared
        .agent(
            "solo",
            model.clone(),
            Arc::new(NoRenew(shared.queue.clone())),
        )
        .build()
        .await
        .unwrap();
    let ran = built.run_with("hi").await;
    assert!(
        matches!(&ran, Err(e) if e.to_string().contains("does not renew leases") && e.to_string().contains("NoRenew")),
        "{ran:?}"
    );
    assert_eq!(model.calls(), 0, "a call ran");
}

/// A run whose process died holding its lease is refused to an agent,
/// naming the run and about how long its lease has left, and a window
/// returns Pending; once the lease ends the run resumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_a_dead_process_held_is_refused_until_its_lease_ends() {
    let shared = Shared::new();
    let model = Gated::new("done", false);
    let built = shared
        .agent("solo", model.clone(), shared.queue.clone())
        .build()
        .await
        .unwrap();
    let id = built.start("hi").await.unwrap();
    let (_dead, prior) = shared.queue.claim(id, LEASE_MS).await.unwrap().unwrap();
    assert_eq!(prior, None);
    shared.clock.advance(LEASE_MS / 2);
    let window = built.resume_for(id, Duration::from_secs(1)).await;
    assert!(
        matches!(window, Ok(Progress::Pending { run_id }) if run_id == id),
        "{window:?}"
    );
    let refused = built.resume(id).await;
    let Err(KitError::Config { message, .. }) = &refused else {
        panic!("{refused:?}");
    };
    for part in [
        id.to_string().as_str(),
        "ends in about 1 s",
        "wait and retry",
    ] {
        assert!(message.contains(part), "{part} missing from: {message}");
    }
    assert_eq!(model.calls(), 0, "a held run was stepped");
    shared.clock.advance(LEASE_MS / 2);
    assert_eq!(built.resume(id).await.unwrap(), "done");
    assert_eq!(shared.queue.job(id), None);
}

/// Dropping a team run while a member's model call runs (#238) lets the
/// call finish on the run's detached task: every call is in the ledger
/// once, no other holder takes the run meanwhile, the run stops before
/// another member step, and the lease ends after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_team_run_records_its_member_call_once() {
    let shared = Shared::new();
    let (lead, member) = (route(), Gated::new("found", true));
    let built = shared
        .team(lead.clone(), member.clone())
        .build()
        .await
        .unwrap();
    let kit = built.clone();
    let running = tokio::spawn(async move { kit.run_with("research it").await });
    member.entered().await;
    let id = shared.store.first();
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    assert!(
        shared.queue.claim(id, LEASE_MS).await.unwrap().is_none(),
        "another holder took a team run whose member call still runs"
    );
    member.open.notify_one();
    shared.freed(id).await;
    assert_eq!(member.calls(), 1, "the dropped run stepped on");
    assert_eq!(shared.spent().await, CALL_COST * (lead.calls() + 1));
}

/// While a team run steps, its lease keeps every other holder out: no
/// worker takes its job and no other process claims it, also once a
/// member call has run past the lease length; the run then ends with
/// every call in the ledger once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_run_keeps_its_lease_past_its_length() {
    let shared = Shared::new();
    let (lead, member) = (route(), Gated::new("found", true));
    let built = shared
        .team(lead.clone(), member.clone())
        .build()
        .await
        .unwrap();
    let kit = built.clone();
    let running = tokio::spawn(async move { kit.run_with("research it").await });
    member.entered().await;
    let id = shared.store.first();
    for _ in 0..3 {
        shared.clock.advance(LEASE_MS - 1);
        tokio::time::sleep(lease_wait()).await;
        assert!(
            shared
                .queue
                .claim_due(10, LEASE_MS)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            shared.queue.claim(id, LEASE_MS).await.unwrap().is_none(),
            "another holder took a team run in flight"
        );
    }
    member.hold.store(false, Ordering::SeqCst);
    member.open.notify_one();
    let outcome = running.await.unwrap().unwrap();
    assert_eq!(outcome.run_id(), id);
    let calls = lead.calls() + member.calls();
    assert_eq!(outcome.usage().cost_usd_micros, CALL_COST * calls);
    assert_eq!(shared.spent().await, CALL_COST * calls);
    assert_eq!(shared.queue.job(id), None);
}

/// A team run whose lease is lost while a member's model call runs never
/// saves the member's step: the member's save is refused as the team's
/// is, the run ends as lost, and every call is in the ledger once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_step_of_a_lost_team_run_is_not_saved() {
    let shared = Shared::new();
    let (lead, member) = (Arc::new(Manager::default()), Gated::new("found", true));
    let flaky = Arc::new(Flaky {
        inner: shared.queue.clone(),
        refuse: AtomicBool::new(false),
    });
    let built = shared
        .crew(
            lead.clone(),
            member.clone(),
            TeamMode::Coordinate,
            flaky.clone(),
        )
        .build()
        .await
        .unwrap();
    let kit = built.clone();
    let running = tokio::spawn(async move { kit.run_with("find it").await });
    member.entered().await;
    let id = shared.store.first();
    let member_run = shared.store.nth(1).expect("the member saved its start");
    flaky.refuse.store(true, Ordering::SeqCst);
    tokio::time::sleep(lease_wait()).await;
    member.open.notify_one();
    let ran = running.await.unwrap();
    assert!(
        matches!(&ran, Err(KitError::LeaseLost { run_id, .. }) if *run_id == id),
        "{ran:?}"
    );
    let saved = shared.store.latest(member_run).await.unwrap().unwrap();
    assert_eq!(saved.step, 0, "a lost team run saved its member's step");
    assert_eq!(member.calls(), 1);
    assert_eq!(
        shared.spent().await,
        CALL_COST * (lead.calls() + member.calls())
    );
}

/// A team run another holder leases is refused to `resume`, naming the
/// run and that another worker holds it, and runs no call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_run_another_holder_leases_is_refused() {
    let shared = Shared::new();
    let (lead, member) = (route(), Gated::new("found", false));
    let built = shared
        .team(lead.clone(), member.clone())
        .build()
        .await
        .unwrap();
    built.run_with("research it").await.unwrap();
    let id = shared.store.first();
    let calls = lead.calls() + member.calls();
    let (_other, _) = shared.queue.claim(id, LEASE_MS).await.unwrap().unwrap();
    let refused = built.resume(id).await;
    let Err(KitError::Config { message, .. }) = &refused else {
        panic!("{refused:?}");
    };
    for part in [id.to_string().as_str(), "held by another worker"] {
        assert!(message.contains(part), "{part} missing from: {message}");
    }
    assert_eq!(
        lead.calls() + member.calls(),
        calls,
        "a held run was stepped"
    );
}

/// An agent leases its run for 30 s unless it sets `lease_ms`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_leases_for_30_s_by_default() {
    let shared = Shared::new();
    let model = Gated::new("done", true);
    let built = shared
        .plain("solo", model.clone(), shared.queue.clone())
        .build()
        .await
        .unwrap();
    let id = built.start("hi").await.unwrap();
    let kit = built.clone();
    let stepping = tokio::spawn(async move { kit.resume(id).await });
    model.entered().await;
    assert_eq!(shared.queue.lease_left_ms(id).await.unwrap(), Some(30_000));
    model.open.notify_one();
    assert_eq!(stepping.await.unwrap().unwrap(), "done");
}

/// Starts `run`, then loses its lease while member `a`'s model call runs:
/// the member's step is not saved, the run ends as lost, and every call
/// is in the ledger once. Input: the shared store, the run's queue, the
/// leader's and the member's models, and the run.
async fn lose_mid_member_call<T: std::fmt::Debug + Send + 'static>(
    shared: &Shared,
    flaky: &Flaky,
    lead: &Manager,
    member: &Gated,
    running: tokio::task::JoinHandle<Result<T, KitError>>,
) {
    member.entered().await;
    let started = shared
        .store
        .agent_run("a")
        .await
        .expect("the member saved its start");
    assert_eq!(started.step, 0);
    flaky.refuse.store(true, Ordering::SeqCst);
    tokio::time::sleep(lease_wait()).await;
    member.open.notify_one();
    let ran = running.await.unwrap();
    assert!(matches!(&ran, Err(KitError::LeaseLost { .. })), "{ran:?}");
    let saved = shared.store.agent_run("a").await.unwrap();
    assert_eq!(saved.step, 0, "a lost run saved its member's step");
    assert_eq!(member.calls(), 1);
    assert_eq!(
        shared.spent().await,
        CALL_COST * (lead.calls() + member.calls())
    );
}

/// A kit graph whose lease is lost while a crew member's model call runs
/// never saves the member's step, and records every call once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delegate_step_of_a_lost_graph_run_is_not_saved() {
    let shared = Shared::new();
    let (lead, member) = (Arc::new(Manager::default()), Gated::new("found", true));
    let flaky = Arc::new(Flaky {
        inner: shared.queue.clone(),
        refuse: AtomicBool::new(false),
    });
    let manager = Agent::new("lead")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(lead.clone())
        .price(PRICE);
    let crew = Crew::hierarchical(manager).task(Task::new(
        "find",
        shared.member(member.clone()),
        "Find it.",
    ));
    let built = Graph::new("crewed")
        .crew("crew", crew)
        .checkpoints(Storage::custom_with_queue(
            shared.store.clone(),
            flaky.clone(),
        ))
        .lease_ms(LEASE_MS)
        .ledger(shared.ledger.clone())
        .limits(Limits {
            user: Some(PeriodLimit {
                key: "user-1".into(),
                max_usd_micros: 1_000_000,
            }),
            ..Default::default()
        })
        .build()
        .await
        .unwrap();
    let running = tokio::spawn(async move { built.run_with("find it").await });
    lose_mid_member_call(&shared, &flaky, &lead, &member, running).await;
}

/// An agent whose lease is lost while a delegate member's model call runs
/// never saves the member's step, and records every call once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delegate_step_of_a_lost_agent_run_is_not_saved() {
    let shared = Shared::new();
    let (lead, member) = (Arc::new(Manager::default()), Gated::new("found", true));
    let flaky = Arc::new(Flaky {
        inner: shared.queue.clone(),
        refuse: AtomicBool::new(false),
    });
    let built = Agent::new("lead")
        .instructions("Answer.")
        .model("fake/m")
        .model_client(lead.clone())
        .price(PRICE)
        .retries(0)
        .limits(Limits {
            user: Some(PeriodLimit {
                key: "user-1".into(),
                max_usd_micros: 1_000_000,
            }),
            ..Default::default()
        })
        .ledger(shared.ledger.clone())
        .checkpoints(Storage::custom_with_queue(
            shared.store.clone(),
            flaky.clone(),
        ))
        .lease_ms(LEASE_MS)
        .delegates([shared.member(member.clone())])
        .build()
        .await
        .unwrap();
    let running = tokio::spawn(async move { built.run_with("find it").await });
    lose_mid_member_call(&shared, &flaky, &lead, &member, running).await;
}

/// An agent whose lease is under the 1000 ms floor is refused at build,
/// naming the floor, also for 0 and -1, which no longer panic; at the
/// floor it builds.
#[tokio::test]
async fn an_agent_lease_under_the_floor_is_refused_at_build() {
    let shared = Shared::new();
    let model = Gated::new("done", false);
    let agent = || shared.plain("solo", model.clone(), shared.queue.clone());
    for low in [999, 0, -1] {
        let refused = agent().lease_ms(low).build().await;
        let Err(KitError::Config { message, .. }) = &refused else {
            panic!("{:?}", refused.err());
        };
        assert!(
            message.contains(&low.to_string()) && message.contains("1000"),
            "{message}"
        );
    }
    assert!(agent().lease_ms(1_000).build().await.is_ok());
}
