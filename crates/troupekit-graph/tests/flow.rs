use troupekit_graph::{
    BudgetSplit, Flow, FlowKind, JoinMode, NodeKind, Reducer, Workflow, WorkflowError,
};

const HEAD: &str = "name = 'f'\nstart = 'a'\n[state]\nx = 'string'\ny = 'string'\nxs = 'list'\nout = 'list'\nn = 'number'\nobj = '{a: string}'\nnext = 'enum(left, right)'\nok = 'bool'\ntmp = 'string?'\n";

fn parse(text: &str) -> Result<Flow, WorkflowError> {
    Flow::parse("test/f.toml", text)
}

fn nodes(list: &[&str]) -> String {
    list.iter().map(|n| format!("[[nodes]]\n{n}\n")).collect()
}

fn edges(list: &[(&str, &str)]) -> String {
    list.iter()
        .map(|(f, t)| format!("[[edges]]\nfrom = '{f}'\nto = '{t}'\n"))
        .collect()
}

fn routed(from: &str, to: &str, when: &str) -> String {
    format!("[[edges]]\nfrom = '{from}'\nto = '{to}'\nwhen = '{when}'\n")
}

fn refused(text: &str, field: &str, part: &str) {
    let e = parse(text).expect_err(&format!("expected `{field}` error for:\n{text}"));
    assert_eq!(e.file, "test/f.toml", "{e}");
    assert_eq!(e.field, field, "{e}");
    assert!(e.message.contains(part), "`{part}` not in: {e}");
}

fn head(start: &str, extra: &str) -> String {
    format!(
        "{}{extra}",
        HEAD.replace("start = 'a'", &format!("start = '{start}'"))
    )
}

const TOOL_A: &str = "id = 'a'\nkind = 'tool'\ntool = 't'";
const END: &str = "id = 'e'\nkind = 'end'";
const JOIN: &str = "id = 'j'\nkind = 'join'";

fn fan(extra: &str, b: &str, c: &str, join: &str) -> String {
    format!(
        "{}{}{}",
        head("a", extra),
        nodes(&[TOOL_A, b, c, join, END]),
        edges(&[("a", "b"), ("a", "c"), ("b", "j"), ("c", "j"), ("j", "e")])
    )
}

fn nested(depth: usize) -> String {
    fn level(
        i: usize,
        depth: usize,
        ns: &mut Vec<String>,
        es: &mut Vec<(String, String)>,
    ) -> (String, String) {
        let (f, l, j) = (format!("f{i}"), format!("l{i}"), format!("j{i}"));
        ns.push(format!("id = '{f}'\nkind = 'tool'\ntool = 't'"));
        ns.push(format!("id = '{l}'\nkind = 'tool'\ntool = 't'"));
        ns.push(format!("id = '{j}'\nkind = 'join'"));
        let (entry, exit) = if i < depth {
            level(i + 1, depth, ns, es)
        } else {
            let r = format!("r{i}");
            ns.push(format!("id = '{r}'\nkind = 'tool'\ntool = 't'"));
            (r.clone(), r)
        };
        es.extend([
            (f.clone(), l.clone()),
            (f.clone(), entry),
            (l, j.clone()),
            (exit, j.clone()),
        ]);
        (f, j)
    }
    let (mut ns, mut es) = (Vec::new(), Vec::new());
    let (_, exit) = level(1, depth, &mut ns, &mut es);
    ns.push(END.to_string());
    es.push((exit, "e".into()));
    let ns: Vec<&str> = ns.iter().map(String::as_str).collect();
    let es: Vec<(&str, &str)> = es.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    format!("{}{}{}", head("f1", ""), nodes(&ns), edges(&es))
}

#[test]
fn every_v1_workflow_parses_as_an_equal_flow() {
    let texts = [
        crate::workflow::FULL.to_string(),
        fan(
            "",
            "id = 'b'\nkind = 'tool'\ntool = 't'",
            "id = 'c'\nkind = 'tool'\ntool = 't'",
            JOIN,
        ),
    ];
    for text in &texts {
        let wf = Workflow::parse("test/f.toml", text).unwrap();
        let flow = parse(text).unwrap();
        assert_eq!(flow, Flow::from(wf.clone()));
        assert_eq!(flow.workflow(), &wf);
        assert!(flow.is_v1());
    }
}

#[test]
fn same_key_from_two_branches_needs_a_reducer() {
    let b = "id = 'b'\nkind = 'tool'\ntool = 't'\nwrites = 'n'";
    let c = "id = 'c'\nkind = 'tool'\ntool = 't'\nwrites = 'n'";
    refused(
        &fan("", b, c, JOIN),
        "nodes.a",
        "two branches of the fan-out write `n`",
    );
    let flow = parse(&fan("[reducers]\nn = 'sum'\n", b, c, JOIN)).unwrap();
    assert_eq!(flow.reducer("n"), Some(Reducer::Sum));
    assert_eq!(flow.reducer("x"), None);
    assert!(!flow.is_v1());
}

#[test]
fn reducer_on_an_undeclared_key_is_refused() {
    let b = "id = 'b'\nkind = 'tool'\ntool = 't'";
    let c = "id = 'c'\nkind = 'tool'\ntool = 't'";
    refused(
        &fan("[reducers]\nzz = 'sum'\n", b, c, JOIN),
        "reducers.zz",
        "not declared",
    );
}

