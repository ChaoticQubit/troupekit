use crate::common::echo_model;
use troupekit::{Agent, Graph, Reducer, Trigger, tool};
use troupekit_graph::Workflow;

/// The workflow a two-node chain built at 2343a4f, frozen as TOML.
/// A chain graph must keep building exactly this value once flow parts
/// exist, so 0.1 and 0.2 users see no change.
const CHAIN_AT_0_2: &str = r#"
name = "pipeline"
start = "draft"
max_retries = 3
[state]
input = "string"
draft = "string"
upper = "string"
[[nodes]]
id = "draft"
kind = "agent"
persona = "drafter"
reads = ["input"]
writes = "draft"
[[nodes]]
id = "upper"
kind = "tool"
tool = "step__upper"
reads = ["draft"]
writes = "upper"
[[nodes]]
id = "end"
kind = "end"
[[edges]]
from = "draft"
to = "upper"
[[edges]]
from = "upper"
to = "end"
"#;

/// Uppercases the draft.
#[tool]
fn louder_draft(draft: String) -> String {
    draft.to_uppercase()
}

#[tokio::test]
async fn chain_graph_still_builds_the_same_workflow() {
    let drafter = Agent::new("drafter")
        .instructions("Draft.")
        .model("fake/m")
        .model_client(echo_model());
    let built = Graph::new("pipeline")
        .agent("draft", drafter)
        .step("upper", louder_draft)
        .build()
        .await
        .unwrap();
    let expected = Workflow::parse("frozen/chain.toml", CHAIN_AT_0_2).unwrap();
    assert_eq!(built.workflow(), &expected);
}

/// Trims the input.
#[tool]
fn trim_input(input: String) -> String {
    input.trim().to_string()
}

/// Uppercases the cleaned text.
#[tool]
fn upper_clean(clean: String) -> String {
    clean.to_uppercase()
}

/// Counts characters of the cleaned text.
#[tool]
fn count_clean(clean: String) -> usize {
    clean.chars().count()
}

/// Joins both branch outputs.
#[tool]
fn report_both(upper: String, count: String) -> String {
    format!("{upper}:{count}")
}

#[tokio::test]
async fn parallel_then_join_in_one_line() {
    let built = Graph::new("fan")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .step("report", report_both)
        .parallel("clean", ["upper", "count"])
        .join("both", ["upper", "count"])
        .edge("both", "report")
        .build()
        .await
        .unwrap();
    assert_eq!(
        built.run("  hi  ").await.unwrap(),
        serde_json::json!("HI:2")
    );
    let outline = built.workflow();
    let join = outline.nodes.iter().find(|n| n.id == "both").unwrap();
    assert_eq!(join.kind, troupekit_graph::NodeKind::Join);
    let report = outline.nodes.iter().find(|n| n.id == "report").unwrap();
    assert_eq!(
        report.reads,
        ["upper", "count"],
        "a node after a join reads each branch by id, in join order"
    );
}

#[tokio::test]
async fn edge_fan_out_still_needs_parallel() {
    let err = Graph::new("fan")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .edge("clean", "upper")
        .edge("clean", "count")
        .join("both", ["upper", "count"])
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("use .parallel"), "{err}");
}

#[tokio::test]
async fn join_of_unknown_branch_fails_build() {
    let err = Graph::new("fan")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .parallel("clean", ["upper", "count"])
        .join("both", ["upper", "ghost"])
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown node `ghost`"), "{err}");
}

/// Passes the count on, one node later than the upper branch.
#[tool]
fn again_count(count: String) -> String {
    count
}

/// Takes both any-join branches as plain strings, which a dropped
/// branch cannot fill.
#[tool]
fn pick_strict(upper: String, again: String) -> String {
    format!("{upper}|{again}")
}

