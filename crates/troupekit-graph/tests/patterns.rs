use toml::{Table, Value};
use troupekit_graph::patterns::{compile, load};
use troupekit_graph::{Flow, FlowKind, JoinMode, Reducer, WorkflowError};

const FILE: &str = "test/team.toml";

const ROUTE: &str = "name = 'triage'\n[team]\nmode = 'route'\nleader = 'triage-lead'\n\
                     members = ['billing', 'tech', 'sales']\napprove = ['billing']\n\
                     [team.state]\ncustomer = 'string?'\n";

const COORDINATE: &str =
    "name = 'desk'\n[team]\nmode = 'coordinate'\nleader = 'lead'\nmembers = ['billing', 'tech']\n";

fn golden(name: &str) -> Table {
    let path = format!(
        "{}/tests/fixtures/patterns/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    toml::from_str(&text).unwrap()
}

fn refused(text: &str, field: &str, part: &str) -> WorkflowError {
    let e = compile(FILE, text).expect_err(&format!("expected `{field}` error for:\n{text}"));
    assert_eq!(e.file, FILE, "{e}");
    assert_eq!(e.field, field, "{e}");
    assert!(e.message.contains(part), "`{part}` not in: {e}");
    e
}

fn nodes(table: &Table) -> &Vec<Value> {
    table["nodes"].as_array().unwrap()
}

fn node<'a>(table: &'a Table, id: &str) -> &'a Table {
    nodes(table)
        .iter()
        .filter_map(Value::as_table)
        .find(|n| n["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("no node `{id}`"))
}

fn edge_list(table: &Table) -> Vec<(&str, &str, Option<&str>)> {
    table["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let e = e.as_table().unwrap();
            let when = e.get("when").and_then(Value::as_str);
            (e["from"].as_str().unwrap(), e["to"].as_str().unwrap(), when)
        })
        .collect()
}

fn strs(v: &Value) -> Vec<&str> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect()
}

#[test]
fn route_compiles_to_goto_leader_and_members() {
    let table = compile(FILE, ROUTE).unwrap();
    assert_eq!(table, golden("team_route.toml"));
    let lead = node(&table, "triage_lead");
    assert_eq!(lead["persona"].as_str(), Some("triage-lead"));
    assert_eq!(strs(&lead["goto"]), ["approve_billing", "tech", "sales"]);
    assert!(
        lead.get("writes").is_none(),
        "a router leader writes nothing"
    );
    for id in ["billing", "tech", "sales"] {
        assert_eq!(node(&table, id)["writes"].as_str(), Some("output"));
    }
}

#[test]
fn coordinate_compiles_to_leader_with_delegates() {
    let table = compile(FILE, COORDINATE).unwrap();
    assert_eq!(table, golden("team_coordinate.toml"));
    let lead = node(&table, "lead");
    assert_eq!(strs(&lead["delegates"]), ["billing", "tech"]);
    assert_eq!(lead["writes"].as_str(), Some("output"));
    assert_eq!(nodes(&table).len(), 2, "members are delegates, not nodes");
}

const PANEL: &str = "name = 'panel'\n[team]\nmode = 'collaborate'\nleader = 'chair'\n\
                     members = ['law', 'tax']\n";

#[test]
fn collaborate_compiles_to_fan_out_join_and_synthesis() {
    let table = compile(FILE, PANEL).unwrap();
    assert_eq!(table, golden("team_collaborate.toml"));
    assert_eq!(node(&table, "brief")["persona"].as_str(), Some("chair"));
    assert_eq!(node(&table, "gather")["kind"].as_str(), Some("join"));
    let synth = node(&table, "synthesize");
    assert_eq!(strs(&synth["reads"]), ["input", "law_answer", "tax_answer"]);
    assert_eq!(synth["writes"].as_str(), Some("output"));
    refused(
        &PANEL.replace("['law', 'tax']", "['law']"),
        "team.members",
        "2 or more members",
    );
}

#[test]
fn broadcast_compiles_to_fan_out_and_merge() {
    let table = compile(FILE, &PANEL.replace("collaborate", "broadcast")).unwrap();
    assert_eq!(table, golden("team_broadcast.toml"));
    assert_eq!(table["reducers"]["answers"].as_str(), Some("append"));
    for id in ["law", "tax"] {
        assert_eq!(node(&table, id)["writes"].as_str(), Some("answers"));
    }
    assert!(
        nodes(&table)
            .iter()
            .all(|n| n["id"].as_str() != Some("synthesize"))
    );
}

#[test]
fn team_state_keys_reach_every_member() {
    let text = ROUTE.replace(
        "customer = 'string?'\n",
        "customer = 'string?'\nplan = 'enum(free, pro)?'\n",
    );
    let table = compile(FILE, &text).unwrap();
    let state = table["state"].as_table().unwrap();
    assert_eq!(state["plan"].as_str(), Some("enum(free, pro)?"));
    for id in ["triage_lead", "billing", "tech", "sales"] {
        assert_eq!(
            strs(&node(&table, id)["reads"]),
            ["input", "customer", "plan"],
            "{id}"
        );
    }
    let unsorted = format!("{COORDINATE}[team.state]\nzone = 'string?'\nage = 'int?'\n");
    let unsorted = compile(FILE, &unsorted).unwrap();
    assert_eq!(
        strs(&node(&unsorted, "lead")["reads"]),
        ["input", "age", "zone"]
    );
    let coordinated = compile(
        FILE,
        &format!("{COORDINATE}[team.state]\nplan = 'string?'\n"),
    );
    let coordinated = coordinated.unwrap();
    assert_eq!(
        strs(&node(&coordinated, "lead")["reads"]),
        ["input", "plan"]
    );
    refused(
        &format!("{COORDINATE}[team.state]\noutput = 'string'\n"),
        "team.state.output",
        "already used",
    );
    refused(
        &format!("{COORDINATE}[team.state]\nBad = 'string'\n"),
        "team.state.Bad",
        "[a-z_][a-z0-9_]*",
    );
    refused(
        &format!("{COORDINATE}[team.state]\nplan = 3\n"),
        "team.state.plan",
        "type string",
    );
}

