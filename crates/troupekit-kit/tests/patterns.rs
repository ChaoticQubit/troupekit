use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use troupekit::{Agent, Crew, Graph, Handoff, KitError, Task, Team};
use troupekit_agent::Limits;
use troupekit_graph::testing::{text_reply, FnModel};
use troupekit_providers::Model;

fn agent(name: &str, model: Arc<dyn Model>) -> Agent {
    Agent::new(name)
        .instructions("Do the work.")
        .model("fake/m")
        .model_client(model)
}

fn counted_reply(count: Arc<AtomicUsize>, reply: &'static str) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |_req| {
        count.fetch_add(1, Ordering::SeqCst);
        text_reply(reply, 10)
    }))
}

fn counted_echo(count: Arc<AtomicUsize>) -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", move |req| {
        count.fetch_add(1, Ordering::SeqCst);
        let asked = req
            .messages
            .last()
            .map(|m| m.text_content())
            .unwrap_or_default();
        text_reply(&format!("Hello! You said: {asked}"), 10)
    }))
}

fn counter() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

fn router() -> Arc<dyn Model> {
    Arc::new(FnModel::new("fake/m", |_req| {
        text_reply(r#"{"next":"tech","reason":"broken device"}"#, 10)
    }))
}

fn config_message(err: KitError) -> String {
    match err {
        KitError::Config { message, .. } => message,
        other => panic!("expected a config error, got {other:?}"),
    }
}

#[tokio::test]
async fn team_in_one_line() {
    let (billing, tech) = (counter(), counter());
    let out = Team::route(agent("desk", router()))
        .member(agent("billing", counted_echo(billing.clone())))
        .member(agent("tech", counted_echo(tech.clone())))
        .run("My laptop broke")
        .await
        .unwrap();
    let text = out.as_str().expect("a route team answers with text");
    assert!(text.starts_with("Hello! You said: "), "{text}");
    assert!(text.contains("My laptop broke"), "{text}");
    assert_eq!(tech.load(Ordering::SeqCst), 1);
    assert_eq!(billing.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn crew_in_one_line() {
    let (research, write) = (counter(), counter());
    let out = Crew::sequential()
        .task(Task::new(
            "research",
            agent("researcher", counted_reply(research.clone(), "Facts.")),
            "Collect facts.",
        ))
        .task(
            Task::new(
                "write",
                agent("writer", counted_reply(write.clone(), "Report.")),
                "Write it.",
            )
            .context(["research"]),
        )
        .run("Rust agents")
        .await
        .unwrap();
    assert_eq!(out, json!("Report."));
    assert_eq!(research.load(Ordering::SeqCst), 1);
    assert_eq!(write.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn handoff_in_one_line() {
    let (desk, billing, tech) = (counter(), counter(), counter());
    let to_tech = r#"{"next":"tech","reason":"hardware","answer":""}"#;
    let fixed = r#"{"next":"end","reason":"done","answer":"Replace the screen."}"#;
    let front = agent("desk", counted_reply(desk.clone(), to_tech));
    let report = Handoff::new(front.clone())
        .allow(
            front,
            [
                agent("billing", counted_reply(billing.clone(), fixed)),
                agent("tech", counted_reply(tech.clone(), fixed)),
            ],
        )
        .run_with("My laptop broke")
        .await
        .unwrap();
    assert_eq!(report.output(), &json!("Replace the screen."));
    assert_eq!(desk.load(Ordering::SeqCst), 1);
    assert_eq!(tech.load(Ordering::SeqCst), 1);
    assert_eq!(billing.load(Ordering::SeqCst), 0);
    let receipts = report.state()["handoffs"]
        .as_array()
        .expect("receipts are on by default");
    assert_eq!(receipts.len(), 2, "{receipts:?}");
}

#[tokio::test]
async fn crew_replay_from_task() {
    let (research, write) = (counter(), counter());
    let built = Crew::sequential()
        .task(Task::new(
            "research",
            agent("researcher", counted_reply(research.clone(), "Facts.")),
            "Collect facts.",
        ))
        .task(
            Task::new(
                "write",
                agent("writer", counted_reply(write.clone(), "Report.")),
                "Write it.",
            )
            .context(["research"]),
        )
        .build()
        .await
        .unwrap();
    let first = built.run_with("Rust agents").await.unwrap();
    assert_eq!(write.load(Ordering::SeqCst), 1);
    let child = built.replay_from(first.run_id(), "write").await.unwrap();
    assert_eq!(built.resume(child).await.unwrap(), json!("Report."));
    assert_eq!(
        research.load(Ordering::SeqCst),
        1,
        "a replay from `write` ran `research` again"
    );
    assert_eq!(
        write.load(Ordering::SeqCst),
        2,
        "a replay from `write` did not run `write` again"
    );
    let err = built
        .replay_from(first.run_id(), "review")
        .await
        .unwrap_err();
    assert!(config_message(err).contains("before node `review`"));
}

#[tokio::test]
async fn team_as_graph_node() {
    let tech = counter();
    let desk = Team::route(agent("desk", router()))
        .member(agent("billing", counted_echo(counter())))
        .member(agent("tech", counted_echo(tech.clone())));
    let out = Graph::new("support")
        .agent(
            "intake",
            agent(
                "intake",
                counted_reply(counter(), "Laptop screen is cracked."),
            ),
        )
        .team("desk", desk.clone())
        .run("help")
        .await
        .unwrap();
    assert_eq!(out, json!("Hello! You said: Laptop screen is cracked."));
    assert_eq!(tech.load(Ordering::SeqCst), 1);

    let refused = [
        (
            desk.clone().limits(Limits {
                run: Some(1),
                ..Limits::default()
            }),
            "sets its own limits",
        ),
        (desk.clone().approve("billing"), "has a human node"),
        (
            Team::broadcast(agent("desk", router())).member(agent("tech", counted_echo(counter()))),
            "tasks or broadcast team",
        ),
    ];
    for (team, want) in refused {
        let err = Graph::new("support")
            .agent("intake", agent("intake", counted_reply(counter(), "x")))
            .team("desk", team)
            .build()
            .await
            .unwrap_err();
        let message = config_message(err);
        assert!(message.contains(want), "{message}");
    }
}

#[tokio::test]
async fn crew_and_handoff_as_graph_nodes() {
    let crew = Crew::sequential().task(Task::new(
        "write",
        agent("writer", counted_reply(counter(), "Report.")),
        "Write it.",
    ));
    let fixed = r#"{"next":"end","reason":"done","answer":"Sent."}"#;
    let handoff = Handoff::new(agent("mailer", counted_reply(counter(), fixed)));
    let out = Graph::new("pipeline")
        .crew("report", crew)
        .handoff("send", handoff)
        .run("topic")
        .await
        .unwrap();
    assert_eq!(out, json!("Sent."));
}

#[tokio::test]
async fn pattern_builders_store_and_check_laws() {
    let built = Team::route(agent("desk", router()))
        .member(agent("tech", counted_echo(counter())))
        .law("spend never passes the cap")
        .auto_laws(false)
        .build()
        .await
        .unwrap();
    assert_eq!(built.laws().inline(), ["spend never passes the cap"]);
    assert!(!built.laws().auto());

    let blank = Crew::sequential()
        .task(Task::new(
            "write",
            agent("writer", counted_reply(counter(), "R.")),
            "Write it.",
        ))
        .law("  ")
        .build()
        .await
        .unwrap_err();
    assert!(config_message(blank).contains("inline law 1 is blank"));

    let missing = Handoff::new(agent("desk", router()))
        .laws("no/such/laws.bend")
        .build()
        .await
        .unwrap_err();
    assert!(matches!(missing, KitError::Config { .. }), "{missing:?}");
}

#[tokio::test]
async fn defaults_are_the_safe_values() {
    let fixed = r#"{"next":"end","reason":"done","answer":"ok"}"#;
    let handoff = Handoff::new(agent("desk", counted_reply(counter(), fixed)))
        .build()
        .await
        .unwrap();
    assert_eq!(
        handoff.workflow().max_steps,
        (8 + 1) * 16,
        "eight handoffs at most"
    );
    assert_eq!(handoff.workflow().max_retries, 3);
    assert!(handoff.laws().auto());
    let report = handoff.run_with("hi").await.unwrap();
    assert!(report.state().contains_key("handoffs"), "receipts are on");

    let team = Team::coordinate(agent("lead", router()))
        .member(agent("tech", counted_echo(counter())))
        .build()
        .await
        .unwrap();
    assert_eq!(team.workflow().max_retries, 3);
    assert!(team.laws().inline().is_empty() && team.laws().paths().is_empty());
}

#[tokio::test]
async fn pattern_builders_refuse_what_a_team_agent_refuses() {
    let private = Team::route(agent("desk", router()).private(true))
        .member(agent("tech", counted_echo(counter())))
        .build()
        .await
        .unwrap_err();
    assert!(config_message(private).contains("agent `tech` is not private"));

    let own_limits = Crew::sequential()
        .task(Task::new(
            "write",
            agent("writer", counted_reply(counter(), "R.")).limits(Limits {
                run: Some(1),
                ..Limits::default()
            }),
            "Write it.",
        ))
        .build()
        .await
        .unwrap_err();
    assert!(config_message(own_limits).contains("sets its own limits"));

    let twins = Crew::sequential()
        .task(Task::new(
            "research",
            agent("writer", counted_reply(counter(), "A.")),
            "Collect.",
        ))
        .task(Task::new(
            "write",
            agent("writer", counted_reply(counter(), "B.")).instructions("Other."),
            "Write.",
        ))
        .build()
        .await
        .unwrap_err();
    assert!(config_message(twins).contains("two different agents are named `writer`"));

    let same = agent("writer", counted_reply(counter(), "R."));
    let built = Crew::sequential()
        .task(Task::new("draft", same.clone(), "Draft it."))
        .task(Task::new("write", same, "Write it.").context(["draft"]))
        .build()
        .await;
    assert!(built.is_ok(), "one agent in two tasks: {:?}", built.err());

    let empty = Team::route(agent("desk", router()))
        .build()
        .await
        .unwrap_err();
    assert!(
        matches!(empty, KitError::Workflow(_) | KitError::Config { .. }),
        "{empty:?}"
    );
}

#[tokio::test]
async fn pattern_spend_counts_against_the_run_limit() {
    let spent = Team::route(agent("desk", router()))
        .member(agent("tech", counted_echo(counter())))
        .limits(Limits {
            run: Some(1),
            ..Limits::default()
        })
        .run("My laptop broke")
        .await;
    assert!(
        spent.is_err(),
        "a run limit of one micro-dollar let a team call its models: {spent:?}"
    );
}