#[tokio::test]
async fn join_any_feed_that_cannot_take_null_fails_build() {
    let err = Graph::new("race")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .step("again", again_count)
        .step("pick", pick_strict)
        .parallel("clean", ["upper", "count"])
        .edge("count", "again")
        .join_any("first", ["upper", "again"])
        .edge("first", "pick")
        .build()
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("step `pick`") && text.contains("must take an Option"),
        "{text}"
    );
}

/// Shows which branch reached an any-join; a dropped branch reads null.
#[tool]
fn pick_first(upper: Option<String>, count: Option<String>) -> String {
    let show = |v: Option<String>| v.unwrap_or_else(|| "-".into());
    format!("{}|{}", show(upper), show(count))
}

#[tokio::test]
async fn join_any_takes_first() {
    let built = Graph::new("race")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .step("pick", pick_first)
        .parallel("clean", ["upper", "count"])
        .join_any("first", ["upper", "count"])
        .edge("first", "pick")
        .build()
        .await
        .unwrap();
    let report = built.run_with("  hi  ").await.unwrap();
    assert_eq!(
        report.output(),
        &serde_json::json!("HI|2"),
        "same-step arrivals keep their writes"
    );
    let pick = built
        .workflow()
        .nodes
        .iter()
        .find(|n| n.id == "pick")
        .unwrap();
    assert_eq!(pick.reads, ["upper", "count"]);
}

#[tokio::test]
async fn after_names_the_trigger() {
    let all = Graph::new("all")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .step("report", report_both)
        .parallel("clean", ["upper", "count"])
        .after("both", ["upper", "count"], Trigger::All)
        .edge("both", "report")
        .run("  hi  ")
        .await
        .unwrap();
    assert_eq!(all, serde_json::json!("HI:2"));
    let any = Graph::new("any")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .step("pick", pick_first)
        .parallel("clean", ["upper", "count"])
        .after("first", ["upper", "count"], Trigger::Any)
        .edge("first", "pick")
        .run("  hi  ")
        .await
        .unwrap();
    assert_eq!(any, serde_json::json!("HI|2"));
}

fn paused(err: troupekit::KitError) -> troupekit_core::ids::RunId {
    match err {
        troupekit::KitError::Paused { run_id, .. } => run_id,
        other => panic!("expected a pause, got {other}"),
    }
}

fn kept() -> troupekit::Storage {
    troupekit::Storage::custom(std::sync::Arc::new(
        troupekit_core::inmem::InMemCheckpoints::default(),
    ))
}

#[tokio::test]
async fn approval_node_pauses_and_answer_resumes() {
    let built = Graph::new("gate")
        .step("clean", trim_input)
        .approval("ok", "Ship it?")
        .step("upper", upper_clean)
        .edge("clean", "ok")
        .edge("ok", "upper")
        .checkpoints(kept())
        .build()
        .await
        .unwrap();
    let upper = built
        .workflow()
        .nodes
        .iter()
        .find(|n| n.id == "upper")
        .unwrap();
    assert_eq!(
        upper.reads,
        ["clean"],
        "an approval passes its feeder through"
    );
    let run = paused(built.run_with("  hi  ").await.unwrap_err());
    assert_eq!(
        built
            .answer(run, "ok", serde_json::json!(true))
            .await
            .unwrap(),
        serde_json::json!("HI")
    );
    let declined = paused(built.run_with("  no  ").await.unwrap_err());
    let err = built
        .answer(declined, "ok", serde_json::json!(false))
        .await
        .unwrap_err();
    assert!(matches!(err, troupekit::KitError::Failed { .. }), "{err}");
    assert!(err.to_string().contains("declined"), "{err}");
}

