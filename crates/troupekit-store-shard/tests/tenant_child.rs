use serde_json::json;
use std::sync::Arc;
use troupekit_agent::Limits;
use troupekit_core::error::CoreError;
use troupekit_core::ids::RunId;
use troupekit_core::inmem::{InMemBlobs, InMemCheckpoints, InMemMemory};
use troupekit_core::store::{BranchWrite, Checkpoint, CheckpointStore, ForkLink, JobQueue};
use troupekit_graph::testing::{FnModel, FnTool, text_reply};
use troupekit_graph::{Flow, GraphRun};
use troupekit_host::{InMemQueue, Runner, TickOptions};
use troupekit_store_shard::{Directory, Router, Shard, Sharded, TenantView};
use troupekit_tools::{ToolOutput, ToolRegistry};

const PRICE: troupekit_providers::Price = troupekit_providers::Price {
    input_usd_micros_per_mtok: 1_000_000,
    output_usd_micros_per_mtok: 2_000_000,
    verified: true,
    long_context: None,
    search_usd_micros: 0,
    cache_read_usd_micros_per_mtok: None,
    cache_write_usd_micros_per_mtok: None,
};

const NEST: &str = "name = 'nest'\nstart = 'seed'\n[state]\ngoal = 'string'\na = 'string?'\n[[nodes]]\nid = 'seed'\nkind = 'tool'\ntool = 'seed'\n[[nodes]]\nid = 'f'\nkind = 'flow'\nflow = 'kid'\nreturns = 'out'\nwrites = 'a'\n[[nodes]]\nid = 'done'\nkind = 'end'\n[[edges]]\nfrom = 'seed'\nto = 'f'\n[[edges]]\nfrom = 'f'\nto = 'done'\n";

const KID: &str = "name = 'kid'\nstart = 'k1'\n[state]\nout = 'string?'\nother = 'string?'\n[[nodes]]\nid = 'k1'\nkind = 'tool'\ntool = 'fast'\nwrites = 'other'\n[[nodes]]\nid = 'k2'\nkind = 'tool'\ntool = 'fast'\nwrites = 'out'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k1'\nto = 'k2'\n[[edges]]\nfrom = 'k2'\nto = 'e'\n";

struct KidIo(Arc<troupekit_graph::SimpleGraphIo>);

#[async_trait::async_trait]
impl troupekit_graph::GraphIo for KidIo {
    fn agent(&self) -> &dyn troupekit_agent::AgentIo {
        self.0.agent()
    }
    async fn persona(
        &self,
        name: &str,
    ) -> Result<troupekit_agent::Persona, troupekit_agent::AgentError> {
        self.0.persona(name).await
    }
    fn conditions(&self) -> &troupekit_graph::Conditions {
        self.0.conditions()
    }
    async fn flow(&self, _name: &str) -> Result<Flow, troupekit_graph::GraphError> {
        Flow::parse("test/kid.toml", KID)
            .map_err(|e| troupekit_graph::GraphError::Setup(e.to_string()))
    }
}

type Writes = Arc<std::sync::Mutex<Vec<(usize, RunId)>>>;

struct Rec(usize, Arc<InMemCheckpoints>, Writes, Writes);

#[async_trait::async_trait]
impl CheckpointStore for Rec {
    async fn save(&self, cp: Checkpoint) -> Result<(), CoreError> {
        self.2.lock().unwrap().push((self.0, cp.run_id));
        self.1.save(cp).await
    }
    async fn latest(&self, run_id: RunId) -> Result<Option<Checkpoint>, CoreError> {
        self.3.lock().unwrap().push((self.0, run_id));
        self.1.latest(run_id).await
    }
    async fn history(&self, run_id: RunId) -> Result<Vec<Checkpoint>, CoreError> {
        self.3.lock().unwrap().push((self.0, run_id));
        self.1.history(run_id).await
    }
    async fn at(&self, run_id: RunId, step: u64) -> Result<Option<Checkpoint>, CoreError> {
        self.3.lock().unwrap().push((self.0, run_id));
        self.1.at(run_id, step).await
    }
    async fn prune(&self, run_id: RunId, keep_last: u64) -> Result<u64, CoreError> {
        self.1.prune(run_id, keep_last).await
    }
    async fn save_branch(
        &self,
        run_id: RunId,
        step: u64,
        write: BranchWrite,
    ) -> Result<bool, CoreError> {
        self.2.lock().unwrap().push((self.0, run_id));
        self.1.save_branch(run_id, step, write).await
    }
    async fn branch_writes(&self, run_id: RunId, step: u64) -> Result<Vec<BranchWrite>, CoreError> {
        self.3.lock().unwrap().push((self.0, run_id));
        self.1.branch_writes(run_id, step).await
    }
    async fn drop_branch_writes(&self, run_id: RunId, below: u64) -> Result<u64, CoreError> {
        self.1.drop_branch_writes(run_id, below).await
    }
    async fn link_fork(&self, link: ForkLink) -> Result<bool, CoreError> {
        self.1.link_fork(link).await
    }
    async fn forks(&self, parent: RunId) -> Result<Vec<ForkLink>, CoreError> {
        self.1.forks(parent).await
    }
}

struct Env {
    writes: Writes,
    reads: Writes,
    clock: Arc<troupekit_core::clock::FixedClock>,
    cps: Vec<Arc<InMemCheckpoints>>,
    sharded: Sharded,
    io: Arc<KidIo>,
}