#[test]
fn approve_inserts_a_human_approval_before_member_answer() {
    let table = compile(FILE, ROUTE).unwrap();
    let gate = node(&table, "approve_billing");
    assert_eq!(gate["kind"].as_str(), Some("human"));
    assert_eq!(gate["ask"].as_str(), Some("approval"));
    assert_eq!(gate["writes"].as_str(), Some("billing_approved"));
    let check = node(&table, "check_billing");
    assert_eq!(check["kind"].as_str(), Some("switch"));
    assert_eq!(check["on"].as_str(), Some("billing_approved"));
    let edges = edge_list(&table);
    assert!(edges.contains(&("approve_billing", "check_billing", None)));
    assert!(edges.contains(&("check_billing", "billing", Some("true"))));
    assert!(edges.contains(&("check_billing", "end", Some("false"))));
    assert!(
        !edges
            .iter()
            .any(|e| e.1 == "billing" && e.0 != "check_billing")
    );
    refused(
        &ROUTE.replace("approve = ['billing']", "approve = ['nobody']"),
        "team.approve[0]",
        "not a member",
    );
    refused(
        &format!("{COORDINATE}approve = ['billing']\n"),
        "team.approve",
        "mode `route`",
    );
}

#[test]
fn team_with_unknown_mode_is_refused() {
    let e = refused(
        &COORDINATE.replace("coordinate", "anarchy"),
        "team.mode",
        "`anarchy` must be one of route, coordinate, collaborate, broadcast, tasks",
    );
    assert!(!e.message.is_empty());
    refused(
        &format!("{COORDINATE}colour = 'red'\n"),
        "colour",
        "unknown field",
    );
    refused(
        &COORDINATE.replace("members = ['billing', 'tech']", "members = []"),
        "team.members",
        "1 to 32",
    );
    refused(
        &COORDINATE.replace("['billing', 'tech']", "['billing', 'billing']"),
        "team.members[1]",
        "repeats",
    );
    refused(
        &COORDINATE.replace("['billing', 'tech']", "['billing', 'lead']"),
        "team.members[1]",
        "is the leader",
    );
    refused(
        &COORDINATE.replace("leader = 'lead'", "leader = 'Lead'"),
        "team.leader",
        "[a-z0-9-]",
    );
    refused(
        &format!("{COORDINATE}max_iterations = 3\n"),
        "team.max_iterations",
        "only for mode `tasks`",
    );
}

#[test]
fn persona_names_map_to_node_ids_and_collisions_are_refused() {
    let text = ROUTE.replace("['billing', 'tech', 'sales']", "['2fa', 'tech', 'sales']");
    let text = text.replace("approve = ['billing']", "approve = []");
    let table = compile(FILE, &text).unwrap();
    assert_eq!(node(&table, "p_2fa")["persona"].as_str(), Some("2fa"));
    refused(
        &text.replace("['2fa', 'tech', 'sales']", "['1', 'p-1']"),
        "team.members[1]",
        "node id `p_1` is already used",
    );
    let long = format!("1{}", "a".repeat(63));
    refused(
        &text.replace("'2fa'", &format!("'{long}'")),
        "team.members[0]",
        "longer than 64 characters",
    );
    let fits = format!("1{}", "a".repeat(61));
    let table = compile(FILE, &text.replace("'2fa'", &format!("'{fits}'"))).unwrap();
    assert_eq!(
        node(&table, &format!("p_{fits}"))["persona"].as_str(),
        Some(fits.as_str())
    );
    refused(
        &COORDINATE.replace("leader = 'lead'", "leader = 'end'"),
        "team",
        "node id `end` is already used",
    );
}

#[test]
fn pattern_text_with_toml_syntax_stays_text() {
    let hostile = "string\"\n[[nodes]]\nid = \"evil\"\nkind = \"end\"\n";
    let text = format!("{COORDINATE}[team.state]\nnote = '''{hostile}'''\n");
    let table = compile(FILE, &text).unwrap();
    let round: Table = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
    assert_eq!(round, table);
    assert_eq!(nodes(&round).len(), 2, "no node is injected");
    assert_eq!(round["state"]["note"].as_str(), Some(hostile));
}

#[test]
fn load_refuses_two_patterns_in_one_file() {
    refused(
        &format!("{COORDINATE}[crew]\nprocess = 'sequential'\n"),
        "crew",
        "found `team` and `crew`",
    );
    refused(
        "name = 'x'\n",
        "",
        "one of nodes, team, crew, handoff or steps",
    );
    let flow = "name = 'f'\nstart = 'e'\n[[nodes]]\nid = 'e'\nkind = 'end'\n";
    assert_eq!(
        compile(FILE, flow).unwrap(),
        toml::from_str::<Table>(flow).unwrap()
    );
}

#[test]
fn defaults_are_the_safe_values() {
    let table = compile(FILE, COORDINATE).unwrap();
    let state = table["state"].as_table().unwrap();
    assert_eq!(state.len(), 2, "only input and output");
    assert_eq!(state["input"].as_str(), Some("string"));
    assert_eq!(state["output"].as_str(), Some("string"));
    let route = compile(FILE, &ROUTE.replace("approve = ['billing']\n", "")).unwrap();
    assert!(
        nodes(&route)
            .iter()
            .all(|n| n["kind"].as_str() != Some("human"))
    );
    assert!(
        table.get("max_steps").is_none(),
        "the workflow step cap applies"
    );
}