#[tokio::test]
async fn question_node_routes_on_answer() {
    let built = Graph::new("ask")
        .step("clean", trim_input)
        .question(
            "how",
            "Loud or count?",
            [("loud", "upper"), ("count", "count")],
        )
        .step("upper", upper_clean)
        .step("count", count_clean)
        .edge("clean", "how")
        .checkpoints(kept())
        .build()
        .await
        .unwrap();
    let run = paused(built.run_with("  hi  ").await.unwrap_err());
    assert_eq!(
        built
            .answer(run, "how", serde_json::json!("count"))
            .await
            .unwrap(),
        serde_json::json!("2")
    );
    let run = paused(built.run_with("  hi  ").await.unwrap_err());
    let wrong = built.answer(run, "how", serde_json::json!("maybe")).await;
    assert!(wrong.is_err(), "an answer outside the routes is refused");
    assert_eq!(
        built
            .answer(run, "how", serde_json::json!("loud"))
            .await
            .unwrap(),
        serde_json::json!("HI")
    );
}

#[tokio::test]
async fn answer_works_with_memory_storage() {
    let built = Graph::new("gate")
        .step("clean", trim_input)
        .approval("ok", "Ship it?")
        .step("upper", upper_clean)
        .edge("clean", "ok")
        .edge("ok", "upper")
        .build()
        .await
        .unwrap();
    let run = paused(built.run_with("hi").await.unwrap_err());
    assert_eq!(
        built
            .answer(run, "ok", serde_json::json!(true))
            .await
            .unwrap(),
        serde_json::json!("HI")
    );
    let other = built
        .answer(
            troupekit_core::ids::RunId::new(),
            "ok",
            serde_json::json!(true),
        )
        .await;
    assert!(
        matches!(other, Err(troupekit::KitError::Config { .. })),
        "{other:?}"
    );
}

/// Lowercases the cleaned text.
#[tool]
fn lower_clean(clean: String) -> String {
    clean.to_lowercase()
}

/// Joins the reduced list of branch outputs.
#[tool]
fn glue(both: Vec<String>) -> String {
    both.join("+")
}

#[tokio::test]
async fn reducer_append_from_two_branches() {
    let built = Graph::new("merge")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("lower", lower_clean)
        .step("glue", glue)
        .parallel("clean", ["upper", "lower"])
        .join("both", ["upper", "lower"])
        .reducer("both", Reducer::Append)
        .edge("both", "glue")
        .build()
        .await
        .unwrap();
    let report = built.run_with("  Hi  ").await.unwrap();
    assert_eq!(
        report.output(),
        &serde_json::json!("HI+hi"),
        "writes apply in branch order"
    );
    assert_eq!(report.state()["both"], serde_json::json!(["HI", "hi"]));
    let after = built
        .workflow()
        .nodes
        .iter()
        .find(|n| n.id == "glue")
        .unwrap();
    assert_eq!(
        after.reads,
        ["both"],
        "the node after a reducing join reads its one key"
    );
}

#[tokio::test]
async fn reducer_needs_a_join_and_a_text_reducer() {
    let base = || {
        Graph::new("merge")
            .step("clean", trim_input)
            .step("upper", upper_clean)
            .step("lower", lower_clean)
            .step("glue", glue)
            .parallel("clean", ["upper", "lower"])
            .join("both", ["upper", "lower"])
            .edge("both", "glue")
    };
    let not_join = base()
        .reducer("upper", Reducer::Append)
        .build()
        .await
        .unwrap_err();
    assert!(
        not_join.to_string().contains("`upper` is not a join"),
        "{not_join}"
    );
    let sum = base()
        .reducer("both", Reducer::Sum)
        .build()
        .await
        .unwrap_err();
    assert!(sum.to_string().contains("append or last"), "{sum}");
}

/// Splits the cleaned text into a JSON array of words.
#[tool]
fn words(clean: String) -> String {
    let words: Vec<&str> = clean.split_whitespace().collect();
    serde_json::to_string(&words).unwrap()
}

/// Uppercases one word of the map.
#[tool]
fn shout_word(each: String) -> String {
    each.to_uppercase()
}

/// Joins the mapped words.
#[tool]
fn join_words(each: Vec<String>) -> String {
    each.join(" ")
}

