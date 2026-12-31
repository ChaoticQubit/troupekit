use crate::support::{lock, scratch_dir};
use std::io::Cursor;
use std::process::Command;
use std::sync::Arc;
use troupekit_trace::view::{
    FieldValue, NodeKind, SpanTree, TermOptions, ViewLimits, read_jsonl, render_html,
    render_terminal,
};
use troupekit_trace::{
    Level, LogLevel, MemorySink, Trace, TraceSet, Tracer, content, trace, trace_span,
};

fn read(text: &str, limits: ViewLimits) -> SpanTree {
    read_jsonl(Cursor::new(text.as_bytes()), limits).unwrap()
}

fn start(span: u64, parent: u64, name: &str, ts: u64) -> String {
    format!(
        "{{\"v\":1,\"t\":\"start\",\"trace\":\"00000000000000ab\",\"span\":{span},\"parent\":{parent},\"cat\":\"agents\",\"name\":\"{name}\",\"ts_us\":{ts}}}\n"
    )
}

fn end(span: u64, ts: u64, dur: u64) -> String {
    format!(
        "{{\"v\":1,\"t\":\"end\",\"trace\":\"00000000000000ab\",\"span\":{span},\"ts_us\":{ts},\"dur_us\":{dur},\"ok\":true}}\n"
    )
}

#[test]
fn reads_its_own_writer_output() {
    let _guard = lock();
    let sink = Arc::new(MemorySink::default());
    let t = Tracer::builder()
        .categories(TraceSet::all())
        .sink(sink.clone())
        .name("demo")
        .build()
        .unwrap();
    t.enter(|| {
        let run = trace_span!(Trace::Agents, "agent.run", run = "r1");
        run.enter(|| {
            let mut step = trace_span!(Trace::Agents, "agent.step", step = 1u64);
            step.enter(|| {
                trace!(
                    Trace::Laws,
                    "law.check",
                    held = false,
                    prompt = content("hi")
                )
            });
            step.record("score", -2i64);
            step.fail("bad");
        });
    });
    drop(t);
    let text = sink.lines().join("\n");
    let tree = read(&text, ViewLimits::default());
    assert_eq!(tree.name(), Some("demo"));
    assert_eq!(tree.bad_lines(), 0);
    assert_eq!(tree.roots().len(), 1);
    let run = tree.node(tree.roots()[0]);
    assert_eq!(run.name(), "agent.run");
    assert_eq!(run.field("run"), Some(&FieldValue::Str("r1".to_owned())));
    assert_eq!(run.ok(), Some(true));
    let step = tree.node(run.children()[0]);
    assert_eq!(step.name(), "agent.step");
    assert_eq!(step.ok(), Some(false));
    assert_eq!(step.err(), Some("bad"));
    assert_eq!(step.field("score"), Some(&FieldValue::Int(-2)));
    let law = tree.node(step.children()[0]);
    assert_eq!(law.kind(), NodeKind::Event);
    assert_eq!(law.category(), Trace::Laws);
    assert_eq!(law.field("held"), Some(&FieldValue::Bool(false)));
    assert_eq!(law.field("prompt"), Some(&FieldValue::Withheld(2)));
    assert_eq!(tree.count(Trace::Agents), 2);
    assert_eq!(tree.count(Trace::Laws), 1);
    let (first, last) = tree.time_range_us().unwrap();
    assert!(first <= last);
}

#[test]
fn random_bytes_never_panic() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let alphabet = b"{}[]\":,0123456789.-+eEtrufalsn\\u \t{\"v\":1,\"t\":\"start\"span}parent";
    let mut text = Vec::new();
    for line in 0..10_000u64 {
        let len = (next() % 200) as usize;
        for _ in 0..len {
            let r = next();
            let byte = if line % 2 == 0 {
                (r & 0xff) as u8
            } else {
                alphabet[(r % alphabet.len() as u64) as usize]
            };
            text.push(if byte == b'\n' { b' ' } else { byte });
        }
        text.push(b'\n');
    }
    let tree = read_jsonl(Cursor::new(text), ViewLimits::default()).unwrap();
    assert!(tree.bad_lines() > 0);
}