async fn env(strict: bool) -> Env {
    let model = FnModel::new("fake/m", |_req| text_reply("{}", 1));
    let mut tools = ToolRegistry::new();
    tools
        .register(FnTool::new("seed", |_, _| async {
            Ok(ToolOutput::text("go"))
        }))
        .unwrap();
    tools
        .register(FnTool::new("fast", |_, _| async {
            Ok(ToolOutput::text("A"))
        }))
        .unwrap();
    let clock = Arc::new(troupekit_core::clock::FixedClock::new(1_000_000));
    let mut agent =
        troupekit_agent::SimpleIo::new(tools).with_model("fake/m", Arc::new(model), PRICE);
    agent.clock = clock.clone();
    let graph_io = Arc::new(troupekit_graph::SimpleGraphIo::new(
        Arc::new(agent),
        troupekit_agent::PersonaLoader::new(Vec::new()),
    ));
    let cps: Vec<Arc<InMemCheckpoints>> = (0..3)
        .map(|_| Arc::new(InMemCheckpoints::with_history()))
        .collect();
    let names = ["main", "a-db", "b-db"];
    let writes = Writes::default();
    let reads = Writes::default();
    let shards = (0..3)
        .map(|i| {
            Shard::from_parts(
                names[i],
                Arc::new(Rec(i, cps[i].clone(), writes.clone(), reads.clone()))
                    as Arc<dyn CheckpointStore>,
                Arc::new(InMemMemory::default()),
                Arc::new(InMemBlobs::default()),
                Arc::new(InMemQueue::new(clock.clone())) as Arc<dyn JobQueue>,
            )
        })
        .collect();
    let mut dir = Directory::new("main")
        .tenant("a", "a-db")
        .tenant("b", "b-db");
    if strict {
        dir = dir.strict();
    }
    let sharded = Sharded::open(shards, Router::Directory(dir)).await.unwrap();
    Env {
        writes,
        reads,
        clock,
        cps,
        sharded,
        io: Arc::new(KidIo(graph_io)),
    }
}

impl Env {
    fn view(&self, tenant: &str) -> Arc<TenantView> {
        Arc::new(self.sharded.tenant(tenant).unwrap())
    }

    fn worker(&self) -> Runner {
        let all = Arc::new(self.sharded.clone());
        Runner::new(all.clone(), all, self.io.clone())
    }

    async fn start(&self, tenant: &str) -> RunId {
        let view = self.view(tenant);
        let flow = Flow::parse("test/nest.toml", NEST).unwrap();
        let input = [("goal".to_string(), json!("g"))].into_iter().collect();
        let run = GraphRun::start(flow, input, Limits::default(), self.io.as_ref())
            .await
            .unwrap();
        Runner::new(view.clone(), view, self.io.clone())
            .enqueue(&run)
            .await
            .unwrap();
        run.run_id()
    }

    async fn ticks(&self, n: usize) {
        let worker = self.worker();
        for _ in 0..n {
            let r = worker.tick(TickOptions::default()).await.unwrap();
            assert!(r.errors.is_empty(), "{:?}", r.errors);
            self.clock.advance(1_500);
        }
    }

    fn placed(&self, id: RunId) -> Vec<usize> {
        let mut out: Vec<usize> = self
            .writes
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, run)| *run == id)
            .map(|(shard, _)| *shard)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }
}

fn child_ids(parent: RunId) -> Vec<RunId> {
    (0..4)
        .map(|n| RunId::derived(parent, &format!("f:child:{n}")))
        .collect()
}

#[tokio::test]
async fn a_child_run_lands_on_its_parent_tenant_shard() {
    for strict in [false, true] {
        let e = env(strict).await;
        let a = e.start("a").await;
        e.ticks(6).await;
        let cp = e.cps[1].latest(a).await.unwrap().unwrap();
        assert_eq!(
            GraphRun::from_checkpoint(&cp).unwrap().state()["a"],
            "A",
            "strict={strict}"
        );
        let placed: Vec<_> = futures_placed(&e, &child_ids(a)).await;
        assert!(!placed.is_empty(), "strict={strict}: the child saved");
        assert!(
            placed.iter().all(|at| at == &vec![1]),
            "strict={strict}: {placed:?}"
        );
    }
}

async fn futures_placed(e: &Env, ids: &[RunId]) -> Vec<Vec<usize>> {
    let mut out = Vec::new();
    for id in ids {
        let at = e.placed(*id);
        if !at.is_empty() {
            out.push(at);
        }
    }
    out
}

#[tokio::test]
async fn another_tenant_cannot_squat_a_child_run_before_its_parent_makes_it() {
    for strict in [false, true] {
        let e = env(strict).await;
        let a = e.start("a").await;
        let vb = e.view("b");
        for c in child_ids(a) {
            assert!(
                vb.save_branch(c, 999, BranchWrite::new(0, "x", json!({})))
                    .await
                    .is_err(),
                "strict={strict}"
            );
        }
        e.ticks(6).await;
        let cp = e.cps[1].latest(a).await.unwrap().unwrap();
        assert_eq!(
            GraphRun::from_checkpoint(&cp).unwrap().state()["a"],
            "A",
            "strict={strict}"
        );
        for c in child_ids(a) {
            assert!(vb.latest(c).await.unwrap().is_none(), "strict={strict}");
            for step in 0..4 {
                assert!(vb.branch_writes(c, step).await.unwrap().is_empty());
            }
            assert!(!e.placed(c).contains(&2), "strict={strict}");
            assert!(vb.save(common_cp(c)).await.is_err(), "strict={strict}");
        }
    }
}

fn common_cp(run_id: RunId) -> Checkpoint {
    Checkpoint {
        run_id,
        step: 0,
        state: json!({}),
    }
}

#[tokio::test]
async fn a_fork_is_linked_to_its_parent_before_its_first_save() {
    let e = env(false).await;
    let a = e.start("a").await;
    e.ticks(6).await;
    let view = e.view("a");
    let runner = e.worker();
    let child = runner.fork(a, 1).await.unwrap();
    assert_eq!(e.placed(child), vec![1]);
    assert_eq!(
        view.forks(a).await.unwrap(),
        vec![ForkLink::new(child, a, 1)]
    );
}

#[tokio::test]
async fn a_member_run_lands_on_the_calling_tenant_shard() {
    use troupekit_agent::delegate::member_run_id;
    use troupekit_agent::{AgentTool, DelegateSettings, Persona, SimpleIo};
    use troupekit_tools::{Tool, ToolContext};
    for strict in [false, true] {
        let e = env(strict).await;
        let (va, vb) = (e.view("a"), e.view("b"));
        let parent = RunId::new();
        va.save(common_cp(parent)).await.unwrap();
        let model = Arc::new(FnModel::new("fake/m", |_req| text_reply("done", 1)));
        let io = Arc::new(SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE));
        let persona = Persona::parse(
            "test/helper.toml",
            "name = 'helper'\ndisplay_name = 'helper'\nrole = 'Helps.'\ngoal = 'An answer.'\ninstructions = 'Answer it.'\nmodel = 'fake/m'\n",
        )
        .unwrap();
        let settings = DelegateSettings::default().with_store(va.clone());
        let tool = AgentTool::new("helper", "Asks.", persona, io, settings).unwrap();
        let ctx = ToolContext::for_call(parent, 3, 0);
        let member = member_run_id(&ctx);
        assert!(vb.save(common_cp(member)).await.is_err(), "strict={strict}");
        let out = tool.call(json!({"task": "Go"}), &ctx).await.unwrap();
        assert!(!out.is_error, "strict={strict}: {}", out.content);
        assert_eq!(e.placed(member), vec![1], "strict={strict}");
        assert!(vb.latest(member).await.unwrap().is_none());
    }
}

