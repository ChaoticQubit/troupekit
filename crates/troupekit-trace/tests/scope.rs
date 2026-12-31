use crate::support::{Collect, YieldOnce, lock, num, poll_once};
use std::sync::{Arc, Barrier};
use std::task::Poll;
use troupekit_trace::{
    LogLevel, Trace, TraceSet, Tracer, content, current, enabled, trace, trace_span,
};
#[cfg(unix)]
use {
    crate::switch::{Null, first_stuck_child},
    std::sync::atomic::{AtomicBool, Ordering},
};

fn tracer(sink: &Arc<Collect>, categories: TraceSet) -> Tracer {
    Tracer::builder()
        .categories(categories)
        .sink(sink.clone())
        .name("t")
        .build()
        .unwrap()
}

#[test]
fn scope_follows_task_across_threads() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::all());
    let mut fut = Box::pin(t.in_scope(async {
        let span = trace_span!(Trace::Models, "model.call");
        span.instrument(async {
            YieldOnce::default().await;
            trace!(Trace::Models, "model.http");
        })
        .await;
        drop(span);
    }));
    assert!(poll_once(fut.as_mut()).is_pending());
    assert!(current().is_none(), "scope leaked onto the polling thread");
    let done = std::thread::spawn(move || {
        let ready = matches!(poll_once(fut.as_mut()), Poll::Ready(()));
        (ready, current().is_none())
    });
    assert_eq!(done.join().unwrap(), (true, true));
    drop(t);
    let span = sink.named("model.call");
    let event = sink.named("model.http");
    assert_eq!(num(&event, "parent"), num(&span, "span"));
    assert_eq!(event["trace"], span["trace"]);
}

#[test]
fn untraced_task_records_nothing_while_another_is_traced() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::all());
    let barrier = Arc::new(Barrier::new(2));
    let gate = barrier.clone();
    let traced = t.clone();
    let left = std::thread::spawn(move || {
        traced.enter(|| {
            gate.wait();
            for _ in 0..100 {
                trace!(Trace::Tools, "traced.point");
            }
            gate.wait();
        })
    });
    barrier.wait();
    let mut leaked = 0;
    for _ in 0..100 {
        leaked += usize::from(enabled(Trace::Tools));
        trace!(Trace::Tools, "untraced.point");
    }
    barrier.wait();
    left.join().unwrap();
    let trace_id = format!("{:016x}", t.trace_id());
    drop(t);
    assert_eq!(leaked, 0);
    let records = sink.records();
    assert!(records.iter().all(|r| r["trace"] == trace_id.as_str()));
    assert!(records.iter().all(|r| r["name"] != "untraced.point"));
    assert_eq!(
        records
            .iter()
            .filter(|r| r["name"] == "traced.point")
            .count(),
        100
    );
}

#[test]
fn current_reenters_inside_spawn_blocking() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::all());
    t.enter(|| {
        let span = trace_span!(Trace::Store, "checkpoint.save");
        span.enter(|| {
            let ctx = current().expect("scope is active");
            std::thread::spawn(move || ctx.enter(|| trace!(Trace::Store, "blocking.inner")))
                .join()
                .unwrap();
        });
    });
    drop(t);
    let parent = num(&sink.named("checkpoint.save"), "span");
    assert_eq!(num(&sink.named("blocking.inner"), "parent"), parent);
}

#[test]
fn nested_scope_unions_categories() {
    let _guard = lock();
    let outer_sink = Collect::new();
    let inner_sink = Collect::new();
    let outer = tracer(&outer_sink, TraceSet::none().with(Trace::Tools));
    let inner = Tracer::builder()
        .categories(TraceSet::none().with(Trace::Laws))
        .content(true)
        .sink(inner_sink.clone())
        .build()
        .unwrap();
    outer.enter(|| {
        assert!(enabled(Trace::Tools));
        assert!(!enabled(Trace::Laws));
        assert!(!current().unwrap().content());
        inner.enter(|| {
            assert!(enabled(Trace::Tools));
            assert!(enabled(Trace::Laws));
            assert!(!current().unwrap().content());
            trace!(Trace::Laws, "law.check", held = true);
        });
        let nested = current()
            .unwrap()
            .nest(TraceSet::none().with(Trace::Budget), None);
        nested.enter(|| assert!(enabled(Trace::Budget) && enabled(Trace::Tools)));
    });
    let outer_id = format!("{:016x}", outer.trace_id());
    drop((outer, inner));
    assert_eq!(outer_sink.named("law.check")["trace"], outer_id.as_str());
    assert!(
        inner_sink
            .records()
            .iter()
            .all(|r| r["t"] == "header" || r["t"] == "footer")
    );
}

