use proptest::prelude::*;

use super::*;
use crate::health::FillLevel::{Notice, Warning};

const GIB: u64 = 1 << 30;

fn hourly(days: i64, start: u64, per_day: impl Fn(i64) -> u64) -> Estimator {
    let mut e = Estimator::default();
    let mut used = start;
    for h in 0..days * 24 {
        if h % 24 == 0 && h > 0 {
            used += per_day(h / 24 - 1);
        }
        e.record(h * HOUR, h * HOUR, used);
    }
    e
}

#[test]
fn fraction_notice_triggers_at_80_and_clears_below_78() {
    let mut l = Ladder::default();
    assert_eq!(l.step(Some(0.799), None), None);
    assert_eq!(l.step(Some(0.80), None), Some(Notice));
    assert_eq!(l.step(Some(0.781), None), Some(Notice));
    assert_eq!(l.step(Some(0.779), None), None);
    assert_eq!(l.step(Some(0.79), None), None);
}

#[test]
fn fraction_warning_triggers_at_90_and_clears_below_88_to_notice() {
    let mut l = Ladder::default();
    assert_eq!(l.step(Some(0.899), None), Some(Notice));
    assert_eq!(l.step(Some(0.90), None), Some(Warning));
    assert_eq!(l.step(Some(0.881), None), Some(Warning));
    assert_eq!(l.step(Some(0.879), None), Some(Notice));
    assert_eq!(l.step(Some(0.89), None), Some(Notice));
}

#[test]
fn days_notice_triggers_at_30_and_clears_above_35() {
    let mut l = Ladder::default();
    assert_eq!(l.step(None, Some(30.1)), None);
    assert_eq!(l.step(None, Some(30.0)), Some(Notice));
    assert_eq!(l.step(None, Some(35.0)), Some(Notice));
    assert_eq!(l.step(None, Some(35.1)), None);
    assert_eq!(l.step(None, Some(31.0)), None);
}

#[test]
fn days_warning_triggers_at_7_and_clears_above_9() {
    let mut l = Ladder::default();
    assert_eq!(l.step(None, Some(7.1)), Some(Notice));
    assert_eq!(l.step(None, Some(7.0)), Some(Warning));
    assert_eq!(l.step(None, Some(9.0)), Some(Warning));
    assert_eq!(l.step(None, Some(9.1)), Some(Notice));
}

#[test]
fn days_level_clears_when_the_estimate_becomes_unknown() {
    let mut l = Ladder::default();
    assert_eq!(l.step(None, Some(1.0)), Some(Warning));
    assert_eq!(l.step(None, None), None);
}

#[test]
fn the_more_severe_half_is_the_level() {
    let mut l = Ladder::default();
    assert_eq!(l.step(Some(0.85), Some(5.0)), Some(Warning));
    assert_eq!(l.step(Some(0.95), Some(100.0)), Some(Warning));
}

#[test]
fn under_three_complete_days_the_rate_is_unknown() {
    assert_eq!(hourly(4, 0, |_| GIB).rate(), None);
    assert_eq!(hourly(5, 0, |_| GIB).rate(), Some(GIB));
}

#[test]
fn a_steady_growth_gives_its_daily_rate() {
    let e = hourly(20, 10 * GIB, |_| GIB);
    assert_eq!(e.rate(), Some(GIB));
    assert_eq!(e.last_24h(), GIB);
}

#[test]
fn falling_use_gives_no_estimate() {
    let mut e = Estimator::default();
    for h in 0..10 * 24 {
        e.record(
            h * HOUR,
            h * HOUR,
            100 * GIB - u64::try_from(h).unwrap() * 1000,
        );
    }
    assert_eq!(e.rate(), None);
    assert_eq!(e.last_24h(), 0);
}

#[test]
fn growth_on_two_days_a_week_is_caught_by_the_slope() {
    let e = hourly(28, 0, |d| if d % 7 < 2 { 7 * GIB } else { 0 });
    let r = e.rate().unwrap();
    assert!(r > GIB, "{r}");
}

#[test]
fn days_left_counts_to_the_low_mark_and_clamps_at_zero() {
    assert!((days_left(12 * GIB, 2 * GIB, GIB) - 10.0).abs() < 1e-6);
    assert!(days_left(GIB, 2 * GIB, GIB).abs() < f32::EPSILON);
}