const REPORT: &str = "name = 'report'\n[crew]\nprocess = 'sequential'\n\
    [crew.state]\nneeds_report = 'bool'\n\
    [[crew.tasks]]\nid = 'research'\nagent = 'researcher'\n\
    description = 'Collect facts about {input}.'\nexpected_output = 'A list of facts.'\n\
    [[crew.tasks]]\nid = 'fact_check'\nagent = 'checker'\ndescription = 'Check the facts.'\n\
    context = ['research']\nasync = true\n\
    [[crew.tasks]]\nid = 'write'\nagent = 'writer'\ndescription = 'Write the report.'\n\
    context = ['research', 'fact_check']\nhuman_input = true\nwhen = 'needs_report'\n";

fn crew(tasks: &[&str]) -> String {
    let mut text = "name = 'c'\n[crew]\nprocess = 'sequential'\n".to_string();
    for t in tasks {
        text.push_str("[[crew.tasks]]\n");
        text.push_str(t);
        text.push('\n');
    }
    text
}

fn task(id: &str, extra: &str) -> String {
    format!("id = '{id}'\nagent = 'a-{id}'\ndescription = 'Do {id}.'\n{extra}")
}

#[test]
fn sequential_crew_chains_tasks_in_order() {
    let table = compile(
        FILE,
        &crew(&[&task("a", ""), &task("b", ""), &task("c", "")]),
    )
    .unwrap();
    assert_eq!(table["start"].as_str(), Some("a"));
    assert_eq!(
        edge_list(&table),
        [("a", "b", None), ("b", "c", None), ("c", "end", None)]
    );
    assert_eq!(node(&table, "a")["writes"].as_str(), Some("a"));
    assert_eq!(node(&table, "b")["writes"].as_str(), Some("b"));
    assert_eq!(node(&table, "c")["writes"].as_str(), Some("output"));
    assert_eq!(node(&table, "b")["persona"].as_str(), Some("a-b"));
    assert_eq!(node(&table, "b")["prompt"].as_str(), Some("Do b."));
    assert_eq!(table["state"]["a"].as_str(), Some("string?"));
}

#[test]
fn task_context_feeds_named_outputs_only() {
    let text = crew(&[
        &task("a", ""),
        &task("b", ""),
        &task("c", "context = ['a']\nexpected_output = 'One line.'"),
    ]);
    let table = compile(FILE, &text).unwrap();
    assert_eq!(strs(&node(&table, "a")["reads"]), ["input"]);
    assert_eq!(strs(&node(&table, "b")["reads"]), ["input"]);
    assert_eq!(strs(&node(&table, "c")["reads"]), ["input", "a"]);
    let prompt = node(&table, "c")["prompt"].as_str().unwrap();
    assert_eq!(prompt, "Do c.\n\nExpected output: One line.");
}

#[test]
fn async_tasks_compile_to_a_fan_out_joined_before_first_reader() {
    let text = crew(&[
        &task("a", ""),
        &task("check", "context = ['a']\nasync = true"),
        &task("outline", "context = ['a']"),
        &task("write", "context = ['check', 'outline']"),
    ]);
    let table = compile(FILE, &text).unwrap();
    assert_eq!(node(&table, "join_check")["kind"].as_str(), Some("join"));
    assert_eq!(
        edge_list(&table),
        [
            ("a", "check", None),
            ("check", "join_check", None),
            ("a", "outline", None),
            ("outline", "join_check", None),
            ("join_check", "write", None),
            ("write", "end", None),
        ]
    );
    let unread = crew(&[&task("a", ""), &task("b", "async = true"), &task("c", "")]);
    let unread = compile(FILE, &unread).unwrap();
    let edges = edge_list(&unread);
    assert!(edges.contains(&("c", "join_b", None)));
    assert!(edges.contains(&("join_b", "end", None)));
    refused(
        &crew(&[&task("a", "async = true"), &task("b", "")]),
        "crew.tasks[0].async",
        "nothing to run beside",
    );
    refused(
        &crew(&[
            &task("a", ""),
            &task("b", "async = true"),
            &task("c", "async = true"),
            &task("d", "context = ['b', 'c']"),
        ]),
        "crew.tasks[2].async",
        "inside another async span",
    );
    assert_eq!(
        compile(FILE, REPORT).unwrap(),
        golden("crew_sequential.toml")
    );
}

#[test]
fn human_input_inside_an_async_span_is_refused() {
    refused(
        &crew(&[
            &task("draft", ""),
            &task("facts", "async = true"),
            &task("review", "human_input = true"),
            &task("write", "context = ['facts']"),
        ]),
        "crew.tasks[2].human_input",
        "inside an async span",
    );
    let closer = crew(&[
        &task("draft", ""),
        &task("facts", "async = true"),
        &task("write", "context = ['facts']\nhuman_input = true"),
        &task("final", ""),
    ]);
    compile(FILE, &closer).unwrap();
}

#[test]
fn conditional_task_compiles_to_switch() {
    let text = crew(&[&task("a", ""), &task("b", "when = 'go'"), &task("c", "")]).replacen(
        "[[crew.tasks]]",
        "[crew.state]\ngo = 'bool'\n[[crew.tasks]]",
        1,
    );
    let table = compile(FILE, &text).unwrap();
    let switch = node(&table, "when_b");
    assert_eq!(switch["kind"].as_str(), Some("switch"));
    assert_eq!(switch["on"].as_str(), Some("go"));
    let edges = edge_list(&table);
    assert!(edges.contains(&("a", "when_b", None)));
    assert!(edges.contains(&("when_b", "b", Some("true"))));
    assert!(edges.contains(&("when_b", "c", Some("false"))));
    assert!(edges.contains(&("b", "c", None)));
    refused(
        &crew(&[&task("a", ""), &task("b", "when = 'nope'")]),
        "crew.tasks[1].when",
        "not declared in [crew.state]",
    );
}

