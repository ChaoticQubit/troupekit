//! The queue of one process log: callers put lines in, and one thread writes
//! them, so no caller waits on the disk longer than a fixed budget, unless no
//! thread can be started.

use super::stderr::say_once;
use super::waits::Waits;
use crate::level::Level;
use crate::sink::locked;
use std::cell::LazyCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The most bytes of lines that wait for the writer. A line that alone holds
/// more is taken by an empty queue.
const QUEUED_BYTES_MAX: usize = 8 * 1024 * 1024;

/// The longest a footer waits to be written.
const FOOTER_WAIT: Duration = Duration::from_secs(1);

/// How long no footer waits after the wait of one ran out.
const STALLED_REST: Duration = Duration::from_secs(10);

/// What the writer's thread runs.
type Body = Box<dyn FnOnce() + Send>;

/// The lines of one log on their way to it. Its lock is never held during disk
/// work, except while no thread can be started.
pub(super) struct Queue {
    state: Mutex<State>,
    /// Signalled when a line waits.
    queued: Condvar,
    /// Signalled when the writer took lines, wrote them or stopped.
    moved: Condvar,
    /// Starts the writer's thread and says whether it did.
    start: fn(Body) -> bool,
}

#[derive(Default)]
struct State {
    /// Whole lines, each with its newline.
    lines: String,
    /// Units ever queued, which numbers each one.
    taken: u64,
    /// The number of the last unit the writer is done with.
    done: u64,
    /// Whether the thread was started.
    running: bool,
    /// Whether what is queued and what comes later is thrown away.
    dead: bool,
    /// What warnings, and other records but errors that find the queue full,
    /// have waited.
    urgent: Waits<50, 1000>,
    /// What errors have waited, which no other record can use up.
    errors: Waits<50, 1000>,
    /// When the wait of a footer last ran out.
    stalled: Option<Instant>,
}

/// The waits a record takes its own from.
type Budget = fn(&mut State) -> &mut Waits<50, 1000>;

/// How long a caller stays for its line to be written.
#[derive(Clone, Copy)]
enum Patience {
    /// Not at all.
    None,
    /// As a warning or an error does, within its budget.
    Alarm(Budget),
    /// As a footer does.
    Footer,
}

/// Marks the queue dead when the writer's thread ends, also by a panic.
struct Abandon<'a>(&'a Queue);

impl Drop for Abandon<'_> {
    fn drop(&mut self) {
        let mut state = locked(&self.0.state);
        state.dead = true;
        state.lines = String::new();
        drop(state);
        self.0.moved.notify_all();
    }
}

fn spawn(body: Body) -> bool {
    let thread = thread::Builder::new().name("troupekit-log".to_owned());
    thread.spawn(body).is_ok()
}

impl Queue {
    /// An empty queue. A `dead` one takes nothing, for a log with no folder.
    pub(super) fn new(dead: bool) -> Queue {
        Queue {
            state: Mutex::new(State {
                dead,
                ..State::default()
            }),
            queued: Condvar::new(),
            moved: Condvar::new(),
            start: spawn,
        }
    }

    /// Queues `line`, after `header()` as one unit with it when `headed` does
    /// not hold `generation`. `out` writes whole lines and returns the message
    /// to show when the log stops. A warning or an error waits for the write
    /// within the budget of its level. Returns `false` when the queue had no
    /// room and the line is dropped.
    pub(super) fn record<Out>(
        &'static self,
        (generation, headed): (u32, &AtomicU32),
        header: impl FnOnce() -> String,
        line: &str,
        level: Level,
        out: Out,
    ) -> bool
    where
        Out: Fn(&str) -> Option<String> + Copy + Send + 'static,
    {
        let header = LazyCell::new(header);
        let budget: Budget = if level == Level::Error {
            |s| &mut s.errors
        } else {
            |s| &mut s.urgent
        };
        let mut state = locked(&self.state);
        let mut waited = false;
        let first = loop {
            if state.dead {
                return true;
            }
            let first = headed.load(Ordering::Relaxed) != generation;
            let head_bytes = if first { header.len() + 1 } else { 0 };
            let bytes = head_bytes + line.len() + 1;
            if state.lines.is_empty() || state.lines.len() + bytes <= QUEUED_BYTES_MAX {
                break first;
            }
            if waited {
                return false;
            }
            state = self.wait(state, budget, |s| s.lines.is_empty() || s.dead);
            waited = true;
        };
        if first {
            headed.store(generation, Ordering::Relaxed);
            push_line(&mut state.lines, &header);
        }
        push_line(&mut state.lines, line);
        let patience = if level >= Level::Warn {
            Patience::Alarm(budget)
        } else {
            Patience::None
        };
        self.send(state, patience, out);
        true
    }