#[test]
fn oversized_line_is_refused_and_counted() {
    let big = format!("{{\"v\":1,\"pad\":\"{}\"}}\n", "x".repeat(1_000));
    let text = start(1, 0, "a", 10) + &big + &end(1, 20, 10);
    let tree = read(&text, ViewLimits::default().with_line_bytes_max(200));
    assert_eq!(tree.oversized_lines(), 1);
    assert_eq!(tree.roots().len(), 1);
    assert_eq!(tree.node(tree.roots()[0]).ok(), Some(true));
}

#[test]
fn deep_nesting_is_refused() {
    let nested = |depth: usize| {
        format!(
            "{{\"v\":1,\"t\":\"event\",\"trace\":\"00000000000000ab\",\"span\":0,\"parent\":0,\"cat\":\"laws\",\"name\":\"e{depth}\",\"ts_us\":1,\"fields\":{{\"x\":{}1{}}}}}\n",
            "[".repeat(depth),
            "]".repeat(depth)
        )
    };
    let tree = read(&(nested(29) + &nested(40)), ViewLimits::default());
    assert_eq!(tree.deep_lines(), 1);
    assert_eq!(tree.roots().len(), 1);
    assert_eq!(tree.node(tree.roots()[0]).name(), "e29");
}

#[test]
fn unclosed_span_is_marked_open() {
    let text = start(1, 0, "root", 10) + &start(2, 1, "child", 11) + &end(2, 15, 4);
    let tree = read(&text, ViewLimits::default());
    let root = tree.node(tree.roots()[0]);
    assert!(root.is_open());
    assert_eq!(root.ok(), None);
    assert!(!tree.node(root.children()[0]).is_open());
    assert_eq!(tree.open_spans(), 1);
}

#[test]
fn record_limit_is_enforced() {
    let text: String = (1..=10).map(|i| start(i, 0, "s", i)).collect();
    let tree = read(&text, ViewLimits::default().with_records_max(3));
    assert_eq!(tree.roots().len(), 3);
    assert!(tree.record_limit_hit());
    let all = read(&text, ViewLimits::default());
    assert_eq!(all.roots().len(), 10);
    assert!(!all.record_limit_hit());
}

const SAMPLE: &str = include_str!("data/sample.jsonl");
const SAMPLE_TERMINAL: &str = include_str!("data/sample_terminal.txt");

fn plain(width: usize) -> TermOptions {
    TermOptions::default().with_width(width).with_color(false)
}

#[test]
fn tree_lists_children_in_start_order() {
    let tree = read(SAMPLE, ViewLimits::default());
    assert_eq!(render_terminal(&tree, &plain(40)), SAMPLE_TERMINAL);
}

#[test]
fn timeline_bars_scale_to_width() {
    let tree = read(SAMPLE, ViewLimits::default());
    let out = render_terminal(&tree, &plain(60));
    let rows: Vec<&str> = out.lines().filter(|l| l.ends_with('|')).collect();
    assert_eq!(rows.len(), 3);
    for row in &rows {
        assert_eq!(row.chars().count(), 60, "{row:?}");
    }
    assert!(rows[0].ends_with(&format!("|{}|", "#".repeat(60 - 24 - 3))));
    let narrow = render_terminal(&tree, &plain(5));
    let row = narrow.lines().find(|l| l.ends_with('|')).unwrap();
    assert_eq!(row.chars().count(), 24 + 3 + 10);
}

#[test]
fn filter_keeps_only_selected_categories() {
    let tree = read(SAMPLE, ViewLimits::default());
    let only = plain(40).with_only(TraceSet::none().with(Trace::Tools));
    let out = render_terminal(&tree, &only);
    assert!(out.contains("\ntool.call [tools] open\n"), "{out}");
    assert!(!out.contains("agent.run"));
    assert!(!out.contains("law.check"));
}

#[test]
fn control_characters_are_escaped() {
    let hostile = "{\"v\":1,\"t\":\"start\",\"trace\":\"00000000000000ab\",\"span\":1,\"parent\":0,\"cat\":\"tools\",\"name\":\"x\\u001b[2Jy\",\"ts_us\":1,\"fields\":{\"k\\u0007\":\"a\\rb\\u009bc\"}}\n".to_string();
    let tree = read(&hostile, ViewLimits::default());
    let out = render_terminal(&tree, &plain(40));
    assert!(out.bytes().all(|b| b >= 0x20 || b == b'\n'), "{out:?}");
    assert!(out.contains("x\\x1b[2Jy"));
    assert!(out.contains("k\\x07=a\\x0db\\u{9b}c"));
    assert!(!out.contains('\u{9b}'));
    let colored = render_terminal(&tree, &plain(40).with_color(true));
    for (at, _) in colored.match_indices('\u{1b}') {
        let code = &colored[at..];
        assert!(
            ["\u{1b}[0m", "\u{1b}[32m", "\u{1b}[31m", "\u{1b}[33m"]
                .iter()
                .any(|c| code.starts_with(c))
        );
    }
}

