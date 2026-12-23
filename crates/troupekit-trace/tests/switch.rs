use crate::support::{Collect, lock};
use std::sync::atomic::{AtomicU32, Ordering};
use troupekit_trace::{Trace, TraceSet, Tracer, enabled, live_categories, trace};
#[cfg(unix)]
use {
    std::sync::atomic::AtomicBool,
    std::time::{Duration, Instant},
    troupekit_trace::{TraceSink, current},
};

/// A sink that takes no lock, so a forked child can write to it.
#[cfg(unix)]
pub(crate) struct Null;

#[cfg(unix)]
impl TraceSink for Null {
    fn write(&self, line: &str) {
        std::hint::black_box(line.len());
    }
}

/// Runs `child` in each of `forks` forked processes while the other threads
/// go on. Returns the number of the first child that did not end cleanly
/// within two seconds, after killing it. It never panics, so the caller can
/// stop its threads before it asserts.
#[cfg(unix)]
#[allow(unsafe_code)]
pub(crate) fn first_stuck_child(forks: usize, child: impl Fn()) -> Option<usize> {
    const NO_HANG: i32 = 1;
    const SIGKILL: i32 = 9;
    // SAFETY: the POSIX signatures, where pid_t and int are 32 bits wide.
    unsafe extern "C" {
        fn fork() -> i32;
        fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
        fn kill(pid: i32, signal: i32) -> i32;
        fn _exit(code: i32) -> !;
    }
    for n in 0..forks {
        // SAFETY: the child runs only `child` and `_exit`.
        let pid = unsafe { fork() };
        if pid == 0 {
            child();
            // SAFETY: ends the child without running the parent's exit code.
            unsafe { _exit(0) };
        }
        if pid < 0 {
            return Some(n);
        }
        let (started, mut status) = (Instant::now(), 0);
        // SAFETY: `status` outlives the call and `pid` is our own child.
        while unsafe { waitpid(pid, &mut status, NO_HANG) } != pid {
            if started.elapsed() > Duration::from_secs(2) {
                // SAFETY: as above; the child is killed and then collected.
                unsafe {
                    kill(pid, SIGKILL);
                    waitpid(pid, &mut status, 0);
                }
                return Some(n);
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        if status != 0 {
            return Some(n);
        }
    }
    None
}

#[cfg(unix)]
#[test]
fn a_forked_child_never_waits_on_the_category_counts() {
    let _guard = lock();
    let base = tracer(TraceSet::all());
    let scope = base.enter(|| current().unwrap());
    let stop = AtomicBool::new(false);
    let count = || drop(scope.nest(TraceSet::all(), None));
    let stuck = std::thread::scope(|threads| {
        for _ in 0..32 {
            threads.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    count();
                }
            });
        }
        let stuck = first_stuck_child(200, count);
        stop.store(true, Ordering::Relaxed);
        stuck
    });
    assert_eq!(stuck, None, "a child waited for a thread it does not have");
}

fn bump(calls: &AtomicU32) -> u32 {
    calls.fetch_add(1, Ordering::SeqCst)
}

fn tracer(categories: TraceSet) -> Tracer {
    Tracer::builder()
        .categories(categories)
        .sink(Collect::new())
        .build()
        .unwrap()
}

#[test]
fn disabled_point_evaluates_no_field() {
    let _guard = lock();
    let calls = AtomicU32::new(0);
    assert_eq!(live_categories(), TraceSet::none());
    for t in Trace::ALL {
        assert!(!enabled(t), "{t} enabled with no tracer");
    }
    trace!(Trace::Laws, "law.check", n = bump(&calls));
    let other = tracer(TraceSet::none().with(Trace::Tools));
    other.enter(|| trace!(Trace::Laws, "law.check", n = bump(&calls)));
    trace!(Trace::Tools, "tool.call", n = bump(&calls));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn mask_is_union_of_live_tracers() {
    let _guard = lock();
    let tools = tracer(TraceSet::none().with(Trace::Tools));
    let laws = tracer(TraceSet::none().with(Trace::Laws));
    assert_eq!(
        live_categories(),
        TraceSet::none().with(Trace::Tools).with(Trace::Laws)
    );
    drop(tools);
    assert_eq!(live_categories(), TraceSet::none().with(Trace::Laws));
    drop(laws);
}

#[test]
fn dropping_last_tracer_clears_mask() {
    let _guard = lock();
    let first = tracer(TraceSet::all());
    let second = first.clone();
    drop(first);
    assert_eq!(live_categories(), TraceSet::all());
    drop(second);
    assert_eq!(live_categories(), TraceSet::none());
}

#[test]
fn a_category_stays_on_while_other_threads_release_it() {
    let _guard = lock();
    let held = TraceSet::none().with(Trace::Tools);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..2000 {
                    let own = tracer(held);
                    own.enter(|| assert!(enabled(Trace::Tools), "a live tracer was off"));
                }
            });
        }
    });
    assert_eq!(live_categories(), TraceSet::none());
}

#[test]
fn builder_without_sink_is_an_error() {
    let _guard = lock();
    assert!(Tracer::builder().build().is_err());
    assert_eq!(live_categories(), TraceSet::none());
}

#[test]
fn trace_names_round_trip() {
    let mut seen = std::collections::BTreeSet::new();
    for t in Trace::ALL {
        let name = t.as_str();
        assert!(
            name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
            "{name}"
        );
        assert!(seen.insert(name), "duplicate name {name}");
        assert_eq!(name.parse::<Trace>().unwrap(), t);
    }
    assert_eq!(seen.len(), 11);
    assert!("nope".parse::<Trace>().is_err());
    assert!("Tools".parse::<Trace>().is_err());
    let set = TraceSet::none().with(Trace::Routing).with(Trace::Agents);
    assert_eq!(TraceSet::from_bits(set.bits()), set);
    assert_eq!(set.iter().collect::<TraceSet>(), set);
    assert_eq!(TraceSet::from_bits(u32::MAX), TraceSet::all());
}

#[test]
fn spec_parses_toml_values() {
    use troupekit_trace::TraceSpec;
    assert_eq!(
        TraceSpec::parse_value(["all"]).unwrap().categories(),
        TraceSet::all()
    );
    assert_eq!(
        TraceSpec::parse_value(["true"]).unwrap().categories(),
        TraceSet::all()
    );
    assert_eq!(
        TraceSpec::parse_value(["false"]).unwrap().categories(),
        TraceSet::none()
    );
    let two = TraceSpec::parse_value(["tools", "laws"]).unwrap();
    assert_eq!(
        two.categories(),
        TraceSet::none().with(Trace::Tools).with(Trace::Laws)
    );
    assert!(!two.content());
    assert_eq!(two.file(), None);
    assert!(TraceSpec::parse_value(["tools", "bogus"]).is_err());
    assert!(TraceSpec::parse_value(vec!["tools"; 65]).is_err());
    let spec = TraceSpec::new(TraceSet::all())
        .with_content(true)
        .with_file("traces/a.jsonl");
    assert!(spec.content());
    assert_eq!(spec.file(), Some("traces/a.jsonl"));
}