    /// Queues the closing `line` of a trace that has its header here, whatever
    /// the queue already holds, and waits until it is written, for at most
    /// 1 s. After a wait that ran out, no footer waits for 10 s.
    pub(super) fn close<Out>(&'static self, line: &str, out: Out)
    where
        Out: Fn(&str) -> Option<String> + Copy + Send + 'static,
    {
        let mut state = locked(&self.state);
        if state.dead {
            return;
        }
        push_line(&mut state.lines, line);
        self.send(state, Patience::Footer, out);
    }

    /// Hands the lines just queued to the writer, and starts it first when it
    /// does not run. Without a thread the caller writes them itself under the
    /// queue's lock, which keeps their order: it, and every caller behind it,
    /// then waits as long as the disk takes, with no budget.
    fn send<Out>(&'static self, mut state: MutexGuard<'_, State>, patience: Patience, out: Out)
    where
        Out: Fn(&str) -> Option<String> + Copy + Send + 'static,
    {
        if !state.running {
            state.running = (self.start)(Box::new(move || self.run(out)));
        }
        if !state.running {
            let failure = out(&std::mem::take(&mut state.lines));
            drop(state);
            if let Some(failure) = failure {
                say_once(&failure);
            }
            return;
        }
        state.taken += 1;
        let number = state.taken;
        self.queued.notify_one();
        let written = move |s: &State| s.done >= number || s.dead;
        match patience {
            Patience::None => {}
            Patience::Alarm(budget) => drop(self.wait(state, budget, written)),
            Patience::Footer => self.wait_footer(state, written),
        }
    }

    /// Waits for `done` as long as `waits` allows.
    fn wait<'a, const LIMIT_MS: u64, const WINDOW_MS: u64>(
        &self,
        mut state: MutexGuard<'a, State>,
        waits: fn(&mut State) -> &mut Waits<LIMIT_MS, WINDOW_MS>,
        done: impl Fn(&State) -> bool,
    ) -> MutexGuard<'a, State> {
        if done(&state) {
            return state;
        }
        let started = Instant::now();
        let Some(left) = waits(&mut state).take(started) else {
            return state;
        };
        let (mut state, _) = self
            .moved
            .wait_timeout_while(state, left, |state| !done(state))
            .unwrap_or_else(PoisonError::into_inner);
        waits(&mut state).give_back(Instant::now(), started.elapsed());
        state
    }

    /// Waits for `done` as a footer does. Any number of callers may wait
    /// at once, and only a wait that runs out stops later ones.
    fn wait_footer(&self, state: MutexGuard<'_, State>, done: impl Fn(&State) -> bool) {
        let rested = |at: Instant| at.elapsed() >= STALLED_REST;
        if done(&state) || !state.stalled.is_none_or(rested) {
            return;
        }
        let (mut state, timeout) = self
            .moved
            .wait_timeout_while(state, FOOTER_WAIT, |state| !done(state))
            .unwrap_or_else(PoisonError::into_inner);
        if timeout.timed_out() {
            state.stalled = Some(Instant::now());
        }
    }

    /// Writes all that is queued, again and again, until `out` says the log
    /// stopped.
    fn run(&self, out: impl Fn(&str) -> Option<String>) {
        let _abandon = Abandon(self);
        loop {
            let mut state = self
                .queued
                .wait_while(locked(&self.state), |state| state.lines.is_empty())
                .unwrap_or_else(PoisonError::into_inner);
            let lines = std::mem::take(&mut state.lines);
            let upto = state.taken;
            drop(state);
            self.moved.notify_all();
            if let Some(failure) = out(&lines) {
                say_once(&failure);
                return;
            }
            let mut state = locked(&self.state);
            state.done = upto;
            drop(state);
            self.moved.notify_all();
        }
    }
}