#[test]
fn reducer_type_must_fit_the_key() {
    let b = "id = 'b'\nkind = 'tool'\ntool = 't'";
    let c = "id = 'c'\nkind = 'tool'\ntool = 't'";
    let with = |r: &str| fan(&format!("[reducers]\n{r}\n"), b, c, JOIN);
    refused(&with("y = 'extend'"), "reducers.y", "needs a list key");
    refused(&with("y = 'append'"), "reducers.y", "needs a list key");
    refused(&with("xs = 'sum'"), "reducers.xs", "needs a number key");
    refused(&with("n = 'merge'"), "reducers.n", "needs an object key");
    refused(
        &with("n = 'concat'"),
        "reducers.n",
        "unknown reducer `concat`",
    );
    let flow = parse(&with(
        "xs = 'extend'\nout = 'append'\nobj = 'merge'\nn = 'max'\ny = 'last'",
    ))
    .unwrap();
    assert_eq!(flow.reducer("xs"), Some(Reducer::Extend));
    assert_eq!(flow.reducer("out"), Some(Reducer::Append));
    assert_eq!(flow.reducer("obj"), Some(Reducer::Merge));
    assert_eq!(flow.reducer("n"), Some(Reducer::Max));
    assert_eq!(flow.reducer("y"), Some(Reducer::Last));
}

fn map_flow(map: &str, body: &str, extra_edges: &str) -> String {
    format!(
        "{}{}{}{extra_edges}",
        head("m", ""),
        nodes(&[map, body, END]),
        edges(&[("m", "e")])
    )
}

const MAP: &str = "id = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'x'\nbody = 'w'\nwrites = 'out'";
const BODY: &str = "id = 'w'\nkind = 'tool'\ntool = 't'\nreads = ['x']\nwrites = 'y'";

#[test]
fn map_needs_a_list_key_and_a_body_without_edges() {
    let flow = parse(&map_flow(MAP, BODY, "")).unwrap();
    assert!(matches!(
        flow.kind("m"),
        Some(FlowKind::Map { over, item, body, .. }) if over == "xs" && item == "x" && body == "w"
    ));
    assert!(!flow.is_v1());
    refused(
        &map_flow(&MAP.replace("'xs'", "'y'"), BODY, ""),
        "nodes.m.over",
        "list key",
    );
    refused(
        &map_flow(MAP, BODY, &edges(&[("w", "e")])),
        "edges[1]",
        "map body has no edges",
    );
    refused(
        &map_flow(&MAP.replace("body = 'w'", "body = 'zz'"), BODY, ""),
        "nodes.m.body",
        "unknown node `zz`",
    );
    refused(
        &map_flow(MAP, &BODY.replace("reads = ['x']", "reads = ['y']"), ""),
        "nodes.m.body",
        "item key `x`",
    );
    refused(
        &map_flow(&MAP.replace("'out'", "'y'"), BODY, ""),
        "nodes.m.writes",
        "not a list",
    );
    refused(
        &map_flow(
            MAP,
            &BODY.replace(
                "kind = 'tool'\ntool = 't'",
                "kind = 'human'\nask = 'question'",
            ),
            "",
        ),
        "nodes.m.body",
        "agent, tool or flow",
    );
    refused(
        &map_flow(MAP, &BODY.replace("\nwrites = 'y'", ""), ""),
        "nodes.m.body",
        "must write one value",
    );
    refused(
        &map_flow(&format!("{MAP}\nmax_items = 0"), BODY, ""),
        "nodes.m.max_items",
        "between 1 and 10000",
    );
    refused(
        &map_flow(&format!("{MAP}\nconcurrency = 257"), BODY, ""),
        "nodes.m.concurrency",
        "between 1 and 256",
    );
}

fn switch_flow(on: &str, routes: &[(&str, &str)]) -> String {
    let l = "id = 'l'\nkind = 'tool'\ntool = 't'";
    let r = "id = 'r'\nkind = 'tool'\ntool = 't'";
    let routes: String = routes
        .iter()
        .map(|(to, when)| routed("s", to, when))
        .collect();
    format!(
        "{}{}{routes}{}",
        head("s", ""),
        nodes(&[
            &format!("id = 's'\nkind = 'switch'\non = '{on}'"),
            l,
            r,
            END
        ]),
        edges(&[("l", "e"), ("r", "e")])
    )
}

#[test]
fn switch_edges_need_labels_and_cover_enum_values() {
    let flow = parse(&switch_flow("next", &[("l", "left"), ("r", "right")])).unwrap();
    assert!(matches!(flow.kind("s"), Some(FlowKind::Switch { on, .. }) if on == "next"));
    parse(&switch_flow("ok", &[("l", "true"), ("r", "false")])).unwrap();
    parse(&switch_flow("y", &[("l", "a"), ("r", "b")])).unwrap();
    refused(
        &switch_flow("next", &[("l", "left"), ("r", "up")]),
        "nodes.s",
        "label `up` is not a value of `next`",
    );
    refused(
        &switch_flow("ok", &[("l", "true"), ("r", "maybe")]),
        "nodes.s",
        "label `maybe`",
    );
    let missing =
        switch_flow("next", &[("l", "left"), ("r", "right")]).replace("when = 'right'\n", "");
    refused(&missing, "edges[1].when", "needs `when`");
    let half = format!(
        "{}{}{}{}",
        head("s", ""),
        nodes(&[
            "id = 's'\nkind = 'switch'\non = 'next'",
            "id = 'l'\nkind = 'tool'\ntool = 't'",
            END
        ]),
        routed("s", "l", "left"),
        edges(&[("l", "e")])
    );
    refused(&half, "nodes.s", "do not cover value `right`");
    refused(
        &switch_flow("xs", &[("l", "a"), ("r", "b")]),
        "nodes.s.on",
        "string, enum or bool",
    );
    let labelled_tool = format!(
        "{}{}{}",
        head("a", "[budget]\n"),
        nodes(&[TOOL_A, END]),
        routed("a", "e", "x")
    );
    refused(
        &labelled_tool,
        "edges[0].when",
        "only router and switch edges",
    );
}

