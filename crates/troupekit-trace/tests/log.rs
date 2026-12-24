use crate::support::scratch_dir;
#[cfg(unix)]
use crate::switch::first_stuck_child;
#[cfg(unix)]
use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::time::{Duration, Instant};
use troupekit_trace::view::{ViewLimits, read_jsonl};
use troupekit_trace::{
    JsonlSink, Level, LogLevel, MemorySink, Span, Trace, TraceSet, TraceSink, Tracer, content,
    current, enabled, live_categories, trace, trace_span,
};

const CASE: &str = "TROUPEKIT_TEST_LOG_CASE";
const PEER: &str = "TROUPEKIT_TEST_LOG_PEER";
const SECRET: &str = "sk-planted-0123456789";
const PROMPT: &str = "planted prompt about the merger";
const RACED: usize = 500;
/// How long a child that floods stderr may take. A child that hangs, or whose
/// every warning waits, takes longer also on an idle machine.
const CHILD_LIMIT: Duration = Duration::from_secs(90);
/// Warnings of [`warn`] that are far more bytes of stderr than a pipe and the
/// log's queue hold.
const WARNINGS: usize = 1000;
const WARNERS: usize = 4;

fn command(case: &str, dir: &Path) -> Command {
    set_up(Command::new(std::env::current_exe().unwrap()), case, dir)
}

/// `command`, told to run `case` of this file with its log in `dir`.
fn set_up(mut command: Command, case: &str, dir: &Path) -> Command {
    command
        .args(["--exact", "log::child", "--nocapture", "--test-threads=1"])
        .env(CASE, case)
        .env("TROUPEKIT_LOG_DIR", dir)
        .env_remove("TROUPEKIT_LOG")
        .env_remove(PEER)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Like [`command`], in a process that may hold 64 descriptors.
#[cfg(unix)]
fn command_with_few_descriptors(case: &str, dir: &Path) -> Command {
    let mut shell = Command::new("sh");
    shell
        .args(["-c", "ulimit -n 64 && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap());
    set_up(shell, case, dir)
}

fn run(case: &str, dir: &Path) -> String {
    stderr_of(command(case, dir).output().unwrap())
}

fn stderr_of(output: Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "child failed: {stderr}");
    stderr
}

fn log_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    files.sort();
    files
}

fn log_text(dir: &Path) -> String {
    log_files(dir)
        .iter()
        .map(|path| fs::read_to_string(path).unwrap())
        .collect()
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    let start = line.find(&format!("\"{key}\":")).unwrap() + key.len() + 3;
    let rest = &line[start..];
    let end = rest.find([',', '}']).unwrap();
    rest[..end].trim_matches('"')
}

fn logger(name: &str, level: LogLevel) -> Tracer {
    Tracer::builder()
        .name(name)
        .scrub(SECRET)
        .log(level)
        .build()
        .unwrap()
}

fn wait_for(path: &Path) {
    let started = Instant::now();
    while !path.exists() {
        assert!(started.elapsed() < Duration::from_secs(60), "no {path:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn flood(tracer: &Tracer, events: u64) {
    tracer.enter(|| {
        for n in 0..events {
            trace!(Trace::Tools, "tool.result", n = n);
        }
    });
}

fn race() {
    const THREADS: usize = 4;
    for _ in 0..RACED {
        let tracer = logger("race", LogLevel::Info);
        let start = Barrier::new(THREADS);
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    start.wait();
                    flood(&tracer, 1);
                });
            }
        });
    }
}

const SHORT_TRACES: usize = 300;

/// Short traces one after another, and the process ends right after the last.
fn short_traces() {
    for _ in 0..SHORT_TRACES {
        flood(&logger("short", LogLevel::Info), 1);
    }
    std::process::exit(0);
}

const CROWD: usize = 8;
const CROWD_EACH: usize = 5000;

/// Many threads of one trace log at once, and the tracer drops right after the
/// last record, as at the end of `main`.
fn crowd() {
    let tracer = logger("crowd", LogLevel::Info);
    std::thread::scope(|scope| {
        for thread in 0..CROWD {
            let tracer = &tracer;
            scope.spawn(move || {
                tracer.enter(|| {
                    for n in 0..CROWD_EACH {
                        trace!(Trace::Tools, "tool.result", thread = thread, n = n);
                    }
                });
            });
        }
    });
}

/// Logs far more than the writer has written by the time of the fork.
#[cfg(unix)]
fn forked_queued() {
    let tracer = logger("queued", LogLevel::Info);
    let text = "x".repeat(15 * 1024);
    tracer.enter(|| {
        for _ in 0..QUEUED {
            trace!(Trace::Tools, "tool.result", text = text.as_str());
        }
    });
    let child = || flood(&logger("own", LogLevel::Info), 1);
    assert_eq!(first_stuck_child(1, child), None);
}

#[cfg(unix)]
const QUEUED: usize = 400;

struct Slow(MemorySink);

impl TraceSink for Slow {
    fn write(&self, line: &str) {
        std::thread::sleep(Duration::from_millis(20));
        self.0.write(line);
    }

    fn flush(&self) {}
}

fn slow_sink() {
    let dir = PathBuf::from(std::env::var_os("TROUPEKIT_LOG_DIR").unwrap());
    let sink = Arc::new(Slow(MemorySink::default()));
    let tracer = Tracer::builder()
        .content(true)
        .sink(sink.clone())
        .log(LogLevel::Info)
        .build()
        .unwrap();
    flood(&tracer, 1);
    let lines = sink.0.lines();
    let event = lines
        .iter()
        .find(|l| l.contains("\"t\":\"event\""))
        .unwrap();
    fs::write(dir.join("sink-line"), event).unwrap();
}

fn replays() {
    let sinks: [Option<Arc<dyn TraceSink>>; 2] = [None, Some(Arc::new(MemorySink::default()))];
    for sink in sinks {
        let mut builder = Tracer::builder().log(LogLevel::Warn);
        if let Some(sink) = sink {
            builder = builder.sink(sink);
        }
        let tracer = builder.build().unwrap();
        tracer.enter(|| {
            let mut fields = vec![("big", "y".repeat(20 * 1024).into())];
            fields.extend((0..39).map(|_| ("n", 1u64.into())));
            let mut span = Span::open(Trace::Tools, Level::Info, "tool.call", fields);
            span.fail("broke");
        });
    }
}

fn agents() -> TraceSet {
    TraceSet::none().with(Trace::Agents)
}

fn crowded(cat: Trace, name: &'static str) -> Span {
    if !enabled(cat) {
        return Span::none();
    }
    let fields = (0..40).map(|_| ("n", 1u64.into())).collect();
    let mut span = Span::open(cat, Level::Info, name, fields);
    for _ in 0..34 {
        span.record("r", 1u64);
    }
    span
}

fn workload() {
    let long = "y".repeat(20 * 1024);
    let root = trace_span!(Trace::Agents, "agent.run");
    root.enter(|| {
        trace!(Trace::Agents, "agent.note", text = long.as_str());
        let tool = trace_span!(Trace::Tools, "tool.call");
        tool.enter(|| {
            trace!(Trace::Agents, "agent.under_tool");
            let sub = trace_span!(Trace::Agents, "agent.sub");
            sub.enter(|| {
                trace!(Trace::Tools, "tool.note", text = long.as_str());
                let mut model = crowded(Trace::Models, "model.call");
                model.enter(|| {
                    let deep = trace_span!(Trace::Agents, "agent.deep");
                    deep.enter(|| trace!(Trace::Laws, "law.check"));
                });
                model.fail("model refused");
            });
        });
        crowded(Trace::Agents, "agent.step").fail("step broke");
        let mut quiet = trace_span!(
            level: Level::Debug, Trace::Agents, "agent.debug", text = long.as_str()
        );
        quiet.fail("debug broke");
        let mut hush = trace_span!(
            level: Level::Debug, Trace::Tools, "tool.debug", text = long.as_str()
        );
        hush.fail("tool broke");
    });
    let outer = trace_span!(Trace::Tools, "tool.root");
    outer.enter(|| trace!(Trace::Agents, "agent.late"));
}

fn write_lines(sink: &MemorySink) {
    let dir = PathBuf::from(std::env::var_os("TROUPEKIT_LOG_DIR").unwrap());
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("sink.txt"), sink.lines().join("\n")).unwrap();
}