fn mapper() -> Graph {
    Graph::new("mapper")
        .step("clean", trim_input)
        .step("split", words)
        .step("shout", shout_word)
        .step("glue", join_words)
        .map("each", "shout")
        .edge("clean", "split")
        .edge("split", "each")
        .edge("each", "glue")
}

#[tokio::test]
async fn map_over_feeder_array() {
    let built = mapper().build().await.unwrap();
    let report = built.run_with("  a bb ccc  ").await.unwrap();
    assert_eq!(report.output(), &serde_json::json!("A BB CCC"));
    assert_eq!(
        report.state()["each"],
        serde_json::json!(["A", "BB", "CCC"])
    );
}

#[tokio::test]
async fn map_on_non_array_fails_naming_the_node() {
    let built = Graph::new("mapper")
        .step("clean", trim_input)
        .step("shout", shout_word)
        .step("glue", join_words)
        .map("each", "shout")
        .edge("clean", "each")
        .edge("each", "glue")
        .build()
        .await
        .unwrap();
    let err = built.run("not a list").await.unwrap_err();
    assert!(matches!(err, troupekit::KitError::Failed { .. }), "{err}");
    assert!(err.to_string().contains("map `each`"), "{err}");
}

#[tokio::test]
async fn map_body_must_stand_alone() {
    let err = mapper().edge("glue", "shout").build().await.unwrap_err();
    assert!(err.to_string().contains("body `shout`"), "{err}");
    let err = mapper().map("again", "ghost").build().await.unwrap_err();
    assert!(err.to_string().contains("`ghost`"), "{err}");
}

async fn untracked_refusal(graph: Graph) -> String {
    graph.build().await.unwrap_err().to_string()
}

#[tokio::test]
async fn a_map_refuses_an_untracked_feeder() {
    let gated = Graph::new("mapper")
        .step("clean", trim_input)
        .step("split", words)
        .step("shout", shout_word)
        .step("glue", join_words)
        .map("each", "shout")
        .approval("check", "Go on?")
        .edge("clean", "split")
        .edge("split", "check")
        .edge("check", "each")
        .edge("each", "glue")
        .untracked("split");
    let nested = Graph::new("outer")
        .step("first", trim_input)
        .subgraph("inner", mapper().untracked("split"))
        .edge("first", "inner");
    for graph in [mapper().untracked("split"), gated, nested] {
        let text = untracked_refusal(graph).await;
        assert!(
            text.contains("map `each`") && text.contains("untracked step `split`"),
            "{text}"
        );
    }
}

#[tokio::test]
async fn untracked_takes_a_step_that_is_not_the_last() {
    let two_ends = Graph::new("routed")
        .step("clean", trim_input)
        .goto("route", router(), ["long_path", "short_path"])
        .step("long_path", long_path)
        .step("short_path", short_path)
        .edge("clean", "route");
    for (graph, last) in [
        (mapper(), "glue"),
        (two_ends.clone(), "long_path"),
        (two_ends, "short_path"),
    ] {
        let text = untracked_refusal(graph.untracked(last)).await;
        assert!(
            text.contains(&format!("step `{last}` ends the graph")),
            "{text}"
        );
    }
    let text = untracked_refusal(mapper().untracked("each")).await;
    assert!(text.contains("untracked a step node"), "{text}");
    let nested = Graph::new("outer")
        .subgraph("inner", mapper())
        .step("last", last_inner)
        .edge("inner", "last")
        .untracked("inner");
    let routed = Graph::new("routed")
        .step("clean", trim_input)
        .goto("inner", router(), ["long_path", "short_path"])
        .step("long_path", long_path)
        .step("short_path", short_path)
        .edge("clean", "inner")
        .untracked("inner");
    for graph in [nested, routed] {
        let text = untracked_refusal(graph).await;
        assert!(
            text.contains("node `inner` is not a step")
                && text.contains("agent, goto or subgraph node"),
            "{text}"
        );
    }
}