#[test]
fn a_skippable_last_task_shares_the_answer_key_with_the_last_task_without_when() {
    let state = "[crew.state]\ngo = 'bool'\nmore = 'bool'\n[[crew.tasks]]";
    let text = crew(&[
        &task("a", ""),
        &task("b", ""),
        &task("c", "when = 'go'\ncontext = ['b']"),
        &task("d", "when = 'more'\ncontext = ['a', 'b']"),
    ])
    .replacen("[[crew.tasks]]", state, 1);
    let table = compile(FILE, &text).unwrap();
    assert_eq!(node(&table, "a")["writes"].as_str(), Some("a"));
    assert_eq!(node(&table, "b")["writes"].as_str(), Some("output"));
    assert_eq!(node(&table, "c")["writes"].as_str(), Some("c"));
    assert_eq!(node(&table, "d")["writes"].as_str(), Some("output"));
    assert_eq!(strs(&node(&table, "c")["reads"]), ["input", "output"]);
    assert_eq!(strs(&node(&table, "d")["reads"]), ["input", "a", "output"]);
    assert!(table["state"].get("b").is_none());
    assert!(edge_list(&table).contains(&("when_d", "end", Some("false"))));
    let all_skippable = crew(&[&task("a", "when = 'go'"), &task("b", "when = 'more'")]).replacen(
        "[[crew.tasks]]",
        state,
        1,
    );
    refused(&all_skippable, "crew.tasks[1].when", "can skip every task");
}

#[test]
fn human_input_task_keeps_an_approval_node() {
    let text = crew(&[&task("a", "human_input = true"), &task("b", "")]);
    let table = compile(FILE, &text).unwrap();
    let review = node(&table, "review_a");
    assert_eq!(review["kind"].as_str(), Some("human"));
    assert_eq!(review["ask"].as_str(), Some("question"));
    assert_eq!(strs(&review["reads"]), ["a"]);
    assert_eq!(review["writes"].as_str(), Some("a_feedback"));
    assert_eq!(strs(&node(&table, "b")["reads"]), ["input", "a_feedback"]);
    let edges = edge_list(&table);
    assert!(edges.contains(&("a", "review_a", None)));
    assert!(edges.contains(&("review_a", "b", None)));
}

const HIERARCHY: &str = "name = 'report'\n[crew]\nprocess = 'hierarchical'\n\
    manager_model = 'openai/gpt-6-luna'\n\
    [[crew.tasks]]\nid = 'research'\nagent = 'researcher'\n\
    description = 'Collect facts about {input}.'\nexpected_output = 'A list of facts.'\n\
    [[crew.tasks]]\nid = 'fact_check'\nagent = 'checker'\ndescription = 'Check the facts.'\n\
    context = ['research']\n\
    [[crew.tasks]]\nid = 'write'\nagent = 'writer'\ndescription = 'Write the report.'\n";

#[test]
fn hierarchical_manager_prompt_keeps_task_ids_and_context() {
    let table = compile(FILE, HIERARCHY).unwrap();
    let prompt = node(&table, "manager")["prompt"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        prompt.contains("\n2. fact_check [checker]: Check the facts."),
        "{prompt}"
    );
    assert!(
        prompt.contains("Uses the results of: research."),
        "{prompt}"
    );
    assert!(
        prompt.contains("\n3. write [writer]: Write the report."),
        "{prompt}"
    );
    assert_eq!(prompt.matches("Uses the results of").count(), 1, "{prompt}");
}

#[test]
fn hierarchical_crew_uses_builtin_manager_with_members_as_delegates() {
    let table = compile(FILE, HIERARCHY).unwrap();
    assert_eq!(table, golden("crew_hierarchical.toml"));
    let manager = node(&table, "manager");
    assert_eq!(manager["persona"].as_str(), Some("crew-manager"));
    assert_eq!(
        strs(&manager["delegates"]),
        ["researcher", "checker", "writer"]
    );
    let async_task = HIERARCHY.replace(
        "description = 'Check the facts.'\n",
        "description = 'Check the facts.'\nasync = true\n",
    );
    refused(
        &async_task,
        "crew.tasks[1]",
        "only for process `sequential`",
    );
}

#[test]
fn custom_manager_persona_replaces_builtin() {
    let text = HIERARCHY.replace("manager_model = 'openai/gpt-6-luna'", "manager = 'editor'");
    let table = compile(FILE, &text).unwrap();
    let manager = node(&table, "manager");
    assert_eq!(manager["persona"].as_str(), Some("editor"));
    assert!(manager.get("model").is_none());
    refused(
        &crew(&[&task("a", "")]).replace(
            "process = 'sequential'",
            "process = 'sequential'\nmanager = 'editor'",
        ),
        "crew.manager",
        "only for process `hierarchical`",
    );
    refused(
        &HIERARCHY.replace("hierarchical", "chaotic"),
        "crew.process",
        "`chaotic` must be `sequential` or `hierarchical`",
    );
}

#[test]
fn context_naming_a_later_task_is_refused() {
    refused(
        &crew(&[&task("a", "context = ['b']"), &task("b", "")]),
        "crew.tasks[0].context[0]",
        "not an earlier task",
    );
    refused(
        &crew(&[&task("a", "context = ['a']")]),
        "crew.tasks[0].context[0]",
        "not an earlier task",
    );
    refused(
        &crew(&[&task("a", ""), &task("b", "context = ['zz']")]),
        "crew.tasks[1].context[0]",
        "`zz` is not a task",
    );
    refused(
        &crew(&[&task("a", ""), &task("a", "")]),
        "crew.tasks[1].id",
        "repeats",
    );
    refused(
        &crew(&[&task("output", "")]),
        "crew.tasks[0].id",
        "must be 1 to 64",
    );
}