const LEADER: &str = "name = 'writer'\ndisplay_name = 'W'\nrole = 'Writes.'\ngoal = 'Done.'\ninstructions = 'Do it.'\nmodel = 'fake/m'\n";
const HELPER: &str = "name = 'helper'\ndisplay_name = 'H'\nrole = 'Helps.'\ngoal = 'Answer.'\ninstructions = 'Help.'\nmodel = 'fake/h'\n";
const DESK: &str = "name = 'desk'\nstart = 'a'\n[state]\nout = 'string?'\n[[nodes]]\nid = 'a'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Write.'\nwrites = 'out'\ndelegates = ['helper']\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'a'\nto = 'e'\n";

const OUTER: &str = "name = 'outer'\nstart = 'f'\n[state]\na = 'string?'\n[[nodes]]\nid = 'f'\nkind = 'flow'\nflow = 'desk'\nreturns = 'out'\nwrites = 'a'\n[[nodes]]\nid = 'done'\nkind = 'end'\n[[edges]]\nfrom = 'f'\nto = 'done'\n";

struct DeskIo(Arc<troupekit_graph::SimpleGraphIo>);

#[async_trait::async_trait]
impl troupekit_graph::GraphIo for DeskIo {
    fn agent(&self) -> &dyn troupekit_agent::AgentIo {
        self.0.agent()
    }
    async fn persona(
        &self,
        name: &str,
    ) -> Result<troupekit_agent::Persona, troupekit_agent::AgentError> {
        self.0.persona(name).await
    }
    fn conditions(&self) -> &troupekit_graph::Conditions {
        self.0.conditions()
    }
    fn agent_arc(&self) -> Option<Arc<dyn troupekit_agent::AgentIo>> {
        self.0.agent_arc()
    }
    fn checkpoints(&self) -> Option<Arc<dyn CheckpointStore>> {
        self.0.checkpoints()
    }
    async fn flow(&self, _name: &str) -> Result<Flow, troupekit_graph::GraphError> {
        Flow::parse("test/desk.toml", DESK)
            .map_err(|e| troupekit_graph::GraphError::Setup(e.to_string()))
    }
}

fn leader_model() -> Arc<FnModel> {
    use troupekit_core::message::{ContentPart, Message, Role};
    use troupekit_providers::{CompletionResponse, StopReason};
    Arc::new(FnModel::new("fake/m", |req| {
        let done = req
            .messages
            .iter()
            .flat_map(|m| &m.parts)
            .find_map(|p| match p {
                ContentPart::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            });
        match done {
            Some(content) => text_reply(&content, 10),
            None => Ok(CompletionResponse {
                message: Message {
                    role: Role::Assistant,
                    parts: vec![ContentPart::ToolCall {
                        id: "c1".into(),
                        name: "delegate_work".into(),
                        arguments: json!({"coworker": "helper", "task": "say hi"}),
                    }],
                },
                usage: troupekit_core::event::Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd_micros: 0,
                    ..Default::default()
                },
                stop: StopReason::ToolUse,
            }),
        }
    }))
}

fn desk_io(e: &Env, members: Arc<dyn CheckpointStore>) -> Arc<dyn troupekit_graph::GraphIo> {
    use troupekit_agent::{MemorySource, PersonaLoader, SimpleIo};
    use troupekit_graph::SimpleGraphIo;
    let helper = Arc::new(FnModel::new("fake/h", |_| text_reply("member says hi", 10)));
    let mut agent = SimpleIo::new(ToolRegistry::new())
        .with_model("fake/m", leader_model(), PRICE)
        .with_model("fake/h", helper, PRICE);
    agent.clock = e.clock.clone();
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), LEADER.to_string()),
            ("helper.toml".to_string(), HELPER.to_string()),
        ],
    ))]);
    Arc::new(DeskIo(Arc::new(
        SimpleGraphIo::new(Arc::new(agent), personas).with_checkpoints(members),
    )))
}

#[tokio::test]
async fn a_graph_agent_nodes_member_lands_on_the_tenant_shard() {
    for (via_view, strict, nested) in [
        (true, false, false),
        (true, true, false),
        (false, false, false),
        (false, true, false),
        (true, false, true),
        (false, false, true),
    ] {
        let e = env(strict).await;
        let members: Arc<dyn CheckpointStore> = if via_view {
            e.view("a")
        } else {
            Arc::new(e.sharded.clone())
        };
        let io = desk_io(&e, members);
        let (text, key) = if nested { (OUTER, "a") } else { (DESK, "out") };
        let flow = Flow::parse("test/top.toml", text).unwrap();
        let run = GraphRun::start(flow, Default::default(), Limits::default(), io.as_ref())
            .await
            .unwrap();
        let view = e.view("a");
        Runner::new(view.clone(), view, io.clone())
            .enqueue(&run)
            .await
            .unwrap();
        let worker = Runner::new(
            Arc::new(e.sharded.clone()),
            Arc::new(e.sharded.clone()),
            io.clone(),
        );
        for _ in 0..8 {
            let r = worker.tick(TickOptions::default()).await.unwrap();
            assert!(r.errors.is_empty(), "{:?}", r.errors);
            e.clock.advance(1_500);
        }
        let cp = e.cps[1].latest(run.run_id()).await.unwrap().unwrap();
        let label = format!("via_view={via_view} strict={strict} nested={nested}");
        let saved = GraphRun::from_checkpoint(&cp).unwrap();
        let out = saved.state()[key].to_string();
        assert!(out.contains("member says hi"), "{label}: {out}");
        let writes = e.writes.lock().unwrap().clone();
        let mut ids: Vec<RunId> = writes.iter().map(|(_, id)| *id).collect();
        ids.sort_by_key(ToString::to_string);
        ids.dedup();
        assert!(ids.len() >= 2, "{label}: the member saved");
        assert!(
            writes.iter().all(|(shard, _)| *shard == 1),
            "{label}: {writes:?}"
        );
    }
}