/// Passes on the answer of the inner graph.
#[tool]
fn last_inner(inner: Option<String>) -> String {
    inner.unwrap_or_default()
}

/// Adds a bang to the upper text.
#[tool]
fn add_bang(upper: String) -> String {
    format!("{upper}!")
}

/// Adds a question mark to the upper text.
#[tool]
fn add_query(upper: String) -> String {
    format!("{upper}?")
}

/// Joins the inner branches.
#[tool]
fn pair_up(bang: String, query: String) -> String {
    format!("{bang}{query}")
}

/// Joins the outer branches.
#[tool]
fn report_pair(pair: String, count: String) -> String {
    format!("{pair}:{count}")
}

#[tokio::test]
async fn parallel_then_join_nested() {
    let out = Graph::new("nest")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .step("bang", add_bang)
        .step("query", add_query)
        .step("pair", pair_up)
        .step("report", report_pair)
        .parallel("clean", ["upper", "count"])
        .parallel("upper", ["bang", "query"])
        .join("inner", ["bang", "query"])
        .edge("inner", "pair")
        .join("outer", ["pair", "count"])
        .edge("outer", "report")
        .run("  hi  ")
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!("HI!HI?:2"));
}

#[tokio::test]
async fn map_can_start_the_graph() {
    let out = Graph::new("first")
        .step("shout", shout_word)
        .step("glue", join_words)
        .map("each", "shout")
        .edge("each", "glue")
        .run(r#"["a", "b"]"#)
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!("A B"));
}

#[tokio::test]
async fn map_over_an_append_join() {
    let out = Graph::new("joined")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("lower", lower_clean)
        .step("shout", shout_word)
        .step("glue", join_words)
        .parallel("clean", ["upper", "lower"])
        .join("both", ["upper", "lower"])
        .reducer("both", Reducer::Append)
        .map("each", "shout")
        .edge("both", "each")
        .edge("each", "glue")
        .run("  Hi  ")
        .await
        .unwrap();
    assert_eq!(out, serde_json::json!("HI HI"));
}

#[tokio::test]
async fn question_without_routes_and_reserved_ids_fail_build() {
    let routes: [(&str, &str); 0] = [];
    let err = Graph::new("ask")
        .step("clean", trim_input)
        .question("how", "Which?", routes)
        .step("upper", upper_clean)
        .edge("clean", "how")
        .edge("how", "upper")
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("at least two routes"), "{err}");
    let err = Graph::new("ask")
        .step("clean", trim_input)
        .step("x__gate", upper_clean)
        .approval("ok", "Ship?")
        .edge("clean", "ok")
        .edge("ok", "x__gate")
        .build()
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("kept for generated nodes"),
        "{err}"
    );
}

/// Labels the cleaned text `long` above five characters, else `short`.
#[tool]
fn size_label(clean: String) -> String {
    if clean.chars().count() > 5 {
        "long"
    } else {
        "short"
    }
    .to_string()
}

/// Answers the long route with the label it was given.
#[tool]
fn long_route(size: String) -> String {
    format!("long route for {size}")
}

/// Answers the short route with the label it was given.
#[tool]
fn short_route(size: String) -> String {
    format!("short route for {size}")
}

#[tokio::test]
async fn switch_on_node_output() {
    let built = Graph::new("sized")
        .step("clean", trim_input)
        .step("size", size_label)
        .step("long", long_route)
        .step("short", short_route)
        .edge("clean", "size")
        .edge("size", "pick")
        .switch("pick", "size", [("long", "long"), ("short", "short")])
        .build()
        .await
        .unwrap();
    assert_eq!(
        built.run("  hello world ").await.unwrap(),
        serde_json::json!("long route for long")
    );
    assert_eq!(
        built.run("hi").await.unwrap(),
        serde_json::json!("short route for short")
    );
    let err = Graph::new("bad")
        .step("clean", trim_input)
        .step("size", size_label)
        .step("long", long_route)
        .edge("clean", "size")
        .edge("size", "pick")
        .switch("pick", "size", [("long", "long")])
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("at least two routes"), "{err}");
}

