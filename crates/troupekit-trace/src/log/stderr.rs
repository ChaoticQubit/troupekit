//! The process log's lines on stderr, which never keep a caller waiting long.
//!
//! One thread per process writes them, through a duplicate of the descriptor,
//! so Rust's stderr lock is not held while a write waits for a reader. That
//! lock is taken only where the duplicate cannot serve: when the process has no
//! free descriptor, on a target that is neither Unix nor Windows, and on a
//! Windows console, which garbles UTF-8 written to the handle.

use super::process_id;
use crate::sink::locked;
use crate::value::cut_to;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The most that callers, all together, wait for stderr in any second.
const WAIT: Duration = Duration::from_millis(50);
/// How long a wait counts against [`WAIT`] after it ended.
const SECOND: Duration = Duration::from_secs(1);
/// Waits that end this close together are counted as one.
const SLOT: Duration = Duration::from_millis(100);
/// The most lines that wait for the writer. One more is dropped and counted.
const QUEUED_MAX: usize = 256;
/// How long a refused notice waits for another line before stderr gets it
/// again. Each such try that fails doubles the next wait, up to [`RETRY_MAX`].
const RETRY: Duration = SECOND;
/// The longest wait between two tries of a refused notice.
const RETRY_MAX: Duration = Duration::from_secs(4);
/// The queue's limit for a notice said once, which it therefore never drops.
const UNBOUNDED: usize = usize::MAX;
/// The most bytes of a record's line with its newline. A pipe takes that many
/// in one piece on every Unix.
const LINE_BYTES_MAX: usize = 512;
/// The chain of writers, one for each process.
static FIRST: OnceLock<Box<Writer>> = OnceLock::new();

/// The writer of one process. A forked child adds its own behind its parent's
/// and touches nothing else there, because a thread it does not have may hold
/// the lock.
struct Writer {
    process: u32,
    state: Mutex<State>,
    /// Signalled when a line waits.
    queued: Condvar,
    /// Signalled when a line is written.
    written: Condvar,
    next: OnceLock<Box<Writer>>,
}

#[derive(Default)]
struct State {
    lines: VecDeque<Line>,
    /// Lines ever handed over, dropped ones included.
    arrived: u64,
    /// Lines ever queued, which numbers each one.
    taken: u64,
    /// Queued lines the writer is done with.
    done: u64,
    /// Lines left out of stderr that no notice has counted yet.
    dropped: u64,
    /// `out` refused a notice when [`Self::arrived`] was this, so it waits for
    /// the next line.
    held_at: Option<u64>,
    /// Whether the thread was started.
    running: bool,
    waits: Waits,
}

/// A queued line.
struct Line {
    text: String,
    /// A notice said once, which stays first in line until `out` takes it.
    once: bool,
}

/// What callers have waited lately.
#[derive(Default)]
struct Waits {
    /// The waits of the last second summed by [`SLOT`], each with the time the
    /// first of them ended.
    slots: VecDeque<(Instant, Duration)>,
    /// Whether a caller waits now. It may take all that is left, so no other
    /// one waits meanwhile.
    waiting: bool,
}

impl Waits {
    /// How long one caller may wait from `now`, if at all. It hands the wait
    /// back with [`Self::give_back`].
    fn take(&mut self, now: Instant) -> Option<Duration> {
        while let Some(&(first, _)) = self.slots.front()
            && now.duration_since(first) >= SECOND + SLOT
        {
            self.slots.pop_front();
        }
        let spent = self.slots.iter().map(|&(_, waited)| waited).sum();
        let left = WAIT.saturating_sub(spent);
        if self.waiting || left.is_zero() {
            return None;
        }
        self.waiting = true;
        Some(left)
    }

    /// Counts the `waited` of a wait that ended at `now`.
    fn give_back(&mut self, now: Instant, waited: Duration) {
        assert!(self.waiting, "only a taken wait is given back");
        self.waiting = false;
        match self.slots.back_mut() {
            Some((first, sum)) if now.duration_since(*first) < SLOT => *sum += waited,
            _ => self.slots.push_back((now, waited)),
        }
    }
}

/// Writes `line` and a newline to stderr, cut to [`LINE_BYTES_MAX`] bytes. A
/// cut line ends in `...`. Returns when that is done or sooner: callers
/// together wait at most 50 ms in any second. A line not yet written by then is
/// written later, and is lost when the process ends first.
pub(super) fn say(line: &str) {
    assert!(!line.contains('\n'), "a line stays one line");
    writer(&FIRST, process_id()).hand_over(&cut(line), QUEUED_MAX);
}