#[tokio::test]
async fn a_graph_stepped_without_a_store_binds_its_agent_runs_through_the_io_store() {
    let e = env(false).await;
    let io = desk_io(&e, e.view("a"));
    let flow = Flow::parse("test/top.toml", DESK).unwrap();
    let mut run = GraphRun::start(flow, Default::default(), Limits::default(), io.as_ref())
        .await
        .unwrap();
    e.view("a").save(run.checkpoint()).await.unwrap();
    let out = loop {
        match run.step(io.as_ref()).await {
            troupekit_graph::GraphOutcome::Done(out) => break out,
            troupekit_graph::GraphOutcome::Continue => {}
            other => panic!("{other:?}"),
        }
    };
    assert!(out["out"].to_string().contains("member says hi"), "{out:?}");
    let writes = e.writes.lock().unwrap().clone();
    assert!(!writes.is_empty(), "the member saved");
    assert!(writes.iter().all(|(shard, _)| *shard == 1), "{writes:?}");
}

#[tokio::test]
async fn a_flow_child_without_a_derivation_key_is_refused_at_load() {
    let e = env(false).await;
    let flow = Flow::parse("test/nest.toml", NEST).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let mut run = GraphRun::start(flow, input, Limits::default(), e.io.as_ref())
        .await
        .unwrap();
    let cp = loop {
        let cp = run.checkpoint();
        if cp.state["branches"][0]["at"]["run"].is_object() {
            break cp;
        }
        run.step(e.io.as_ref()).await;
    };
    assert!(
        GraphRun::from_checkpoint(&cp).is_ok(),
        "a child made with its key loads"
    );
    let mut bare = cp.clone();
    let child = bare.state["branches"][0]["at"]["run"]
        .as_object_mut()
        .unwrap();
    assert!(child.remove("key").is_some(), "the child kept its key");
    let Err(troupekit_graph::GraphError::Checkpoint(m)) = GraphRun::from_checkpoint(&bare) else {
        panic!("a flow child with no key must not load");
    };
    assert!(m.contains("no derivation key"), "{m}");
    assert!(m.contains(&cp.run_id.to_string()), "{m}");
}