const PIPELINE: &str = "name = 'pipeline'\n\
    [[steps]]\nid = 'draft'\nagent = 'writer'\n\
    [[steps]]\nid = 'review'\nparallel = ['grammar', 'facts']\n\
    [[steps]]\nid = 'ok'\nfeedback = { prompt = 'Publish?', routes = { yes = 'publish', no = 'draft' } }\n\
    [[steps]]\nid = 'publish'\nagent = 'publisher'\n";

#[test]
fn sequence_and_parallel_shortcuts_compile() {
    let table = compile(FILE, PIPELINE).unwrap();
    assert_eq!(table, golden("steps_pipeline.toml"));
    let plain = "name = 'p'\n[[steps]]\nid = 'a'\nagent = 'x'\nprompt = 'Go.'\n\
                 [[steps]]\nid = 'b'\nagent = 'y'\n";
    let table = compile(FILE, plain).unwrap();
    assert_eq!(edge_list(&table), [("a", "b", None), ("b", "end", None)]);
    assert_eq!(node(&table, "a")["prompt"].as_str(), Some("Go."));
    assert_eq!(strs(&node(&table, "b")["reads"]), ["input", "a"]);
    refused(
        "name = 'p'\n[[steps]]\nid = 'a'\nparallel = ['x', 'y']\n",
        "steps[0].parallel",
        "nothing to fan out from",
    );
    refused(
        "name = 'p'\n[[steps]]\nid = 'a'\nagent = 'x'\nparallel = ['x', 'y']\n",
        "steps[0]",
        "exactly one of agent, parallel, loop or feedback",
    );
}

#[test]
fn when_on_a_step_compiles_to_switch() {
    let text = "name = 'p'\n[state]\napproved = 'bool'\n\
                [[steps]]\nid = 'a'\nagent = 'x'\n\
                [[steps]]\nid = 'b'\nagent = 'y'\nwhen = 'approved'\n\
                [[steps]]\nid = 'c'\nagent = 'z'\n";
    let table = compile(FILE, text).unwrap();
    assert_eq!(node(&table, "when_b")["on"].as_str(), Some("approved"));
    let edges = edge_list(&table);
    assert!(edges.contains(&("a", "when_b", None)));
    assert!(edges.contains(&("when_b", "b", Some("true"))));
    assert!(edges.contains(&("when_b", "c", Some("false"))));
    assert!(edges.contains(&("b", "c", None)));
    refused(
        &text.replace("approved = 'bool'\n", ""),
        "steps[1].when",
        "not declared in [state]",
    );
}

#[test]
fn when_on_a_key_that_is_not_bool_is_refused_at_compile() {
    let steps = "name = 'p'\n[state]\ngo = 'string'\n\
                 [[steps]]\nid = 'a'\nagent = 'x'\n\
                 [[steps]]\nid = 'b'\nagent = 'y'\nwhen = 'go'\n";
    refused(steps, "steps[1].when", "needs a `bool` key");
    refused(
        &steps.replace("'string'", "'bool?'"),
        "steps[1].when",
        "needs a `bool` key",
    );
    let crew_text = crew(&[&task("a", ""), &task("b", "when = 'go'"), &task("c", "")]).replacen(
        "[[crew.tasks]]",
        "[crew.state]\ngo = 'string'\n[[crew.tasks]]",
        1,
    );
    refused(&crew_text, "crew.tasks[1].when", "needs a `bool` key");
    assert!(compile(FILE, &steps.replace("'string'", "'bool'")).is_ok());
}

#[test]
fn feedback_step_routes_on_the_answer() {
    let table = compile(FILE, PIPELINE).unwrap();
    let ask = node(&table, "ok");
    assert_eq!(ask["kind"].as_str(), Some("human"));
    assert_eq!(ask["ask"].as_str(), Some("question"));
    assert_eq!(table["state"]["ok"].as_str(), Some("enum(no, yes)"));
    let edges = edge_list(&table);
    assert!(edges.contains(&("route_ok", "publish", Some("yes"))));
    assert!(edges.contains(&("route_ok", "draft", Some("no"))));
    assert!(!edges.iter().any(|e| e.0 == "route_ok" && e.2.is_none()));
    refused(
        &PIPELINE.replace("no = 'draft'", "no = 'nowhere'"),
        "steps[2].feedback.routes.no",
        "not a step or `end`",
    );
    refused(
        &PIPELINE.replace("no = 'draft'", "no = 'review'"),
        "steps[2].feedback.routes.no",
        "parallel step",
    );
}

#[test]
fn loop_and_after_steps_wait_for_the_pattern_ir() {
    refused(
        "name = 'p'\n[[steps]]\nid = 'a'\nloop = { agent = 'x', until = 'done', max_iterations = 3 }\n",
        "steps[0].loop",
        "not built yet",
    );
    refused(
        "name = 'p'\n[[steps]]\nid = 'a'\nagent = 'x'\nafter = ['b']\ntrigger = 'all'\n",
        "steps[0].after",
        "not built yet",
    );
}

#[test]
fn trigger_only_step_reports_its_trigger_field() {
    refused(
        "name = 'p'\n[[steps]]\nid = 'a'\nagent = 'x'\ntrigger = 'all'\n",
        "steps[0].trigger",
        "not built yet",
    );
}

