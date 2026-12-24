use serde_json::{Map, Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_agent::{Limits, PeriodLimit};
use troupekit_core::event::Usage;
use troupekit_core::ids::RunId;
use troupekit_core::store::{BranchWrite, CheckpointStore};
use troupekit_graph::{Flow, GraphError, GraphIo, GraphOutcome, GraphRun};
use troupekit_store_sqlite::SqliteStore;

use crate::kept_child::{Io, agent, flow, join, neighbour, rewrite, setup, spent, subflow, tool};
use crate::pending::Store;
use crate::restored::{find, kept_tool, owed};

/// Subflow levels, outermost first; a true lead runs a tool before the
/// level's work, so that level's child run is saved before the cut step.
fn levels(leads: &[bool]) -> Vec<(String, String)> {
    let mut nodes = vec![tool("s"), subflow("k1"), neighbour(), join()];
    let mut edges = vec![("s", "a"), ("a", "j"), ("b", "j"), ("j", "e")];
    let waits: Vec<String> = (0..leads.iter().filter(|l| **l).count())
        .map(|i| format!("p{i}"))
        .collect();
    let mut last = "s";
    for p in &waits {
        nodes.push(tool(p));
        edges.push((last, p));
        last = p;
    }
    edges.push((last, "b"));
    let parent = flow("parent", "untracked = ['y']\n", "s", &nodes, &edges);
    let mut out = vec![("parent".to_string(), parent)];
    for (i, lead) in leads.iter().enumerate() {
        let name = format!("k{}", i + 1);
        let (work, id) = if i + 1 == leads.len() {
            (agent("k", "out"), "k")
        } else {
            (subflow(&format!("k{}", i + 2)), "a")
        };
        let (mut nodes, mut edges, mut start) = (vec![work], vec![(id, "e")], id);
        if *lead {
            nodes.push(tool("l"));
            edges.push(("l", id));
            start = "l";
        }
        let text = flow(&name, "", start, &nodes, &edges);
        out.push((name, text));
    }
    out
}

fn shapes() -> Vec<Vec<bool>> {
    (1..=3)
        .flat_map(|d| (0..1 << d).map(move |m| (0..d).map(|i| m >> i & 1 == 1).collect()))
        .collect()
}

async fn start(io: &Io, text: &str, store: &dyn CheckpointStore) -> GraphRun {
    let parent = Flow::parse("test/parent.toml", text).unwrap();
    let user = PeriodLimit {
        key: "user:u".into(),
        max_usd_micros: 1_000_000,
    };
    let limits = Limits {
        user: Some(user),
        ..Limits::default()
    };
    let run = GraphRun::start(parent, Map::new(), limits, io)
        .await
        .unwrap();
    store.save(run.checkpoint()).await.unwrap();
    run
}

async fn step_saved(run: &mut GraphRun, io: &Io, store: &dyn CheckpointStore) {
    let out = run.step_durable(io, store).await.unwrap();
    assert_eq!(out, GraphOutcome::Continue);
    store.save(run.checkpoint()).await.unwrap();
}

/// Every run below `id` a flow of `depth` levels can have made.
fn below(id: RunId, depth: usize) -> Vec<RunId> {
    let mut at = id;
    (0..depth)
        .map(|_| {
            at = RunId::derived(at, "a:child:0");
            at
        })
        .collect()
}

async fn rows(store: &dyn CheckpointStore, ids: &[RunId]) -> usize {
    let mut found = 0;
    for &id in ids {
        for step in 0..8 {
            found += store.branch_writes(id, step).await.unwrap().len();
        }
    }
    found
}

/// The newest step run `id` keeps a write for.
async fn newest(store: &dyn CheckpointStore, id: RunId) -> Option<u64> {
    for step in (1..8).rev() {
        if !store.branch_writes(id, step).await.unwrap().is_empty() {
            return Some(step);
        }
    }
    None
}

/// The parent of `levels` cut down to its subflow, so its first step makes
/// the first child run.
fn made(leads: &[bool]) -> Vec<(String, String)> {
    let mut out = levels(leads);
    out[0].1 = flow("parent", "", "a", &[subflow("k1")], &[("a", "e")]);
    out
}

/// Runs `saved` steps and one more that pays agent `k` and loses its save,
/// after making the kept result of `k` and each kept child run above it owe
/// 20 and 30. The kept child runs of the `lost` outer levels are lost, and
/// with `spoil` the kept result of `k` is one a restored step refuses.
/// Returns the run id.
async fn cut(
    io: &Io,
    store: &dyn CheckpointStore,
    (saved, depth): (usize, usize),
    (lost, spoil): (usize, bool),
) -> RunId {
    let mut run = start(io, &io.1[0].1, store).await;
    let id = run.run_id();
    for _ in 0..saved {
        step_saved(&mut run, io, store).await;
    }
    run.step_durable(io, store).await.unwrap();
    let mut ids = vec![id];
    ids.extend(below(id, depth));
    for (level, at) in ids.into_iter().enumerate() {
        let Some(step) = newest(store, at).await else {
            continue;
        };
        rewrite(store, (at, step), |_, node, write| {
            if node == "k" {
                let agent = find(write, "spec").unwrap();
                agent["unrecorded"] = owed(&[20, 30]);
                if spoil {
                    agent["state"] = json!({"state": "call_tools", "calls": []});
                }
            } else if node == "a" {
                find(write, "branches").unwrap()["owed"] = owed(&[20, 30]);
            }
            (node != "a" || level >= lost).then(|| node.to_string())
        })
        .await;
    }
    id
}

async fn finish(run: &mut GraphRun, io: &Io, store: &dyn CheckpointStore) {
    for _ in 0..20 {
        match run.step_durable(io, store).await.unwrap() {
            GraphOutcome::Continue => store.save(run.checkpoint()).await.unwrap(),
            GraphOutcome::Done(_) => return store.save(run.checkpoint()).await.unwrap(),
            out => panic!("{out:?}"),
        }
    }
    panic!("the run never ended");
}

async fn save_dropped(run: &GraphRun, store: &dyn CheckpointStore) {
    store.save(run.checkpoint()).await.unwrap();
    store
        .drop_branch_writes(run.run_id(), run.kept_writes_from())
        .await
        .unwrap();
    for (child, under) in run.child_writes() {
        store.drop_branch_writes(child, under).await.unwrap();
    }
}

async fn ledger(io: &Io, key: &str) -> u64 {
    io.agent().ledger().period_total(key).await.unwrap()
}

async fn every_debt_of_a_dropped_result_is_recorded(
    open: impl AsyncFn() -> Box<dyn CheckpointStore>,
) {
    let mut wrong = Vec::new();
    let held = shapes()
        .into_iter()
        .map(|l| (1 + l.iter().filter(|w| **w).count(), l, false));
    let new = (1..=3).map(|d| (0, vec![false; d], true));
    for (saved, leads, top) in held.chain(new) {
        let depth = leads.len();
        for (lost, spoil) in (0..=depth).flat_map(|n| [(n, false), (n, true)]) {
            let flows = if top { made(&leads) } else { levels(&leads) };
            let (io, _model, _gates) = setup(flows);
            let store = open().await;
            let id = cut(&io, &*store, (saved, depth), (lost, spoil)).await;
            let children = below(id, depth);
            let paid = spent(&io).await;
            let before = rows(&*store, &children).await;
            let (mut run, names) = GraphRun::restore_dropping_kept(&*store, id).await.unwrap();
            let owes: u64 = run.debts().iter().map(|d| d.1).sum();
            let total = run.usage().cost_usd_micros;
            let path = format!("{}k", "a/".repeat(depth));
            let named = match lost {
                0 => names.iter().any(|n| n == "a"),
                n if n >= depth => names == [path],
                _ => !names.is_empty(),
            };
            let kept = rows(&*store, &children).await;
            save_dropped(&run, &*store).await;
            let left = rows(&*store, &children).await;
            finish(&mut run, &io, &*store).await;
            let recorded = ledger(&io, "user:PLANTED").await;
            let got = (owes, total, named, kept, left, recorded);
            let want = (50, paid, true, before, 0, 50);
            if got != want {
                wrong.push(format!(
                    "{leads:?} top {top} lost {lost} spoil {spoil}: {got:?} want {want:?} {names:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_dropped_step_keeps_every_debt_and_cost() {
    every_debt_of_a_dropped_result_is_recorded(async || Box::new(Store::default()) as _).await;
}

#[tokio::test]
async fn sqlite_keeps_every_debt_and_cost_of_a_dropped_step() {
    let dir = tempfile::tempdir().unwrap();
    let made = AtomicUsize::new(0);
    every_debt_of_a_dropped_result_is_recorded(async || {
        let file = format!("{}.db", made.fetch_add(1, Ordering::SeqCst));
        Box::new(SqliteStore::open(dir.path().join(file)).await.unwrap()) as _
    })
    .await;
}

#[tokio::test]
async fn a_bad_row_of_a_skipped_run_does_not_stop_the_drop() {
    let (io, _model, _gates) = setup(levels(&[false, false]));
    let store = Store::default();
    let id = cut(&io, &store, (1, 2), (2, false)).await;
    let skipped = below(id, 2);
    let bad = BranchWrite::new(7, "zz", json!({"kind": "nope"}));
    store.save_branch(skipped[1], 1, bad).await.unwrap();
    let (mut run, names) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(names, ["a/a/k", "a/a/zz"]);
    assert_eq!(run.debts().iter().map(|d| d.1).sum::<u64>(), 50);
    save_dropped(&run, &store).await;
    assert_eq!(rows(&store, &skipped).await, 0);
    finish(&mut run, &io, &store).await;
}

#[tokio::test]
async fn a_dropped_result_with_a_bad_owed_op_keeps_its_debt() {
    let usage = Usage {
        cost_usd_micros: 1024,
        ..Usage::default()
    };
    for op in [String::new(), "o".repeat(513)] {
        let (io, _model, _gates) = setup(levels(&[false, false]));
        let store = Store::default();
        let id = cut(&io, &store, (1, 2), (2, false)).await;
        let step = newest(&store, below(id, 2)[1]).await.unwrap();
        rewrite(&store, (below(id, 2)[1], step), |_, node, write| {
            let agent = find(write, "spec").unwrap();
            agent["unrecorded"] = json!([["user:PLANTED", usage, null, 5, op]]);
            Some(node.to_string())
        })
        .await;
        let (run, names) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
        assert_eq!(names, ["a/a/k"]);
        assert_eq!(run.debts().iter().map(|d| d.1).sum::<u64>(), 1024);
    }
}

/// The saved child run of the only subflow branch of `run`.
fn saved_child(run: &GraphRun) -> Value {
    let mut state = run.checkpoint().state;
    let branches = find(&mut state, "branches").unwrap()["branches"].take();
    let held = branches
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["node"] == "a");
    let child = held.unwrap()["at"]["run"].clone();
    assert!(child["steps"].is_u64(), "{child}");
    child
}

/// The flows of `levels`, `depth` subflows deep, with the first child run
/// limited to `max` steps.
fn limited(depth: usize, max: u32) -> Vec<(String, String)> {
    let mut flows = levels(&vec![true; depth]);
    flows[1].1 = flows[1]
        .1
        .replace("[state]", &format!("max_steps = {max}\n[state]"));
    flows
}

async fn ends(run: &mut GraphRun, io: &dyn GraphIo, store: &dyn CheckpointStore) -> bool {
    loop {
        match run.step_durable(io, store).await.unwrap() {
            GraphOutcome::Continue => store.save(run.checkpoint()).await.unwrap(),
            out => return matches!(out, GraphOutcome::Done(_)),
        }
    }
}

/// The fewest steps the first child run of `limited` ends within.
async fn needs(depth: usize, open: &impl AsyncFn() -> Box<dyn CheckpointStore>) -> u32 {
    for max in 1..10 {
        let (io, _model, _gates) = setup(limited(depth, max));
        let store = open().await;
        let mut run = start(&io, &io.1[0].1, &*store).await;
        if ends(&mut run, &io, &*store).await {
            return max;
        }
    }
    panic!("the child never ended");
}

async fn an_unbegun_child_keeps_its_steps(open: impl AsyncFn() -> Box<dyn CheckpointStore>) {
    for depth in 1..=3 {
        let max = needs(depth, &open).await;
        let (io, _model, _gates) = setup(limited(depth, max));
        let store = open().await;
        let mut run = start(&io, &io.1[0].1, &*store).await;
        step_saved(&mut run, &io, &*store).await;
        step_saved(&mut run, &io, &*store).await;
        let saved = saved_child(&run);
        let (mut run, names) = GraphRun::restore_dropping_kept(&*store, run.run_id())
            .await
            .unwrap();
        assert!(names.is_empty(), "depth {depth}: {names:?}");
        let steps = &saved_child(&run)["steps"];
        assert_eq!(steps, &saved["steps"], "depth {depth}");
        save_dropped(&run, &*store).await;
        assert!(ends(&mut run, &io, &*store).await, "depth {depth}");
    }
}

#[tokio::test]
async fn a_child_the_cut_step_never_began_keeps_its_step_count() {
    an_unbegun_child_keeps_its_steps(async || Box::new(Store::default()) as _).await;
}

#[tokio::test]
async fn sqlite_keeps_the_step_count_of_a_child_never_begun() {
    let dir = tempfile::tempdir().unwrap();
    let made = AtomicUsize::new(0);
    an_unbegun_child_keeps_its_steps(async || {
        let file = format!("{}.db", made.fetch_add(1, Ordering::SeqCst));
        Box::new(SqliteStore::open(dir.path().join(file)).await.unwrap()) as _
    })
    .await;
}

async fn a_dropped_run_is_restored_after_a_crash(store: &dyn CheckpointStore) {
    for depth in 1..=3 {
        let (io, _model, _gates) = setup(levels(&vec![false; depth]));
        let mut run = start(&io, &io.1[0].1, store).await;
        let id = run.run_id();
        step_saved(&mut run, &io, store).await;
        let mut crashed = GraphRun::restore(store, id).await.unwrap();
        crashed.step_durable(&io, store).await.unwrap();
        let (mut run, _) = GraphRun::restore_dropping_kept(store, id).await.unwrap();
        save_dropped(&run, store).await;
        run.step_durable(&io, store).await.unwrap();
        for attempt in 0..3 {
            let mut run = GraphRun::restore(store, id).await.unwrap();
            let out: Result<GraphOutcome, GraphError> = run.step_durable(&io, store).await;
            assert!(out.is_ok(), "depth {depth}, attempt {attempt}: {out:?}");
        }
    }
}

#[tokio::test]
async fn a_run_dropped_on_one_branch_is_stored_again() {
    a_dropped_run_is_restored_after_a_crash(&Store::default()).await;
}

#[tokio::test]
async fn sqlite_stores_a_run_dropped_on_one_branch_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(dir.path().join("run.db")).await.unwrap();
    a_dropped_run_is_restored_after_a_crash(&store).await;
}

/// A `#child` row of the run `held`, put at the first child branch plus `at`.
async fn plant_child(store: &Store, held: RunId, at: u32, row: Value) {
    let step = newest(store, held).await.unwrap();
    let write = BranchWrite::new((1 << 31) + at, "#child", row);
    store.save_branch(held, step, write).await.unwrap();
}

#[tokio::test]
async fn a_child_named_by_many_rows_is_dropped_once() {
    let (io, _model, _gates) = setup(levels(&[false, false, false]));
    let store = Store::default();
    let id = cut(&io, &store, (1, 3), (3, false)).await;
    let skipped = below(id, 3);
    for &held in &skipped[..2] {
        for at in 1..36 {
            plant_child(&store, held, at, json!({"node": "a", "nth": 0})).await;
        }
    }
    let (run, names) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert_eq!(names, ["a/a/a/k"]);
    assert_eq!(run.debts().iter().map(|d| d.1).sum::<u64>(), 50);
}

#[tokio::test]
async fn a_child_row_that_does_not_decode_is_named_by_its_run() {
    let (io, _model, _gates) = setup(levels(&[false, false]));
    let store = Store::default();
    let id = cut(&io, &store, (1, 2), (2, false)).await;
    for held in below(id, 2) {
        plant_child(&store, held, 9, json!({"x": 1})).await;
        plant_child(&store, held, 10, json!({"x": 2})).await;
    }
    let (mut run, mut names) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    names.sort();
    assert_eq!(names, ["a", "a/a", "a/a/k"]);
    save_dropped(&run, &store).await;
    finish(&mut run, &io, &store).await;
}

#[tokio::test]
async fn a_child_row_no_step_can_have_written_is_not_followed() {
    let (io, _model, _gates) = setup(levels(&[true, false]));
    let store = Store::default();
    let id = cut(&io, &store, (2, 2), (1, false)).await;
    let kid = below(id, 1)[0];
    let far = 1_u64 << 33;
    let mut phantom = Vec::new();
    for (at, node, nth) in [(5, "l", 1), (6, "a", far)] {
        plant_child(&store, kid, at, json!({"node": node, "nth": nth})).await;
        let run = RunId::derived(kid, &format!("{node}:child:{nth}"));
        let write = BranchWrite::new(0, "zz", kept_tool(&[7]));
        store.save_branch(run, 1, write).await.unwrap();
        phantom.push(run);
    }
    let (run, names) = GraphRun::restore_dropping_kept(&store, id).await.unwrap();
    assert!(!names.iter().any(|n| n.ends_with("zz")), "{names:?}");
    assert_eq!(run.debts().iter().map(|d| d.1).sum::<u64>(), 50);
    let dropped = run.child_writes();
    assert!(
        dropped.iter().all(|d| !phantom.contains(&d.0)),
        "{dropped:?}"
    );
}