#[tokio::test]
async fn a_forked_agent_run_id_cannot_meet_another_agent_run_id() {
    use troupekit_agent::{MemorySource, PersonaLoader, SimpleIo};
    let model = Arc::new(FnModel::new("fake/m", |_| text_reply("ok", 10)));
    let agent = SimpleIo::new(ToolRegistry::new()).with_model("fake/m", model, PRICE);
    let personas = PersonaLoader::new(vec![Arc::new(MemorySource::new(
        "test",
        [
            ("writer.toml".to_string(), LEADER.to_string()),
            (
                "helper.toml".to_string(),
                LEADER.replace("writer", "helper"),
            ),
        ],
    ))]);
    let io = Arc::new(DeskIo(Arc::new(troupekit_graph::SimpleGraphIo::new(
        Arc::new(agent),
        personas,
    ))));
    let flow = Flow::parse("test/desk.toml", DESK).unwrap();
    let tight = Limits {
        run: Some(1),
        ..Limits::default()
    };
    let mut run = GraphRun::start(flow, Default::default(), tight, io.as_ref())
        .await
        .unwrap();
    run.step(io.as_ref()).await;
    let cp = run.checkpoint();
    let ids = |v: &serde_json::Value| -> Vec<String> {
        fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
            match v {
                serde_json::Value::Object(m) => {
                    for (k, x) in m {
                        match (k.as_str(), x) {
                            ("run_id", serde_json::Value::String(id)) => out.push(id.clone()),
                            _ => walk(x, out),
                        }
                    }
                }
                serde_json::Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(v, &mut out);
        out
    };
    let before = ids(&cp.state);
    assert!(before.len() >= 2, "the graph and its agent run: {before:?}");
    let fork = GraphRun::fork(&cp).unwrap();
    let after = ids(&fork.checkpoint().state);
    let derive = |n: u64| RunId::derived(fork.run_id(), &format!("a:agent:{n}")).to_string();
    let taken = (0..4)
        .find(|n| after.contains(&derive(*n)))
        .expect("the forked agent run has an id derived from the fork's run id");
    assert_eq!(taken, 1, "the fork continues the source's agent count");
    assert!(
        !after.contains(&derive(taken + 1)),
        "the next id stays free"
    );
    assert!(
        (0..4).all(|n| !before.contains(&derive(n))),
        "the source never holds an id derived from the fork's run id"
    );
}
#[tokio::test]
async fn a_tenant_cannot_stop_the_shared_worker_with_a_keyless_nested_kept_child() {
    for strict in [false, true] {
        let e = env(strict).await;
        let view = e.view("a");
        let flow = Flow::parse("test/nest.toml", NEST).unwrap();
        let input = [("goal".to_string(), json!("g"))].into_iter().collect();
        let mut run = GraphRun::start(flow, input, Limits::default(), e.io.as_ref())
            .await
            .unwrap();
        let a = run.run_id();
        let runner = Runner::new(view.clone(), view.clone(), e.io.clone());
        runner.enqueue(&run).await.unwrap();
        let cp = loop {
            let cp = run.checkpoint();
            if cp.state["branches"][0]["at"]["run"].is_object() {
                break cp;
            }
            run.step_durable(e.io.as_ref(), view.as_ref())
                .await
                .unwrap();
        };
        let child = &cp.state["branches"][0]["at"]["run"];
        let mut kept = child.clone();
        kept["steps"] = json!(child["steps"].as_u64().unwrap() + 1);
        let mut grandchild = child.clone();
        grandchild.as_object_mut().unwrap().remove("key");
        kept["branches"][0]["at"] = json!({"at": "flow", "run": grandchild});
        let write = json!({
            "finished": {"kind": "flow", "outcome": {"outcome": "continue"}, "run": kept},
            "nth": 0
        });
        view.save_branch(a, cp.step + 1, BranchWrite::new(0, "f", write))
            .await
            .unwrap();
        let planted = true;
        assert!(planted, "strict={strict}: the child run was never made");
        for _ in 0..6 {
            let r = tokio::spawn({
                let worker = e.worker();
                async move {
                    worker
                        .tick(TickOptions::default())
                        .await
                        .map(|r| r.errors.len())
                }
            })
            .await;
            assert!(r.is_ok(), "strict={strict}: the shared worker panicked");
            assert!(
                r.unwrap().is_ok(),
                "strict={strict}: the tick itself failed"
            );
            e.clock.advance(1_500);
        }
    }
}

fn runner_for(e: &Env, io: &Arc<dyn troupekit_graph::GraphIo>, via_view: bool) -> Runner {
    if via_view {
        let view = e.view("a");
        Runner::new(view.clone(), view, io.clone())
    } else {
        let all = Arc::new(e.sharded.clone());
        Runner::new(all.clone(), all, io.clone())
    }
}

async fn desk_run(
    e: &Env,
    io: &Arc<dyn troupekit_graph::GraphIo>,
    via_view: bool,
) -> (GraphRun, Arc<dyn CheckpointStore>) {
    let store: Arc<dyn CheckpointStore> = if via_view {
        e.view("a")
    } else {
        Arc::new(e.sharded.clone())
    };
    let flow = Flow::parse("test/top.toml", DESK).unwrap();
    let run = GraphRun::start(flow, Default::default(), Limits::default(), io.as_ref())
        .await
        .unwrap();
    let view = e.view("a");
    Runner::new(view.clone(), view, io.clone())
        .enqueue(&run)
        .await
        .unwrap();
    (run, store)
}

#[tokio::test]
async fn a_forked_agent_runs_member_lands_on_the_tenant_shard() {
    for (via_view, strict) in [(true, false), (true, true), (false, false), (false, true)] {
        let e = env(strict).await;
        let members: Arc<dyn CheckpointStore> = if via_view {
            e.view("a")
        } else {
            Arc::new(e.sharded.clone())
        };
        let io = desk_io(&e, members);
        let (run, _store) = desk_run(&e, &io, via_view).await;
        let a = run.run_id();
        let worker = Runner::new(
            Arc::new(e.sharded.clone()),
            Arc::new(e.sharded.clone()),
            io.clone(),
        );
        for _ in 0..8 {
            let r = worker.tick(TickOptions::default()).await.unwrap();
            assert!(r.errors.is_empty(), "{:?}", r.errors);
            e.clock.advance(1_500);
        }
        let label = format!("via_view={via_view} strict={strict}");
        let last = e.cps[1].latest(a).await.unwrap().unwrap().step;
        let mut at = None;
        for step in 1..=last {
            let cp = e.cps[1].at(a, step).await.unwrap().unwrap();
            if cp.state["branches"][0]["at"]["at"] == "agent" {
                at = Some(step);
                break;
            }
        }
        let at = at.unwrap_or_else(|| panic!("{label}: no step holds the agent run"));
        let before = e.writes.lock().unwrap().len();
        let fork = runner_for(&e, &io, via_view).fork(a, at).await.unwrap();
        for _ in 0..8 {
            let r = worker.tick(TickOptions::default()).await.unwrap();
            assert!(r.errors.is_empty(), "{label}: {:?}", r.errors);
            e.clock.advance(1_500);
        }
        let cp = e.cps[1].latest(fork).await.unwrap().unwrap();
        let out = GraphRun::from_checkpoint(&cp).unwrap().state()["out"].to_string();
        assert!(out.contains("member says hi"), "{label}: {out}");
        let writes = e.writes.lock().unwrap()[before..].to_vec();
        assert!(writes.len() >= 3, "{label}: {writes:?}");
        assert!(
            writes.iter().all(|(shard, _)| *shard == 1),
            "{label}: {writes:?}"
        );
    }
}

#[tokio::test]
async fn a_dropped_kept_agent_runs_member_lands_on_the_tenant_shard() {
    for (via_view, strict) in [(true, false), (true, true), (false, false), (false, true)] {
        let e = env(strict).await;
        let members: Arc<dyn CheckpointStore> = if via_view {
            e.view("a")
        } else {
            Arc::new(e.sharded.clone())
        };
        let io = desk_io(&e, members);
        let (mut run, store) = desk_run(&e, &io, via_view).await;
        let a = run.run_id();
        let label = format!("via_view={via_view} strict={strict}");
        run.step_durable(io.as_ref(), store.as_ref()).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        let held = store.latest(a).await.unwrap().unwrap();
        assert_eq!(held.state["branches"][0]["at"]["at"], "agent", "{label}");
        run.step_durable(io.as_ref(), store.as_ref()).await.unwrap();
        assert!(
            !store
                .branch_writes(a, held.step + 1)
                .await
                .unwrap()
                .is_empty(),
            "{label}"
        );
        drop(run);
        let before = e.writes.lock().unwrap().len();
        let dropped = runner_for(&e, &io, via_view).drop_kept(a).await.unwrap();
        assert!(!dropped.is_empty(), "{label}: nothing was kept");
        let worker = Runner::new(
            Arc::new(e.sharded.clone()),
            Arc::new(e.sharded.clone()),
            io.clone(),
        );
        for _ in 0..8 {
            let r = worker.tick(TickOptions::default()).await.unwrap();
            assert!(r.errors.is_empty(), "{label}: {:?}", r.errors);
            e.clock.advance(1_500);
        }
        let cp = e.cps[1].latest(a).await.unwrap().unwrap();
        let out = GraphRun::from_checkpoint(&cp).unwrap().state()["out"].to_string();
        assert!(out.contains("member says hi"), "{label}: {out}");
        let writes = e.writes.lock().unwrap()[before..].to_vec();
        assert!(writes.len() >= 3, "{label}: {writes:?}");
        assert!(
            writes.iter().all(|(shard, _)| *shard == 1),
            "{label}: {writes:?}"
        );
    }
}

async fn keyless_agent_checkpoint(e: &Env, released_id: bool) -> Checkpoint {
    let io = desk_io(e, Arc::new(InMemCheckpoints::with_history()));
    let flow = Flow::parse("test/top.toml", DESK).unwrap();
    let mut run = GraphRun::start(flow, Default::default(), Limits::default(), io.as_ref())
        .await
        .unwrap();
    let mut bare = loop {
        let cp = run.checkpoint();
        if cp.state["branches"][0]["at"]["at"] == "agent" {
            break cp;
        }
        run.step(io.as_ref()).await;
    };
    let at = bare.state["branches"][0]["at"].as_object_mut().unwrap();
    assert!(at.remove("key").is_some(), "the agent branch kept its key");
    if released_id {
        let id = bare.state["branches"][0]["at"]["run"]["run_id"].clone();
        assert!(id.is_string(), "the agent run id is a string: {id}");
        bare.state["branches"][0]["at"]["run"]["run_id"] = json!(RunId::new().to_string());
    }
    bare
}

async fn finish(
    run: &mut GraphRun,
    io: &Arc<dyn troupekit_graph::GraphIo>,
    store: &dyn CheckpointStore,
) -> serde_json::Value {
    for _ in 0..20 {
        match run.step_durable(io.as_ref(), store).await.unwrap() {
            troupekit_graph::GraphOutcome::Done(out) => return serde_json::Value::Object(out),
            troupekit_graph::GraphOutcome::Continue => {}
            other => panic!("{other:?}"),
        }
    }
    panic!("the run did not finish");
}

#[tokio::test]
async fn a_pre_0_5_agent_branch_without_a_key_steps_to_completion_on_a_plain_store() {
    let e = env(false).await;
    let bare = keyless_agent_checkpoint(&e, true).await;
    let store: Arc<dyn CheckpointStore> = Arc::new(InMemCheckpoints::with_history());
    let io = desk_io(&e, store.clone());
    let mut run = GraphRun::from_checkpoint(&bare).unwrap();
    let out = finish(&mut run, &io, store.as_ref()).await;
    assert!(out["out"].to_string().contains("member says hi"), "{out:?}");
}

#[tokio::test]
async fn a_derived_agent_run_without_a_key_is_refused_on_every_store() {
    for (via_view, strict) in [(true, false), (true, true), (false, false), (false, true)] {
        let e = env(strict).await;
        let bare = keyless_agent_checkpoint(&e, false).await;
        let agent = bare.state["branches"][0]["at"]["run"]["run_id"]
            .as_str()
            .unwrap()
            .to_string();
        let store: Arc<dyn CheckpointStore> = if via_view {
            e.view("a")
        } else {
            Arc::new(e.sharded.clone())
        };
        let io = desk_io(&e, store.clone());
        let mut run = GraphRun::from_checkpoint(&bare).unwrap();
        let before = e.writes.lock().unwrap().len();
        let label = format!("via_view={via_view} strict={strict}");
        let Err(troupekit_graph::GraphError::Checkpoint(m)) =
            run.step_durable(io.as_ref(), store.as_ref()).await
        else {
            panic!("{label}: a derived agent run with no key must be refused");
        };
        assert!(
            m.contains("is derived but has no derivation key"),
            "{label}: {m}"
        );
        assert!(m.contains(&agent), "{label}: {m}");
        let writes = e.writes.lock().unwrap()[before..].to_vec();
        assert!(writes.is_empty(), "{label}: {writes:?}");
    }
}

#[tokio::test]
async fn a_worker_reports_a_derived_agent_run_without_a_key_and_writes_outside_no_shard() {
    for strict in [false, true] {
        let e = env(strict).await;
        let io = desk_io(&e, e.view("a"));
        let (mut run, store) = desk_run(&e, &io, true).await;
        run.step_durable(io.as_ref(), store.as_ref()).await.unwrap();
        let mut bare = run.checkpoint();
        assert_eq!(bare.state["branches"][0]["at"]["at"], "agent");
        let at = bare.state["branches"][0]["at"].as_object_mut().unwrap();
        assert!(at.remove("key").is_some(), "the agent branch kept its key");
        store.save(bare).await.unwrap();
        let before = e.writes.lock().unwrap().len();
        let worker = Runner::new(
            Arc::new(e.sharded.clone()),
            Arc::new(e.sharded.clone()),
            io.clone(),
        );
        let mut errors = Vec::new();
        for _ in 0..4 {
            let r = worker.tick(TickOptions::default()).await.unwrap();
            errors.extend(r.errors.iter().map(ToString::to_string));
            e.clock.advance(1_500);
        }
        assert!(
            errors
                .iter()
                .any(|m| m.contains("is derived but has no derivation key")),
            "strict={strict}: {errors:?}"
        );
        let writes = e.writes.lock().unwrap()[before..].to_vec();
        assert!(
            writes.iter().all(|(shard, _)| *shard == 1),
            "strict={strict}: {writes:?}"
        );
    }
}

#[tokio::test]
async fn a_released_agent_run_id_without_a_key_through_raw_sharded_stays_on_the_default_shard() {
    for strict in [false, true] {
        let e = env(strict).await;
        let bare = keyless_agent_checkpoint(&e, true).await;
        let store: Arc<dyn CheckpointStore> = Arc::new(e.sharded.clone());
        let io = desk_io(&e, store.clone());
        let mut run = GraphRun::from_checkpoint(&bare).unwrap();
        let before = e.writes.lock().unwrap().len();
        if strict {
            let err = run.step_durable(io.as_ref(), store.as_ref()).await;
            assert!(
                matches!(&err, Err(troupekit_graph::GraphError::Store(m)) if m.to_string().contains("strict")),
                "{err:?}"
            );
            assert_eq!(e.writes.lock().unwrap().len(), before);
            continue;
        }
        let out = finish(&mut run, &io, store.as_ref()).await;
        assert!(out["out"].to_string().contains("member says hi"), "{out:?}");
        let writes = e.writes.lock().unwrap()[before..].to_vec();
        let label = format!("strict={strict}");
        assert!(
            writes.iter().all(|(shard, _)| *shard == 0),
            "{label}: a released run on a raw Sharded writes to the default shard: {writes:?}"
        );
        let mut ids: Vec<RunId> = writes.iter().map(|(_, id)| *id).collect();
        ids.sort_by_key(ToString::to_string);
        ids.dedup();
        assert!(ids.len() >= 2, "{label}: the member saved: {writes:?}");
    }
}

#[tokio::test]
async fn a_keyless_agent_branch_through_a_tenant_view_is_refused_without_a_write_outside_the_tenant()
 {
    let e = env(false).await;
    let bare = keyless_agent_checkpoint(&e, true).await;
    let view = e.view("a");
    let io = desk_io(&e, view.clone());
    let mut run = GraphRun::from_checkpoint(&bare).unwrap();
    let before = e.writes.lock().unwrap().len();
    let refused = run.step_durable(io.as_ref(), view.as_ref()).await;
    assert!(
        matches!(&refused, Err(troupekit_graph::GraphError::Store(m)) if m.to_string().contains("not a run of tenant `a`")),
        "an unadopted agent id must be refused: {refused:?}"
    );
    let writes = e.writes.lock().unwrap()[before..].to_vec();
    assert!(writes.iter().all(|(shard, _)| *shard == 1), "{writes:?}");
}

fn strip_keys(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(o) => {
            if o.get("at").and_then(|x| x.as_str()) == Some("agent") {
                o.remove("key");
            }
            o.values_mut().for_each(strip_keys);
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(strip_keys),
        _ => {}
    }
}

fn swap(v: &mut serde_json::Value, from: &str, to: &str) {
    match v {
        serde_json::Value::String(s) if s == from => *s = to.to_string(),
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| swap(x, from, to)),
        serde_json::Value::Object(o) => o.values_mut().for_each(|x| swap(x, from, to)),
        _ => {}
    }
}