#[test]
fn skipped_task_output_cannot_be_read() {
    let gated = |extra: &str, next: &str| {
        crew(&[
            &task("draft", &format!("when = 'go'\n{extra}")),
            &task("publish", next),
        ])
        .replacen(
            "[[crew.tasks]]",
            "[crew.state]\ngo = 'bool'\n[[crew.tasks]]",
            1,
        )
    };
    refused(
        &gated("", "context = ['draft']"),
        "crew.tasks[1].context[0]",
        "`draft` can be skipped by `when`",
    );
    refused(
        &gated("human_input = true", ""),
        "crew.tasks[0].human_input",
        "`when` can skip",
    );
    let last = crew(&[
        &task("a", ""),
        &task("b", "when = 'go'\nhuman_input = true"),
    ])
    .replacen(
        "[[crew.tasks]]",
        "[crew.state]\ngo = 'bool'\n[[crew.tasks]]",
        1,
    );
    assert!(
        compile(FILE, &last).is_ok(),
        "nobody reads the last task's feedback"
    );
    assert!(compile(FILE, REPORT).is_ok());
}

#[test]
fn step_after_a_skipped_step_reads_only_written_keys() {
    let text = "name = 'p'\n[state]\ngo = 'bool'\n\
                [[steps]]\nid = 'a'\nagent = 'x'\n\
                [[steps]]\nid = 'b'\nagent = 'y'\nwhen = 'go'\n\
                [[steps]]\nid = 'c'\nagent = 'z'\n";
    let table = compile(FILE, text).unwrap();
    assert_eq!(node(&table, "a")["writes"].as_str(), Some("a"));
    assert_eq!(strs(&node(&table, "b")["reads"]), ["input", "a"]);
    assert_eq!(node(&table, "b")["writes"].as_str(), Some("a"));
    assert_eq!(strs(&node(&table, "c")["reads"]), ["input", "a"]);
    assert!(table["state"].get("b").is_none());
    let edges = edge_list(&table);
    assert!(
        edges.contains(&("b", "c", None)),
        "go = true: b runs, its result replaces a's"
    );
    assert!(
        edges.contains(&("when_b", "c", Some("false"))),
        "go = false: c reads a's result"
    );
    let chain = "name = 'p'\n[state]\ngo = 'bool'\nmore = 'bool'\n\
                 [[steps]]\nid = 'a'\nagent = 'x'\n\
                 [[steps]]\nid = 'b'\nagent = 'y'\nwhen = 'go'\n\
                 [[steps]]\nid = 'c'\nagent = 'z'\nwhen = 'more'\n";
    let table = compile(FILE, chain).unwrap();
    for id in ["a", "b", "c"] {
        assert_eq!(node(&table, id)["writes"].as_str(), Some("output"), "{id}");
    }
    assert_eq!(strs(&node(&table, "c")["reads"]), ["input", "output"]);
    let first = "name = 'p'\n[state]\ngo = 'bool'\n\
                 [[steps]]\nid = 'a'\nagent = 'x'\nwhen = 'go'\n\
                 [[steps]]\nid = 'b'\nagent = 'y'\n";
    refused(
        first,
        "steps[0].when",
        "needs an agent step right before it",
    );
    let after_parallel = "name = 'p'\n[state]\ngo = 'bool'\n\
                          [[steps]]\nid = 'a'\nagent = 'x'\n\
                          [[steps]]\nid = 'r'\nparallel = ['y', 'z']\n\
                          [[steps]]\nid = 'b'\nagent = 'w'\nwhen = 'go'\n";
    refused(
        after_parallel,
        "steps[2].when",
        "needs an agent step right before it",
    );
}

#[test]
fn last_agent_step_writes_output_before_feedback() {
    let text = "name = 'p'\n[[steps]]\nid = 'draft'\nagent = 'writer'\n\
                [[steps]]\nid = 'ok'\n\
                feedback = { prompt = 'Done?', routes = { yes = 'end', no = 'draft' } }\n";
    let table = compile(FILE, text).unwrap();
    assert_eq!(node(&table, "draft")["writes"].as_str(), Some("output"));
    assert_eq!(strs(&node(&table, "ok")["reads"]), ["input", "output"]);
    assert!(table["state"].get("draft").is_none());
    let piped = compile(FILE, PIPELINE).unwrap();
    assert_eq!(node(&piped, "draft")["writes"].as_str(), Some("draft"));
    assert_eq!(node(&piped, "publish")["writes"].as_str(), Some("output"));
}

#[test]
fn feedback_route_cannot_skip_a_writer() {
    let text = "name = 'p'\n\
                [[steps]]\nid = 'choose'\n\
                feedback = { prompt = 'Review?', routes = { full = 'review', direct = 'publish' } }\n\
                [[steps]]\nid = 'review'\nagent = 'x'\n\
                [[steps]]\nid = 'publish'\nagent = 'y'\n";
    refused(
        text,
        "steps[0].feedback.routes.direct",
        "jumps past step `review`",
    );
    let fixed = text.replace("direct = 'publish'", "direct = 'end'");
    assert!(compile(FILE, &fixed).is_ok());
    assert!(
        compile(FILE, PIPELINE).is_ok(),
        "routing back or to the next step stays valid"
    );
}

fn loaded(text: &str) -> Flow {
    load(FILE, text).unwrap_or_else(|e| panic!("does not load as a flow: {e}\n{text}"))
}