#[test]
fn span_parent_is_enclosing_span() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::all());
    t.enter(|| {
        let outer = trace_span!(Trace::Agents, "agent.run", run = "r1");
        outer.enter(|| {
            let mut inner = trace_span!(Trace::Agents, "agent.step", step = 1u64);
            inner.record("state", "thinking");
            inner.fail("boom");
        });
    });
    drop(t);
    let outer = sink.named("agent.run");
    let inner = sink.named("agent.step");
    assert_eq!(num(&outer, "parent"), 0);
    assert_eq!(num(&inner, "parent"), num(&outer, "span"));
    assert!(num(&inner, "span") > num(&outer, "span"));
    let ends = sink.of("end");
    assert_eq!(ends.len(), 2);
    assert_eq!(num(&ends[0], "span"), num(&inner, "span"));
    assert_eq!(ends[0]["ok"], false);
    assert_eq!(ends[0]["err"], "boom");
    assert_eq!(ends[0]["fields"]["state"], "thinking");
    assert_eq!(ends[1]["ok"], true);
}

#[test]
fn span_outside_scope_is_disabled() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::all());
    let span = trace_span!(Trace::Models, "model.call");
    assert!(!span.is_enabled());
    assert_eq!(span.id(), 0);
    drop(span);
    drop(t);
    assert!(
        sink.records()
            .iter()
            .all(|r| r["t"] == "header" || r["t"] == "footer")
    );
}

#[test]
fn disabled_span_instrument_keeps_the_caller_scope() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::none().with(Trace::Tools));
    let mut fut = Box::pin(t.in_scope(async {
        let off = trace_span!(Trace::Models, "model.call");
        assert!(!off.is_enabled());
        off.instrument(async {
            YieldOnce::default().await;
            trace!(Trace::Tools, "tool.inside");
        })
        .await;
    }));
    assert!(poll_once(fut.as_mut()).is_pending());
    assert!(poll_once(fut.as_mut()).is_ready());
    drop(t);
    assert_eq!(num(&sink.named("tool.inside"), "parent"), 0);
}

#[test]
fn macros_evaluate_the_category_once() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::none().with(Trace::Models));
    t.enter(|| {
        let mut cats = [Trace::Models, Trace::Tools].into_iter();
        trace!(cats.next().unwrap(), "point.once");
        assert_eq!(cats.next(), Some(Trace::Tools));
        let mut cats = [Trace::Models, Trace::Tools].into_iter();
        let span = trace_span!(cats.next().unwrap(), "span.once");
        assert_eq!(cats.next(), Some(Trace::Tools));
        drop(span);
    });
    drop(t);
    assert_eq!(sink.named("point.once")["cat"], "models");
    assert_eq!(sink.named("span.once")["cat"], "models");
}

#[test]
fn macros_accept_const_blocks_as_arguments() {
    let _guard = lock();
    let sink = Collect::new();
    let t = tracer(&sink, TraceSet::none().with(Trace::Models));
    t.enter(|| {
        trace!(const { Trace::Models }, "point.const", n = const { 7u64 });
        let span = trace_span!(const { Trace::Models }, "span.const", n = const { 9u64 });
        drop(span);
    });
    drop(t);
    assert_eq!(sink.named("point.const")["cat"], "models");
    assert_eq!(sink.named("span.const")["cat"], "models");
}