fn cut(line: &str) -> Cow<'_, str> {
    if line.len() < LINE_BYTES_MAX {
        return Cow::Borrowed(line);
    }
    let kept = cut_to(line, LINE_BYTES_MAX - "...\n".len());
    Cow::Owned(format!("{kept}..."))
}

/// Like [`say`], for a notice that stands in no file: it is not cut, and the
/// queue's limit does not drop it, and a stderr that takes nothing of it gets
/// it again with the next line, or by itself at growing gaps. One taken in
/// part counts as left out, so it does not hold up the lines behind it. The
/// caller says each such notice once in a process, or once for each process's
/// log, which bounds how many can wait.
pub(super) fn say_once(line: &str) {
    assert!(!line.contains('\n'), "a line stays one line");
    writer(&FIRST, process_id()).hand_over(line, UNBOUNDED);
}

/// The writer of `process`, which is the last of the chain or a new one. It is
/// built before it is set, which keeps the cell half-set only for a moment. A
/// child forked in that moment can still wait on it for ever.
fn writer(first: &'static OnceLock<Box<Writer>>, process: u32) -> &'static Writer {
    let mut link = first;
    loop {
        let here = link.get().unwrap_or_else(|| {
            let built = Box::new(Writer {
                process,
                state: Mutex::default(),
                queued: Condvar::new(),
                written: Condvar::new(),
                next: OnceLock::new(),
            });
            let _ = link.set(built);
            link.get().expect("a writer was just set")
        });
        if here.process == process && here.next.get().is_none() {
            return here;
        }
        link = &here.next;
    }
}

impl Writer {
    /// Queues `line` and waits for it as long as [`Waits`] allows, or until
    /// `out` refuses a notice that it then stands behind. The line is dropped
    /// when `queued_max` lines wait or no thread can be started.
    fn hand_over(&'static self, line: &str, queued_max: usize) {
        let mut state = locked(&self.state);
        if !state.running {
            let thread = thread::Builder::new().name("troupekit-stderr".to_owned());
            state.running = thread.spawn(move || self.run(Stderr, RETRY)).is_ok();
        }
        state.arrived += 1;
        let arrival = state.arrived;
        if !state.running || state.lines.len() >= queued_max {
            state.dropped += 1;
            self.queued.notify_one();
            return;
        }
        state.lines.push_back(Line {
            text: line.to_owned(),
            once: queued_max == UNBOUNDED,
        });
        state.taken += 1;
        let number = state.taken;
        self.queued.notify_one();
        let started = Instant::now();
        let Some(left) = state.waits.take(started) else {
            return;
        };
        let (mut state, _) = self
            .written
            .wait_timeout_while(state, left, |state| {
                state.done < number && state.held_at.is_none_or(|at| at < arrival)
            })
            .unwrap_or_else(PoisonError::into_inner);
        state.waits.give_back(Instant::now(), started.elapsed());
    }

    /// Writes each queued line to `out`. Once none waits, it says how many
    /// were left out. A refused notice is tried again once another line was
    /// handed over, or after `retry`, which doubles while nothing else comes.
    fn run(&self, mut out: impl Write, retry: Duration) {
        let mut torn = false;
        let mut pause = retry;
        loop {
            let idle = |state: &mut State| {
                state.held_at == Some(state.arrived)
                    || (state.lines.is_empty() && state.dropped == 0)
            };
            let state = locked(&self.state);
            let mut state = if state.held_at.is_some() {
                let (state, waited) = self
                    .queued
                    .wait_timeout_while(state, pause, idle)
                    .unwrap_or_else(PoisonError::into_inner);
                pause = match waited.timed_out() {
                    true => (pause * 2).min(RETRY_MAX),
                    false => retry,
                };
                state
            } else {
                pause = retry;
                self.queued
                    .wait_while(state, idle)
                    .unwrap_or_else(PoisonError::into_inner)
            };
            let next = state.lines.pop_front();
            let counted = match next {
                Some(_) => 0,
                None => std::mem::take(&mut state.dropped),
            };
            let arrived = state.arrived;
            drop(state);
            let count;
            let text = match &next {
                Some(line) => line.text.as_str(),
                None => {
                    count = format!("troupekit: lines left out of stderr: {counted}");
                    count.as_str()
                }
            };
            let taken = put(&mut out, &mut torn, text);
            let again = match &next {
                Some(line) => line.once && taken == Taken::Nothing,
                None => taken != Taken::All,
            };
            let mut state = locked(&self.state);
            state.held_at = again.then_some(arrived);
            match next {
                Some(line) if again => state.lines.push_front(line),
                Some(_) => {
                    state.done += 1;
                    state.dropped += u64::from(taken != Taken::All);
                }
                None if again => state.dropped += counted,
                None => {}
            }
            assert!(state.done <= state.taken, "only queued lines are done");
            self.written.notify_all();
        }
    }
}

/// How much of a line stderr took.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taken {
    All,
    Part,
    Nothing,
}