fn selected(placement: &str) {
    let sink = Arc::new(MemorySink::default());
    let mut builder = Tracer::builder()
        .name("deciding")
        .categories(agents())
        .sink(sink.clone());
    if placement == "beside" {
        builder = builder.log(LogLevel::Info);
    }
    let tracer = builder.build().unwrap();
    let mut log_id = tracer.trace_id();
    if placement == "within" {
        let outer = logger("outer", LogLevel::Info);
        log_id = outer.trace_id();
        outer.enter(|| {
            let span = trace_span!(Trace::Store, "store.outer");
            span.enter(|| tracer.enter(workload));
        });
    } else {
        tracer.enter(workload);
    }
    let ids = format!("{:016x} {log_id:016x}", tracer.trace_id());
    drop(tracer);
    write_lines(&sink);
    let dir = PathBuf::from(std::env::var_os("TROUPEKIT_LOG_DIR").unwrap());
    fs::write(dir.join("ids"), ids).unwrap();
}

/// The sink's lines of a tracer built with `inner` inside one built with
/// `outer`, after a prompt as an event and as a span field.
fn prompted(outer: Option<bool>, outer_sinks: bool, inner: Option<bool>) -> String {
    let sink = Arc::new(MemorySink::default());
    let build = |content: Option<bool>, sinks: bool| {
        let mut builder = Tracer::builder();
        if let Some(content) = content {
            builder = builder.content(content);
        }
        builder = if sinks {
            builder.sink(sink.clone())
        } else {
            builder.log(LogLevel::Debug)
        };
        builder.build().unwrap()
    };
    let around = build(outer, outer_sinks);
    let within = build(inner, !outer_sinks);
    around.enter(|| {
        within.enter(|| {
            let _span = trace_span!(Trace::Models, "model.call", ask = content(PROMPT));
            trace!(Trace::Models, "model.note", ask = content(PROMPT));
        });
    });
    drop((around, within));
    sink.lines().join("\n")
}

fn contents() {
    let kept = |lines: String| lines.matches(PROMPT).count();
    assert_eq!(kept(prompted(None, false, Some(true))), 2);
    assert_eq!(kept(prompted(Some(true), false, None)), 0);
    assert_eq!(kept(prompted(Some(true), true, None)), 2);
    assert_eq!(kept(prompted(Some(true), true, Some(false))), 0);
    assert_eq!(kept(prompted(Some(false), true, Some(true))), 0);
    assert_eq!(kept(prompted(None, true, Some(true))), 0);
}

fn scopes() {
    let sink = Arc::new(MemorySink::default());
    let filed = Tracer::builder()
        .categories(agents())
        .sink(sink)
        .build()
        .unwrap();
    let logged = Tracer::builder()
        .categories(TraceSet::none().with(Trace::Laws))
        .content(true)
        .log(LogLevel::Info)
        .build()
        .unwrap();
    assert_eq!(logged.categories(), TraceSet::none().with(Trace::Laws));
    logged.enter(|| {
        let scope = current().unwrap();
        assert!(!scope.has_sink() && !scope.content());
        assert!(enabled(Trace::Tools));
        let nested = scope.nest(TraceSet::none().with(Trace::Budget), Some(true));
        assert!(!nested.has_sink() && !nested.content());
        filed.enter(|| {
            let merged = current().unwrap();
            assert!(merged.has_sink());
            assert_eq!(merged.categories(), agents());
            trace!(Trace::Tools, "tool.note");
        });
    });
    filed.enter(|| {
        logged.enter(|| {
            let merged = current().unwrap();
            assert!(merged.has_sink() && !merged.content());
            assert_eq!(merged.categories(), agents());
            assert!(enabled(Trace::Tools));
        });
    });
}

fn switched() {
    let sinking = |level| {
        Tracer::builder()
            .categories(agents())
            .sink(Arc::new(MemorySink::default()))
            .log(level)
            .build()
            .unwrap()
    };
    let quiet = sinking(LogLevel::Off);
    let check_off = || {
        assert_eq!(live_categories(), agents());
        quiet.enter(|| {
            assert!(!enabled(Trace::Tools));
            assert!(!trace_span!(Trace::Tools, "tool.call").is_enabled());
        });
    };
    check_off();
    let both = sinking(LogLevel::Info);
    assert_eq!(live_categories(), TraceSet::all());
    both.enter(|| assert!(enabled(Trace::Tools)));
    assert_eq!(both.categories(), agents());
    drop(both);
    check_off();
    drop(quiet);
    assert_eq!(live_categories(), TraceSet::none());
}

fn lost_to_the_log() {
    let sink = Arc::new(MemorySink::default());
    let tracer = Tracer::builder()
        .categories(agents())
        .sink(sink.clone())
        .log(LogLevel::Info)
        .build()
        .unwrap();
    tracer.enter(|| {
        let mut span = trace_span!(Trace::Models, "model.call");
        for _ in 0..33 {
            span.record("r", 1u64);
        }
        trace!(Trace::Models, "model.note", text = "y".repeat(20 * 1024));
    });
    drop(tracer);
    write_lines(&sink);
}

/// A run, a step under it and a note under that, with `meet` called while
/// both spans are open.
fn run_and_step(names: [&'static str; 3], meet: impl Fn()) {
    let [run, step, note] = names;
    let run = trace_span!(Trace::Agents, run);
    run.enter(|| {
        meet();
        let step = trace_span!(Trace::Agents, step);
        step.enter(|| {
            meet();
            trace!(Trace::Agents, note);
        });
    });
}

/// One sink tracer entered inside two log-only tracers.
fn shared_sink(at_once: bool) {
    let sink = Arc::new(MemorySink::default());
    let tracer = Tracer::builder()
        .name("built")
        .sink(sink.clone())
        .build()
        .unwrap();
    let meet = Barrier::new(2);
    let graph = |name: &str, names: [&'static str; 3]| {
        logger(name, LogLevel::Info).enter(|| {
            tracer.enter(|| {
                run_and_step(names, || {
                    if at_once {
                        meet.wait();
                    }
                });
            });
        });
    };
    let left = ["left.run", "left.step", "left.note"];
    let right = ["right.run", "right.step", "right.note"];
    if at_once {
        std::thread::scope(|scope| {
            scope.spawn(|| graph("left", left));
            scope.spawn(|| graph("right", right));
        });
    } else {
        graph("left", left);
        graph("right", right);
    }
    drop(tracer);
    write_lines(&sink);
}

/// The outer tracer of this thread learns `SECRET-B` from the tracer entered
/// inside its open span, and writes it again after that scope ended.
fn learned() {
    let sink = Arc::new(MemorySink::default());
    let outer = Tracer::builder()
        .sink(sink.clone())
        .log(LogLevel::Info)
        .build()
        .unwrap();
    let inner = Tracer::builder()
        .scrub("SECRET-B")
        .log(LogLevel::Info)
        .build()
        .unwrap();
    outer.enter(|| {
        let mut span = trace_span!(Trace::Tools, "tool.call");
        let failed: Result<(), &str> =
            span.enter(|| inner.enter(|| Err("refused SECRET-B by the peer")));
        span.record("note", "used SECRET-B");
        span.record("SECRET-B", 1u64);
        span.fail(failed.unwrap_err());
        drop(span);
        trace!(level: Level::Warn, Trace::Tools, "drop.SECRET-B", reason = "kept SECRET-B");
    });
    let lines = sink.lines().join("\n");
    assert!(!lines.contains("SECRET-B"), "{lines}");
    for kept in [
        "\"err\":\"refused [redacted] by the peer\"",
        "\"note\":\"used [redacted]\"",
        "\"[redacted]\":1",
        "\"name\":\"drop.[redacted]\"",
        "\"reason\":\"kept [redacted]\"",
    ] {
        assert!(lines.contains(kept), "no {kept} in {lines}");
    }
}

/// The log's header is written after the trace learned the secret its name
/// holds.
fn learned_name() {
    let outer = logger("run SECRET-C", LogLevel::Info);
    let inner = Tracer::builder()
        .scrub("SECRET-C")
        .log(LogLevel::Info)
        .build()
        .unwrap();
    outer.enter(|| {
        inner.enter(|| ());
        trace!(Trace::Tools, "tool.result");
    });
}

/// Enters inside `outer` a tracer with `count` secrets named after `prefix`.
fn enter_with_secrets(outer: &Tracer, prefix: &str, count: usize) {
    let mut builder = Tracer::builder().log(LogLevel::Info);
    for n in 0..count {
        builder = builder.scrub(&format!("{prefix}-{n:04}"));
    }
    let inner = builder.build().unwrap();
    let last = format!("{prefix}-{:04}", count - 1);
    outer.enter(|| {
        for _ in 0..2 {
            inner.enter(|| trace!(Trace::Tools, "tool.inner", key = last.as_str()));
        }
    });
}

fn overflowed() {
    let outer = logger("full", LogLevel::Info);
    for group in 0..66 {
        enter_with_secrets(&outer, &format!("GROUP{group:02}"), 2);
    }
}

/// An outer tracer with no log meets one group more than it holds.
fn overflowed_without_a_log() {
    let build = |secret: &str, sink: Arc<MemorySink>| {
        let builder = Tracer::builder().scrub(secret).sink(sink);
        builder.build().unwrap()
    };
    let sink = Arc::new(MemorySink::new(256));
    build("outer-only", sink.clone()).enter(|| {
        for group in 0..65 {
            let inner = build(&format!("group-{group:04}"), Arc::new(MemorySink::new(4)));
            inner.enter(|| ());
        }
    });
    let lines = sink.lines().join("\n");
    assert_eq!(lines.matches("trace.secrets_full").count(), 1, "{lines}");
}

/// Logs a step of a run, forks, and only frees the run in the child.
#[cfg(unix)]
fn forked_free() {
    let tracer = logger("freed", LogLevel::Info);
    flood(&tracer, 1);
    let held = Cell::new(Some(tracer));
    assert_eq!(first_stuck_child(1, || drop(held.take())), None);
}

/// The child logs a run of its own and frees one it never stepped there.
#[cfg(unix)]
fn forked_other() {
    let tracer = logger("inherited", LogLevel::Info);
    flood(&tracer, 1);
    let held = Cell::new(Some(tracer));
    let child = || {
        flood(&logger("own", LogLevel::Info), 1);
        drop(held.take());
    };
    assert_eq!(first_stuck_child(1, child), None);
}

/// Steps one run before a fork and twice in the child.
#[cfg(unix)]
fn forked_step() {
    let tracer = logger("stepped", LogLevel::Info);
    flood(&tracer, 1);
    let held = Cell::new(Some(tracer));
    let child = || {
        if let Some(tracer) = held.take() {
            flood(&tracer, 1);
            flood(&tracer, 1);
        }
    };
    assert_eq!(first_stuck_child(1, child), None);
}

/// The reason of each warning of [`warn`], which makes its line long, so a few
/// of them fill a pipe.
fn padding() -> String {
    "y".repeat(300)
}

fn warn(tracer: &Tracer, warnings: usize) {
    let reason = padding();
    tracer.enter(|| {
        for _ in 0..warnings {
            trace!(level: Level::Warn, Trace::Tools, "tool.retry", reason = reason.as_str());
        }
    });
}

fn named_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("TROUPEKIT_LOG_DIR").unwrap())
}