fn panic_text(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(ToString::to_string))
        .unwrap_or_else(|| "?".into())
}

async fn seed_b(e: &Env) -> RunId {
    use troupekit_agent::{AgentTool, DelegateSettings, Persona, SimpleIo};
    use troupekit_tools::{Tool, ToolContext};
    let vb = e.view("b");
    let xb = RunId::new();
    vb.save(common_cp(xb)).await.unwrap();
    let model = Arc::new(FnModel::new("fake/h", |_req| text_reply("B SECRET", 1)));
    let io = Arc::new(SimpleIo::new(ToolRegistry::new()).with_model("fake/h", model, PRICE));
    let persona = Persona::parse("test/helper.toml", HELPER).unwrap();
    let tool = AgentTool::new(
        "helper",
        "Asks.",
        persona,
        io,
        DelegateSettings::default().with_store(vb.clone()),
    )
    .unwrap();
    for s in 0..12u64 {
        let ctx = ToolContext::for_call(xb, s, 0);
        let out = tool.call(json!({"task": "b work"}), &ctx).await.unwrap();
        assert!(out.content.contains("B SECRET"), "{}", out.content);
    }
    xb
}

#[derive(Clone, Copy, Debug)]
enum Field {
    Top,
    Agent,
    FlowChild,
    NestedAgent,
    KeptAgent,
}