fn push_line(lines: &mut String, line: &str) {
    lines.push_str(line);
    lines.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    /// An output that takes nothing while it is shut.
    #[derive(Default)]
    struct Gate {
        shut: Mutex<bool>,
        opened: Condvar,
        kept: Mutex<String>,
        /// How long each write takes.
        takes: Duration,
    }

    impl Gate {
        fn shut() -> &'static Gate {
            let gate: &'static Gate = Box::leak(Box::default());
            *locked(&gate.shut) = true;
            gate
        }

        fn slow(takes: Duration) -> &'static Gate {
            Box::leak(Box::new(Gate {
                takes,
                ..Gate::default()
            }))
        }

        fn take(&self, lines: &str) -> Option<String> {
            thread::sleep(self.takes);
            drop(
                self.opened
                    .wait_while(locked(&self.shut), |shut| *shut)
                    .unwrap_or_else(PoisonError::into_inner),
            );
            locked(&self.kept).push_str(lines);
            None
        }

        fn open(&self) {
            *locked(&self.shut) = false;
            self.opened.notify_all();
        }

        fn kept(&self) -> String {
            locked(&self.kept).clone()
        }
    }

    fn queue() -> &'static Queue {
        Box::leak(Box::new(Queue::new(false)))
    }

    fn headed() -> &'static AtomicU32 {
        Box::leak(Box::default())
    }

    fn put(
        own: &'static Queue,
        gate: &'static Gate,
        headed: &AtomicU32,
        line: &str,
        urgent: bool,
    ) -> bool {
        let level = if urgent { Level::Warn } else { Level::Info };
        log_at(own, gate, headed, line, level)
    }

    fn log_at(
        own: &'static Queue,
        gate: &'static Gate,
        headed: &AtomicU32,
        line: &str,
        level: Level,
    ) -> bool {
        let out = move |lines: &str| gate.take(lines);
        own.record((1, headed), || "head".to_owned(), line, level, out)
    }

    fn close(own: &'static Queue, gate: &'static Gate, line: &str) {
        own.close(line, move |lines: &str| gate.take(lines));
    }

    /// Runs `f` on a thread of its own and fails when it is still not back.
    fn ends<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (send, done) = mpsc::channel();
        thread::spawn(move || send.send(f()));
        done.recv_timeout(Duration::from_secs(30))
            .expect("the caller still waits")
    }

    fn wait_until(done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(30), "not done");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn timed(f: impl FnOnce()) -> Duration {
        let started = Instant::now();
        f();
        started.elapsed()
    }

    #[test]
    fn info_records_return_while_the_output_stalls_for_good() {
        let (own, gate) = (queue(), Gate::shut());
        let taken = ends(move || {
            let headed = AtomicU32::new(0);
            timed(|| {
                for _ in 0..1000 {
                    assert!(put(own, gate, &headed, "line", false));
                }
            })
        });
        assert!(taken < Duration::from_secs(5), "{taken:?}");
    }

    #[test]
    fn warnings_together_stay_under_the_budget_on_a_stalled_output() {
        let (own, gate) = (queue(), Gate::shut());
        let taken = ends(move || {
            let headed = AtomicU32::new(0);
            timed(|| {
                for _ in 0..100 {
                    assert!(put(own, gate, &headed, "warning", true));
                }
            })
        });
        assert!(taken < Duration::from_millis(1000), "{taken:?}");
    }

    #[test]
    fn a_warning_is_written_when_its_call_returns() {
        let written = (0..5).any(|_| {
            let (own, gate) = (queue(), Gate::shut());
            gate.open();
            put(own, gate, headed(), "warning", true);
            gate.kept() == "head\nwarning\n"
        });
        assert!(written);
    }

    #[test]
    fn an_error_is_written_at_its_return_after_a_burst_of_warnings() {
        let gate = Gate::slow(Duration::from_millis(2));
        let kept = ends(move || {
            let (own, headed) = (queue(), AtomicU32::new(0));
            for _ in 0..100 {
                put(own, gate, &headed, "warning", true);
            }
            log_at(own, gate, &headed, "error", Level::Error);
            gate.kept()
        });
        assert!(kept.ends_with("error\n"), "{} bytes kept", kept.len());
    }

    #[test]
    fn an_error_waits_for_room_after_others_spent_their_waits() {
        let kept = (0..5).any(|_| {
            let (own, gate) = (queue(), Gate::shut());
            ends(move || {
                let (line, headed) = ("x".repeat(1024 * 1024), AtomicU32::new(0));
                while put(own, gate, &headed, &line, false) {}
                let opener = thread::spawn(|| {
                    thread::sleep(Duration::from_millis(10));
                    gate.open();
                });
                let kept = log_at(own, gate, &headed, &line, Level::Error);
                opener.join().unwrap();
                kept
            })
        });
        assert!(kept, "the error was dropped");
    }

    #[test]
    fn a_full_queue_drops_and_the_next_record_brings_the_header_again() {
        let (own, gate) = (queue(), Gate::shut());
        let dropped = ends(move || {
            let line = "x".repeat(1024 * 1024);
            let (first, late) = (AtomicU32::new(0), headed());
            let dropped = (0..40).filter(|_| !put(own, gate, &first, &line, false));
            let dropped = dropped.count();
            assert!(!put(own, gate, late, &line, false));
            assert_eq!(late.load(Ordering::Relaxed), 0, "not headed");
            gate.open();
            wait_until(|| locked(&own.state).lines.is_empty());
            assert!(put(own, gate, late, "after", true));
            wait_until(|| gate.kept().ends_with("head\nafter\n"));
            dropped
        });
        assert!((20..40).contains(&dropped), "{dropped} dropped");
    }

    #[test]
    fn threads_of_one_trace_queue_its_header_once_and_first() {
        for _ in 0..200 {
            let (own, gate) = (queue(), Gate::shut());
            let headed = headed();
            thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| put(own, gate, headed, "line", false));
                }
            });
            gate.open();
            wait_until(|| gate.kept().len() == "head\n".len() + 4 * "line\n".len());
            assert_eq!(gate.kept(), "head\nline\nline\nline\nline\n");
        }
    }

    #[test]
    fn a_footer_is_written_at_its_return_while_another_trace_stays_open() {
        let gate = Gate::slow(Duration::from_millis(20));
        let kept = ends(move || {
            let own = queue();
            let (parked, ending) = (AtomicU32::new(0), AtomicU32::new(0));
            put(own, gate, &parked, "parked", false);
            put(own, gate, &ending, "line", false);
            close(own, gate, "end");
            gate.kept()
        });
        assert_eq!(kept, "head\nparked\nhead\nline\nend\n");
    }

    #[test]
    fn footers_at_once_on_a_stalled_output_wait_one_second_together() {
        let (own, gate) = (queue(), Gate::shut());
        let (together, later) = ends(move || {
            let heads: Vec<AtomicU32> = (0..16).map(|_| AtomicU32::new(0)).collect();
            for headed in &heads {
                put(own, gate, headed, "line", false);
            }
            let together = timed(|| {
                thread::scope(|scope| {
                    for _ in &heads {
                        scope.spawn(|| close(own, gate, "end"));
                    }
                });
            });
            put(own, gate, headed(), "line", false);
            (together, timed(|| close(own, gate, "end")))
        });
        assert!(together >= Duration::from_millis(900), "{together:?}");
        assert!(together < Duration::from_millis(2000), "{together:?}");
        assert!(later < Duration::from_millis(500), "{later:?}");
    }

    #[test]
    fn three_footers_on_a_stalled_output_wait_one_second_together() {
        let (own, gate) = (queue(), Gate::shut());
        let (three, rested) = ends(move || {
            let trace = || {
                let headed = AtomicU32::new(0);
                put(own, gate, &headed, "line", false);
                close(own, gate, "end");
            };
            let three = timed(|| (0..3).for_each(|_| trace()));
            let rested = Instant::now().checked_sub(Duration::from_secs(11));
            locked(&own.state).stalled = rested;
            (three, timed(trace))
        });
        assert!(three >= Duration::from_millis(900), "{three:?}");
        assert!(three < Duration::from_millis(2000), "{three:?}");
        assert!(rested >= Duration::from_millis(900), "{rested:?}");
    }

    #[test]
    fn a_footer_waits_while_another_one_still_waits() {
        let (own, gate) = (queue(), Gate::shut());
        let second = ends(move || {
            put(own, gate, headed(), "a", false);
            let first = thread::spawn(move || close(own, gate, "end a"));
            wait_until(|| locked(&own.state).taken == 2);
            put(own, gate, headed(), "b", false);
            let second = timed(|| close(own, gate, "end b"));
            first.join().unwrap();
            second
        });
        assert!(second >= Duration::from_millis(900), "{second:?}");
    }

    const SLOW_DISK: &str = "TROUPEKIT_TEST_QUEUE_SLOW_DISK";
    const SHORT_TRACES: usize = 300;

    /// Closes many traces one after another on an output that takes 5 ms for
    /// each write, then ends the process.
    fn close_short_traces(path: &'static Path) -> ! {
        let own = queue();
        let out = move |lines: &str| {
            thread::sleep(Duration::from_millis(5));
            let mut file = OpenOptions::new().append(true).create(true).open(path);
            file.as_mut().unwrap().write_all(lines.as_bytes()).unwrap();
            None
        };
        for _ in 0..SHORT_TRACES {
            own.record(
                (1, &AtomicU32::new(0)),
                || "head".to_owned(),
                "a",
                Level::Info,
                out,
            );
            own.close("end", out);
        }
        std::process::exit(0);
    }

    #[test]
    fn short_traces_in_a_row_lose_nothing_on_a_slow_disk() {
        if let Some(path) = std::env::var_os(SLOW_DISK) {
            close_short_traces(Box::leak(Box::new(PathBuf::from(path))));
        }
        let name = "short_traces_in_a_row_lose_nothing_on_a_slow_disk";
        let (_, module) = module_path!().split_once("::").unwrap();
        let file = format!("troupekit-queue-slow-{}", std::process::id());
        let path = std::env::temp_dir().join(file);
        let _ = std::fs::remove_file(&path);
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{name}")])
            .env(SLOW_DISK, &path)
            .status()
            .unwrap();
        assert!(status.success());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "head\na\nend\n".repeat(SHORT_TRACES));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn without_a_thread_the_caller_writes_and_the_start_is_tried_again() {
        static TRIES: AtomicUsize = AtomicUsize::new(0);
        fn refuse_twice(body: Body) -> bool {
            TRIES.fetch_add(1, Ordering::SeqCst) >= 2 && spawn(body)
        }
        let own: &'static Queue = Box::leak(Box::new(Queue {
            start: refuse_twice,
            ..Queue::new(false)
        }));
        let gate = Gate::shut();
        gate.open();
        let headed = headed();
        put(own, gate, headed, "one", false);
        assert_eq!(gate.kept(), "head\none\n");
        put(own, gate, headed, "two", false);
        assert_eq!(gate.kept(), "head\none\ntwo\n");
        put(own, gate, headed, "three", false);
        close(own, gate, "end");
        assert_eq!(gate.kept(), "head\none\ntwo\nthree\nend\n");
        assert_eq!(TRIES.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_stopped_log_throws_everything_away_without_waiting() {
        stops_after(queue(), |_| {
            Some("troupekit: a test stopped this log".into())
        });
    }

    #[test]
    fn a_writer_that_panics_leaves_no_caller_waiting() {
        stops_after(queue(), |_| panic!("the output broke"));
    }

    fn stops_after(own: &'static Queue, out: fn(&str) -> Option<String>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let taken = ends(move || {
            let headed = AtomicU32::new(0);
            let record = |level| own.record((1, &headed), String::new, "line", level, out);
            record(Level::Info);
            wait_until(|| locked(&own.state).dead);
            timed(|| {
                for _ in 0..100 {
                    assert!(record(Level::Warn));
                    count.fetch_add(1, Ordering::SeqCst);
                }
                own.close("end", out);
            })
        });
        assert!(taken < Duration::from_millis(500), "{taken:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 100);
        assert!(locked(&own.state).lines.is_empty());
    }

    #[test]
    fn a_dead_queue_takes_no_header() {
        let own: &'static Queue = Box::leak(Box::new(Queue::new(true)));
        let headed = headed();
        assert!(put(own, Gate::shut(), headed, "line", true));
        assert_eq!(headed.load(Ordering::Relaxed), 0);
    }
}
