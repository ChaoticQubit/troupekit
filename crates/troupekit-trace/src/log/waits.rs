//! How long callers may wait for a slow output, all together.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Waits that end this close together are counted as one.
const SLOT: Duration = Duration::from_millis(100);

/// What callers have waited lately, of the `LIMIT_MS` they may wait in any
/// `WINDOW_MS`.
#[derive(Default)]
pub(super) struct Waits<const LIMIT_MS: u64, const WINDOW_MS: u64> {
    /// The waits of the last window summed by [`SLOT`], each with the time the
    /// first of them ended.
    slots: VecDeque<(Instant, Duration)>,
    /// Whether a caller waits now. It may take all that is left, so no other
    /// one waits meanwhile.
    waiting: bool,
}

impl<const LIMIT_MS: u64, const WINDOW_MS: u64> Waits<LIMIT_MS, WINDOW_MS> {
    /// How long one caller may wait from `now`, if at all. It hands the wait
    /// back with [`Self::give_back`].
    pub(super) fn take(&mut self, now: Instant) -> Option<Duration> {
        let window = Duration::from_millis(WINDOW_MS);
        while let Some(&(first, _)) = self.slots.front()
            && now.duration_since(first) >= window + SLOT
        {
            self.slots.pop_front();
        }
        let spent = self.slots.iter().map(|&(_, waited)| waited).sum();
        let left = Duration::from_millis(LIMIT_MS).saturating_sub(spent);
        if self.waiting || left.is_zero() {
            return None;
        }
        self.waiting = true;
        Some(left)
    }

    /// Counts the `waited` of a wait that ended at `now`.
    pub(super) fn give_back(&mut self, now: Instant, waited: Duration) {
        assert!(self.waiting, "only a taken wait is given back");
        self.waiting = false;
        match self.slots.back_mut() {
            Some((first, sum)) if now.duration_since(*first) < SLOT => *sum += waited,
            _ => self.slots.push_back((now, waited)),
        }
    }
}