#[test]
fn distinct_switch_labels_may_share_a_destination() {
    let both = format!(
        "{}{}{}{}",
        head("s", ""),
        nodes(&["id = 's'\nkind = 'switch'\non = 'ok'", END]),
        routed("s", "e", "true"),
        routed("s", "e", "false")
    );
    let flow = parse(&both).unwrap();
    assert_eq!(flow.workflow().next("s").len(), 2);
    let repeated = format!("{both}{}", routed("s", "e", "true"));
    refused(&repeated, "edges[2].when", "label `true` repeats");
    let plain_twice = format!(
        "{}{}{}",
        head("a", ""),
        nodes(&[TOOL_A, END]),
        edges(&[("a", "e"), ("a", "e")])
    );
    refused(&plain_twice, "edges[1]", "duplicate edge");
}

fn goto_flow(targets: &str, extra_edges: &str) -> String {
    format!(
        "{}{}{}{extra_edges}",
        head("g", ""),
        nodes(&[
            &format!("id = 'g'\nkind = 'agent'\npersona = 'p'\nprompt = 'Go.'\ngoto = {targets}"),
            "id = 'l'\nkind = 'tool'\ntool = 't'",
            END
        ]),
        edges(&[("l", "g")])
    )
}

#[test]
fn goto_targets_must_exist_and_have_no_plain_edges() {
    let flow = parse(&goto_flow("['l', 'e']", "")).unwrap();
    assert!(matches!(flow.kind("g"), Some(FlowKind::Agent { goto, .. }) if goto == &["l", "e"]));
    let out: Vec<_> = flow
        .workflow()
        .next("g")
        .into_iter()
        .map(|e| (e.to.as_str(), e.when.as_deref()))
        .collect();
    assert_eq!(out, vec![("l", Some("l")), ("e", Some("e"))]);
    refused(
        &goto_flow("['l', 'zz']", ""),
        "nodes.g.goto",
        "unknown node `zz`",
    );
    refused(&goto_flow("['l', 'l']", ""), "nodes.g.goto", "`l` repeats");
    refused(&goto_flow("[]", ""), "nodes.g.goto", "1 to 256");
    refused(
        &goto_flow("['l', 'e']", &edges(&[("g", "e")])),
        "edges[1].from",
        "goto targets",
    );
}

#[test]
fn cycle_after_a_skipped_choice_target_is_still_found() {
    let text = format!(
        "{}{}{}{}{}",
        head("a", ""),
        nodes(&[
            TOOL_A,
            "id = 's'\nkind = 'switch'\non = 'ok'",
            "id = 'b'\nkind = 'tool'\ntool = 't'",
            END
        ]),
        edges(&[("a", "s"), ("a", "b"), ("b", "a")]),
        routed("s", "e", "true"),
        routed("s", "e", "false")
    );
    refused(&text, "nodes.a", "cycle without a router, switch or goto");
}

#[test]
fn cycle_without_switch_router_or_goto_is_refused() {
    let b = "id = 'b'\nkind = 'tool'\ntool = 't'";
    let loop_text = format!(
        "{}{}{}",
        head("a", "[budget]\nsplit = 'even'\n"),
        nodes(&[TOOL_A, b, END]),
        edges(&[("a", "b"), ("b", "a"), ("b", "e")])
    );
    refused(
        &loop_text,
        "nodes.a",
        "cycle without a router, switch or goto",
    );
    parse(&goto_flow("['l', 'e']", "")).unwrap();
    let through_switch = format!(
        "{}{}{}{}{}",
        head("a", ""),
        nodes(&[TOOL_A, "id = 's'\nkind = 'switch'\non = 'ok'", END]),
        edges(&[("a", "s")]),
        routed("s", "a", "false"),
        routed("s", "e", "true")
    );
    parse(&through_switch).unwrap();
}

#[test]
fn nested_fan_out_within_depth_parses() {
    let one = parse(&nested(1)).unwrap();
    assert!(one.is_v1());
    for depth in 2..=4 {
        let text = nested(depth);
        assert!(
            Workflow::parse("test/f.toml", &text).is_err(),
            "0.1 refuses nesting"
        );
        let flow = parse(&text).unwrap_or_else(|e| panic!("depth {depth}: {e}"));
        assert!(!flow.is_v1(), "depth {depth}");
        assert_eq!(flow.workflow().nodes.len(), 3 * depth + 2);
    }
}

#[test]
fn nested_fan_out_deeper_than_4_is_refused() {
    refused(&nested(5), "nodes.f4", "nested fan-out deeper than 4");
}