#[test]
fn tasks_compiles_to_bounded_leader_loop() {
    let text = COORDINATE.replace("'coordinate'", "'tasks'");
    let table = compile(FILE, &text).unwrap();
    assert_eq!(table, golden("team_tasks.toml"));
    assert_eq!(table["max_steps"].as_integer(), Some(96));
    let lead = node(&table, "lead");
    assert!(
        lead.get("writes").is_none(),
        "the leader writes through `sets`"
    );
    assert_eq!(strs(&lead["reads"]), ["input", "tasks", "results"]);
    assert_eq!(table["reducers"]["results"].as_str(), Some("extend"));
    assert_eq!(lead["sets"]["finished"].as_str(), Some("results"));
    let three = compile(FILE, &format!("{text}max_iterations = 3\n")).unwrap();
    assert_eq!(three["max_steps"].as_integer(), Some(64));
    for (table, passes) in [(&table, 5), (&three, 3)] {
        let leaders: Vec<&str> = nodes(table)
            .iter()
            .filter_map(Value::as_table)
            .filter(|n| n.get("persona").and_then(Value::as_str) == Some("lead"))
            .filter_map(|n| n["id"].as_str())
            .collect();
        assert_eq!(leaders.len(), passes, "one leader node per pass");
        let edges = edge_list(table);
        assert!(
            edges.iter().all(|(_, to, _)| *to != "lead"),
            "no edge returns to the first pass"
        );
        for (k, id) in leaders.iter().enumerate() {
            let into: Vec<_> = edges.iter().filter(|(_, to, _)| to == id).collect();
            assert_eq!(into.len(), usize::from(k > 0), "{id} is entered once");
        }
        let last = leaders[passes - 1];
        assert_eq!(
            edges
                .iter()
                .filter(|(from, _, _)| *from == last)
                .collect::<Vec<_>>(),
            [&(last, "end", None)],
            "the last pass ends the run"
        );
    }
    let hundred = loaded(&format!("{text}max_iterations = 100\n"));
    assert!(matches!(
        hundred.kind("lead_pass_100"),
        Some(FlowKind::Agent { .. })
    ));
    refused(
        &format!("{text}max_iterations = 0\n"),
        "team.max_iterations",
        "between 1 and 100",
    );
    refused(
        &format!("{text}max_iterations = 101\n"),
        "team.max_iterations",
        "between 1 and 100",
    );
    let flow = loaded(&text);
    assert!(matches!(
        flow.kind("check_pass_1"),
        Some(FlowKind::Switch { .. })
    ));
    assert!(flow.kind("check_pass_5").is_none());
}