#[test]
fn row_cap_prints_more_line() {
    let text: String = (1..=10).map(|i| start(i, 0, "s", i)).collect();
    let tree = read(&text, ViewLimits::default());
    let out = render_terminal(&tree, &plain(40).with_max_rows(3));
    assert_eq!(out.matches("... 7 more\n").count(), 2, "{out}");
    assert_eq!(
        out.lines().filter(|l| l.starts_with("s [agents]")).count(),
        3
    );
}

#[test]
fn huge_line_limit_does_not_overflow() {
    let text = start(1, 0, "a", 1) + &end(1, 2, 1);
    let tree = read(&text, ViewLimits::default().with_line_bytes_max(usize::MAX));
    assert_eq!(tree.roots().len(), 1);
}

#[test]
fn appended_sessions_keep_both_trees_and_sum_footers() {
    let _guard = lock();
    let sink = Arc::new(MemorySink::new(1_000));
    for session in 0..2u64 {
        let tracer = Tracer::builder()
            .categories(TraceSet::all())
            .sink(sink.clone())
            .build()
            .unwrap();
        tracer.enter(|| {
            let mut span = trace_span!(Trace::Agents, "agent.step", session = session);
            for i in 0..40u64 {
                span.record("extra", i);
            }
            drop(span);
        });
    }
    let text = sink.lines().join("\n") + "\n";
    let tree = read(&text, ViewLimits::default());
    let steps: Vec<_> = tree
        .nodes()
        .iter()
        .filter(|n| n.name() == "agent.step")
        .collect();
    assert_eq!(steps.len(), 2, "same span id in two traces stays two spans");
    assert!(
        steps
            .iter()
            .all(|n| n.kind() == NodeKind::Span && n.end_us().is_some())
    );
    let (dropped, _) = tree.footer_counts().expect("footers read");
    assert_eq!(
        dropped,
        2 * 8,
        "each session dropped 8 end fields past the cap"
    );
}

const HEADER_AB: &str = "{\"v\":1,\"t\":\"header\",\"trace\":\"00000000000000ab\",\"name\":\"demo\",\"started_us\":1}\n";

#[test]
fn non_json_numbers_are_bad_lines() {
    let line = "{\"v\":1,\"t\":\"event\",\"trace\":\"00000000000000ab\",\"span\":0,\"parent\":0,\"cat\":\"laws\",\"name\":\"x\",\"ts_us\":1,\"fields\":{\"n\":1.}}\n";
    let tree = read(line, ViewLimits::default());
    assert_eq!(tree.bad_lines(), 1);
    assert!(tree.nodes().is_empty());
}

#[test]
fn rejected_header_leaves_accepted_metadata() {
    let text = format!("{HEADER_AB}{{\"v\":1,\"t\":\"header\",\"name\":\"replacement\"}}\n");
    let tree = read(&text, ViewLimits::default());
    assert_eq!(tree.bad_lines(), 1);
    assert_eq!(tree.name(), Some("demo"));
    assert_eq!(tree.trace_id(), Some("00000000000000ab"));
}

#[test]
fn reader_caps_fields_text_and_memory() {
    let fields: String = (0..100).map(|i| format!("\"k{i}\":1,")).collect();
    let long = "n".repeat(20_000);
    let line = format!(
        "{{\"v\":1,\"t\":\"start\",\"trace\":\"00000000000000ab\",\"span\":1,\"parent\":0,\"cat\":\"tools\",\"name\":\"{long}\",\"ts_us\":1,\"fields\":{{{fields}\"{long}\":\"{long}\"}}}}\n"
    );
    let tree = read(&line, ViewLimits::default());
    let node = &tree.nodes()[0];
    assert_eq!(node.fields().len(), 32);
    assert_eq!(node.name().len(), 16 * 1024);
    assert_eq!(tree.dropped_and_cut(), (69, 1));
    let many: String = (1..=1_000).map(|i| start(i, 0, "s", i)).collect();
    let capped = read(&many, ViewLimits::default().with_bytes_max(10_000));
    assert!(capped.bytes_limit_hit());
    assert!(capped.nodes().len() < 100, "{}", capped.nodes().len());
    assert!(!read(&many, ViewLimits::default()).bytes_limit_hit());
}