#[test]
fn any_join_closes_one_fan_out() {
    let b = "id = 'b'\nkind = 'tool'\ntool = 't'";
    let c = "id = 'c'\nkind = 'tool'\ntool = 't'";
    let flow = parse(&fan("", b, c, "id = 'j'\nkind = 'join'\nmode = 'any'")).unwrap();
    assert!(matches!(
        flow.kind("j"),
        Some(FlowKind::Join {
            mode: JoinMode::Any,
            ..
        })
    ));
    assert_eq!(flow.workflow().node("j").unwrap().kind, NodeKind::Join);
    assert!(!flow.is_v1());
    refused(
        &fan("", b, c, "id = 'j'\nkind = 'join'\nmode = 'some'"),
        "nodes.j.mode",
        "`all` or `any`",
    );
    let lone = format!(
        "{}{}{}",
        head("a", ""),
        nodes(&[TOOL_A, "id = 'j'\nkind = 'join'\nmode = 'any'", END]),
        edges(&[("a", "j"), ("j", "e")])
    );
    refused(&lone, "nodes.j", "exactly one fan-out");
}

#[test]
fn deferred_flag_only_on_agent_tool_or_flow_nodes() {
    let one = |node: &str| {
        format!(
            "{}{}{}",
            head("a", ""),
            nodes(&[node, END]),
            edges(&[("a", "e")])
        )
    };
    let tool = parse(&one("id = 'a'\nkind = 'tool'\ntool = 't'\ndefer = true")).unwrap();
    assert!(matches!(
        tool.kind("a"),
        Some(FlowKind::Tool { defer: true, .. })
    ));
    parse(&one(
        "id = 'a'\nkind = 'agent'\npersona = 'p'\nprompt = 'Go.'\ndefer = true",
    ))
    .unwrap();
    parse(&one(
        "id = 'a'\nkind = 'flow'\nflow = 'polish'\nreturns = 'summary'\nwrites = 'y'\ndefer = true",
    ))
    .unwrap();
    refused(
        &one("id = 'a'\nkind = 'human'\nask = 'question'\nwrites = 'y'\ndefer = true"),
        "nodes.a.defer",
        "not a field of a human node",
    );
    refused(
        &one("id = 'a'\nkind = 'switch'\non = 'ok'\ndefer = true"),
        "nodes.a.defer",
        "not a field of a switch node",
    );
}

#[test]
fn untracked_key_must_be_nullable() {
    let text = format!(
        "untracked = ['tmp']\n{}{}{}",
        HEAD,
        nodes(&[TOOL_A, END]),
        edges(&[("a", "e")])
    );
    let flow = parse(&text).unwrap();
    assert_eq!(flow.untracked(), &["tmp".to_string()]);
    assert!(!flow.is_v1());
    refused(
        &text.replace("['tmp']", "['y']"),
        "untracked",
        "`y` must be nullable",
    );
    refused(
        &text.replace("['tmp']", "['zz']"),
        "untracked",
        "not declared",
    );
    refused(
        &text.replace("['tmp']", "['tmp', 'tmp']"),
        "untracked",
        "repeats",
    );
}

#[test]
fn subflow_names_are_valid() {
    let one = |node: &str| {
        format!(
            "{}{}{}",
            head("a", ""),
            nodes(&[node, END]),
            edges(&[("a", "e")])
        )
    };
    let good = "id = 'a'\nkind = 'flow'\nflow = 'polish'\nreads = ['x']\nreturns = 'summary'\nwrites = 'y'";
    let flow = parse(&one(good)).unwrap();
    assert!(matches!(
        flow.kind("a"),
        Some(FlowKind::Flow { flow, returns, defer: false, .. }) if flow == "polish" && returns == "summary"
    ));
    refused(
        &one(&good.replace("'polish'", "'Polish'")),
        "nodes.a.flow",
        "must be 1 to 64",
    );
    refused(
        &one(&good.replace("'summary'", "'Sum mary'")),
        "nodes.a.returns",
        "must match",
    );
    refused(
        &one(&good.replace("\nwrites = 'y'", "")),
        "nodes.a.writes",
        "needs `writes`",
    );
    refused(
        &one(&good.replace("\nreturns = 'summary'", "")),
        "nodes.a.returns",
        "needs `returns`",
    );
}

#[test]
fn outline_is_a_valid_workflow_with_placeholder_kinds() {
    let text = format!(
        "{}{}{}{}{}",
        head("m", ""),
        nodes(&[
            MAP,
            BODY,
            "id = 's'\nkind = 'switch'\non = 'ok'",
            "id = 'sub'\nkind = 'flow'\nflow = 'polish'\nreturns = 'summary'\nwrites = 'x'",
            END
        ]),
        edges(&[("m", "s")]),
        routed("s", "sub", "true"),
        routed("s", "e", "false")
    ) + &edges(&[("sub", "e")]);
    let flow = parse(&text).unwrap();
    let outline = flow.workflow();
    let tool = |id: &str| match &outline.node(id).unwrap().kind {
        NodeKind::Tool { tool } => tool.clone(),
        other => panic!("{id}: {other:?}"),
    };
    assert_eq!(tool("m"), "flow-map");
    assert_eq!(tool("s"), "flow-switch");
    assert_eq!(tool("sub"), "flow-flow");
    assert_eq!(tool("w"), "t");
    assert_eq!(outline.node("m").unwrap().writes.as_deref(), Some("out"));
    assert_eq!(outline.node("w").unwrap().reads, vec!["x".to_string()]);
    assert_eq!(outline.next("s").len(), 2);
    assert_eq!(outline.start, "m");
    assert!(
        outline
            .check_value("out", &serde_json::json!(["a"]))
            .is_empty()
    );
    let back: Workflow = serde_json::from_value(serde_json::to_value(outline).unwrap()).unwrap();
    assert_eq!(&back, outline);
    assert_eq!(flow.name(), "f");
    assert_eq!(flow.start(), "m");
}