/// Warns from one thread and then from several while nobody reads stderr. It
/// reports through a file, because a panic could not be written.
fn flood_stuck() {
    let tracer = logger("flood", LogLevel::Warn);
    warn(&tracer, WARNINGS);
    std::thread::scope(|scope| {
        for _ in 0..WARNERS {
            scope.spawn(|| warn(&tracer, WARNINGS / WARNERS));
        }
    });
    fs::write(named_dir().join("flood"), "done").unwrap();
}

/// Forks once the warnings of another thread have filled stderr.
#[cfg(unix)]
fn forked_while_stuck() {
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    std::thread::spawn(move || {
        let tracer = logger("flood", LogLevel::Warn);
        for _ in 0..WARNINGS {
            warn(&tracer, 1);
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    let mut seen = 0;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let now = sent.load(Ordering::Relaxed);
        if now == WARNINGS || (now == seen && now > 0) {
            break;
        }
        seen = now;
    }
    let stuck = first_stuck_child(1, || warn(&logger("own", LogLevel::Warn), 1));
    let verdict = if stuck.is_none() { "done" } else { "stuck" };
    fs::write(named_dir().join("fork"), verdict).unwrap();
    std::process::exit(0);
}

/// Ends with one error a second after stderr was read again. The wait for
/// stderr is whole again by then, so the line is not lost at the exit.
fn read_again() {
    let dir = named_dir();
    let tracer = logger("again", LogLevel::Warn);
    warn(&tracer, WARNINGS);
    fs::write(dir.join("stuck"), "").unwrap();
    wait_for(&dir.join("drained"));
    std::thread::sleep(Duration::from_millis(1200));
    tracer.enter(|| trace!(level: Level::Error, Trace::Tools, "tool.after"));
}

/// Warns and reports a parked spend while no descriptor is free, also none
/// for the log file.
#[cfg(unix)]
fn no_descriptor() {
    let tracer = logger("starved", LogLevel::Info);
    let held: Vec<fs::File> = std::iter::from_fn(|| fs::File::open("/dev/null").ok()).collect();
    assert!(!held.is_empty());
    warn(&tracer, 5);
    tracer.enter(|| {
        trace!(level: Level::Error, Trace::Laws, "law.check", law = "route_spend_recorded");
    });
}

/// Fills stderr, then warns now and then while it is read slowly, and reports
/// how long those warnings took in all. Each counts for 50 ms at most, the
/// longest wait for stderr, so a slow log file cannot add to the sum.
fn slow_reader() {
    let dir = named_dir();
    let tracer = logger("slow", LogLevel::Warn);
    warn(&tracer, WARNINGS);
    fs::write(dir.join("full"), "").unwrap();
    wait_for(&dir.join("reading"));
    let mut waited = Duration::ZERO;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(60));
        let started = Instant::now();
        warn(&tracer, 1);
        waited += started.elapsed().min(Duration::from_millis(50));
    }
    fs::write(dir.join("waited"), waited.as_millis().to_string()).unwrap();
}

/// Fills stderr, which nobody reads, then causes the warning about a wrong
/// `TROUPEKIT_LOG`, and waits for the caller to have read it.
fn late_notice() {
    let dir = named_dir();
    let tracer = logger("late", LogLevel::Warn);
    warn(&tracer, WARNINGS);
    assert_eq!(LogLevel::from_env(), None);
    fs::write(dir.join("stuck"), "").unwrap();
    wait_for(&dir.join("end"));
}

/// Fills a stderr that does not block, and logs an error once it was read.
#[cfg(unix)]
fn read_late() {
    let dir = named_dir();
    let tracer = logger("late", LogLevel::Warn);
    warn(&tracer, WARNINGS);
    fs::write(dir.join("stuck"), "").unwrap();
    wait_for(&dir.join("drained"));
    tracer.enter(|| trace!(level: Level::Error, Trace::Tools, "tool.after"));
    wait_for(&dir.join("end"));
}