/// Whether the outer of two sinks holds a prompt traced in a tracer built
/// with `inner` content inside one built with `outer`.
fn outer_sink_keeps_prompt(outer: Option<bool>, inner: Option<bool>) -> bool {
    let build = |content: Option<bool>, sink: &Arc<Collect>| {
        let mut builder = Tracer::builder().sink(sink.clone());
        if let Some(content) = content {
            builder = builder.content(content);
        }
        builder.build().unwrap()
    };
    let sink = Collect::new();
    let around = build(outer, &sink);
    let within = build(inner, &Collect::new());
    around.enter(|| {
        within.enter(|| trace!(Trace::Models, "model.note", ask = content("planted prompt")));
    });
    let lines = sink.lines().join("\n");
    assert!(lines.contains("model.note"), "{lines}");
    lines.contains("planted prompt")
}

#[test]
fn two_sinks_keep_content_only_when_neither_tracer_refuses_it() {
    let _guard = lock();
    assert!(!outer_sink_keeps_prompt(Some(false), Some(true)));
    assert!(!outer_sink_keeps_prompt(None, Some(true)));
    assert!(!outer_sink_keeps_prompt(Some(true), Some(false)));
    assert!(outer_sink_keeps_prompt(Some(true), Some(true)));
    assert!(outer_sink_keeps_prompt(Some(true), None));
}

/// A tracer whose only secret is `secret`, with a sink of its own.
fn keeper(secret: &str) -> Tracer {
    Tracer::builder()
        .scrub(secret)
        .sink(Collect::new())
        .build()
        .unwrap()
}

#[test]
fn an_outer_scope_removes_the_secrets_of_tracers_entered_on_other_threads() {
    let _guard = lock();
    let sink = Collect::new();
    let outer = tracer(&sink, TraceSet::all());
    let secrets: Vec<String> = (0..8).map(|n| format!("thread-key-{n}")).collect();
    outer.enter(|| {
        let start = Barrier::new(secrets.len());
        std::thread::scope(|threads| {
            for secret in &secrets {
                let (scope, start) = (current().unwrap(), &start);
                threads.spawn(move || {
                    let inner = keeper(secret);
                    start.wait();
                    scope.enter(|| inner.enter(|| ()));
                });
            }
        });
        for secret in &secrets {
            trace!(Trace::Store, "outer.note", text = secret.as_str());
        }
    });
    let lines = sink.lines().join("\n");
    assert!(!lines.contains("thread-key-"), "{lines}");
    assert_eq!(lines.matches("[redacted]").count(), secrets.len());
}

#[test]
fn a_secret_learned_before_takes_no_more_room() {
    let _guard = lock();
    let sink = Collect::new();
    let outer = tracer(&sink, TraceSet::all());
    let (again, later) = (keeper("repeated-key"), keeper("later-key"));
    outer.enter(|| {
        for _ in 0..1000 {
            again.enter(|| ());
        }
        later.enter(|| ());
        trace!(Trace::Store, "outer.note", text = "later-key");
    });
    let lines = sink.lines().join("\n");
    assert!(!lines.contains("later-key"), "{lines}");
}

/// A tracer whose secrets are `secrets`, with a sink of its own.
fn holder<S: AsRef<str>>(secrets: &[S]) -> Tracer {
    let mut builder = Tracer::builder().sink(Collect::new());
    for secret in secrets {
        builder = builder.scrub(secret.as_ref());
    }
    builder.build().unwrap()
}

/// `count` distinct secrets, each long enough to be learned.
fn keys(prefix: &str, count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{prefix}-key-{n:04}")).collect()
}

/// Enters inside the current scope one tracer for each of `secrets`.
fn enter_each(secrets: &[String]) {
    for secret in secrets {
        keeper(secret).enter(|| ());
    }
}