#[test]
fn defaults_are_the_safe_values() {
    assert_eq!(JoinMode::default(), JoinMode::All);
    assert_eq!(BudgetSplit::default(), BudgetSplit::Even);
    let flow = parse(&map_flow(MAP, BODY, "")).unwrap();
    assert!(matches!(
        flow.kind("m"),
        Some(FlowKind::Map {
            max_items: 256,
            concurrency: 8,
            ..
        })
    ));
    assert_eq!(flow.budget_split(), BudgetSplit::Even);
    assert!(flow.untracked().is_empty());
    assert_eq!(flow.max_steps(), 200);
    assert_eq!(flow.max_retries(), 5);
    let b = "id = 'b'\nkind = 'tool'\ntool = 't'";
    let c = "id = 'c'\nkind = 'tool'\ntool = 't'";
    let joined = parse(&fan("[budget]\n", b, c, JOIN)).unwrap();
    assert!(matches!(
        joined.kind("j"),
        Some(FlowKind::Join {
            mode: JoinMode::All,
            ..
        })
    ));
    assert!(matches!(
        joined.kind("b"),
        Some(FlowKind::Tool { defer: false, .. })
    ));
    let shared = parse(&fan("[budget]\nsplit = 'shared'\n", b, c, JOIN)).unwrap();
    assert_eq!(shared.budget_split(), BudgetSplit::Shared);
    assert!(shared.is_v1());
    refused(
        &fan("[budget]\nsplit = 'half'\n", b, c, JOIN),
        "budget.split",
        "`even` or `shared`",
    );
}

#[test]
fn flow_parse_rejects_unknown_keys() {
    let b = "id = 'b'\nkind = 'tool'\ntool = 't'";
    let c = "id = 'c'\nkind = 'tool'\ntool = 't'";
    let base = fan("[reducers]\nn = 'sum'\n", b, c, JOIN);
    assert!(parse(&format!("colour = 1\n{base}")).is_err());
    assert!(
        parse(&base.replace(
            "tool = 't'\n[[nodes]]\nid = 'c'",
            "tool = 't'\nspeed = 2\n[[nodes]]\nid = 'c'"
        ))
        .is_err()
    );
    assert!(parse(&fan("[budget]\ncap = 1\n", b, c, JOIN)).is_err());
    let wrong_field = fan(
        "",
        b,
        "id = 'c'\nkind = 'tool'\ntool = 't'\non = 'ok'",
        JOIN,
    );
    refused(&wrong_field, "nodes.c.on", "not a field of a tool node");
    refused(
        &fan("", b, "id = 'c'\nkind = 'wait'", JOIN),
        "nodes.c.kind",
        "unknown kind",
    );
    refused(
        &fan("[budget]\n", b, "id = 'c'\nkind = 'wait'", JOIN),
        "nodes.c.kind",
        "switch, map, flow",
    );
}

#[test]
fn goto_into_a_join_is_an_input_from_outside_the_fan_out() {
    let text = |target: &str| {
        format!(
            "{}{}{}{}{}",
            head("r", ""),
            nodes(&[
                "id = 'r'\nkind = 'router'\ncondition = 'flag(ok)'",
                TOOL_A,
                "id = 'b'\nkind = 'tool'\ntool = 't'",
                "id = 'c'\nkind = 'tool'\ntool = 't'",
                JOIN,
                &format!(
                    "id = 'g'\nkind = 'agent'\npersona = 'p'\nprompt = 'Go.'\ngoto = ['{target}']"
                ),
                END
            ]),
            routed("r", "a", "true"),
            routed("r", "g", "false"),
            edges(&[("a", "b"), ("a", "c"), ("b", "j"), ("c", "j"), ("j", "e")])
        )
    };
    parse(&text("e")).unwrap();
    refused(
        &text("j"),
        "nodes.j",
        "inputs from outside the fan-out at `a`",
    );
}

mod untracked {
    use crate::pending::Store;
    use serde_json::{Map, Value, json};
    use std::sync::Arc;
    use troupekit_agent::{Limits, PersonaLoader, SimpleIo};
    use troupekit_core::store::CheckpointStore;
    use troupekit_graph::testing::GatedTool;
    use troupekit_graph::{Flow, GraphError, GraphOutcome, GraphRun, SimpleGraphIo};
    use troupekit_tools::{ToolOutput, ToolRegistry};

    const SECRET: &str = "s3cr3t-token-value";