/// The lines of `pipe`, read on a thread until it ends.
fn lines_of(pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (send, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            if send.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    lines
}

/// Whether `line` is a whole line of [`warn`], whose reason is `padding`.
fn is_warning(line: &str, padding: &str) -> bool {
    line.contains(" warn tool.retry: ") && line.ends_with(padding)
}

/// The warnings shown on stderr and those its notices count.
fn accounted(lines: &[String]) -> usize {
    let padding = padding();
    let shown = lines.iter().filter(|l| is_warning(l, &padding));
    let left_out: usize = lines
        .iter()
        .filter_map(|l| l.strip_prefix("troupekit: lines left out of stderr: "))
        .map(|count| count.parse::<usize>().unwrap())
        .sum();
    shown.count() + left_out
}

/// Adds lines to `seen` until `done` says so or none comes for `quiet`.
/// Returns whether `done` said so.
fn read_until(
    lines: &mpsc::Receiver<String>,
    seen: &mut Vec<String>,
    quiet: Duration,
    done: impl Fn(&[String]) -> bool,
) -> bool {
    while !done(seen) {
        match lines.recv_timeout(quiet) {
            Ok(line) => seen.push(line),
            Err(_) => return false,
        }
    }
    true
}

/// Causes the warning about a long wrong `TROUPEKIT_LOG`, then warns with a
/// long reason.
fn long_lines() {
    assert_eq!(LogLevel::from_env(), None);
    let tracer = logger("long", LogLevel::Warn);
    let reason = "é".repeat(600);
    tracer.enter(|| {
        trace!(level: Level::Warn, Trace::Tools, "tool.retry", reason = reason.as_str());
    });
}

/// Waits for `child`, and kills it when it has not ended within `limit`.
fn finish(mut child: Child, limit: Duration) -> Output {
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > limit {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the child did not end within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

/// A child whose stderr is a pipe, which the caller reads or leaves to fill.
fn piped(case: &str, dir: &Path) -> Child {
    command(case, dir).stdout(Stdio::null()).spawn().unwrap()
}

fn warning_records(dir: &Path) -> usize {
    log_text(dir).matches("\"name\":\"tool.retry\"").count()
}

#[test]
fn warnings_return_when_nobody_reads_stderr() {
    let dir = scratch_dir("log-stderr-full");
    let output = finish(piped("flood-stuck", &dir), CHILD_LIMIT);
    let stderr = stderr_of(output);
    assert_eq!(fs::read_to_string(dir.join("flood")).unwrap(), "done");
    let sent = WARNINGS + WARNERS * (WARNINGS / WARNERS);
    assert_eq!(warning_records(&dir), sent);
    let shown = stderr.matches(" warn tool.retry: ").count();
    assert!(shown < sent, "stderr never filled");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_error_logged_right_before_the_exit_reaches_stderr() {
    let dir = scratch_dir("log-stderr-exit");
    for run in 0..100 {
        let output = finish(piped("log-and-exit", &dir), Duration::from_secs(30));
        let stderr = stderr_of(output);
        assert!(
            stderr.contains(" error tool.lost\n"),
            "run {run}: {stderr:?}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_child_forked_while_stderr_is_stuck_logs_and_ends() {
    let dir = scratch_dir("log-stderr-fork");
    stderr_of(finish(piped("fork-stuck", &dir), CHILD_LIMIT));
    assert_eq!(fs::read_to_string(dir.join("fork")).unwrap(), "done");
    let files = records(&dir);
    assert_eq!(files.len(), 2);
    let own = ["header troupekit-log", "header own", "event", "footer"];
    assert_eq!(files[1], own);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stderr_read_again_gets_later_lines_and_the_number_left_out() {
    let dir = scratch_dir("log-stderr-again");
    let mut child = piped("read-again", &dir);
    let started = Instant::now();
    while !dir.join("stuck").exists() {
        if started.elapsed() > CHILD_LIMIT {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the warnings did not return");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let lines = lines_of(child.stderr.take().unwrap());
    let mut seen = Vec::new();
    let quiet = Duration::from_secs(20);
    let all = read_until(&lines, &mut seen, quiet, |seen| accounted(seen) >= WARNINGS);
    fs::write(dir.join("drained"), "").unwrap();
    assert!(all, "{} warnings accounted for", accounted(&seen));
    read_until(&lines, &mut seen, quiet, |_| false);
    assert!(finish(child, quiet).status.success());
    let after = seen.iter().filter(|l| l.ends_with(" error tool.after"));
    assert_eq!((accounted(&seen), after.count()), (WARNINGS, 1));
    assert_eq!(warning_records(&dir), WARNINGS);
    assert!(log_text(&dir).contains("tool.after"));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn warnings_reach_stderr_when_no_descriptor_is_free() {
    let dir = scratch_dir("log-stderr-no-descriptor");
    let output = command_with_few_descriptors("no-descriptor", &dir).output();
    let stderr = stderr_of(output.unwrap());
    assert_eq!(stderr.matches(" warn tool.retry: ").count(), 5, "{stderr}");
    assert_eq!(stderr.matches(" error law.check\n").count(), 1, "{stderr}");
    assert_eq!(
        stderr.matches("log file unavailable").count(),
        1,
        "{stderr}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn warnings_behind_a_slow_reader_do_not_add_up_their_waits() {
    let dir = scratch_dir("log-stderr-slow");
    let mut child = piped("slow-reader", &dir);
    let mut pipe = child.stderr.take().unwrap();
    let (waited, full, reading) = (dir.join("waited"), dir.join("full"), dir.join("reading"));
    let reader = std::thread::spawn(move || {
        wait_for(&full);
        fs::write(reading, "").unwrap();
        let mut bytes = [0; 512];
        while !waited.exists() && pipe.read(&mut bytes).unwrap() > 0 {
            std::thread::sleep(Duration::from_millis(30));
        }
        std::io::copy(&mut pipe, &mut std::io::sink()).unwrap();
    });
    assert!(finish(child, Duration::from_secs(90)).status.success());
    reader.join().unwrap();
    let waited = fs::read_to_string(dir.join("waited")).unwrap();
    let waited: u64 = waited.parse().unwrap();
    assert!(waited < 1500, "40 warnings took {waited} ms");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_one_time_notice_is_kept_while_stderr_is_stuck() {
    let dir = scratch_dir("log-stderr-notice");
    let mut command = command("late-notice", &dir);
    let mut child = command
        .env("TROUPEKIT_LOG", "loud")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&dir.join("stuck"));
    let lines = lines_of(child.stderr.take().unwrap());
    let mut seen = Vec::new();
    read_until(&lines, &mut seen, Duration::from_secs(5), |seen| {
        accounted(seen) >= WARNINGS
            && seen
                .iter()
                .any(|l| l.starts_with("troupekit: TROUPEKIT_LOG is `loud`"))
    });
    fs::write(dir.join("end"), "").unwrap();
    assert!(finish(child, Duration::from_secs(20)).status.success());
    let notices = seen
        .iter()
        .filter(|l| l.contains("TROUPEKIT_LOG is"))
        .count();
    assert_eq!((notices, accounted(&seen)), (1, WARNINGS));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_stderr_that_does_not_block_has_every_refused_line_counted() {
    let dir = scratch_dir("log-stderr-nonblocking");
    let (ours, theirs) = UnixStream::pair().unwrap();
    theirs.set_nonblocking(true).unwrap();
    let mut command = command("read-late", &dir);
    command.stdout(Stdio::null()).stderr(OwnedFd::from(theirs));
    let child = command.spawn().unwrap();
    drop(command);
    wait_for(&dir.join("stuck"));
    let lines = lines_of(ours);
    let mut seen = Vec::new();
    read_until(&lines, &mut seen, Duration::from_secs(1), |_| false);
    fs::write(dir.join("drained"), "").unwrap();
    read_until(&lines, &mut seen, Duration::from_secs(5), |seen| {
        accounted(seen) >= WARNINGS && seen.iter().any(|l| l.ends_with(" error tool.after"))
    });
    fs::write(dir.join("end"), "").unwrap();
    assert!(finish(child, Duration::from_secs(20)).status.success());
    assert_eq!(accounted(&seen), WARNINGS);
    let joined = seen.iter().find(|l| l.matches(" tool.").count() > 1);
    assert_eq!(joined, None);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_long_line_of_a_record_is_cut_and_a_notice_is_not() {
    let dir = scratch_dir("log-stderr-long");
    let word = "x".repeat(600);
    let mut command = command("long-lines", &dir);
    let stderr = stderr_of(command.env("TROUPEKIT_LOG", &word).output().unwrap());
    let notice = stderr
        .lines()
        .find(|l| l.contains("TROUPEKIT_LOG"))
        .unwrap();
    assert!(notice.contains(&word), "{notice}");
    assert!(
        notice.ends_with("; ignored, and the log stays on unless the code turns it off"),
        "{notice}"
    );
    let line = stderr
        .lines()
        .find(|l| l.contains(" warn tool.retry: "))
        .unwrap();
    let bytes = line.len() + 1;
    assert!((511..=512).contains(&bytes), "{bytes} bytes");
    assert!(line.ends_with("é..."), "{line}");
    assert!(log_text(&dir).contains(&"é".repeat(600)));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    match case.as_str() {
        #[cfg(unix)]
        "no-descriptor" => no_descriptor(),
        "slow-reader" => slow_reader(),
        "late-notice" => late_notice(),
        #[cfg(unix)]
        "read-late" => read_late(),
        "long-lines" => long_lines(),
        "one" => {
            let tracer = logger("demo", LogLevel::Info);
            tracer.enter(|| {
                let _span = trace_span!(Trace::Tools, "tool.call", tool = "search");
                trace!(Trace::Tools, "tool.result", ok = true);
            });
        }
        "peer" => {
            let dir = PathBuf::from(std::env::var_os("TROUPEKIT_LOG_DIR").unwrap());
            let peer = std::env::var(PEER).unwrap();
            let tracer = logger(&peer, LogLevel::Info);
            flood(&tracer, 1);
            fs::write(dir.join(format!("ready-{peer}")), "").unwrap();
            wait_for(&dir.join("ready-a"));
            wait_for(&dir.join("ready-b"));
            flood(&tracer, 2000);
        }
        "threads" => {
            std::thread::scope(|scope| {
                for name in ["left", "right"] {
                    scope.spawn(move || flood(&logger(name, LogLevel::Info), 2000));
                }
            });
        }
        "big" => {
            let tracer = logger("big", LogLevel::Info);
            let text = "x".repeat(15 * 1024);
            tracer.enter(|| {
                for _ in 0..1200 {
                    trace!(Trace::Tools, "tool.result", text = text.as_str());
                }
            });
        }
        "hold" => {
            let dir = PathBuf::from(std::env::var_os("TROUPEKIT_LOG_DIR").unwrap());
            let tracer = logger("holder", LogLevel::Info);
            flood(&tracer, 1);
            while !log_text(&dir).contains("\"t\":\"event\"") {
                std::thread::sleep(Duration::from_millis(5));
            }
            fs::write(dir.join("held"), "").unwrap();
            wait_for(&dir.join("release"));
        }
        "alarms" => {
            let tracer = logger("alarms", LogLevel::Info);
            tracer.enter(|| {
                trace!(Trace::Tools, "tool.result", ok = true);
                trace!(level: Level::Warn, Trace::Tools, "tool.retry",
                    reason = "busy\nforged line\u{1b}[31m"
                );
                trace!(level: Level::Error, Trace::Tools, "tool.lost");
                let mut span = trace_span!(Trace::Models, "model.call");
                span.fail(format!("refused key {SECRET}"));
            });
        }
        "secret" => {
            let tracer = logger(&format!("run {SECRET}"), LogLevel::Debug);
            tracer.enter(|| {
                trace!(level: Level::Warn, Trace::Tools, "tool.retry", reason = SECRET);
                let mut span = trace_span!(Trace::Models, "model.call", key = SECRET);
                span.record("note", format!("used {SECRET}"));
                span.fail(format!("refused {SECRET}"));
            });
        }
        "prompt" => {
            let dir = PathBuf::from(std::env::var_os("TROUPEKIT_LOG_DIR").unwrap());
            let trace_file = dir.join("trace-file.txt");
            let sink = Arc::new(JsonlSink::create(&trace_file).unwrap());
            let tracer = Tracer::builder()
                .name("prompt")
                .scrub(SECRET)
                .content(true)
                .sink(sink)
                .log(LogLevel::Debug)
                .build()
                .unwrap();
            tracer.enter(|| {
                let mut span = trace_span!(Trace::Models, "model.call", ask = content(PROMPT));
                trace!(level: Level::Warn, Trace::Models, "model.retry",
                    error = content(PROMPT)
                );
                span.record("reply", content(PROMPT));
            });
            drop(tracer);
            let kept = fs::read_to_string(trace_file).unwrap();
            assert_eq!(kept.matches(PROMPT).count(), 3, "{kept}");
        }
        "quiet" => {
            let tracer = logger("quiet", LogLevel::Warn);
            tracer.enter(|| {
                trace!(Trace::Tools, "tool.result", ok = true);
                let _fine = trace_span!(Trace::Tools, "tool.fine");
                let mut span = trace_span!(Trace::Models, "model.call", model = "small");
                span.fail("model call failed");
            });
        }
        "off" => {
            let tracer = logger("off", LogLevel::Off);
            assert_eq!(tracer.categories(), TraceSet::none());
            tracer.enter(|| trace!(level: Level::Error, Trace::Tools, "tool.lost"));
        }
        "idle" => drop(logger("idle", LogLevel::Info)),
        "nested" => {
            let sink = Arc::new(MemorySink::default());
            let outer = logger("outer", LogLevel::Info);
            let inner = Tracer::builder()
                .name("inner")
                .sink(sink.clone())
                .build()
                .unwrap();
            outer.enter(|| inner.enter(|| trace!(Trace::Tools, "tool.result")));
            assert!(sink.lines().iter().any(|l| l.contains("tool.result")));
        }
        "env" => {
            assert_eq!(LogLevel::from_env(), None);
            assert_eq!(LogLevel::from_env(), None);
        }
        "env-off" => assert_eq!(LogLevel::from_env(), Some(LogLevel::Off)),
        "alone" | "beside" | "within" => selected(&case),
        "contents" => contents(),
        "scopes" => scopes(),
        "switched" => switched(),
        "lost" => lost_to_the_log(),
        "race" => race(),
        "short-traces" => short_traces(),
        "crowd" => crowd(),
        #[cfg(unix)]
        "forked-queued" => forked_queued(),
        "slow" => slow_sink(),
        "learned" => learned(),
        "learned-name" => learned_name(),
        "overflow" => overflowed(),
        "overflow-sink" => overflowed_without_a_log(),
        "replay" => replays(),
        #[cfg(unix)]
        "forked-free" => forked_free(),
        #[cfg(unix)]
        "forked-other" => forked_other(),
        #[cfg(unix)]
        "forked-step" => forked_step(),
        "flood-stuck" => flood_stuck(),
        "log-and-exit" => {
            let tracer = logger("exit", LogLevel::Info);
            tracer.enter(|| trace!(level: Level::Error, Trace::Tools, "tool.lost"));
            std::process::exit(0);
        }
        #[cfg(unix)]
        "fork-stuck" => forked_while_stuck(),
        "read-again" => read_again(),
        "in-turn" => shared_sink(false),
        "at-once" => shared_sink(true),
        other => panic!("unknown case {other}"),
    }
}

#[test]
fn a_program_leaves_one_private_log_the_viewer_opens() {
    let base = scratch_dir("log-one");
    let dir = base.join("logs");
    assert_eq!(run("one", &dir), "");
    let files = log_files(&dir);
    assert_eq!(files.len(), 1);
    let text = log_text(&dir);
    assert!(text.starts_with(
        "{\"v\":1,\"t\":\"header\",\"trace\":\"0000000000000000\",\"name\":\"troupekit-log\","
    ));
    assert_eq!(fs::read_to_string(dir.join(".gitignore")).unwrap(), "*\n");
    let tree = read_jsonl(text.as_bytes(), ViewLimits::default()).unwrap();
    assert_eq!((tree.bad_lines(), tree.sessions()), (0, 1));
    assert_eq!(tree.name(), Some("demo"));
    assert_eq!(tree.nodes().len(), 2);
    assert!(tree.footer_counts().is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&files[0]), mode(&dir)), (0o600, 0o700));
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn the_default_folder_is_logs_in_the_working_folder() {
    let base = scratch_dir("log-default");
    let output = command("one", &base)
        .env_remove("TROUPEKIT_LOG_DIR")
        .current_dir(&base)
        .output()
        .unwrap();
    stderr_of(output);
    assert_eq!(log_files(&base.join("logs")).len(), 1);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_folder_the_log_did_not_make_gets_no_gitignore() {
    let dir = scratch_dir("log-existing");
    run("one", &dir);
    assert_eq!(log_files(&dir).len(), 1);
    assert!(!dir.join(".gitignore").exists());
    fs::remove_dir_all(dir).unwrap();
}

/// Each record of each log file, oldest file first, as its kind and, for a
/// header, its name.
#[cfg(unix)]
fn records(dir: &Path) -> Vec<Vec<String>> {
    let record = |line: &str| match field(line, "t") {
        "header" => format!("header {}", field(line, "name")),
        kind => kind.to_owned(),
    };
    log_files(dir)
        .iter()
        .map(|path| {
            fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(record)
                .collect()
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn a_forked_child_that_only_frees_a_run_starts_no_file() {
    let dir = scratch_dir("log-forked-free");
    run("forked-free", &dir);
    let parent = ["header troupekit-log", "header freed", "event", "footer"];
    assert_eq!(records(&dir), [parent]);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_forked_child_writes_no_footer_of_a_run_its_file_lacks() {
    let dir = scratch_dir("log-forked-other");
    run("forked-other", &dir);
    let parent = [
        "header troupekit-log",
        "header inherited",
        "event",
        "footer",
    ];
    let child = ["header troupekit-log", "header own", "event", "footer"];
    assert_eq!(records(&dir), [parent, child]);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_run_stepped_in_a_forked_child_is_headed_in_both_files() {
    let dir = scratch_dir("log-forked-step");
    run("forked-step", &dir);
    let top = ["header troupekit-log", "header stepped", "event"];
    let parent = [&top[..], &["footer"]].concat();
    let child = [&top[..], &["event", "footer"]].concat();
    assert_eq!(records(&dir), [parent, child]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn two_processes_at_once_keep_their_own_files() {
    let dir = scratch_dir("log-processes");
    let children: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|peer| command("peer", &dir).env(PEER, peer).spawn().unwrap())
        .collect();
    for child in children {
        stderr_of(child.wait_with_output().unwrap());
    }
    let files = log_files(&dir);
    assert_eq!(files.len(), 2);
    for path in files {
        let text = fs::read(path).unwrap();
        let tree = read_jsonl(text.as_slice(), ViewLimits::default()).unwrap();
        assert_eq!((tree.bad_lines(), tree.nodes().len()), (0, 2001));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn two_threads_at_once_share_one_file_without_torn_lines() {
    let dir = scratch_dir("log-threads");
    run("threads", &dir);
    assert_eq!(log_files(&dir).len(), 1);
    let text = log_text(&dir);
    let tree = read_jsonl(text.as_bytes(), ViewLimits::default()).unwrap();
    assert_eq!((tree.bad_lines(), tree.nodes().len()), (0, 4000));
    assert_eq!(tree.sessions(), 2);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_crowd_that_ends_right_away_loses_nothing_and_keeps_each_threads_order() {
    let dir = scratch_dir("log-crowd");
    run("crowd", &dir);
    let text = log_text(&dir);
    let mut lines = text
        .lines()
        .filter(|line| !line.contains("\"name\":\"troupekit-log\""));
    assert!(lines.next().unwrap().contains("\"t\":\"header\""));
    let footer = lines.next_back().unwrap();
    assert_eq!(
        (field(footer, "t"), field(footer, "dropped")),
        ("footer", "0")
    );
    let mut next = [0; CROWD];
    for line in lines {
        let thread: usize = field(line, "thread").parse().unwrap();
        assert_eq!(field(line, "n"), next[thread].to_string(), "{line}");
        next[thread] += 1;
    }
    assert_eq!(next, [CROWD_EACH; CROWD]);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_child_forked_behind_queued_records_writes_none_of_them() {
    let dir = scratch_dir("log-forked-queued");
    run("forked-queued", &dir);
    let files = records(&dir);
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].len(), QUEUED + 3);
    let own = ["header troupekit-log", "header own", "event", "footer"];
    assert_eq!(files[1], own);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_file_rolls_at_sixteen_mebibytes() {
    let dir = scratch_dir("log-big");
    run("big", &dir);
    let files = log_files(&dir);
    assert_eq!(files.len(), 2);
    for path in files {
        assert!(fs::metadata(&path).unwrap().len() <= 16 * 1024 * 1024);
        let text = fs::read(path).unwrap();
        assert!(text.starts_with(b"{\"v\":1,\"t\":\"header\",\"trace\":\"0000000000000000\""));
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_folder_limit_spares_a_file_another_process_writes() {
    let dir = scratch_dir("log-limit");
    let holder = command("hold", &dir).spawn().unwrap();
    wait_for(&dir.join("held"));
    let held = log_files(&dir).remove(0);
    let header = fs::read(&held).unwrap();
    let header = &header[..=header.iter().position(|&b| b == b'\n').unwrap()];
    let newer: Vec<PathBuf> = (0..9)
        .map(|n| {
            let path = dir.join(format!("troupekit-99990101T000000.000000Z-1-{n}.jsonl"));
            fs::write(&path, header).unwrap();
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(16 * 1024 * 1024).unwrap();
            path
        })
        .collect();
    run("one", &dir);
    assert!(held.exists(), "a live file was deleted");
    let left = newer.iter().filter(|path| path.exists()).count();
    assert_eq!(left, 6, "112 MiB stays, so the new file fits under 128 MiB");
    assert!(!newer[0].exists() && newer[8].exists());
    fs::write(dir.join("release"), "").unwrap();
    stderr_of(holder.wait_with_output().unwrap());
    let extra = dir.join("troupekit-99990101T000000.000000Z-2-0.jsonl");
    fs::write(&extra, header).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&extra).unwrap();
    file.set_len(16 * 1024 * 1024).unwrap();
    drop(file);
    run("one", &dir);
    assert!(!held.exists(), "a finished file is the oldest");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_folder_keeps_two_hundred_of_the_logs_own_files() {
    let dir = scratch_dir("log-count");
    let holder = command("hold", &dir).spawn().unwrap();
    wait_for(&dir.join("held"));
    let held = log_files(&dir).remove(0);
    let header = fs::read(&held).unwrap();
    let header = &header[..=header.iter().position(|&b| b == b'\n').unwrap()];
    let named = |stamp: u32| dir.join(format!("troupekit-99990101T000000.{stamp:06}Z-1-0.jsonl"));
    let newer: Vec<PathBuf> = (0..250).map(named).collect();
    for path in &newer {
        fs::write(path, header).unwrap();
    }
    let foreign = [
        (dir.join("notes.txt"), header),
        (dir.join("troupekit-mine.jsonl"), header),
        (named(900_000), b"{\"v\":1,\"t\":\"header\"}\n".as_slice()),
        (named(900_001), b"".as_slice()),
        (named(900_002), &header[..20]),
    ];
    for (path, text) in &foreign {
        fs::write(path, text).unwrap();
    }
    run("one", &dir);
    assert!(held.exists(), "a live file was deleted");
    for (path, text) in &foreign {
        assert_eq!(&fs::read(path).unwrap(), text, "{path:?}");
    }
    let own = log_files(&dir)
        .into_iter()
        .filter(|path| foreign.iter().all(|(other, _)| other != path))
        .count();
    assert_eq!(own, 200);
    assert!(
        !newer[51].exists() && newer[52].exists(),
        "the oldest go first"
    );
    fs::write(dir.join("release"), "").unwrap();
    stderr_of(holder.wait_with_output().unwrap());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn warnings_and_errors_are_one_escaped_line_each_on_stderr() {
    let dir = scratch_dir("log-alarms");
    let stderr = run("alarms", &dir);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 3, "{stderr}");
    assert!(lines[0].ends_with("Z warn tool.retry: busy\\x0aforged line\\x1b[31m"));
    assert!(lines[1].ends_with("Z error tool.lost"));
    assert!(lines[2].ends_with("Z error model.call: refused key [redacted]"));
    assert_eq!(&lines[0][4..5], "-");
    assert_eq!(&lines[0][10..11], "T");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_planted_secret_reaches_neither_the_log_nor_stderr() {
    let dir = scratch_dir("log-secret");
    let stderr = run("secret", &dir);
    let text = log_text(&dir);
    assert!(text.contains("[redacted]") && stderr.contains("[redacted]"));
    assert!(!text.contains(SECRET), "{text}");
    assert!(!stderr.contains(SECRET), "{stderr}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_secret_of_an_inner_tracer_stays_out_of_the_outer_records() {
    let dir = scratch_dir("log-learned");
    let stderr = run("learned", &dir);
    let text = log_text(&dir);
    assert!(!text.contains("SECRET-B"), "{text}");
    assert!(!stderr.contains("SECRET-B"), "{stderr}");
    assert!(text.contains("\"err\":\"refused [redacted] by the peer\""));
    assert!(text.contains("\"reason\":\"kept [redacted]\""));
    assert!(stderr.contains("error tool.call: refused [redacted] by the peer"));
    assert!(stderr.contains("warn drop.[redacted]: kept [redacted]"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_log_header_written_late_removes_a_learned_secret_from_the_name() {
    let dir = scratch_dir("log-learned-name");
    run("learned-name", &dir);
    let text = log_text(&dir);
    assert!(text.contains("\"name\":\"run [redacted]\""), "{text}");
    assert!(!text.contains("SECRET-C"), "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn more_learned_secrets_than_fit_warn_once_and_stay_out_of_the_inner_scope() {
    let dir = scratch_dir("log-overflow");
    let stderr = run("overflow", &dir);
    let warnings: Vec<&str> = stderr.lines().collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(
        warnings[0].contains("warn trace.secrets_full: "),
        "{stderr}"
    );
    let text = log_text(&dir);
    let logged = text.matches("\"name\":\"trace.secrets_full\"").count();
    assert_eq!(logged, 1, "{text}");
    assert_eq!(
        text.matches("\"key\":\"[redacted]\"").count(),
        132,
        "{text}"
    );
    assert!(!text.contains("GROUP") && !stderr.contains("GROUP"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_full_list_warns_a_scope_without_a_log_only_in_its_sink() {
    let dir = scratch_dir("log-overflow-sink");
    let stderr = run("overflow-sink", &dir);
    assert_eq!(stderr, "");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_prompt_kept_by_the_trace_file_stays_out_of_the_log() {
    let dir = scratch_dir("log-prompt");
    let stderr = run("prompt", &dir);
    let text = log_text(&dir);
    assert!(!text.contains("planted"), "{text}");
    assert!(!stderr.contains("planted"), "{stderr}");
    assert!(text.contains("\"content\":false"));
    assert!(text.contains("\"ask\":{\"bytes\":31}"), "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failed_span_below_the_level_still_shows_in_the_viewer() {
    let dir = scratch_dir("log-quiet");
    let stderr = run("quiet", &dir);
    assert!(stderr.contains("error model.call: model call failed"));
    let text = log_text(&dir);
    let tree = read_jsonl(text.as_bytes(), ViewLimits::default()).unwrap();
    assert_eq!((tree.bad_lines(), tree.unmatched_ends()), (0, 0));
    assert_eq!(tree.nodes().len(), 1, "{text}");
    let node = &tree.nodes()[0];
    assert_eq!((node.name(), node.level()), ("model.call", Level::Error));
    assert!(node.field("model").is_some());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn off_and_a_tracer_with_no_points_make_nothing() {
    let base = scratch_dir("log-off");
    for case in ["off", "idle"] {
        let dir = base.join(case);
        assert_eq!(run(case, &dir), "");
        assert!(!dir.exists(), "{case} made the folder");
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_nested_tracer_keeps_its_own_sink_inside_a_log_only_one() {
    let dir = scratch_dir("log-nested");
    run("nested", &dir);
    assert!(log_text(&dir).contains("tool.result"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_unusable_folder_is_said_once_and_fails_nothing() {
    let base = scratch_dir("log-unusable");
    let file = base.join("file");
    fs::write(&file, "mine").unwrap();
    let stderr = run("alarms", &file);
    assert_eq!(
        stderr.matches("log file unavailable").count(),
        1,
        "{stderr}"
    );
    assert_eq!(stderr.lines().count(), 4, "{stderr}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
    fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn a_read_only_folder_is_said_once_and_fails_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch_dir("log-readonly");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let stderr = run("alarms", &dir);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        stderr.matches("log file unavailable").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("error tool.lost"));
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_level_parses_and_a_wrong_value_warns_once() {
    for (text, level) in [
        ("off", LogLevel::Off),
        ("error", LogLevel::Error),
        ("warn", LogLevel::Warn),
        ("info", LogLevel::Info),
        ("debug", LogLevel::Debug),
        (" OFF ", LogLevel::Off),
    ] {
        assert_eq!(text.parse::<LogLevel>().unwrap(), level);
    }
    assert!("loud".parse::<LogLevel>().is_err());
    assert_eq!(LogLevel::default(), LogLevel::Info);
    let dir = scratch_dir("log-env");
    let stderr = stderr_of(
        command("env", &dir)
            .env("TROUPEKIT_LOG", "lo\nud")
            .output()
            .unwrap(),
    );
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.contains("TROUPEKIT_LOG") && stderr.contains("lo\\x0aud"));
    let off = command("env-off", &dir)
        .env("TROUPEKIT_LOG", "off")
        .output();
    assert_eq!(stderr_of(off.unwrap()), "");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_variable_takes_other_words_for_off() {
    let dir = scratch_dir("log-env-off");
    for word in ["0", "false", "no", "none", " FALSE ", "No", "\tNone\n"] {
        let off = command("env-off", &dir).env("TROUPEKIT_LOG", word).output();
        assert_eq!(stderr_of(off.unwrap()), "", "{word:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn threads_that_start_a_trace_together_log_its_header_first() {
    let dir = scratch_dir("log-race");
    run("race", &dir);
    let text = log_text(&dir);
    let mut headed = HashMap::new();
    for line in text.lines() {
        let trace = field(line, "trace");
        if line.contains("\"name\":\"troupekit-log\"") {
            continue;
        }
        let header = line.contains("\"t\":\"header\"");
        let seen = headed.insert(trace.to_owned(), ()).is_some();
        assert_eq!(header, !seen, "{line}");
    }
    assert_eq!(headed.len(), RACED);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn short_traces_in_a_row_are_all_on_disk_when_the_process_ends() {
    let dir = scratch_dir("log-short-traces");
    run("short-traces", &dir);
    let text = log_text(&dir);
    assert_eq!(text.matches("\"t\":\"footer\"").count(), SHORT_TRACES);
    assert_eq!(
        text.matches("\"name\":\"tool.result\"").count(),
        SHORT_TRACES
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn both_outputs_give_an_event_the_same_time() {
    let dir = scratch_dir("log-time");
    run("slow", &dir);
    let sunk = fs::read_to_string(dir.join("sink-line")).unwrap();
    let text = log_text(&dir);
    let logged = text
        .lines()
        .find(|l| l.contains("\"t\":\"event\""))
        .unwrap();
    assert_eq!(field(&sunk, "ts_us"), field(logged, "ts_us"));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_replayed_start_counts_its_lost_fields_once() {
    let dir = scratch_dir("log-replay");
    run("replay", &dir);
    let text = log_text(&dir);
    let footers: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("\"t\":\"footer\""))
        .collect();
    assert_eq!(footers.len(), 2, "{text}");
    for footer in footers {
        let counts = (field(footer, "dropped"), field(footer, "truncated"));
        assert_eq!(counts, ("8", "1"), "{footer}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_file_whose_header_fails_is_removed() {
    let dir = scratch_dir("log-full");
    let child = command("alarms", &dir);
    let mut limited = Command::new("sh");
    limited
        .args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\" \"$@\""])
        .arg(child.get_program())
        .args(child.get_args())
        .env(CASE, "alarms")
        .env("TROUPEKIT_LOG_DIR", &dir)
        .env_remove("TROUPEKIT_LOG");
    let stderr = stderr_of(limited.output().unwrap());
    assert_eq!(
        stderr.matches("log file unavailable").count(),
        1,
        "{stderr}"
    );
    assert_eq!(log_files(&dir), Vec::<PathBuf>::new());
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn fill(dir: &Path) -> Vec<PathBuf> {
    for n in 0..210 {
        let name = format!("troupekit-20000101T000000.{n:06}Z-1-0.jsonl");
        let header = "{\"v\":1,\"t\":\"header\",\"trace\":\"0000000000000000\",\
                      \"name\":\"troupekit-log\",}\n";
        fs::write(dir.join(name), header).unwrap();
    }
    log_files(dir)
}

#[cfg(unix)]
fn run_in(case: &str, base: &Path) -> String {
    let output = command(case, base)
        .env_remove("TROUPEKIT_LOG_DIR")
        .current_dir(base)
        .output();
    stderr_of(output.unwrap())
}

#[cfg(unix)]
fn assert_refused(base: &Path, folder: &Path) {
    let before = fill(folder);
    let stderr = run_in("alarms", base);
    assert_eq!(
        stderr.matches("log file unavailable").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("TROUPEKIT_LOG_DIR"), "{stderr}");
    assert_eq!(log_files(folder), before);
    assert_eq!(fs::read_dir(folder).unwrap().count(), before.len());
}

#[cfg(unix)]
#[test]
fn a_default_folder_anyone_can_write_is_refused() {
    let base = scratch_dir("log-open");
    let dir = base.join("logs");
    fs::create_dir(&dir).unwrap();
    chmod(&dir, 0o777);
    assert_refused(&base, &dir);
    fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlinked_default_folder_is_refused() {
    let base = scratch_dir("log-linked");
    let target = base.join("elsewhere");
    fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, base.join("logs")).unwrap();
    assert_refused(&base, &target);
    fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn a_group_writable_default_folder_and_a_named_open_one_are_used() {
    let base = scratch_dir("log-group");
    let dir = base.join("logs");
    fs::create_dir(&dir).unwrap();
    chmod(&dir, 0o775);
    assert_eq!(run_in("one", &base), "");
    assert_eq!(log_files(&dir).len(), 1);
    chmod(&dir, 0o777);
    let link = base.join("named");
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    assert_eq!(run("one", &link), "");
    assert_eq!(log_files(&dir).len(), 2);
    fs::remove_dir_all(base).unwrap();
}

/// The records with trace ids and times removed, and span ids numbered in
/// the order they first appear.
fn comparable(lines: &str) -> Vec<serde_json::Value> {
    let mut ids = HashMap::from([(0, 0)]);
    lines
        .lines()
        .map(|line| {
            let mut record: serde_json::Value = serde_json::from_str(line).unwrap();
            let fields = record.as_object_mut().unwrap();
            for key in ["trace", "ts_us", "dur_us", "started_us"] {
                fields.remove(key);
            }
            for key in ["span", "parent"] {
                if let Some(id) = fields.get(key).map(|id| id.as_u64().unwrap()) {
                    let next = ids.len();
                    fields.insert(key.to_owned(), (*ids.entry(id).or_insert(next)).into());
                }
            }
            record
        })
        .collect()
}

#[test]
fn a_trace_file_is_the_same_with_the_log_on_off_or_around_it() {
    let base = scratch_dir("log-deciding");
    let runs = ["alone", "beside", "within"].map(|placement| {
        let dir = base.join(placement);
        run(placement, &dir);
        let sunk = fs::read_to_string(dir.join("sink.txt")).unwrap();
        (placement, dir, sunk)
    });
    let alone = comparable(&runs[0].2);
    for (placement, dir, sunk) in &runs {
        assert_eq!(comparable(sunk), alone, "{placement}");
        let tree = read_jsonl(sunk.as_bytes(), ViewLimits::default()).unwrap();
        assert_eq!((tree.bad_lines(), tree.unmatched_ends()), (0, 0));
        assert!(!sunk.contains("tool."), "{placement}: {sunk}");
        let ids = fs::read_to_string(dir.join("ids")).unwrap();
        let (sink_id, log_id) = ids.split_once(' ').unwrap();
        for line in sunk.lines() {
            assert_eq!(field(line, "trace"), sink_id, "{placement}: {line}");
        }
        assert_eq!(sink_id != log_id, *placement == "within", "{placement}");
        if *placement == "alone" {
            continue;
        }
        let log = log_text(dir);
        for line in log.lines() {
            if !line.contains("\"name\":\"troupekit-log\"") {
                assert_eq!(field(line, "trace"), log_id, "{placement}: {line}");
            }
        }
        for name in [
            "agent.run",
            "agent.note",
            "agent.under_tool",
            "agent.sub",
            "agent.deep",
            "agent.step",
            "agent.debug",
            "agent.late",
            "tool.call",
            "tool.note",
            "tool.debug",
            "tool.root",
            "model.call",
            "law.check",
        ] {
            let wanted = format!("\"name\":\"{name}\"");
            assert!(log.contains(&wanted), "{placement}: no {name}");
        }
    }
    let started: Vec<(&str, &str)> = alone
        .iter()
        .filter(|r| r["t"] == "start" || r["t"] == "event")
        .map(|r| {
            let parent = alone
                .iter()
                .find(|p| p["t"] == "start" && p["span"] == r["parent"]);
            let parent = parent.map_or("", |p| p["name"].as_str().unwrap());
            assert!(r["parent"] == 0 || !parent.is_empty(), "{r}");
            (r["name"].as_str().unwrap(), parent)
        })
        .collect();
    assert_eq!(
        started,
        [
            ("agent.run", ""),
            ("agent.note", "agent.run"),
            ("agent.under_tool", "agent.run"),
            ("agent.sub", "agent.run"),
            ("agent.deep", "agent.sub"),
            ("agent.step", "agent.run"),
            ("agent.debug", "agent.run"),
            ("agent.late", ""),
        ]
    );
    let footer = alone.last().unwrap();
    assert_eq!(
        (&footer["dropped"], &footer["truncated"]),
        (&10.into(), &2.into())
    );
    assert_eq!(alone[0]["categories"], serde_json::json!(["agents"]));
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn content_follows_the_tracer_that_owns_the_sink() {
    let dir = scratch_dir("log-contents");
    run("contents", &dir);
    let text = log_text(&dir);
    assert!(!text.contains("planted"), "{text}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_log_only_scope_neither_widens_nor_limits_a_sink() {
    let dir = scratch_dir("log-scopes");
    run("scopes", &dir);
    let text = log_text(&dir);
    let headers: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("\"name\":\"trace\"") && l.contains("\"t\":\"header\""))
        .collect();
    assert!(!headers.is_empty(), "{text}");
    for header in headers {
        assert!(
            header.contains("\"laws\",") && header.contains("\"tools\""),
            "{header}"
        );
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_log_switches_every_category_on_and_off_again() {
    let base = scratch_dir("log-switched");
    let dir = base.join("logs");
    run("switched", &dir);
    assert!(!dir.exists());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn what_only_the_log_lost_is_not_in_the_sinks_footer() {
    let dir = scratch_dir("log-lost");
    run("lost", &dir);
    let sunk = fs::read_to_string(dir.join("sink.txt")).unwrap();
    let footer = sunk.lines().last().unwrap();
    let counts = (field(footer, "dropped"), field(footer, "truncated"));
    assert_eq!(counts, ("0", "0"), "{footer}");
    let text = log_text(&dir);
    let footer = text.lines().last().unwrap();
    let counts = (field(footer, "dropped"), field(footer, "truncated"));
    assert_eq!(counts, ("1", "1"), "{footer}");
    fs::remove_dir_all(dir).unwrap();
}

/// Every node of the trace file the case `case` wrote, as its name and its
/// parent's name, after checking that the viewer took every line.
fn named_parents(case: &str) -> Vec<(String, String)> {
    let dir = scratch_dir(&format!("log-{case}"));
    run(case, &dir);
    let sunk = fs::read_to_string(dir.join("sink.txt")).unwrap();
    let tree = read_jsonl(sunk.as_bytes(), ViewLimits::default()).unwrap();
    assert_eq!(
        (tree.bad_lines(), tree.unmatched_ends(), tree.open_spans()),
        (0, 0, 0),
        "{sunk}"
    );
    let name = |index: &usize| tree.node(*index).name().to_owned();
    let mut found: Vec<(String, String)> = tree
        .roots()
        .iter()
        .map(|root| (name(root), String::new()))
        .collect();
    for parent in tree.nodes() {
        let children = parent.children().iter();
        found.extend(children.map(|child| (name(child), parent.name().to_owned())));
    }
    found.sort();
    fs::remove_dir_all(dir).unwrap();
    found
}

const BOTH_GRAPHS: [(&str, &str); 6] = [
    ("left.note", "left.step"),
    ("left.run", ""),
    ("left.step", "left.run"),
    ("right.note", "right.step"),
    ("right.run", ""),
    ("right.step", "right.run"),
];

#[test]
fn one_sink_in_two_logging_graphs_in_turn_repeats_no_span_id() {
    let found = named_parents("in-turn");
    let found: Vec<(&str, &str)> = found.iter().map(|(n, p)| (&**n, &**p)).collect();
    assert_eq!(found, BOTH_GRAPHS);
}

#[test]
fn one_sink_in_two_logging_graphs_at_once_repeats_no_span_id() {
    let found = named_parents("at-once");
    let found: Vec<(&str, &str)> = found.iter().map(|(n, p)| (&**n, &**p)).collect();
    assert_eq!(found, BOTH_GRAPHS);
}