static ORDER: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

/// Logs `first` and passes the text on.
#[tool]
fn first_leg(clean: String) -> String {
    ORDER.lock().unwrap().push("first");
    clean
}

/// Logs `second` and passes the text on.
#[tool]
fn second_leg(first: String) -> String {
    ORDER.lock().unwrap().push("second");
    first
}

/// Logs `late` and passes the text on.
#[tool]
fn late_leg(clean: String) -> String {
    ORDER.lock().unwrap().push("late");
    clean
}

/// Joins the two branch outputs.
#[tool]
fn legs_joined(second: String, late: String) -> String {
    format!("{second}+{late}")
}

#[tokio::test]
async fn deferred_node_runs_last() {
    let built = Graph::new("defer")
        .step("clean", trim_input)
        .step("first", first_leg)
        .step("second", second_leg)
        .step("late", late_leg)
        .step("glued", legs_joined)
        .parallel("clean", ["first", "late"])
        .edge("first", "second")
        .join("both", ["second", "late"])
        .edge("both", "glued")
        .defer("late")
        .build()
        .await
        .unwrap();
    assert_eq!(built.run("x").await.unwrap(), serde_json::json!("x+x"));
    assert_eq!(*ORDER.lock().unwrap(), ["first", "second", "late"]);
    let err = Graph::new("bad")
        .step("clean", trim_input)
        .defer("nope")
        .build()
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not an agent or step node"),
        "{err}"
    );
}

/// Builds scratch text from the cleaned input.
#[tool]
fn scratch_note(clean: String) -> String {
    format!("note:{clean}")
}

/// Uppercases the scratch note, empty when a resume lost it.
#[tool]
fn upper_scratch(scratch: Option<String>) -> String {
    scratch.unwrap_or_default().to_uppercase()
}

#[tokio::test]
async fn untracked_key_not_in_checkpoint() {
    let built = Graph::new("scratch")
        .step("clean", trim_input)
        .step("scratch", scratch_note)
        .step("upper", upper_scratch)
        .edge("clean", "scratch")
        .edge("scratch", "upper")
        .untracked("scratch")
        .build()
        .await
        .unwrap();
    let report = built.run_with(" hi ").await.unwrap();
    assert_eq!(report.output(), &serde_json::json!("NOTE:HI"));
    let history = built.history(report.run_id()).await.unwrap();
    assert!(history.len() > 2, "{}", history.len());
    for cp in &history {
        let run = troupekit_graph::GraphRun::from_checkpoint(cp).unwrap();
        let kept = run.state().get("scratch").filter(|v| !v.is_null());
        assert!(
            kept.is_none(),
            "step {} kept the untracked key: {kept:?}",
            cp.step
        );
        assert!(
            !cp.state.to_string().contains("note:hi"),
            "step {} holds the text",
            cp.step
        );
    }
}

/// Answers the long path with the text the goto agent was fed.
#[tool]
fn long_path(clean: String) -> String {
    format!("long:{clean}")
}

/// Answers the short path with the text the goto agent was fed.
#[tool]
fn short_path(clean: String) -> String {
    format!("short:{clean}")
}