    pub(super) const FAN: &str = "name = 'u'\nstart = 'k'\nuntracked = ['secret']\n[state]\nsecret = 'string?'\nseen = 'string?'\nother = 'string?'\n[[nodes]]\nid = 'k'\nkind = 'tool'\ntool = 'k'\nwrites = 'secret'\n[[nodes]]\nid = 'f'\nkind = 'tool'\ntool = 'f'\nwrites = 'other'\n[[nodes]]\nid = 'u'\nkind = 'tool'\ntool = 'u'\nreads = ['secret']\nwrites = 'seen'\n[[nodes]]\nid = 'j'\nkind = 'join'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k'\nto = 'f'\n[[edges]]\nfrom = 'k'\nto = 'u'\n[[edges]]\nfrom = 'f'\nto = 'j'\n[[edges]]\nfrom = 'u'\nto = 'j'\n[[edges]]\nfrom = 'j'\nto = 'e'\n";

    pub(super) fn io(gates: &GatedTool) -> SimpleGraphIo {
        let mut tools = ToolRegistry::new();
        tools
            .register(gates.tool("k", |_| ToolOutput::text(SECRET)))
            .unwrap();
        tools
            .register(gates.tool("f", |_| ToolOutput::text("fine")))
            .unwrap();
        tools
            .register(gates.tool("u", |args| {
                let got = if args["secret"].is_null() {
                    "none"
                } else {
                    "used"
                };
                ToolOutput::text(got)
            }))
            .unwrap();
        SimpleGraphIo::new(Arc::new(SimpleIo::new(tools)), PersonaLoader::new(vec![]))
    }

    fn leaky_io(
        gates: &GatedTool,
        k: impl Fn(Value) -> ToolOutput + Send + Sync + 'static,
        u: impl Fn(Value) -> ToolOutput + Send + Sync + 'static,
    ) -> SimpleGraphIo {
        for g in ["k", "f", "u"] {
            gates.open(g);
        }
        let mut tools = ToolRegistry::new();
        tools.register(gates.tool("k", k)).unwrap();
        tools
            .register(gates.tool("f", |_| ToolOutput::text("fine")))
            .unwrap();
        tools.register(gates.tool("u", u)).unwrap();
        SimpleGraphIo::new(Arc::new(SimpleIo::new(tools)), PersonaLoader::new(vec![]))
    }

    async fn failure_of(io: &SimpleGraphIo) -> (String, String) {
        let mut run = start(FAN, io).await.unwrap();
        for _ in 0..10 {
            if let GraphOutcome::Failed(error) = run.step(io).await {
                let cp = serde_json::to_string(&run.checkpoint().state).unwrap();
                return (error, cp);
            }
        }
        panic!("the run must fail");
    }

    #[tokio::test]
    async fn wrong_typed_untracked_value_stays_out_of_the_failure() {
        let gates = GatedTool::new();
        let io = leaky_io(
            &gates,
            |_| ToolOutput::text(json!({"access_token": SECRET}).to_string()),
            |_| ToolOutput::text("used"),
        );
        let (error, cp) = failure_of(&io).await;
        assert!(error.contains("untracked key `secret`"), "{error}");
        assert!(
            !error.contains(SECRET),
            "the error holds the value: {error}"
        );
        assert!(!cp.contains(SECRET), "the checkpoint holds the value");
    }

    #[tokio::test]
    async fn tool_error_that_echoes_an_untracked_value_is_scrubbed() {
        let gates = GatedTool::new();
        let io = leaky_io(
            &gates,
            |_| ToolOutput::text(SECRET),
            |args| ToolOutput::error(format!("bad token {}", args["secret"])),
        );
        let (error, cp) = failure_of(&io).await;
        assert!(error.contains("[untracked]"), "{error}");
        assert!(
            !error.contains(SECRET),
            "the error holds the value: {error}"
        );
        assert!(!cp.contains(SECRET), "the checkpoint holds the value");
    }

    pub(super) async fn start(text: &str, io: &SimpleGraphIo) -> Result<GraphRun, GraphError> {
        let flow = Flow::parse("test/u.toml", text).unwrap();
        GraphRun::start(flow, Map::new(), Limits::default(), io).await
    }

    /// Loops until `max_steps = 5`, with 5 also held by an untracked key.
    const SPIN: &str = "name = 'u'\nstart = 'k'\nmax_steps = 5\nuntracked = ['n']\n[state]\nn = 'int?'\nagain = 'bool'\n[[nodes]]\nid = 'k'\nkind = 'tool'\ntool = 'k'\nwrites = 'n'\n[[nodes]]\nid = 'a'\nkind = 'tool'\ntool = 'a'\nwrites = 'again'\n[[nodes]]\nid = 'r'\nkind = 'router'\ncondition = 'flag(again)'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'k'\nto = 'a'\n[[edges]]\nfrom = 'a'\nto = 'r'\n[[edges]]\nfrom = 'r'\nto = 'a'\nwhen = 'true'\n[[edges]]\nfrom = 'r'\nto = 'e'\nwhen = 'false'\n";

    #[tokio::test]
    async fn a_reloaded_run_past_max_steps_keeps_that_reason() {
        let mut tools = ToolRegistry::new();
        let gates = GatedTool::new();
        for (name, out) in [("k", "5"), ("a", "true")] {
            gates.open(name);
            tools
                .register(gates.tool(name, move |_| ToolOutput::text(out)))
                .unwrap();
        }
        let io = SimpleGraphIo::new(Arc::new(SimpleIo::new(tools)), PersonaLoader::new(vec![]));
        let mut run = start(SPIN, &io).await.unwrap();
        let mut outcome = run.step(&io).await;
        while outcome == GraphOutcome::Continue {
            outcome = run.step(&io).await;
        }
        assert_eq!(outcome, GraphOutcome::Failed("max_steps 5 reached".into()));
        assert_eq!(run.failure_code(), "max_steps");
        let reloaded = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
        assert_eq!(reloaded.failure_code(), "max_steps");
    }

