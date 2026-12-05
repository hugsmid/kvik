//! Batch-sync pacing (spec §3 Group commit, Q-980 to Q-985): the sync-rate budget, a token bucket that refills at
//! one batch sync per interval, and the batch-sync duration estimate that sets the interval (Q-712).

use std::time::Duration;

/// The interval is this many times the batch-sync duration estimate (Q-712).
pub(crate) const MULTIPLIER: u64 = 8;
/// The estimate is the least of this many latest samples (Q-712).
pub(crate) const WINDOW: usize = 8;
/// The batch syncs the budget holds: how many may start back to back after a quiet period (Q-985).
pub(crate) const BURST: u64 = 4;
/// One batch sync of the budget, in the units the budget is counted in.
const TOKEN: u128 = 1_000_000_000;

pub(crate) fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// The durations of the latest [`WINDOW`] batch syncs that succeeded, in nanoseconds; the estimate is their least,
/// so one slow sync cannot move it (Q-712, invariant P-1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SyncPace {
    samples: [u64; WINDOW],
    /// Slots holding a sample, at most [`WINDOW`].
    filled: usize,
    /// The slot the next sample replaces: the oldest once all are filled.
    next: usize,
}

impl SyncPace {
    pub(crate) fn sample(&mut self, sample: u64) {
        self.samples[self.next] = sample;
        self.next = (self.next + 1) % WINDOW;
        self.filled = (self.filled + 1).min(WINDOW);
    }

    fn estimate_nanos(&self) -> Option<u64> {
        self.samples[..self.filled].iter().copied().min()
    }

    pub(crate) fn estimate(&self) -> Option<Duration> {
        self.estimate_nanos().map(Duration::from_nanos)
    }

    /// The interval in force: the ceiling with no estimate, else the estimate times [`MULTIPLIER`] within
    /// `[min(floor, ceiling), ceiling]`; in `u64` nanoseconds either way (Q-713).
    pub(crate) fn interval(&self, floor: Duration, ceiling: Duration) -> Duration {
        let c = nanos(ceiling);
        let Some(d) = self.estimate_nanos() else {
            return Duration::from_nanos(c);
        };
        let f = nanos(floor).min(c);
        Duration::from_nanos(d.saturating_mul(MULTIPLIER).clamp(f, c))
    }
}

/// The sync-rate budget (Q-980): [`BURST`] batch syncs, refilled at one per interval, counted in billionths of a
/// sync. Full at the start; a zero interval leaves it full.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Budget {
    /// Billionths of a sync spent below full, as of `at`; `None`: full.
    spent: Option<(u64, Duration)>,
}

impl Budget {
    fn full() -> u128 {
        u128::from(BURST) * TOKEN
    }

    /// The budget left at `now` with `interval` in force.
    fn left(&self, now: Duration, interval: Duration) -> u128 {
        let Some((spent, at)) = self.spent else {
            return Self::full();
        };
        let i = u128::from(nanos(interval));
        if i == 0 {
            return Self::full();
        }
        let refill = u128::from(nanos(now.saturating_sub(at))) * TOKEN / i;
        (Self::full() - u128::from(spent) + refill).min(Self::full())
    }

    /// When the next batch sync may start: at once while a sync is left, else when the refill reaches one.
    pub(crate) fn ready_at(&self, interval: Duration) -> Duration {
        let Some((spent, at)) = self.spent else {
            return Duration::ZERO;
        };
        let left = Self::full() - u128::from(spent);
        if left >= TOKEN || interval.is_zero() {
            return Duration::ZERO;
        }
        let wait = ((TOKEN - left) * u128::from(nanos(interval))).div_ceil(TOKEN);
        at.saturating_add(Duration::from_nanos(
            u64::try_from(wait).unwrap_or(u64::MAX),
        ))
    }