#[test]
fn terminal_marks_partial_traces() {
    let truncated = format!(
        "{SAMPLE}{{\"v\":1,\"t\":\"truncated\",\"trace\":\"00000000000000ab\",\"ts_us\":3000}}\n"
    );
    let out = render_terminal(&read(&truncated, ViewLimits::default()), &plain(40));
    assert!(
        out.starts_with(
            "trace demo 00000000000000ab\npartial: the writer stopped at its byte limit\n"
        ),
        "{out}"
    );
    let text: String = (1..=10).map(|i| start(i, 0, "s", i)).collect();
    let limited = read(&text, ViewLimits::default().with_records_max(3));
    assert!(
        render_terminal(&limited, &plain(40))
            .contains("\npartial: the reader stopped at its limit\n")
    );
    assert!(!render_terminal(&read(SAMPLE, ViewLimits::default()), &plain(40)).contains("partial"));
}

#[test]
fn terminal_header_names_combined_sessions() {
    let second = SAMPLE.replace("00000000000000ab", "00000000000000cd");
    let tree = read(&format!("{SAMPLE}{second}"), ViewLimits::default());
    assert_eq!(tree.sessions(), 2);
    let out = render_terminal(&tree, &plain(40));
    assert!(
        out.starts_with("trace combined 2 sessions, last demo 00000000000000cd\n"),
        "{out}"
    );
    assert_eq!(read(SAMPLE, ViewLimits::default()).sessions(), 1);
}

#[test]
fn timeline_labels_are_measured_in_columns() {
    let text =
        start(1, 0, "\u{51e6}\u{7406}", 1) + &end(1, 5, 4) + &start(2, 0, "ab", 1) + &end(2, 5, 4);
    let tree = read(&text, ViewLimits::default());
    let out = render_terminal(&tree, &plain(40));
    let rows: Vec<&str> = out.lines().filter(|l| l.ends_with('|')).collect();
    assert_eq!(rows.len(), 2);
    let wide = rows[0].chars().count() + 2;
    assert_eq!(wide, rows[1].chars().count(), "{rows:?}");
    assert_eq!(
        rows[0].find('|').unwrap(),
        "\u{51e6}\u{7406}".len() + 20 + 1
    );
}

const PRE_LEVELS: &str = include_str!("data/pre_levels.jsonl");

fn level_of(tree: &SpanTree, name: &str) -> Level {
    let node = tree.nodes().iter().find(|n| n.name() == name);
    node.unwrap_or_else(|| panic!("no node {name}")).level()
}

#[test]
fn a_file_from_before_levels_reads_as_info_or_error() {
    assert!(!PRE_LEVELS.contains("\"level\""));
    let tree = read(PRE_LEVELS, ViewLimits::default());
    assert_eq!(tree.bad_lines(), 0);
    assert_eq!(tree.nodes().len(), 3);
    assert_eq!(level_of(&tree, "agent.run"), Level::Info);
    assert_eq!(level_of(&tree, "law.check"), Level::Info);
    assert_eq!(level_of(&tree, "model.call"), Level::Error);
    let out = render_terminal(&tree, &plain(60));
    assert!(out.contains("\nagent.run [agents] ok "), "{out}");
    assert!(out.contains("\n  ERROR model.call [models] err "), "{out}");
}

fn leveled() -> String {
    let start = |span: u64, name: &str, level: &str| {
        format!(
            "{{\"v\":1,\"t\":\"start\",\"trace\":\"00000000000000ab\",\"span\":{span},\"parent\":0,\"cat\":\"tools\",\"name\":\"{name}\",\"level\":{level},\"ts_us\":{span}}}\n"
        )
    };
    let end = |span: u64, ok: bool, level: &str| {
        format!(
            "{{\"v\":1,\"t\":\"end\",\"trace\":\"00000000000000ab\",\"span\":{span},\"ts_us\":9,\"dur_us\":1,\"ok\":{ok},\"level\":{level}}}\n"
        )
    };
    [
        start(1, "warned", "\"warn\""),
        end(1, true, "\"warn\""),
        start(2, "failed", "\"info\""),
        end(2, false, "\"info\""),
        start(3, "later", "\"fatal\""),
        start(4, "number", "7"),
        start(5, "quiet", "\"debug\""),
        end(5, true, "\"loud\""),
        start(6, "waiting", "\"warn\""),
    ]
    .concat()
}