#[test]
fn a_sample_inside_the_hour_is_not_kept() {
    let mut e = Estimator::default();
    assert!(e.record(0, 0, 1));
    assert!(!e.record(HOUR - 1, HOUR - 1, 2));
    assert!(e.record(HOUR, HOUR, 2));
}

#[test]
fn a_sample_across_a_forward_jump_is_dropped_and_history_moves_with_it() {
    let mut e = Estimator::default();
    assert!(e.record(0, 0, 1));
    assert!(!e.record(10 * DAY, HOUR, 2));
    assert!(e.record(10 * DAY + HOUR, 2 * HOUR, 3));
    assert_eq!(e.samples.front().unwrap().0, 10 * DAY - HOUR);
}

#[test]
fn a_wall_clock_behind_the_history_after_a_restart_discards_it() {
    let mut e = Estimator::default();
    e.record(10 * DAY, 0, 1);
    let mut restarted = Estimator::decode(&e.encode(7), 7);
    assert!(restarted.record(DAY, 0, 5));
    assert_eq!(restarted.samples.len(), 1);
}

#[test]
fn samples_older_than_28_days_are_trimmed() {
    let e = hourly(40, 0, |_| 1);
    let (old, new) = (e.samples.front().unwrap().0, e.samples.back().unwrap().0);
    assert!(new - old <= KEEP_DAYS * DAY);
}

#[test]
fn saved_samples_reload_under_their_key_only() {
    let e = hourly(5, 0, |_| GIB);
    let bytes = e.encode(42);
    assert_eq!(
        Estimator::decode(&bytes, 42),
        Estimator { anchor: None, ..e }
    );
    assert_eq!(Estimator::decode(&bytes, 43), Estimator::default());
    assert_eq!(
        Estimator::decode(&bytes[..bytes.len() - 1], 42),
        Estimator::default()
    );
}

proptest! {
    #[test]
    fn up_to_three_burst_days_a_week_raise_the_rate_by_at_most_bursts_over_28_days(
        base in 1u64..GIB, burst in 0u64..(100 * GIB), days in prop::collection::vec(0i64..7, 0..=3),
    ) {
        let e = hourly(29, 0, |d| if d >= 21 && days.contains(&(d - 21)) { base + burst } else { base });
        let r = e.rate().unwrap();
        prop_assert!(r >= base);
        let bursts = u64::try_from(days.iter().collect::<std::collections::BTreeSet<_>>().len()).unwrap();
        prop_assert!(r <= base + bursts * burst / 27 + 1, "rate {} base {} burst {}", r, base, burst);
    }

    #[test]
    fn clock_jumps_never_panic_and_keep_samples_ordered(
        steps in prop::collection::vec((-(40 * DAY)..(40 * DAY), 0u64..GIB), 1..200),
    ) {
        let mut e = Estimator::default();
        let (mut wall, mut mono) = (100 * DAY, 0i64);
        for (dw, used) in steps {
            mono += HOUR;
            wall += HOUR + if dw.abs() > 30 * DAY { dw } else { 0 };
            e.record(wall, mono, used);
            let _ = e.rate();
            prop_assert!(e.samples.iter().zip(e.samples.iter().skip(1)).all(|(a, b)| a.0 < b.0));
            prop_assert!(e.samples.len() <= usize::try_from(KEEP_DAYS * 24 + 1).unwrap());
        }
    }

    #[test]
    fn falling_or_flat_use_never_gives_an_estimate(
        drops in prop::collection::vec(0u64..GIB, 72..400),
    ) {
        let mut e = Estimator::default();
        let mut used = 1000 * GIB;
        for (h, d) in (0i64..).zip(drops) {
            used -= d;
            e.record(h * HOUR, h * HOUR, used);
        }
        prop_assert_eq!(e.rate(), None);
    }

    #[test]
    fn under_three_complete_days_never_gives_an_estimate(hours in 1i64..72, per in 1u64..GIB) {
        let mut e = Estimator::default();
        for h in 0..hours {
            e.record(h * HOUR, h * HOUR, u64::try_from(h).unwrap() * per);
        }
        prop_assert_eq!(e.rate(), None);
    }
}

#[test]
fn a_small_backward_wall_step_keeps_the_history() {
    let mut e = Estimator::default();
    e.record(10 * DAY, 0, 1);
    let mut restarted = Estimator::decode(&e.encode(7), 7);
    restarted.record(10 * DAY - 60, 0, 2);
    assert_eq!(restarted.samples.len(), 1);
    assert_eq!(restarted.samples[0], (10 * DAY, 1));
}