#[derive(Clone, Copy, Debug)]
enum Value {
    TenantBRun,
    TenantBDerivedChild,
    UntenantedOnDefault,
    FreshRunId,
}

struct Outcome {
    writes: Vec<(usize, RunId)>,
    reads: Vec<(usize, RunId)>,
    leaked: bool,
    panic: Option<String>,
}

fn target_ready(field: Field, s: &serde_json::Value) -> bool {
    let kind = |p: &str| s.pointer(p).and_then(|v| v.as_str()).map(str::to_string);
    match field {
        Field::Top | Field::Agent | Field::KeptAgent => {
            kind("/branches/0/at/at").as_deref() == Some("agent")
        }
        Field::FlowChild => kind("/branches/0/at/at").as_deref() == Some("flow"),
        Field::NestedAgent => {
            kind("/branches/0/at/run/branches/0/at/at").as_deref() == Some("agent")
        }
    }
}

async fn crafted(strict: bool, members_view: bool, field: Field, value: Value) -> Outcome {
    let e = env(strict).await;
    let view = e.view("a");
    let members: Arc<dyn CheckpointStore> = if members_view {
        view.clone()
    } else {
        Arc::new(e.sharded.clone())
    };
    let io = desk_io(&e, members);
    let seeded = match value {
        Value::TenantBRun | Value::TenantBDerivedChild => Some(seed_b(&e).await),
        _ => None,
    };
    let target = match value {
        Value::TenantBRun => seeded.unwrap(),
        Value::TenantBDerivedChild => {
            let xb = seeded.unwrap();
            let found = e
                .writes
                .lock()
                .unwrap()
                .iter()
                .find(|(shard, id)| *shard == 2 && *id != xb)
                .map(|(_, id)| *id);
            found.expect("tenant b made a member run")
        }
        Value::UntenantedOnDefault => {
            let id = RunId::new();
            if strict {
                e.cps[0].save(common_cp(id)).await.unwrap();
            } else {
                e.sharded.save(common_cp(id)).await.unwrap();
            }
            id
        }
        Value::FreshRunId => RunId::new(),
    };
    let text = match field {
        Field::FlowChild | Field::NestedAgent => OUTER,
        _ => DESK,
    };
    let flow = Flow::parse("test/top.toml", text).unwrap();
    let mut run = GraphRun::start(flow, Default::default(), Limits::default(), io.as_ref())
        .await
        .unwrap();
    let a = run.run_id();
    Runner::new(view.clone(), view.clone(), io.clone())
        .enqueue(&run)
        .await
        .unwrap();
    let mut tries = 0;
    let held = loop {
        let cp = run.checkpoint();
        if target_ready(field, &cp.state) {
            break cp;
        }
        tries += 1;
        assert!(tries < 10, "{field:?}: the run never reached its target");
        run.step_durable(io.as_ref(), view.as_ref()).await.unwrap();
        view.save(run.checkpoint()).await.unwrap();
    };
    let path = match field {
        Field::Top => "/run_id",
        Field::Agent | Field::FlowChild | Field::KeptAgent => "/branches/0/at/run/run_id",
        Field::NestedAgent => "/branches/0/at/run/branches/0/at/run/run_id",
    };
    let old = held
        .state
        .pointer(path)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let new = target.to_string();
    let mut st = held.state.clone();
    if !matches!(field, Field::Top | Field::FlowChild) {
        strip_keys(&mut st);
    }
    match field {
        Field::Top => st["run_id"] = json!(new),
        _ => swap(&mut st, &old, &new),
    }
    let step = held.step + 1;
    st["steps"] = json!(step);
    let mut kept = Vec::new();
    if matches!(field, Field::KeptAgent) {
        run.step_durable(io.as_ref(), view.as_ref()).await.unwrap();
        kept = view.branch_writes(a, held.step + 1).await.unwrap();
        assert!(!kept.is_empty(), "{field:?}: the step kept no writes");
    }
    drop(run);
    let w0 = e.writes.lock().unwrap().len();
    let r0 = e.reads.lock().unwrap().len();
    let saved = view
        .save(Checkpoint {
            run_id: a,
            step,
            state: st,
        })
        .await;
    if saved.is_ok() {
        for w in kept {
            let mut v = serde_json::to_value(&w).unwrap();
            strip_keys(&mut v);
            swap(&mut v, &old, &new);
            let w: BranchWrite = serde_json::from_value(v).unwrap();
            view.save_branch(a, step + 1, w).await.unwrap();
        }
    }
    let mut panic = None;
    if saved.is_ok() {
        let worker = Runner::new(
            Arc::new(e.sharded.clone()),
            Arc::new(e.sharded.clone()),
            io.clone(),
        );
        if matches!(field, Field::KeptAgent) {
            let w = worker.clone();
            if let Err(j) = tokio::spawn(async move { w.drop_kept(a).await }).await {
                panic = Some(panic_text(j.into_panic()));
            }
        }
        for _ in 0..8 {
            let w = worker.clone();
            if let Err(j) = tokio::spawn(async move { w.tick(TickOptions::default()).await }).await
            {
                panic = Some(panic_text(j.into_panic()));
                break;
            }
            e.clock.advance(1_500);
        }
    }
    let writes = e.writes.lock().unwrap()[w0..].to_vec();
    let reads = e.reads.lock().unwrap()[r0..].to_vec();
    let mut ids: Vec<RunId> = writes.iter().map(|(_, id)| *id).collect();
    ids.push(a);
    ids.sort_by_key(ToString::to_string);
    ids.dedup();
    let mut leaked = false;
    for id in ids {
        for cp in e.cps[1].history(id).await.unwrap() {
            leaked |= cp.state.to_string().contains("B SECRET");
        }
    }
    Outcome {
        writes,
        reads,
        leaked,
        panic,
    }
}