    #[tokio::test]
    async fn untracked_key_never_written_to_checkpoint() {
        let gates = GatedTool::new();
        for g in ["k", "f", "u"] {
            gates.open(g);
        }
        let io = io(&gates);
        let mut run = start(FAN, &io).await.unwrap();
        let mut texts = vec![run.checkpoint().state.to_string()];
        let mut out = GraphOutcome::Continue;
        for _ in 0..10 {
            out = run.step(&io).await;
            texts.push(run.checkpoint().state.to_string());
            if out != GraphOutcome::Continue {
                break;
            }
        }
        let GraphOutcome::Done(state) = out else {
            panic!("{out:?}");
        };
        assert_eq!(
            state["seen"],
            json!("used"),
            "tools read the untracked value in memory"
        );
        for t in texts {
            assert!(
                !t.contains(SECRET),
                "a checkpoint holds the untracked value: {t}"
            );
        }
    }

    #[tokio::test]
    async fn untracked_key_reads_null_after_resume() {
        let gates = GatedTool::new();
        for g in ["k", "f", "u"] {
            gates.open(g);
        }
        let io = io(&gates);
        let mut run = start(FAN, &io).await.unwrap();
        assert_eq!(run.step(&io).await, GraphOutcome::Continue);
        let mut run = GraphRun::from_checkpoint(&run.checkpoint()).unwrap();
        let mut out = GraphOutcome::Continue;
        for _ in 0..10 {
            out = run.step(&io).await;
            if out != GraphOutcome::Continue {
                break;
            }
        }
        let GraphOutcome::Done(state) = out else {
            panic!("{out:?}");
        };
        assert_eq!(
            state["seen"],
            json!("none"),
            "an untracked key is absent after resume"
        );
    }

    #[tokio::test]
    async fn untracked_key_never_in_branch_write() {
        let text = FAN
            .replace("[[edges]]\nfrom = 'k'\nto = 'f'\n[[edges]]\nfrom = 'k'\nto = 'u'\n", "[[edges]]\nfrom = 's'\nto = 'k'\n[[edges]]\nfrom = 's'\nto = 'f'\n[[edges]]\nfrom = 'k'\nto = 'u'\n")
            .replace("start = 'k'", "start = 's'")
            .replace("[[nodes]]\nid = 'k'", "[[nodes]]\nid = 's'\nkind = 'tool'\ntool = 'f'\n[[nodes]]\nid = 'k'");
        let (store, gates) = (Store::default(), GatedTool::new());
        for g in ["k", "f", "u"] {
            gates.open(g);
        }
        let io = io(&gates);
        let mut run = start(&text, &io).await.unwrap();
        store.save(run.checkpoint()).await.unwrap();
        for _ in 0..10 {
            let out = run.step_durable(&io, &store).await.unwrap();
            store.save(run.checkpoint()).await.unwrap();
            if out != GraphOutcome::Continue {
                break;
            }
        }
        let writes = store.writes.lock().unwrap();
        assert!(!writes.is_empty(), "tracked branches keep their writes");
        for w in writes.values() {
            assert!(
                !w.write().to_string().contains(SECRET),
                "a branch write holds the untracked value: {}",
                w.node()
            );
        }
    }