/// Writes `text` from the current scope and returns what `sink` got for it.
fn written(sink: &Collect, name: &'static str, text: &str) -> String {
    trace!(Trace::Store, name, text = text);
    sink.named(name)["fields"]["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn all_redacted(count: usize) -> String {
    vec!["[redacted]"; count].join(" ")
}

fn full_warnings(sink: &Collect) -> usize {
    let records = sink.records();
    records
        .iter()
        .filter(|r| r["name"] == "trace.secrets_full")
        .count()
}

#[test]
fn secrets_of_tracers_entered_by_many_threads_at_once_are_all_learned() {
    let _guard = lock();
    let (shared, later) = (keys("shared", 8), keys("later", 48));
    let keepers: Vec<Tracer> = shared.iter().map(|secret| keeper(secret)).collect();
    let followers: Vec<Tracer> = later.iter().map(|secret| keeper(secret)).collect();
    let text = [shared.join(" "), later.join(" ")].join(" ");
    for round in 0..200 {
        let sink = Collect::new();
        tracer(&sink, TraceSet::all()).enter(|| {
            let (scope, start) = (current().unwrap(), Barrier::new(16));
            std::thread::scope(|threads| {
                for n in 0..16 {
                    let (scope, start, inner) = (&scope, &start, &keepers[n % 8]);
                    threads.spawn(move || {
                        start.wait();
                        scope.enter(|| inner.enter(|| ()));
                    });
                }
            });
            followers.iter().for_each(|inner| inner.enter(|| ()));
            let kept = written(&sink, "outer.note", &text);
            assert_eq!(kept, all_redacted(56), "round {round}");
        });
    }
}

#[test]
fn a_trace_holds_64_groups_and_warns_once_about_more() {
    let _guard = lock();
    let sink = Collect::new();
    let secrets = keys("group", 66);
    tracer(&sink, TraceSet::none().with(Trace::Store)).enter(|| {
        enter_each(&secrets[..64]);
        let kept = written(&sink, "outer.full", &secrets[..64].join(" "));
        assert_eq!(kept, all_redacted(64));
        assert_eq!(full_warnings(&sink), 0);
        enter_each(&secrets[64..]);
        let kept = written(&sink, "outer.over", &secrets[64]);
        assert_eq!(kept, secrets[64]);
    });
    assert_eq!(full_warnings(&sink), 1);
    let warning = sink.named("trace.secrets_full");
    assert_eq!(warning["level"], "warn");
    let reason = warning["fields"]["reason"].as_str().unwrap();
    assert!(reason.contains("64 groups"), "{reason}");
}

#[test]
fn threads_that_fill_the_list_at_once_warn_once() {
    let _guard = lock();
    let (held, over) = (keys("held", 64), keys("over", 16));
    let fill: Vec<Tracer> = held.iter().map(|secret| keeper(secret)).collect();
    let extra: Vec<Tracer> = over.iter().map(|secret| keeper(secret)).collect();
    for round in 0..2000 {
        let sink = Collect::new();
        tracer(&sink, TraceSet::all()).enter(|| {
            fill.iter().for_each(|inner| inner.enter(|| ()));
            let (scope, start) = (current().unwrap(), Barrier::new(extra.len()));
            std::thread::scope(|threads| {
                for inner in &extra {
                    let (scope, start) = (&scope, &start);
                    threads.spawn(move || {
                        start.wait();
                        scope.enter(|| inner.enter(|| ()));
                    });
                }
            });
        });
        assert_eq!(full_warnings(&sink), 1, "round {round}");
    }
}

#[test]
fn a_tracer_with_1024_secrets_is_learned_whole_as_one_group() {
    let _guard = lock();
    let sink = Collect::new();
    let (bulk, more) = (keys("bulk", 1024), keys("more", 63));
    let inner = holder(&bulk);
    tracer(&sink, TraceSet::all()).enter(|| {
        inner.enter(|| ());
        for (chunk, name) in bulk.chunks(256).zip(["a", "b", "c", "d"]) {
            assert_eq!(written(&sink, name, &chunk.join(" ")), all_redacted(256));
        }
        enter_each(&more);
        assert_eq!(written(&sink, "e", &more.join(" ")), all_redacted(63));
    });
    assert_eq!(full_warnings(&sink), 0);
}

#[test]
fn a_secret_that_begins_a_known_one_is_still_learned() {
    let _guard = lock();
    let sink = Collect::new();
    tracer(&sink, TraceSet::all()).enter(|| {
        keeper("prefix-key-long").enter(|| ());
        keeper("prefix-key").enter(|| ());
        let kept = written(&sink, "outer.note", "prefix-key.");
        assert_eq!(kept, "[redacted].");
    });
}

#[test]
fn an_entry_that_brings_nothing_new_takes_no_slot() {
    let _guard = lock();
    let sink = Collect::new();
    let around = Tracer::builder()
        .sink(sink.clone())
        .scrub("outer-scope-key")
        .build()
        .unwrap();
    let more = keys("fresh", 62);
    around.enter(|| {
        keeper("first-learned").enter(|| ());
        keeper("second-learned").enter(|| ());
        keeper("outer-scope-key").enter(|| ());
        holder(&["second-learned", "outer-scope-key", "first-learned"]).enter(|| ());
        enter_each(&more);
        assert_eq!(
            written(&sink, "outer.note", &more.join(" ")),
            all_redacted(62)
        );
    });
    assert_eq!(full_warnings(&sink), 0);
}

#[test]
fn a_tracer_brings_what_its_own_trace_learned_to_the_scope_around() {
    let _guard = lock();
    let own = Collect::new();
    let between = tracer(&own, TraceSet::all());
    between.enter(|| keeper("learned-inside").enter(|| ()));
    let silent = Tracer::builder().log(LogLevel::Off).build().unwrap();
    silent.enter(|| {
        between.enter(|| {
            let kept = written(&own, "merged.note", "learned-inside");
            assert_eq!(kept, "[redacted]");
        });
    });
    let sink = Collect::new();
    tracer(&sink, TraceSet::all()).enter(|| {
        between.enter(|| ());
        let kept = written(&sink, "outer.note", "learned-inside");
        assert_eq!(kept, "[redacted]");
    });
}

#[test]
fn a_secret_under_8_bytes_is_removed_only_where_its_own_tracer_is() {
    let _guard = lock();
    let sink = Collect::new();
    let inner = holder(&["q", "seven-7", "eight-88"]);
    let more = keys("fresh", 63);
    tracer(&sink, TraceSet::all()).enter(|| {
        inner.enter(|| {
            let kept = written(&sink, "inner.note", "q seven-7 eight-88");
            assert_eq!(kept, all_redacted(3));
        });
        let kept = written(&sink, "outer.note", "q seven-7 eight-88");
        assert_eq!(kept, "q seven-7 [redacted]");
        (0..64).for_each(|n| keeper(&format!("k{n:02}")).enter(|| ()));
        enter_each(&more);
        assert_eq!(
            written(&sink, "later.note", &more.join(" ")),
            all_redacted(63)
        );
    });
    assert_eq!(full_warnings(&sink), 0);
}

#[cfg(unix)]
#[test]
fn a_forked_child_never_waits_on_the_learned_secrets() {
    let _guard = lock();
    let build = |secrets: &[String]| {
        let builder = Tracer::builder().sink(Arc::new(Null));
        let builder = secrets.iter().fold(builder, |b, secret| b.scrub(secret));
        builder.build().unwrap()
    };
    let (outer, inner) = (build(&[]), build(&keys("bulk", 1024)));
    let fresh = build(&keys("child", 1));
    let scope = outer.enter(|| current().unwrap());
    scope.enter(|| inner.enter(|| ()));
    let stop = AtomicBool::new(false);
    let learn = || scope.enter(|| inner.enter(|| ()));
    let stuck = std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    learn();
                }
            });
        }
        let stuck = first_stuck_child(200, || {
            learn();
            scope.enter(|| {
                fresh.enter(|| ());
                trace!(Trace::Store, "child.note", text = "child-key-0000");
            });
        });
        stop.store(true, Ordering::Relaxed);
        stuck
    });
    assert_eq!(stuck, None, "a child waited for a thread it does not have");
}