/// Writes `line` and a newline to `out`, and returns how much of the line
/// `out` took. `torn` says that the last write ended inside a line, which a
/// newline of its own then closes. A line that lacks only its newline counts
/// as taken, because that newline closes it.
fn put(out: &mut impl Write, torn: &mut bool, line: &str) -> Taken {
    if *torn && out.write_all(b"\n").is_err() {
        return Taken::Nothing;
    }
    let bytes = format!("{line}\n").into_bytes();
    let mut taken = 0;
    while taken < bytes.len() {
        match out.write(&bytes[taken..]) {
            Ok(0) => break,
            Ok(count) => taken += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    *torn = taken > 0 && taken < bytes.len();
    match taken {
        _ if taken + 1 >= bytes.len() => Taken::All,
        0 => Taken::Nothing,
        _ => Taken::Part,
    }
}

/// The process's stderr: a duplicate of the descriptor for each write, or
/// Rust's handle and its lock where that cannot serve.
struct Stderr;

impl Write for Stderr {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let console = cfg!(windows) && io::stderr().is_terminal();
        if !console && let Ok(mut own) = duplicate() {
            return own.write(bytes);
        }
        io::stderr().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A handle of its own on stderr, which Rust's stderr lock does not guard.
#[cfg(unix)]
fn duplicate() -> io::Result<File> {
    use std::os::fd::AsFd;
    io::stderr().as_fd().try_clone_to_owned().map(File::from)
}

#[cfg(windows)]
fn duplicate() -> io::Result<File> {
    use std::os::windows::io::AsHandle;
    io::stderr()
        .as_handle()
        .try_clone_to_owned()
        .map(File::from)
}

#[cfg(not(any(unix, windows)))]
fn duplicate() -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    #[test]
    fn each_process_of_a_chain_gets_its_own_writer() {
        static CHAIN: OnceLock<Box<Writer>> = OnceLock::new();
        let parent = writer(&CHAIN, 1);
        assert!(std::ptr::eq(parent, writer(&CHAIN, 1)));
        let child = writer(&CHAIN, 2);
        assert!(!std::ptr::eq(parent, child));
        assert!(std::ptr::eq(child, writer(&CHAIN, 2)));
    }

    /// Takes what each step of `script` says, a number of bytes or a refusal,
    /// and everything once the script has ended.
    #[derive(Clone, Default)]
    struct Scripted {
        script: Arc<Mutex<VecDeque<Option<usize>>>>,
        refuses: bool,
        writes: Arc<AtomicUsize>,
        kept: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Scripted {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            let step = locked(&self.script).pop_front();
            let count = match step {
                Some(Some(count)) => count.min(bytes.len()),
                Some(None) => return Err(io::ErrorKind::WouldBlock.into()),
                None if self.refuses => return Err(io::ErrorKind::BrokenPipe.into()),
                None => bytes.len(),
            };
            locked(&self.kept).extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A writer of its own, whose thread writes to `out`.
    fn writing_to(out: impl Write + Send + 'static) -> &'static Writer {
        writing_again(out, Duration::from_secs(3600))
    }

    /// Like [`writing_to`], and tries a refused notice again after `retry`.
    fn writing_again(out: impl Write + Send + 'static, retry: Duration) -> &'static Writer {
        let chain: &'static OnceLock<Box<Writer>> = Box::leak(Box::default());
        let own = writer(chain, 1);
        locked(&own.state).running = true;
        thread::spawn(move || own.run(out, retry));
        own
    }

    /// Waits until `done`, which a loaded machine may reach late.
    fn wait_until(done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(30), "not done");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether the writer is done with `lines` lines and waits for another
    /// before it tries its notice again.
    fn holds_after(own: &Writer, lines: u64) -> bool {
        let state = locked(&own.state);
        state.done == lines && state.held_at.is_some()
    }

    fn kept(out: &Scripted) -> String {
        String::from_utf8(locked(&out.kept).clone()).unwrap()
    }

    #[test]
    fn a_stderr_that_is_gone_is_not_tried_again_and_again() {
        let out = Scripted {
            refuses: true,
            ..Scripted::default()
        };
        let own = writing_to(out.clone());
        own.hand_over("one", QUEUED_MAX);
        own.hand_over("two", QUEUED_MAX);
        wait_until(|| holds_after(own, 2));
        thread::sleep(Duration::from_millis(100));
        let writes = out.writes.load(Ordering::SeqCst);
        assert!(writes <= 4, "{writes} writes for two lines");
        assert_eq!(locked(&own.state).dropped, 2);
    }

    #[test]
    fn a_refused_line_and_a_refused_notice_are_counted_at_the_next_line() {
        let out = Scripted::default();
        locked(&out.script).extend([None, None]);
        let own = writing_to(out.clone());
        own.hand_over("one", QUEUED_MAX);
        wait_until(|| holds_after(own, 1));
        assert_eq!(out.writes.load(Ordering::SeqCst), 2);
        own.hand_over("two", QUEUED_MAX);
        let all = "two\ntroupekit: lines left out of stderr: 1\n";
        wait_until(|| kept(&out) == all);
    }

    #[test]
    fn a_refused_notice_comes_out_before_the_next_line() {
        let out = Scripted::default();
        locked(&out.script).push_back(None);
        let own = writing_to(out.clone());
        own.hand_over("notice", usize::MAX);
        wait_until(|| out.writes.load(Ordering::SeqCst) == 1);
        own.hand_over("two", QUEUED_MAX);
        wait_until(|| kept(&out) == "notice\ntwo\n");
    }

    #[test]
    fn a_notice_taken_in_part_is_counted_and_not_tried_again() {
        let out = Scripted::default();
        locked(&out.script).extend([Some(3), None]);
        let own = writing_to(out.clone());
        own.hand_over("notice", usize::MAX);
        wait_until(|| out.writes.load(Ordering::SeqCst) >= 2);
        own.hand_over("two", QUEUED_MAX);
        wait_until(|| kept(&out).contains("\ntwo\n"));
        assert!(!kept(&out).contains("notice"), "{}", kept(&out));
        let count = "\ntroupekit: lines left out of stderr: 1\n";
        wait_until(|| kept(&out).contains(count));
    }

    #[test]
    fn a_refused_notice_and_the_lines_behind_it_come_out_without_another_line() {
        let out = Scripted::default();
        locked(&out.script).extend([None; 4]);
        let own = writing_again(out.clone(), Duration::from_millis(20));
        own.hand_over("notice", usize::MAX);
        own.hand_over("two", QUEUED_MAX);
        wait_until(|| kept(&out) == "notice\ntwo\n");
    }

    #[test]
    fn a_stderr_that_refuses_a_notice_is_tried_at_growing_gaps() {
        let out = Scripted {
            refuses: true,
            ..Scripted::default()
        };
        let own = writing_again(out.clone(), Duration::from_millis(20));
        own.hand_over("notice", usize::MAX);
        thread::sleep(Duration::from_millis(1200));
        let writes = out.writes.load(Ordering::SeqCst);
        assert!((3..=7).contains(&writes), "{writes} writes in 1.2 s");
    }

    #[test]
    fn a_refused_notice_is_tried_again_when_the_queue_drops_a_line() {
        let out = Scripted::default();
        locked(&out.script).push_back(None);
        let own = writing_to(out.clone());
        own.hand_over("notice", usize::MAX);
        wait_until(|| out.writes.load(Ordering::SeqCst) == 1);
        own.hand_over("left out", 0);
        let all = "notice\ntroupekit: lines left out of stderr: 1\n";
        wait_until(|| kept(&out) == all);
    }

    #[test]
    fn a_refused_notice_is_tried_once_for_each_later_line() {
        let out = Scripted {
            refuses: true,
            ..Scripted::default()
        };
        let own = writing_to(out.clone());
        own.hand_over("notice", usize::MAX);
        wait_until(|| out.writes.load(Ordering::SeqCst) == 1);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(out.writes.load(Ordering::SeqCst), 1);
        own.hand_over("two", QUEUED_MAX);
        wait_until(|| out.writes.load(Ordering::SeqCst) == 2);
        thread::sleep(Duration::from_millis(100));
        assert_eq!(out.writes.load(Ordering::SeqCst), 2);
        let state = locked(&own.state);
        assert_eq!((state.lines.len(), state.done, state.dropped), (2, 0, 0));
    }

    #[test]
    fn nobody_waits_for_a_notice_that_stderr_has_refused() {
        let quickest = (0..5)
            .map(|_| {
                let own = writing_to(Scripted {
                    refuses: true,
                    ..Scripted::default()
                });
                let started = Instant::now();
                own.hand_over("notice", usize::MAX);
                started.elapsed()
            })
            .min();
        assert!(quickest < Some(WAIT / 2), "{quickest:?}");
    }

    #[test]
    fn a_line_cut_by_a_failed_write_is_closed_before_the_next() {
        let out = Scripted::default();
        locked(&out.script).extend([Some(2), None]);
        let own = writing_to(out.clone());
        own.hand_over("first", QUEUED_MAX);
        let all = "fi\ntroupekit: lines left out of stderr: 1\n";
        wait_until(|| kept(&out) == all);
    }

    #[test]
    fn a_line_that_lacks_only_its_newline_is_taken() {
        let out = Scripted::default();
        locked(&out.script).extend([Some(5), None]);
        let mut out = out;
        let mut torn = false;
        assert_eq!(put(&mut out, &mut torn, "first"), Taken::All);
        assert!(torn);
        assert_eq!(put(&mut out, &mut torn, "next"), Taken::All);
        assert_eq!(*locked(&out.kept), b"first\nnext\n");
    }

    /// Takes `takes` for each line and counts those it got.
    #[derive(Clone)]
    struct Slow {
        takes: Duration,
        lines: Arc<AtomicUsize>,
    }

    impl Write for Slow {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            thread::sleep(self.takes);
            self.lines.fetch_add(1, Ordering::SeqCst);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Hands 50 lines over, one after another, to a writer that takes `takes`
    /// for each, and checks that the waits together stay far below one for
    /// each line and that every line arrives.
    fn one_after_another(takes: Duration) {
        let out = Slow {
            takes,
            lines: Arc::default(),
        };
        let own = writing_to(out.clone());
        let (mut sum, mut longest) = (Duration::ZERO, Duration::ZERO);
        for _ in 0..50 {
            let started = Instant::now();
            own.hand_over("line", QUEUED_MAX);
            let waited = started.elapsed();
            sum += waited;
            longest = longest.max(waited);
        }
        let bound = Duration::from_millis(500);
        assert!(sum < bound, "sum {sum:?}, longest {longest:?}");
        wait_until(|| out.lines.load(Ordering::SeqCst) == 50);
    }

    #[test]
    fn callers_behind_40_ms_a_line_do_not_add_up_their_waits() {
        one_after_another(Duration::from_millis(40));
    }

    #[test]
    fn callers_behind_25_ms_a_line_do_not_add_up_their_waits() {
        one_after_another(Duration::from_millis(25));
    }

    #[test]
    fn waits_count_for_a_second_after_they_end() {
        let mut waits = Waits::default();
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        assert_eq!(waits.take(at(0)), Some(WAIT));
        assert_eq!(waits.take(at(0)), None, "another caller waits");
        waits.give_back(at(30), Duration::from_millis(30));
        assert_eq!(waits.take(at(900)), Some(Duration::from_millis(20)));
        waits.give_back(at(990), Duration::from_millis(20));
        assert_eq!(waits.take(at(1029)), None);
        assert_eq!(waits.take(at(1130)), Some(Duration::from_millis(30)));
        waits.give_back(at(1130), Duration::from_millis(70));
        assert_eq!(waits.take(at(2000)), None);
    }

    #[test]
    #[should_panic(expected = "only a taken wait is given back")]
    fn a_wait_nobody_took_is_refused() {
        Waits::default().give_back(Instant::now(), WAIT);
    }

    #[test]
    #[should_panic(expected = "a line stays one line")]
    fn a_line_with_a_newline_is_refused() {
        say("one\ntwo");
    }
}