#[tokio::test]
async fn a_crafted_checkpoint_never_reads_or_writes_a_run_that_is_not_the_tenants() {
    let fields = [
        Field::Top,
        Field::Agent,
        Field::FlowChild,
        Field::NestedAgent,
        Field::KeptAgent,
    ];
    let values = [
        Value::TenantBRun,
        Value::TenantBDerivedChild,
        Value::UntenantedOnDefault,
        Value::FreshRunId,
    ];
    let mut bad = Vec::new();
    for strict in [false, true] {
        for members_view in [false, true] {
            for field in fields {
                for value in values {
                    let o = crafted(strict, members_view, field, value).await;
                    let label = format!(
                        "strict={strict} members_view={members_view} {field:?} <- {value:?}"
                    );
                    if let Some(p) = &o.panic {
                        bad.push(format!("{label}: panicked: {p}"));
                    }
                    if o.leaked {
                        bad.push(format!("{label}: tenant b's output reached tenant a"));
                    }
                    if let Some(w) = o.writes.iter().find(|(shard, _)| *shard != 1) {
                        bad.push(format!("{label}: wrote on shard {} run {}", w.0, w.1));
                    }
                    if let Some(r) = o.reads.iter().find(|(shard, _)| *shard == 2) {
                        bad.push(format!("{label}: read tenant b's shard, run {}", r.1));
                    }
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} rows failed:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

async fn child_checkpoint(e: &Env) -> Checkpoint {
    let flow = Flow::parse("test/nest.toml", NEST).unwrap();
    let input = [("goal".to_string(), json!("g"))].into_iter().collect();
    let mut run = GraphRun::start(flow, input, Limits::default(), e.io.as_ref())
        .await
        .unwrap();
    loop {
        let cp = run.checkpoint();
        if cp.state["branches"][0]["at"]["run"].is_object() {
            return cp;
        }
        run.step(e.io.as_ref()).await;
    }
}

#[tokio::test]
async fn a_flow_child_whose_key_does_not_derive_its_id_is_refused_at_load() {
    let e = env(false).await;
    let mut cp = child_checkpoint(&e).await;
    assert!(GraphRun::from_checkpoint(&cp).is_ok());
    cp.state["branches"][0]["at"]["run"]["key"] = json!("f:child:7");
    let Err(troupekit_graph::GraphError::Checkpoint(m)) = GraphRun::from_checkpoint(&cp) else {
        panic!("a flow child whose key does not derive its id must not load");
    };
    assert!(m.contains("does not derive"), "{m}");
}

#[tokio::test]
async fn an_agent_branch_whose_key_does_not_derive_its_id_is_refused_at_load() {
    let e = env(false).await;
    let bare = keyless_agent_checkpoint(&e, false).await;
    let mut cp = bare.clone();
    assert!(GraphRun::from_checkpoint(&cp).is_ok());
    cp.state["branches"][0]["at"]["key"] = json!("agent:other:9");
    let Err(troupekit_graph::GraphError::Checkpoint(m)) = GraphRun::from_checkpoint(&cp) else {
        panic!("an agent branch whose key does not derive its id must not load");
    };
    assert!(m.contains("does not derive"), "{m}");
}

#[tokio::test]
async fn a_worker_fails_a_job_whose_child_key_does_not_derive_its_id_instead_of_rescheduling() {
    for strict in [false, true] {
        let e = env(strict).await;
        let mut cp = child_checkpoint(&e).await;
        cp.state["branches"][0]["at"]["run"]["key"] = json!("f:child:7");
        cp.step = 0;
        cp.state["steps"] = json!(0);
        let view = e.view("a");
        view.save(cp.clone()).await.unwrap();
        view.enqueue(cp.run_id, 0).await.unwrap();
        let worker = e.worker();
        let mut errors = Vec::new();
        for _ in 0..4 {
            let r = worker.tick(TickOptions::default()).await.unwrap();
            errors.extend(r.errors.iter().map(ToString::to_string));
            e.clock.advance(1_500);
        }
        assert_eq!(errors.len(), 1, "strict={strict}: {errors:?}");
        assert!(errors[0].contains("does not derive"), "{errors:?}");
    }
}