#[test]
fn last_24h_takes_the_sample_exactly_a_day_old_as_its_base() {
    let mut e = Estimator::default();
    e.record(0, 0, 10);
    e.record(HOUR, HOUR, 50);
    e.record(DAY + HOUR, DAY + HOUR, 100);
    assert_eq!(e.last_24h(), 50);
}

#[test]
fn saved_samples_with_a_repeated_time_read_as_none() {
    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&5u64.to_le_bytes());
    for used in [1u64, 2] {
        bytes.extend_from_slice(&100i64.to_le_bytes());
        bytes.extend_from_slice(&used.to_le_bytes());
    }
    assert_eq!(Estimator::decode(&bytes, 5), Estimator::default());
}

#[test]
fn the_median_of_an_even_count_averages_the_middle_two() {
    assert_eq!(median(vec![10, 1, 3, 2]), 2);
    assert_eq!(median(vec![1, 4, 6, 100]), 5);
}

#[test]
fn a_set_aside_alone_needs_no_attention() {
    use crate::health::{Health, Reason, SetAsideReport};
    use crate::time::Timestamp;
    use crate::types::Position;
    let p = Position {
        generation: 1,
        sequence: 1,
    };
    let r = Reason::SetAside(SetAsideReport {
        first: p,
        last: p,
        facts: 1,
        commit_time_first: Timestamp(0),
        commit_time_last: Timestamp(0),
    });
    assert!(!r.needs_attention());
    assert!(!Health::Degraded { reasons: vec![r] }.needs_attention());
}

#[test]
fn a_wall_clock_behind_the_history_by_under_a_day_drops_the_sample_and_keeps_the_history() {
    let mut e = Estimator::default();
    e.record(10 * DAY, 0, 1);
    let mut restarted = Estimator::decode(&e.encode(7), 7);
    assert!(!restarted.record(10 * DAY - DAY, 0, 5));
    assert_eq!(restarted.samples.len(), 1);
    assert!(!restarted.record(10 * DAY - DAY + HOUR, HOUR, 6));
    assert!(restarted.record(10 * DAY + HOUR, 2 * HOUR, 7));
    assert_eq!(restarted.samples.len(), 2);
}

#[test]
fn a_wall_clock_more_than_a_day_behind_the_history_discards_it() {
    let mut e = Estimator::default();
    e.record(10 * DAY, 0, 1);
    let mut restarted = Estimator::decode(&e.encode(7), 7);
    assert!(restarted.record(10 * DAY - DAY - 1, 0, 5));
    assert_eq!(restarted.samples.len(), 1);
}

#[test]
fn a_day_missing_from_the_series_gives_no_increase_across_the_gap() {
    let mut e = Estimator::default();
    for d in [0i64, 1, 2, 4] {
        e.record(d * DAY, d * DAY, u64::try_from(d).unwrap() * GIB);
    }
    e.record(5 * DAY, 5 * DAY, 5 * GIB);
    assert_eq!(e.rate(), None);
}

#[test]
fn a_read_only_writer_needs_attention() {
    use crate::health::Health;
    assert!(
        Health::ReadOnly {
            cause: crate::error::Fault::Io {
                op: "write",
                path: "x".into(),
                kind: std::io::ErrorKind::Other,
            },
            reasons: vec![],
        }
        .needs_attention()
    );
}

proptest! {
    #[test]
    fn clock_jumps_leave_the_rate_as_if_the_dropped_samples_were_never_taken(
        steps in prop::collection::vec((0u64..GIB, 0u8..12, 1i64..4, prop::bool::ANY), 80..700),
    ) {
        let (mut jumped, mut plain) = (Estimator::default(), Estimator::default());
        let (mut mono, mut off, mut used) = (0i64, 0i64, 0u64);
        jumped.record(100 * DAY, mono, used);
        plain.record(100 * DAY, mono, used);
        for (inc, every, size, forward) in steps {
            mono += HOUR;
            used += inc;
            if every == 0 {
                off += if forward { size } else { -size } * DAY;
                prop_assert!(!jumped.record(100 * DAY + mono + off, mono, used));
            } else {
                prop_assert_eq!(
                    jumped.record(100 * DAY + mono + off, mono, used),
                    plain.record(100 * DAY + mono, mono, used)
                );
            }
        }
        prop_assert_eq!(jumped.rate(), plain.rate());
    }
}