    /// Spends one sync for a batch sync starting at `now`.
    pub(crate) fn spend(&mut self, now: Duration, interval: Duration) {
        let left = self.left(now, interval).saturating_sub(TOKEN);
        let spent = u64::try_from(Self::full() - left).expect("the budget holds a few syncs");
        self.spent = Some((spent, now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const US: u64 = 1_000;
    const FLOOR: Duration = Duration::from_millis(2);
    const CEILING: Duration = Duration::from_millis(10);

    fn pace(samples: &[u64]) -> SyncPace {
        let mut p = SyncPace::default();
        for &s in samples {
            p.sample(s);
        }
        p
    }

    fn est(p: &SyncPace) -> u64 {
        nanos(p.estimate().unwrap())
    }

    #[test]
    fn no_estimate_gives_the_ceiling_whatever_the_floor() {
        let p = SyncPace::default();
        assert_eq!(p.estimate(), None);
        assert_eq!(p.interval(FLOOR, CEILING), CEILING);
        assert_eq!(p.interval(Duration::ZERO, CEILING), CEILING);
        assert_eq!(p.interval(20 * MS, CEILING), CEILING);
    }

    #[test]
    fn the_first_sample_is_the_estimate() {
        assert_eq!(est(&pace(&[300 * US])), 300 * US);
    }

    #[test]
    fn a_lower_sample_is_taken_at_once() {
        assert_eq!(est(&pace(&[2_000 * US, 160 * US])), 160 * US);
    }

    #[test]
    fn one_slow_sample_leaves_the_estimate_where_it_was() {
        let mut p = pace(&[300 * US; WINDOW]);
        p.sample(20_000 * US);
        assert_eq!(est(&p), 300 * US);
        assert_eq!(p.interval(FLOOR, CEILING), Duration::from_micros(2_400));
    }

    #[test]
    fn before_the_window_fills_the_estimate_is_the_least_sample_so_far() {
        let p = pace(&[900 * US, 400 * US, 700 * US]);
        assert_eq!(est(&p), 400 * US);
    }

    #[test]
    fn a_window_of_slow_samples_raises_the_estimate_and_one_fewer_does_not() {
        let mut p = pace(&[160 * US]);
        for _ in 0..WINDOW - 1 {
            p.sample(2_000 * US);
        }
        assert_eq!(est(&p), 160 * US);
        p.sample(3_000 * US);
        assert_eq!(est(&p), 2_000 * US);
        assert_eq!(p.interval(FLOOR, CEILING), CEILING);
    }

    #[test]
    fn the_oldest_sample_leaves_the_window_after_eight_more() {
        let mut p = pace(&[100 * US, 900 * US]);
        for _ in 0..WINDOW - 2 {
            p.sample(800 * US);
        }
        assert_eq!(est(&p), 100 * US);
        p.sample(700 * US);
        assert_eq!(est(&p), 700 * US);
        p.sample(950 * US);
        assert_eq!(est(&p), 700 * US, "the 900 left too; the 700 stays");
    }

    #[test]
    fn the_interval_is_eight_times_the_estimate_between_the_bounds() {
        assert_eq!(pace(&[500 * US]).interval(FLOOR, CEILING), 4 * MS);
        assert_eq!(pace(&[160 * US]).interval(FLOOR, CEILING), FLOOR);
        assert_eq!(pace(&[1_250 * US]).interval(FLOOR, CEILING), CEILING);
        assert_eq!(pace(&[0]).interval(Duration::ZERO, CEILING), Duration::ZERO);
        assert_eq!(pace(&[160 * US]).interval(20 * MS, CEILING), CEILING);
        assert_eq!(
            pace(&[160 * US]).interval(FLOOR, Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn the_largest_sample_and_ceiling_saturate() {
        let p = pace(&[u64::MAX]);
        assert_eq!(p.interval(FLOOR, CEILING), CEILING);
        let top = Duration::from_nanos(u64::MAX);
        assert_eq!(p.interval(FLOOR, Duration::MAX), top);
        assert_eq!(SyncPace::default().interval(FLOOR, Duration::MAX), top);
        assert_eq!(est(&pace(&[u64::MAX; WINDOW])), u64::MAX);
        assert_eq!(est(&pace(&[u64::MAX, 0])), 0);
    }

    proptest::proptest! {
        #[test]
        fn the_estimate_is_the_least_of_the_latest_eight_samples(
            samples in proptest::collection::vec(proptest::prelude::any::<u64>(), 0..40),
        ) {
            let mut p = SyncPace::default();
            for (k, &x) in samples.iter().enumerate() {
                p.sample(x);
                let latest = &samples[(k + 1).saturating_sub(8)..=k];
                proptest::prop_assert_eq!(est(&p), *latest.iter().min().unwrap());
            }
            proptest::prop_assert_eq!(p.estimate().is_none(), samples.is_empty());
        }
    }

    #[test]
    fn a_full_budget_lets_the_burst_through_at_once_then_one_sync_per_interval() {
        let mut b = Budget::default();
        let t = Duration::from_secs(1);
        for k in 0..BURST {
            assert_eq!(b.ready_at(FLOOR), Duration::ZERO, "sync {k}");
            b.spend(t, FLOOR);
        }
        assert_eq!(b.ready_at(FLOOR), t + FLOOR);
        b.spend(t + FLOOR, FLOOR);
        assert_eq!(b.ready_at(FLOOR), t + 2 * FLOOR);
    }

    #[test]
    fn the_budget_refills_to_full_and_no_further() {
        let mut b = Budget::default();
        let t = Duration::from_secs(1);
        b.spend(t, FLOOR);
        assert_eq!(b.left(t + FLOOR / 2, FLOOR), Budget::full() - TOKEN / 2);
        assert_eq!(b.left(t + 100 * FLOOR, FLOOR), Budget::full());
        b.spend(t + 100 * FLOOR, FLOOR);
        assert_eq!(b.left(t + 100 * FLOOR, FLOOR), Budget::full() - TOKEN);
    }

    #[test]
    fn the_wait_for_a_partial_sync_rounds_up_so_the_refill_has_reached_it() {
        let mut b = Budget::default();
        let (i, ns) = (Duration::from_nanos(7), Duration::from_nanos(1));
        let t = Duration::from_secs(1);
        for _ in 0..BURST {
            b.spend(t, i);
        }
        b.spend(t + 10 * ns, i);
        let r = b.ready_at(i);
        assert_eq!(r, t + 15 * ns);
        assert!(b.left(r, i) >= TOKEN);
        assert!(b.left(r - ns, i) < TOKEN);
    }

    #[test]
    fn a_zero_interval_leaves_the_budget_full() {
        let mut b = Budget::default();
        for _ in 0..10 * BURST {
            b.spend(Duration::from_secs(1), Duration::ZERO);
            assert_eq!(b.ready_at(Duration::ZERO), Duration::ZERO);
        }
    }

    #[test]
    fn the_ready_time_saturates() {
        let mut b = Budget::default();
        let top = Duration::from_nanos(u64::MAX);
        for _ in 0..BURST {
            b.spend(Duration::MAX, top);
        }
        assert_eq!(b.ready_at(top), Duration::MAX);
    }
}