#[test]
fn every_team_mode_parses_as_a_flow() {
    let route = loaded(ROUTE);
    assert_eq!(route.start(), "triage_lead");
    assert!(
        matches!(route.kind("triage_lead"), Some(FlowKind::Agent { goto, .. })
        if goto == &["approve_billing", "tech", "sales"])
    );
    assert!(matches!(
        route.kind("check_billing"),
        Some(FlowKind::Switch { .. })
    ));
    let coordinate = loaded(COORDINATE);
    assert!(
        matches!(coordinate.kind("lead"), Some(FlowKind::Agent { delegates, .. })
        if delegates == &["billing", "tech"])
    );
    let collaborate = loaded(PANEL);
    assert!(matches!(
        collaborate.kind("gather"),
        Some(FlowKind::Join {
            mode: JoinMode::All,
            ..
        })
    ));
    let broadcast = loaded(&PANEL.replace("collaborate", "broadcast"));
    assert_eq!(broadcast.reducer("answers"), Some(Reducer::Append));
    for table in [
        "team_route",
        "team_coordinate",
        "team_collaborate",
        "team_broadcast",
        "team_tasks",
    ] {
        let path = format!(
            "{}/tests/fixtures/patterns/{table}.toml",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        Flow::parse(&path, &text).unwrap_or_else(|e| panic!("golden {table}: {e}"));
    }
}

#[test]
fn every_crew_parses_as_a_flow() {
    let report = loaded(REPORT);
    assert_eq!(report.start(), "research");
    assert!(matches!(
        report.kind("join_fact_check"),
        Some(FlowKind::Join { .. })
    ));
    assert!(matches!(
        report.kind("when_write"),
        Some(FlowKind::Switch { .. })
    ));
    assert!(matches!(
        report.kind("review_write"),
        Some(FlowKind::Human { .. })
    ));
    let hierarchy = loaded(HIERARCHY);
    assert!(
        matches!(hierarchy.kind("manager"), Some(FlowKind::Agent { delegates, model, .. })
        if delegates == &["researcher", "checker", "writer"]
            && model.as_deref() == Some("openai/gpt-6-luna"))
    );
    let spans = crew(&[
        &task("a", ""),
        &task("check", "context = ['a']\nasync = true"),
        &task("outline", "context = ['a']"),
        &task(
            "write",
            "context = ['check', 'outline']\nhuman_input = true",
        ),
    ]);
    loaded(&spans);
    loaded(&crew(&[
        &task("a", "human_input = true"),
        &task("b", "context = ['a']"),
    ]));
    loaded(&crew(&[
        &task("a", ""),
        &task("b", "async = true"),
        &task("c", ""),
    ]));
    for table in ["crew_sequential", "crew_hierarchical"] {
        let path = format!(
            "{}/tests/fixtures/patterns/{table}.toml",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(&path).unwrap();
        Flow::parse(&path, &text).unwrap_or_else(|e| panic!("golden {table}: {e}"));
    }
}

#[test]
fn every_shortcut_parses_as_a_flow() {
    let pipeline = loaded(PIPELINE);
    assert!(matches!(
        pipeline.kind("review"),
        Some(FlowKind::Join { .. })
    ));
    assert!(matches!(pipeline.kind("ok"), Some(FlowKind::Human { .. })));
    assert!(matches!(
        pipeline.kind("route_ok"),
        Some(FlowKind::Switch { .. })
    ));
    loaded(
        "name = 'p'\n[state]\ngo = 'bool'\n\
         [[steps]]\nid = 'a'\nagent = 'x'\nprompt = 'Go.'\n\
         [[steps]]\nid = 'b'\nagent = 'y'\nwhen = 'go'\n\
         [[steps]]\nid = 'c'\nagent = 'z'\n",
    );
    loaded(
        "name = 'p'\n[[steps]]\nid = 'draft'\nagent = 'writer'\n\
         [[steps]]\nid = 'ok'\n\
         feedback = { prompt = 'Done?', routes = { yes = 'end', no = 'draft' } }\n",
    );
    let path = format!(
        "{}/tests/fixtures/patterns/steps_pipeline.toml",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    Flow::parse(&path, &text).unwrap();
}

const SUPPORT: &str = "name = 'support'\n[handoff]\nstart = 'frontdesk'\nmax_handoffs = 8\n\
    receipts = true\nrequire_reason = false\n[handoff.allow]\nfrontdesk = ['billing', 'tech']\n\
    billing = ['frontdesk']\ntech = ['frontdesk']\n";

#[test]
fn handoff_compiles_to_goto_agents_with_allowed_targets() {
    let table = compile(FILE, SUPPORT).unwrap();
    assert_eq!(table, golden("handoff_support.toml"));
    assert_eq!(table["start"].as_str(), Some("frontdesk"));
    assert_eq!(
        strs(&node(&table, "frontdesk")["goto"]),
        ["billing", "tech", "end"]
    );
    assert_eq!(strs(&node(&table, "billing")["goto"]), ["frontdesk", "end"]);
    assert_eq!(strs(&node(&table, "tech")["goto"]), ["frontdesk", "end"]);
    for id in ["frontdesk", "billing", "tech"] {
        let n = node(&table, id);
        assert_eq!(n["fields"]["answer"].as_str(), Some("string"), "{id}");
        assert_eq!(n["sets"]["answer"].as_str(), Some("output"), "{id}");
    }
    let leaf = "name = 's'\n[handoff]\nstart = 'a'\n[handoff.allow]\na = ['b']\n";
    let table = compile(FILE, leaf).unwrap();
    assert_eq!(strs(&node(&table, "b")["goto"]), ["end"]);
    assert_eq!(table["max_steps"].as_integer(), Some(9 * 16));
    assert_eq!(
        table["max_gotos"].as_integer(),
        Some(8),
        "the cap counts handoffs, not steps"
    );
}

#[test]
fn handoff_to_unlisted_agent_is_refused() {
    let table = compile(FILE, SUPPORT).unwrap();
    assert!(!strs(&node(&table, "billing")["goto"]).contains(&"tech"));
    assert!(table.get("edges").is_none(), "handoffs route only by goto");
    let edge = format!("{SUPPORT}[[edges]]\nfrom = 'billing'\nto = 'tech'\n");
    assert!(compile(FILE, &edge).is_err());
    refused(
        &SUPPORT.replace("billing = ['frontdesk']", "billing = ['billing']"),
        "handoff.allow.billing[0]",
        "hands off to itself",
    );
    refused(
        &SUPPORT.replace("tech = ['frontdesk']", "tech = ['frontdesk', 'frontdesk']"),
        "handoff.allow.tech[1]",
        "repeats",
    );
    refused(
        &SUPPORT.replace("start = 'frontdesk'", "start = 'Front'"),
        "handoff.start",
        "",
    );
    refused(
        &SUPPORT.replace("require_reason = false", "require_reason = true"),
        "handoff.require_reason",
        "not built yet",
    );
}

#[test]
fn handoff_receipts_append_from_to_reason() {
    let table = compile(FILE, SUPPORT).unwrap();
    assert_eq!(
        table["state"]["handoffs"].as_str(),
        Some("list<{next, reason, answer}>?")
    );
    assert_eq!(table["reducers"]["handoffs"].as_str(), Some("append"));
    for id in ["frontdesk", "billing", "tech"] {
        let n = node(&table, id);
        assert_eq!(n["writes"].as_str(), Some("handoffs"), "{id}");
        assert_eq!(strs(&n["reads"]), ["input", "handoffs"], "{id}");
    }
    let quiet = compile(
        FILE,
        &SUPPORT.replace("receipts = true", "receipts = false"),
    )
    .unwrap();
    assert!(quiet["state"].get("handoffs").is_none());
    assert!(node(&quiet, "billing").get("writes").is_none());
    assert_eq!(strs(&node(&quiet, "billing")["reads"]), ["input"]);
}

#[test]
fn max_handoffs_bounds_the_cycle() {
    let table = compile(FILE, SUPPORT).unwrap();
    assert_eq!(table["max_steps"].as_integer(), Some(9 * 16));
    let one = compile(
        FILE,
        &SUPPORT.replace("max_handoffs = 8", "max_handoffs = 1"),
    )
    .unwrap();
    assert_eq!(one["max_steps"].as_integer(), Some(2 * 16));
    assert_eq!(one["max_gotos"].as_integer(), Some(1));
    refused(
        &SUPPORT.replace("max_handoffs = 8", "max_handoffs = 0"),
        "handoff.max_handoffs",
        "1 to 100",
    );
    refused(
        &SUPPORT.replace("max_handoffs = 8", "max_handoffs = 101"),
        "handoff.max_handoffs",
        "1 to 100",
    );
}

#[test]
fn every_handoff_parses_as_a_flow() {
    let flow = loaded(SUPPORT);
    assert_eq!(flow.start(), "frontdesk");
    assert!(
        matches!(flow.kind("billing"), Some(FlowKind::Agent { goto, .. })
        if goto == &["frontdesk", "end"])
    );
    assert_eq!(flow.reducer("handoffs"), Some(Reducer::Append));
    assert_eq!(flow.max_gotos(), Some(8));
    loaded(&SUPPORT.replace("receipts = true", "receipts = false"));
    let path = format!(
        "{}/tests/fixtures/patterns/handoff_support.toml",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    Flow::parse(&path, &text).unwrap();
}