/// A router agent whose model picks `long_path` for input with a space,
/// else `short_path`, as the goto reply object.
fn router() -> Agent {
    let model = troupekit_graph::testing::FnModel::new("fake/m", |req| {
        let asked = req
            .messages
            .last()
            .map(|m| m.text_content())
            .unwrap_or_default();
        let next = if asked.contains("hello world") {
            "long_path"
        } else {
            "short_path"
        };
        troupekit_graph::testing::text_reply(
            &format!(r#"{{"next": "{next}", "reason": "fits"}}"#),
            5,
        )
    });
    Agent::new("router")
        .instructions("Pick the path.")
        .model("fake/m")
        .model_client(std::sync::Arc::new(model))
}

#[tokio::test]
async fn goto_agent_picks_next_node() {
    let built = Graph::new("routed")
        .step("clean", trim_input)
        .goto("route", router(), ["long_path", "short_path"])
        .step("long_path", long_path)
        .step("short_path", short_path)
        .edge("clean", "route")
        .build()
        .await
        .unwrap();
    assert_eq!(
        built.run(" hello world ").await.unwrap(),
        serde_json::json!("long:hello world")
    );
    assert_eq!(
        built.run("hi").await.unwrap(),
        serde_json::json!("short:hi")
    );
    let err = Graph::new("bad")
        .step("clean", trim_input)
        .goto("route", router(), ["long_path", "short_path"])
        .step("long_path", long_path)
        .step("short_path", short_path)
        .edge("clean", "route")
        .edge("route", "long_path")
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("picks its next node"), "{err}");
}

/// Uppercases the subgraph input.
#[tool]
fn shout_input(input: String) -> String {
    input.to_uppercase()
}

/// Adds a bang to the cleaned text.
#[tool]
fn bang_clean(clean: String) -> String {
    format!("{clean}!")
}

/// Wraps the subgraph's answer in brackets.
#[tool]
fn wrap_loud(loud: String) -> String {
    format!("[{loud}]")
}

/// Wraps the nested subgraph's answer in angle brackets.
#[tool]
fn seal_b(b: String) -> String {
    format!("<{b}>")
}

/// The fan-out graph of `parallel_then_join_in_one_line`, unbuilt, so a
/// test can embed it as a subgraph: answers `UPPER:count` of its input.
fn fan() -> Graph {
    Graph::new("fan")
        .step("clean", trim_input)
        .step("upper", upper_clean)
        .step("count", count_clean)
        .step("report", report_both)
        .parallel("clean", ["upper", "count"])
        .join("both", ["upper", "count"])
        .edge("both", "report")
}

#[tokio::test]
async fn subgraph_runs_as_one_node() {
    let inner = Graph::new("inner")
        .step("clean", shout_input)
        .step("tail", bang_clean);
    let built = Graph::new("outer")
        .step("clean", trim_input)
        .subgraph("loud", inner)
        .step("done", wrap_loud)
        .build()
        .await
        .unwrap();
    assert_eq!(
        built.run("  hi  ").await.unwrap(),
        serde_json::json!("[HI!]")
    );
    let ids: Vec<&str> = built
        .workflow()
        .nodes
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(ids.iter().filter(|id| **id == "loud").count(), 1);
    assert_eq!(
        ids.iter().filter(|id| **id == "clean").count(),
        1,
        "the child's `clean` stays inside it"
    );
    assert!(!ids.contains(&"tail"), "{ids:?}");
}

#[tokio::test]
async fn subgraph_nests_and_repeats() {
    let built = Graph::new("outer")
        .subgraph("a", fan())
        .subgraph("b", Graph::new("wrap").subgraph("inner", fan()))
        .step("sealed", seal_b)
        .build()
        .await
        .unwrap();
    assert_eq!(
        built.run("  hi  ").await.unwrap(),
        serde_json::json!("<HI:2:4>")
    );
}

/// Keeps every step and branch write in memory and records the run id of
/// each branch write, so a test can see which runs still hold rows.
#[derive(Default)]
struct Rows {
    inner: troupekit_core::inmem::InMemCheckpoints,
    runs: std::sync::Mutex<std::collections::BTreeSet<troupekit_core::ids::RunId>>,
}

#[async_trait::async_trait]
impl troupekit_core::store::CheckpointStore for Rows {
    async fn save(
        &self,
        cp: troupekit_core::store::Checkpoint,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.inner.save(cp).await
    }

    async fn latest(
        &self,
        run_id: troupekit_core::ids::RunId,
    ) -> Result<Option<troupekit_core::store::Checkpoint>, troupekit_core::error::CoreError> {
        self.inner.latest(run_id).await
    }