#[test]
fn levels_are_read_and_unknown_ones_are_not_bad_lines() {
    let tree = read(&leveled(), ViewLimits::default());
    assert_eq!(tree.bad_lines(), 0);
    for (name, level) in [
        ("warned", Level::Warn),
        ("failed", Level::Error),
        ("later", Level::Info),
        ("number", Level::Info),
        ("quiet", Level::Debug),
        ("waiting", Level::Warn),
    ] {
        assert_eq!(level_of(&tree, name), level, "{name}");
    }
}

#[test]
fn warnings_and_errors_stand_out_without_color() {
    let tree = read(&leveled(), ViewLimits::default());
    let out = render_terminal(&tree, &plain(40));
    assert!(out.contains("\nWARN warned [tools] ok "), "{out}");
    assert!(out.contains("\nERROR failed [tools] err "), "{out}");
    assert!(out.contains("\nquiet [tools] ok "), "{out}");
    let bar = |name: &str| {
        let row = out
            .lines()
            .find(|l| l.starts_with(name) && l.ends_with('|'));
        row.unwrap().split('|').nth(1).unwrap().trim().to_owned()
    };
    for name in ["warned", "failed", "quiet"] {
        assert!(!bar(name).is_empty(), "{name} has no bar: {out}");
    }
    assert!(bar("warned").chars().all(|c| c == '!'), "{out}");
    assert!(bar("failed").chars().all(|c| c == 'x'), "{out}");
    assert!(bar("quiet").chars().all(|c| c == '#'), "{out}");
}

#[test]
fn html_carries_and_marks_levels() {
    let page = render_html(&read(&leveled(), ViewLimits::default()));
    assert!(page.contains("\"n\":\"warned\",\"lv\":\"warn\""), "data");
    assert!(page.contains("\"n\":\"failed\",\"lv\":\"error\""), "data");
    assert!(page.contains("function tag(node) {"));
    assert!(page.contains("el(\"div\", \"bar\", tag(node) + node.n)"));
    assert!(page.contains("[\"level\", node.lv]"));
}

#[test]
fn the_log_files_own_header_is_not_a_session() {
    let text = concat!(
        "{\"v\":1,\"t\":\"header\",\"trace\":\"0000000000000000\",\"name\":\"troupekit-log\"}\n",
        "{\"v\":1,\"t\":\"header\",\"trace\":\"00000000000000cd\",\"name\":\"demo\"}\n",
    );
    let tree = read(text, ViewLimits::default());
    assert_eq!((tree.sessions(), tree.bad_lines()), (1, 0));
    assert_eq!(tree.name(), Some("demo"));
}

fn event(parent: u64, name: &str, ts: u64) -> String {
    format!(
        "{{\"v\":1,\"t\":\"event\",\"trace\":\"00000000000000ab\",\"span\":0,\"parent\":{parent},\"cat\":\"agents\",\"name\":\"{name}\",\"ts_us\":{ts}}}\n"
    )
}

/// Every node as `depth:name`, walked from the roots.
fn shape(tree: &SpanTree) -> Vec<String> {
    let mut rows = Vec::new();
    let mut stack: Vec<(usize, usize)> = tree.roots().iter().rev().map(|&i| (i, 0)).collect();
    while let Some((index, depth)) = stack.pop() {
        let node = tree.node(index);
        rows.push(format!("{depth}:{}", node.name()));
        stack.extend(node.children().iter().rev().map(|&i| (i, depth + 1)));
    }
    rows
}

#[test]
fn a_parent_read_later_takes_its_spans_and_events() {
    let text = start(2, 1, "child", 20) + &event(1, "seen", 30) + &start(1, 0, "root", 10);
    let tree = read(&text, ViewLimits::default());
    assert_eq!(shape(&tree), ["0:root", "1:child", "1:seen"]);
    let out = render_terminal(&tree, &plain(40));
    assert!(
        out.contains("\nroot [agents] open\n  child [agents] open\n  seen "),
        "{out}"
    );
    let page = render_html(&tree);
    assert!(page.contains("\"roots\":[2]"), "page roots");
    assert!(page.contains("\"ch\":[0,1]"), "page children");
}