    #[tokio::test]
    async fn untracked_key_written_by_a_flow_node_is_refused_at_start() {
        let gates = GatedTool::new();
        let io = io(&gates);
        let text = "name = 'l'\nstart = 'sub'\nuntracked = ['token']\n[state]\ntoken = 'string?'\n[[nodes]]\nid = 'sub'\nkind = 'flow'\nflow = 'login'\nreturns = 'token'\nwrites = 'token'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'sub'\nto = 'e'\n";
        let err = start(text, &io).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Setup(m) if m.contains("flow node `sub`") && m.contains("untracked key `token`")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn untracked_key_read_by_an_agent_is_refused_at_start() {
        let gates = GatedTool::new();
        let io = io(&gates);
        let text = FAN.replace(
            "id = 'u'\nkind = 'tool'\ntool = 'u'\n",
            "id = 'u'\nkind = 'agent'\npersona = 'writer'\n",
        );
        let err = start(&text, &io).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Setup(m) if m.contains("node `u`") && m.contains("untracked key `secret`")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn untracked_set_beside_a_tracked_whole_reply_is_refused_at_start() {
        let gates = GatedTool::new();
        let io = io(&gates);
        let text = "name = 'l'\nstart = 'login'\nuntracked = ['token']\n[state]\ntoken = 'string?'\nreply = '{token: string, note: string}?'\n[[nodes]]\nid = 'login'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Log in.'\nfields = { token = 'string', note = 'string' }\nsets = { token = 'token' }\nwrites = 'reply'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'login'\nto = 'e'\n";
        let err = start(text, &io).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Setup(m) if m.contains("agent node `login`") && m.contains("untracked key `token`")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn untracked_key_written_by_a_map_body_is_refused_at_start() {
        let gates = GatedTool::new();
        let io = io(&gates);
        let text = "name = 'l'\nstart = 'm'\nuntracked = ['token']\n[state]\nxs = 'list?'\nx = 'string?'\ntoken = 'string?'\nout = 'list?'\n[[nodes]]\nid = 'm'\nkind = 'map'\nover = 'xs'\nitem = 'x'\nbody = 'w'\nwrites = 'out'\n[[nodes]]\nid = 'w'\nkind = 'tool'\ntool = 'u'\nreads = ['x']\nwrites = 'token'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'm'\nto = 'e'\n";
        let err = start(text, &io).await.unwrap_err();
        assert!(
            matches!(&err, GraphError::Setup(m) if m.contains("map body `w`") && m.contains("untracked key `token`")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn untracked_key_written_or_set_by_an_agent_is_refused_at_start() {
        let gates = GatedTool::new();
        let io = io(&gates);
        let sets = "name = 'l'\nstart = 'login'\nuntracked = ['token']\n[state]\ntoken = 'string?'\n[[nodes]]\nid = 'login'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Log in.'\nfields = { token = 'string' }\nsets = { token = 'token' }\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'login'\nto = 'e'\n";
        let writes = "name = 'l'\nstart = 'login'\nuntracked = ['token']\n[state]\ntoken = 'string?'\n[[nodes]]\nid = 'login'\nkind = 'agent'\npersona = 'writer'\nprompt = 'Log in.'\nwrites = 'token'\n[[nodes]]\nid = 'e'\nkind = 'end'\n[[edges]]\nfrom = 'login'\nto = 'e'\n";
        for text in [sets, writes] {
            let err = start(text, &io).await.unwrap_err();
            assert!(
                matches!(&err, GraphError::Setup(m) if m.contains("agent node `login`") && m.contains("untracked key `token`")),
                "{err}"
            );
        }
    }
}

mod stored {
    use super::untracked::{FAN, io, start};
    use serde_json::{Value, json};
    use troupekit_graph::testing::GatedTool;
    use troupekit_graph::{Flow, GraphError, GraphRun};

    fn any_fan() -> Flow {
        let b = "id = 'b'\nkind = 'tool'\ntool = 't'";
        let c = "id = 'c'\nkind = 'tool'\ntool = 't'";
        super::parse(&super::fan(
            "",
            b,
            c,
            "id = 'j'\nkind = 'join'\nmode = 'any'",
        ))
        .unwrap()
    }

    fn drop_from_workflow(wf: &mut Value, id: &str) {
        let nodes = wf["nodes"].as_array_mut().unwrap();
        nodes.retain(|n| n["id"] != json!(id));
        let edges = wf["edges"].as_array_mut().unwrap();
        edges.retain(|e| e["from"] != json!(id) && e["to"] != json!(id));
    }

    fn drop_node(flow: &mut Value, id: &str) {
        flow["kinds"].as_object_mut().unwrap().remove(id);
        drop_from_workflow(&mut flow["workflow"], id);
    }

    #[test]
    fn stored_flow_round_trips_through_its_check() {
        let flow = any_fan();
        let back: Flow = serde_json::from_value(serde_json::to_value(&flow).unwrap()).unwrap();
        assert_eq!(back, flow);
        let v1 = super::parse(&format!(
            "{}{}{}",
            super::head("a", ""),
            super::nodes(&[super::TOOL_A, super::END]),
            super::edges(&[("a", "e")])
        ))
        .unwrap();
        let back: Flow = serde_json::from_value(serde_json::to_value(&v1).unwrap()).unwrap();
        assert_eq!(back, v1);
    }

    #[test]
    fn stored_flow_with_a_missing_or_stray_kind_is_refused() {
        let good = serde_json::to_value(any_fan()).unwrap();
        let mut missing = good.clone();
        missing["kinds"].as_object_mut().unwrap().remove("c");
        let e = serde_json::from_value::<Flow>(missing)
            .unwrap_err()
            .to_string();
        assert!(e.contains("one kind per outline node"), "{e}");
        let mut stray = good;
        stray["kinds"]["zz"] = json!({"type": "end"});
        let e = serde_json::from_value::<Flow>(stray)
            .unwrap_err()
            .to_string();
        assert!(e.contains("one kind per outline node"), "{e}");
    }

    #[test]
    fn stored_any_join_that_closes_no_fan_out_is_refused() {
        let mut v = serde_json::to_value(any_fan()).unwrap();
        drop_node(&mut v, "c");
        let e = serde_json::from_value::<Flow>(v).unwrap_err().to_string();
        assert!(e.contains("nodes.j"), "{e}");
    }

    #[tokio::test]
    async fn checkpoint_with_a_malformed_flow_fails_to_load() {
        let gates = GatedTool::new();
        let io = io(&gates);
        let run = start(FAN, &io).await.unwrap();
        let cp = run.checkpoint();
        assert!(GraphRun::from_checkpoint(&cp).is_ok());

        let mut bad = cp.clone();
        drop_node(&mut bad.state["flow"], "f");
        assert!(matches!(
            GraphRun::from_checkpoint(&bad),
            Err(GraphError::Checkpoint(_))
        ));

        let mut split = cp.clone();
        drop_from_workflow(&mut split.state["workflow"], "f");
        let Err(GraphError::Checkpoint(m)) = GraphRun::from_checkpoint(&split) else {
            panic!("a workflow that differs from the flow must not load");
        };
        assert!(m.contains("differ"), "{m}");
    }
}
