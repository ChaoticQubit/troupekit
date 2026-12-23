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
use std::time::Duration;

/// How long a caller waits for its line to be written.
const WAIT: Duration = Duration::from_millis(50);
/// The most lines that wait for the writer. One more is dropped and counted.
const QUEUED_MAX: usize = 256;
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
    lines: VecDeque<String>,
    /// Lines ever queued, which numbers each one.
    taken: u64,
    /// Queued lines the writer is done with.
    done: u64,
    /// Lines left out of stderr that no notice has counted yet.
    dropped: u64,
    /// `out` refused the notice of dropped lines, which then waits for the
    /// next line.
    held: bool,
    /// Whether the thread was started.
    running: bool,
    /// A caller's wait ran out and lines have waited ever since.
    stuck: bool,
}

/// Writes `line` and a newline to stderr, cut to [`LINE_BYTES_MAX`] bytes. A
/// cut line ends in `...`. Returns when that is done, or after a short wait at
/// most.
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
/// queue's limit does not drop it. The caller says each such notice once in a process, or once
/// for each process's log, which bounds how many can wait.
pub(super) fn say_once(line: &str) {
    assert!(!line.contains('\n'), "a line stays one line");
    writer(&FIRST, process_id()).hand_over(line, usize::MAX);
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
    /// Queues `line` and waits for it, unless the writer is stuck. The line is
    /// dropped when `queued_max` lines wait or no thread can be started.
    fn hand_over(&'static self, line: &str, queued_max: usize) {
        let mut state = locked(&self.state);
        if !state.running {
            let thread = thread::Builder::new().name("troupekit-stderr".to_owned());
            state.running = thread.spawn(move || self.run(Stderr)).is_ok();
        }
        if !state.running || state.lines.len() >= queued_max {
            state.dropped += 1;
            return;
        }
        state.lines.push_back(line.to_owned());
        state.taken += 1;
        let number = state.taken;
        self.queued.notify_one();
        if state.stuck {
            return;
        }
        let (mut state, wait) = self
            .written
            .wait_timeout_while(state, WAIT, |state| state.done < number)
            .unwrap_or_else(PoisonError::into_inner);
        if wait.timed_out() && state.done < number {
            state.stuck = true;
        }
    }

    /// Writes each queued line to `out`. Once none waits, it says how many
    /// were left out.
    fn run(&self, mut out: impl Write) {
        let mut torn = false;
        loop {
            let mut state = self
                .queued
                .wait_while(locked(&self.state), |state| {
                    state.lines.is_empty() && (state.dropped == 0 || state.held)
                })
                .unwrap_or_else(PoisonError::into_inner);
            let next = state.lines.pop_front();
            let counted = match next {
                Some(_) => 0,
                None => std::mem::take(&mut state.dropped),
            };
            drop(state);
            let queued = next.is_some();
            let line =
                next.unwrap_or_else(|| format!("troupekit: lines left out of stderr: {counted}"));
            let written = put(&mut out, &mut torn, &line);
            let mut state = locked(&self.state);
            state.done += u64::from(queued);
            state.held = !queued && !written;
            if !written {
                state.dropped += if queued { 1 } else { counted };
            }
            state.stuck &= !state.lines.is_empty();
            assert!(state.done <= state.taken, "only queued lines are done");
            self.written.notify_all();
        }
    }
}

/// Writes `line` and a newline to `out`, and returns whether `out` took the
/// whole line. `torn` says that the last write ended inside a line, which a
/// newline of its own then closes. A line that lacks only its newline counts
/// as taken, because that newline closes it.
fn put(out: &mut impl Write, torn: &mut bool, line: &str) -> bool {
    if *torn && out.write_all(b"\n").is_err() {
        return false;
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
    taken + 1 >= bytes.len()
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
    fn writing_to(out: Scripted) -> &'static Writer {
        let chain: &'static OnceLock<Box<Writer>> = Box::leak(Box::default());
        let own = writer(chain, 1);
        locked(&own.state).running = true;
        thread::spawn(move || own.run(out));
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
        state.done == lines && state.held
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
        assert!(put(&mut out, &mut torn, "first"));
        assert!(torn);
        assert!(put(&mut out, &mut torn, "next"));
        assert_eq!(*locked(&out.kept), b"first\nnext\n");
    }

    #[test]
    #[should_panic(expected = "a line stays one line")]
    fn a_line_with_a_newline_is_refused() {
        say("one\ntwo");
    }
}