#[test]
fn children_are_listed_by_start_time_wherever_they_stand() {
    let text = event(1, "last", 40)
        + &start(1, 0, "root", 10)
        + &start(3, 1, "second", 30)
        + &start(2, 1, "first", 20);
    let tree = read(&text, ViewLimits::default());
    assert_eq!(shape(&tree), ["0:root", "1:first", "1:second", "1:last"]);
}

#[test]
fn a_parent_that_never_comes_leaves_the_child_a_root() {
    let elsewhere = start(7, 0, "other", 1).replace("00000000000000ab", "00000000000000cd");
    let text = start(2, 7, "orphan", 20) + &event(9, "stray", 30) + &elsewhere;
    let tree = read(&text, ViewLimits::default());
    assert_eq!(shape(&tree), ["0:orphan", "0:stray", "0:other"]);
}

#[test]
fn spans_that_name_each_other_as_parent_do_not_loop() {
    for (text, expected) in [
        (start(1, 1, "own", 1), vec!["0:own"]),
        (
            start(1, 2, "a", 1) + &start(2, 1, "b", 2),
            vec!["0:a", "1:b"],
        ),
        (
            start(1, 3, "a", 1) + &start(2, 1, "b", 2) + &start(3, 2, "c", 3),
            vec!["0:a", "1:b", "2:c"],
        ),
        (
            start(4, 1, "tail", 4) + &start(1, 2, "a", 1) + &start(2, 1, "b", 2),
            vec!["0:a", "1:b", "1:tail"],
        ),
    ] {
        let tree = read(&text, ViewLimits::default());
        assert_eq!(shape(&tree), expected, "{text}");
        render_terminal(&tree, &plain(40));
        render_html(&tree);
    }
}

#[test]
fn a_long_chain_read_backwards_is_one_tree() {
    const LINKS: u64 = 100_000;
    let text: String = (1..=LINKS)
        .rev()
        .map(|i| start(i, i - 1, "link", i))
        .collect();
    let tree = read(&text, ViewLimits::default());
    assert_eq!(tree.roots(), [LINKS as usize - 1]);
    assert_eq!(shape(&tree).len(), LINKS as usize);
    assert!(render_terminal(&tree, &plain(40)).contains("... 98000 more"));
    assert!(render_html(&tree).contains("\"roots\":[99999]"));
}

#[test]
fn trace_ids_kept_for_late_parents_count_against_the_budget() {
    let text: String = (1..=1_000u64)
        .map(|i| {
            let id = format!("{i:0>10000}");
            start(1, 2, "s", i).replace("00000000000000ab", &id)
        })
        .collect();
    let tree = read(&text, ViewLimits::default().with_bytes_max(100_000));
    assert!(tree.bytes_limit_hit());
    assert!(tree.nodes().len() < 20, "{}", tree.nodes().len());
}

const LOG_CASE: &str = "TROUPEKIT_TEST_VIEW_LOG";

#[test]
fn nested_failures_log_child() {
    if std::env::var_os(LOG_CASE).is_none() {
        return;
    }
    let tracer = Tracer::builder()
        .name("nested")
        .log(LogLevel::Error)
        .build()
        .unwrap();
    tracer.enter(|| {
        let mut run = trace_span!(Trace::Agents, "agent.run");
        run.enter(|| {
            let mut step = trace_span!(Trace::Agents, "agent.step");
            step.fail("inner");
        });
        run.fail("outer");
    });
}

#[test]
fn a_log_of_nested_failures_shows_one_tree() {
    let dir = scratch_dir("view-log");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "view::nested_failures_log_child"])
        .env(LOG_CASE, "1")
        .env("TROUPEKIT_LOG_DIR", &dir)
        .env_remove("TROUPEKIT_LOG")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text: String = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .map(|path| std::fs::read_to_string(path).unwrap())
        .collect();
    let tree = read(&text, ViewLimits::default());
    assert_eq!(shape(&tree), ["0:agent.run", "1:agent.step"], "{text}");
    let out = render_terminal(&tree, &plain(40));
    assert!(out.contains("\nERROR agent.run [agents] err "), "{out}");
    assert!(out.contains("\n  ERROR agent.step [agents] err "), "{out}");
    let root = tree.roots()[0];
    let page = render_html(&tree);
    assert!(page.contains(&format!("\"roots\":[{root}]")), "page roots");
    assert!(page.contains(&format!("\"ch\":[{}]", tree.node(root).children()[0])));
    std::fs::remove_dir_all(dir).unwrap();
}
