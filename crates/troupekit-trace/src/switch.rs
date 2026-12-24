use crate::category::{Trace, TraceSet};
use std::sync::atomic::{AtomicU32, Ordering};

const COUNT: usize = Trace::ALL.len();

/// How many live scopes switch each category on. A counter each and no lock,
/// so a child forked while other threads count never waits on one of them.
static COUNTS: [AtomicU32; COUNT] = [const { AtomicU32::new(0) }; COUNT];

/// Returns whether a point of category `t` records anything here.
/// One relaxed atomic load and a comparison when no live tracer has `t`;
/// otherwise also a check of the current scope on this thread.
#[inline]
pub fn enabled(t: Trace) -> bool {
    if COUNTS[t.index()].load(Ordering::Relaxed) == 0 {
        return false;
    }
    scope_enabled(t)
}

#[cold]
#[inline(never)]
fn scope_enabled(t: Trace) -> bool {
    crate::tracer::scope_contains(t)
}

/// Returns the union of the categories that live tracers and their scopes
/// switch on: a sink's categories, or all of them for one that feeds the log.
/// Empty when none is alive, except in a forked child, which keeps the counts
/// held by threads it does not have. Each category is read on its own, so a
/// tracer built or dropped meanwhile may show for some of its categories only.
pub fn live_categories() -> TraceSet {
    Trace::ALL
        .into_iter()
        .filter(|t| COUNTS[t.index()].load(Ordering::Relaxed) > 0)
        .fold(TraceSet::none(), TraceSet::with)
}

pub(crate) fn acquire(set: TraceSet) {
    add_counts(&COUNTS, set);
}

pub(crate) fn release(set: TraceSet) {
    sub_counts(&COUNTS, set);
}

fn add_counts(counts: &[AtomicU32; COUNT], set: TraceSet) {
    for t in set.iter() {
        let added = step(&counts[t.index()], |n| n.checked_add(1));
        assert!(added, "trace count overflow for {t}");
    }
}

fn sub_counts(counts: &[AtomicU32; COUNT], set: TraceSet) {
    for t in set.iter() {
        let released = step(&counts[t.index()], |n| n.checked_sub(1));
        assert!(released, "trace count underflow for {t}");
    }
}

/// Moves `count` to `next` of its value, leaving it alone and returning
/// `false` when there is none. Retries until an exchange succeeds: one fails
/// when another thread moved the count, and on some targets also without one.
fn step(count: &AtomicU32, next: impl Fn(u32) -> Option<u32>) -> bool {
    let mut held = count.load(Ordering::Relaxed);
    while let Some(new) = next(held) {
        match count.compare_exchange_weak(held, new, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(seen) => held = seen,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zeroes() -> [AtomicU32; COUNT] {
        [const { AtomicU32::new(0) }; COUNT]
    }

    #[test]
    #[should_panic(expected = "trace count underflow")]
    fn releasing_an_unheld_category_panics() {
        sub_counts(&zeroes(), TraceSet::none().with(Trace::Laws));
    }

    #[test]
    #[should_panic(expected = "trace count overflow")]
    fn a_count_at_its_limit_panics() {
        let counts = zeroes();
        counts[Trace::Laws.index()].store(u32::MAX, Ordering::Relaxed);
        add_counts(&counts, TraceSet::none().with(Trace::Laws));
    }

    #[test]
    fn counts_follow_holds() {
        let counts = zeroes();
        let set = TraceSet::none().with(Trace::Tools).with(Trace::Store);
        add_counts(&counts, set);
        add_counts(&counts, TraceSet::none().with(Trace::Tools));
        sub_counts(&counts, set);
        let held = |t: Trace| counts[t.index()].load(Ordering::Relaxed);
        assert_eq!((held(Trace::Tools), held(Trace::Store)), (1, 0));
    }
}
