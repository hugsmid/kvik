//! The window clock and the refresh instants of live staleness, kept per process.
//!
//! `now` (spec §6) never runs backwards: max(system clock, previous value), advanced by the monotonic clock. Live
//! staleness of an observed series (spec §5.4, Q-16) is measured on the monotonic clock since the call that last
//! refreshed it was acknowledged; a reader process, and the writer before such a call, measure `now` less the
//! commit time of the live-state fact's batch, which the log keeps as its `received_at` (`format.md` A.7).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Waker;

use crate::env::Clock;

#[derive(Debug)]
struct State {
    /// The last `now` and the monotonic time it was taken at.
    now: i64,
    mono: u64,
    /// Per series id, the monotonic time of its last commit that refreshes live staleness.
    refreshed: BTreeMap<u32, u64>,
    /// Calls to [`Clocks::refresh`] that refreshed a series.
    refreshes: u64,
    /// Series refreshed since [`Clocks::take_refreshed`], kept only while a waker is registered.
    pending: BTreeSet<u32>,
    waker: Option<Waker>,
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct Clocks {
    env: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl Clocks {
    /// Clocks starting at the wall clock now.
    pub(crate) fn new(env: Arc<dyn Clock>) -> Self {
        let state = State {
            now: env.wall().0,
            mono: env.monotonic().0,
            refreshed: BTreeMap::new(),
            refreshes: 0,
            pending: BTreeSet::new(),
            waker: None,
        };
        Clocks {
            env,
            state: Mutex::new(state),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The window clock now.
    pub(crate) fn now(&self) -> i64 {
        let mut s = self.lock();
        // The wall clock is read before the monotonic one: a step of both clocks between the reads then leaves only
        // the wall reading stale, which the max absorbs. Read the other way round, `now` takes the stepped wall and
        // the next read adds the step again.
        let wall = self.env.wall().0;
        let mono = self.env.monotonic().0;
        let advanced = i64::try_from(mono.saturating_sub(s.mono)).unwrap_or(i64::MAX);
        s.mono = s.mono.max(mono);
        s.now = s.now.saturating_add(advanced).max(wall);
        s.now
    }

    /// Notes a commit that refreshes the live staleness of the series `ids`, all at one instant: one clock read and
    /// one lock per acknowledged call.
    pub(crate) fn refresh(&self, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        let mono = self.env.monotonic().0;
        let mut s = self.lock();
        for &id in ids {
            s.refreshed.insert(id, mono);
        }
        s.refreshes += 1;
        if let Some(w) = s.waker.clone() {
            s.pending.extend(ids);
            drop(s);
            w.wake();
        }
    }

    /// Wakes `w` after every refresh, which [`Clocks::take_refreshed`] then names.
    pub(crate) fn on_refresh(&self, w: Waker) {
        self.lock().waker = Some(w);
    }

    /// The series refreshed since the last call.
    pub(crate) fn take_refreshed(&self) -> BTreeSet<u32> {
        std::mem::take(&mut self.lock().pending)
    }

    /// How many calls have refreshed a series: a live read judges the staleness of its observed series again when
    /// this moves.
    pub(crate) fn refreshes(&self) -> u64 {
        self.lock().refreshes
    }

    /// The series refreshed at or after monotonic instant `since` (nanoseconds).
    pub(crate) fn refreshed_since(&self, since: u64) -> Vec<u32> {
        self.lock()
            .refreshed
            .iter()
            .filter(|(_, m)| **m >= since)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Nanoseconds on the monotonic clock since the last commit that refreshed series `id` in this process.
    pub(crate) fn since_refresh(&self, id: u32) -> Option<i64> {
        let mono = self.env.monotonic().0;
        self.lock()
            .refreshed
            .get(&id)
            .map(|m| i64::try_from(mono.saturating_sub(*m)).unwrap_or(i64::MAX))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::env::Monotonic;
    use crate::time::Timestamp;

    /// A clock whose monotonic time moves on by a second at every read.
    #[derive(Debug, Default)]
    struct Ticking(AtomicU64);

    impl Clock for Ticking {
        fn wall(&self) -> Timestamp {
            Timestamp(0)
        }
        fn monotonic(&self) -> Monotonic {
            Monotonic(self.0.fetch_add(1_000_000_000, Ordering::SeqCst))
        }
        fn synchronised(&self) -> bool {
            true
        }
    }

    /// A clock that steps both readings by `step` right after the next read of either, as a concurrent
    /// `ManualClock::advance` can.
    #[derive(Debug)]
    struct SteppedBetweenReads {
        state: std::sync::Mutex<(i64, u64, Option<u64>)>,
    }

    impl SteppedBetweenReads {
        fn read<T>(&self, f: impl FnOnce(i64, u64) -> T) -> T {
            let mut s = self.state.lock().unwrap();
            let out = f(s.0, s.1);
            if let Some(step) = s.2.take() {
                s.0 += step as i64;
                s.1 += step;
            }
            out
        }
    }

    impl Clock for SteppedBetweenReads {
        fn wall(&self) -> Timestamp {
            self.read(|w, _| Timestamp(w))
        }
        fn monotonic(&self) -> Monotonic {
            self.read(|_, m| Monotonic(m))
        }
        fn synchronised(&self) -> bool {
            true
        }
    }

    #[test]
    fn a_step_of_both_clocks_between_the_two_reads_is_counted_once() {
        let env = Arc::new(SteppedBetweenReads {
            state: std::sync::Mutex::new((1_000, 0, None)),
        });
        let c = Clocks::new(env.clone());
        env.state.lock().unwrap().2 = Some(3_932);
        c.now();
        assert_eq!(c.now(), 4_932);
        assert_eq!(c.now(), 4_932);
    }

    #[test]
    fn the_series_of_one_call_are_refreshed_at_one_instant_with_one_clock_read() {
        let env = Arc::new(Ticking::default());
        let c = Clocks::new(env.clone());
        let before = env.0.load(Ordering::SeqCst);
        c.refresh(&[7, 3, 7, 5]);
        assert_eq!(env.0.load(Ordering::SeqCst) - before, 1_000_000_000);
        let since: Vec<_> = [3, 5, 7]
            .iter()
            .map(|id| c.lock().refreshed.get(id).copied())
            .collect();
        assert_eq!(since, vec![Some(before); 3]);
        c.refresh(&[]);
        assert_eq!(env.0.load(Ordering::SeqCst) - before, 1_000_000_000);
    }
}
