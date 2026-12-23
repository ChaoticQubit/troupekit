//! The process log's lines on stderr, which never keep a caller waiting long.
//!
//! One thread per process writes them, through a duplicate of the descriptor,
//! so Rust's stderr lock is not held while a write waits for a reader. That
//! lock is taken only where the duplicate cannot serve: when the process has no
//! free descriptor, on a target that is neither Unix nor Windows, and on a
//! Windows console, which garbles UTF-8 written to the handle.

use super::process_id;
use crate::sink::locked;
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
    dropped: u64,
    /// Whether the thread was started.
    running: bool,
    /// A caller's wait ran out and lines have waited ever since.
    stuck: bool,
}

/// Writes `line` and a newline to stderr. Returns when that is done, or after
/// a short wait at most.
pub(super) fn say(line: &str) {
    assert!(!line.contains('\n'), "a line stays one line");
    writer(&FIRST, process_id()).hand_over(line);
}

/// The writer of `process`, which is the last of the chain or a new one. It is
/// built before it is set, so a child forked meanwhile has no half-set cell to
/// wait on.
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
    /// dropped when the queue is full or no thread can be started.
    fn hand_over(&'static self, line: &str) {
        let mut state = locked(&self.state);
        if !state.running {
            let thread = thread::Builder::new().name("troupekit-stderr".to_owned());
            state.running = thread.spawn(move || self.run()).is_ok();
        }
        if !state.running || state.lines.len() >= QUEUED_MAX {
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

    /// Writes each queued line. Once none waits, it says how many were dropped.
    fn run(&self) {
        loop {
            let mut state = self
                .queued
                .wait_while(locked(&self.state), |state| {
                    state.lines.is_empty() && state.dropped == 0
                })
                .unwrap_or_else(PoisonError::into_inner);
            let next = state.lines.pop_front();
            let queued = next.is_some();
            let line = next.unwrap_or_else(|| {
                let dropped = std::mem::take(&mut state.dropped);
                format!("troupekit: lines left out of stderr: {dropped}")
            });
            drop(state);
            write_line(line);
            let mut state = locked(&self.state);
            state.done += u64::from(queued);
            state.stuck &= !state.lines.is_empty();
            assert!(state.done <= state.taken, "only queued lines are done");
            self.written.notify_all();
        }
    }
}

/// Writes `line` whole. A stderr that is closed or gone is left silent.
fn write_line(mut line: String) {
    line.push('\n');
    let _ = Stderr.write_all(line.as_bytes());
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

    #[test]
    fn each_process_of_a_chain_gets_its_own_writer() {
        static CHAIN: OnceLock<Box<Writer>> = OnceLock::new();
        let parent = writer(&CHAIN, 1);
        assert!(std::ptr::eq(parent, writer(&CHAIN, 1)));
        let child = writer(&CHAIN, 2);
        assert!(!std::ptr::eq(parent, child));
        assert!(std::ptr::eq(child, writer(&CHAIN, 2)));
    }

    #[test]
    #[should_panic(expected = "a line stays one line")]
    fn a_line_with_a_newline_is_refused() {
        say("one\ntwo");
    }
}
