//! A home's staggered series, and the numbers the sync budget promises (spec §3 Group commit, Q-983, Q-985). The
//! reference schedule takes its burst from `SYNC_BURST`; these tests write the promised numbers out.

use std::time::Duration;

use super::harness::*;

/// A device slow enough for the ceiling: eight times this is past 10 ms.
const SLOW: Duration = Duration::from_micros(2_300);

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n
    }
}

/// `secs` seconds of 75 series at 1 Hz, each at its own phase and every reading up to 100 ms either side of it.
fn home(seed: u64, secs: u64) -> History {
    let mut rng = Rng(seed);
    let mut calls = Vec::new();
    for _ in 0..75 {
        let phase = rng.below(1_000_000);
        for s in 0..secs {
            let us = s * 1_000_000 + phase + rng.below(200_001);
            calls.push((START + Duration::from_micros(us), WAKE));
        }
    }
    calls.sort();
    History {
        calls,
        late: 50 * US,
        syncs: vec![SLOW],
    }
}

#[test]
fn a_home_load_just_under_a_slow_devices_refill_is_hardly_ever_held() {
    const SECS: u64 = 60;
    let mut rates: Vec<f64> = (1..=100)
        .map(|seed| {
            let s = reference(&home(seed, SECS), Setup::base(), true);
            s.holds as f64 / SECS as f64
        })
        .collect();
    rates.sort_by(f64::total_cmp);
    // How the phases fall decides the rate, so the bound is on the run of sets, not on every one (Q-13703).
    let (median, worst) = (rates[rates.len() / 2], rates[rates.len() - 1]);
    let over = rates.iter().filter(|r| **r > 0.1).count();
    assert!(
        median <= 0.1 && over <= 25 && worst < 2.0,
        "holds a second: median {median:.3}, worst {worst:.3}, {over} of 100 sets above 0.1"
    );
}

#[test]
fn the_writer_holds_a_home_load_as_the_reference_schedule_does() {
    for seed in 1..=3 {
        let h = home(seed, 20);
        let (_, got) = run(Setup::base(), &h);
        assert_eq!(got, reference(&h, Setup::base(), true), "seed {seed}");
    }
}

/// The least burst that allows `starts`: the most batch syncs in any window over its length in whole intervals.
fn excess(starts: &[Duration], interval: Duration) -> usize {
    let whole = |d: Duration| (d.as_nanos() / interval.as_nanos()) as usize;
    (0..starts.len())
        .flat_map(|i| (i..starts.len()).map(move |j| (i, j)))
        .map(|(i, j)| (j + 1 - i).saturating_sub(whole(starts[j] - starts[i])))
        .max()
        .unwrap()
}

#[test]
fn any_window_holds_its_length_over_the_least_interval_plus_eight() {
    for (sync, interval) in [(FAST, FLOOR), (SLOW, CEILING)] {
        let s = saturated(Setup::base(), 400, |_| sync);
        assert_eq!(s.w.sync_interval(), interval);
        assert_eq!(excess(&s.starts, interval), 8, "sync {sync:?}");
    }
}

#[test]
fn a_slow_device_sustains_a_hundred_batch_syncs_a_second() {
    let (s, _) = periodic(Setup::base(), 10_000, MS, SLOW);
    let n = s.starts.len();
    // The promised burst, written out so that a larger one fails too (Q-985).
    assert!((998..=1_000 + 8).contains(&n), "{n} batch syncs in 10 s");
}

/// Forty lone calls on a fast device, then more calls than it can sync alone from the moment its syncs take `slow`:
/// the starts from there on.
fn stalled(slow: Duration) -> Vec<Duration> {
    let quiet = (0..40u32).map(|k| (START + CEILING * k, WAKE));
    let from = START + CEILING * 40;
    let load = (0..5_000u32).map(|k| (from + 100 * US * k, WAKE));
    let h = History {
        calls: quiet.chain(load).collect(),
        late: 50 * US,
        syncs: [vec![FAST; 40], vec![slow; 5_000]].concat(),
    };
    let (s, _) = run(Setup::base(), &h);
    assert!(s.starts[40] >= from && s.starts[39] < from);
    s.starts[40..].to_vec()
}

#[test]
fn sixteen_batch_syncs_run_at_the_fast_interval_after_a_stall_begins_then_the_ceilings_rate_holds()
{
    let starts = stalled(2 * MS);
    let together = starts
        .windows(2)
        .take_while(|p| p[1] - p[0] == 2 * MS)
        .count();
    assert_eq!(together + 1, 16);
    // A longer sync refills more of the budget while it runs (Q-13704).
    for slow in [1_300 * US, 2 * MS, 5 * MS, 9 * MS] {
        let starts = stalled(slow);
        for (k, t) in starts.iter().enumerate() {
            let refilled = ((*t - starts[0]).as_nanos() / CEILING.as_nanos()) as usize;
            assert!(k < 16 + refilled, "sync {k} at {t:?}, each taking {slow:?}");
        }
    }
}