    async fn history(
        &self,
        run_id: troupekit_core::ids::RunId,
    ) -> Result<Vec<troupekit_core::store::Checkpoint>, troupekit_core::error::CoreError> {
        self.inner.history(run_id).await
    }

    async fn save_branch(
        &self,
        run_id: troupekit_core::ids::RunId,
        step: u64,
        write: troupekit_core::store::BranchWrite,
    ) -> Result<bool, troupekit_core::error::CoreError> {
        self.runs.lock().unwrap().insert(run_id);
        self.inner.save_branch(run_id, step, write).await
    }

    async fn branch_writes(
        &self,
        run_id: troupekit_core::ids::RunId,
        step: u64,
    ) -> Result<Vec<troupekit_core::store::BranchWrite>, troupekit_core::error::CoreError> {
        self.inner.branch_writes(run_id, step).await
    }

    async fn drop_branch_writes(
        &self,
        run_id: troupekit_core::ids::RunId,
        below: u64,
    ) -> Result<u64, troupekit_core::error::CoreError> {
        self.inner.drop_branch_writes(run_id, below).await
    }
}

#[tokio::test]
async fn finished_subgraph_leaves_no_branch_rows() {
    use troupekit_core::store::CheckpointStore;
    let store = std::sync::Arc::new(Rows {
        inner: troupekit_core::inmem::InMemCheckpoints::with_history(),
        runs: Default::default(),
    });
    let built = Graph::new("outer")
        .subgraph("a", fan())
        .checkpoints(troupekit::Storage::custom(store.clone()))
        .build()
        .await
        .unwrap();
    let report = built.run_with("  hi  ").await.unwrap();
    assert_eq!(report.output(), &serde_json::json!("HI:2"));
    let runs = store.runs.lock().unwrap().clone();
    assert!(
        runs.iter().any(|r| *r != report.run_id()),
        "the child's fan-out kept its branch writes under the child run"
    );
    for run in runs {
        for step in 0..=64 {
            let left = store.branch_writes(run, step).await.unwrap();
            assert!(
                left.is_empty(),
                "run {run} step {step} keeps {} rows",
                left.len()
            );
        }
    }
}

#[tokio::test]
async fn subgraph_refuses_what_it_would_drop() {
    let gated = Graph::new("gated")
        .step("clean", trim_input)
        .approval("ok", "Ship it?")
        .step("upper", upper_clean)
        .edge("clean", "ok")
        .edge("ok", "upper");
    let err = Graph::new("outer")
        .subgraph("gate", gated)
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("subgraph `gate`"), "{err}");
    let capped = Graph::new("capped")
        .step("clean", trim_input)
        .limits(troupekit_agent::Limits {
            run: Some(5),
            ..Default::default()
        });
    let err = Graph::new("outer")
        .subgraph("cap", capped)
        .build()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("subgraph `cap`"), "{err}");
}

fn twin_step(node: &str) -> troupekit_graph::ChildStep {
    troupekit_graph::ChildStep {
        node: node.into(),
        item: None,
    }
}

#[tokio::test]
async fn answer_at_takes_the_path_and_never_reroutes() {
    let built = Graph::new("gate")
        .step("clean", trim_input)
        .approval("ok", "Ship it?")
        .step("upper", upper_clean)
        .edge("clean", "ok")
        .edge("ok", "upper")
        .checkpoints(kept())
        .build()
        .await
        .unwrap();
    let run = paused(built.run_with("  hi  ").await.unwrap_err());
    let yes = serde_json::json!(true);
    let wrong = built
        .answer_at(run, &[twin_step("sub")], "ok", yes.clone())
        .await
        .unwrap_err();
    assert!(wrong.to_string().contains("no branch waits"), "{wrong}");
    assert_eq!(
        built.answer_at(run, &[], "ok", yes).await.unwrap(),
        serde_json::json!("HI")
    );
}
