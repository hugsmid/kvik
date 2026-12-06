//! The stored levels (design 7.1b section 2): one table, shared by writer, reader and model. Files carry level ids
//! and repeat the table they were written under, so changing this table changes no byte layout.

/// One minute in nanoseconds; entry gaps and level widths are whole minutes (`format-tree.md` T.9).
pub const MINUTE: i64 = 60_000_000_000;

/// The greatest multiple of `w` at or below `t`, when it is an `i64`.
pub fn floor(t: i64, w: i64) -> Option<i64> {
    t.checked_sub(t.rem_euclid(w))
}

/// [`floor`], or `i64::MIN` where it is not an `i64`: for the end of a range, which is then empty. Never a key or
/// a period start; those use [`day_of`].
pub fn floor_or_least(t: i64, w: i64) -> i64 {
    floor(t, w).unwrap_or(i64::MIN)
}

/// The least multiple of `w` at or above `t`, or `i64::MAX` where it is not an `i64`.
pub fn ceil(t: i64, w: i64) -> i64 {
    match t.rem_euclid(w) {
        0 => t,
        r => t.saturating_add(w - r),
    }
}

const DAY: i64 = 1_440 * MINUTE;

/// The start of the first whole UTC day. The tree holds nothing before it (Q-4163, provisional): no node, no part
/// period, no covered range.
pub const FIRST_DAY: i64 = i64::MIN + (DAY - i64::MIN.rem_euclid(DAY));

/// The UTC day holding `t`, or `None` before [`FIRST_DAY`], where `t` is in no part.
pub fn day_of(t: i64) -> Option<i64> {
    floor(t, DAY)
}

/// The start of the span of width `w` holding `t`, when the whole span lies within `i64` (`format-tree.md` Span:
/// `start` is an `i64` and `end` fits one). The spans at either end that do not are in no covered range.
pub fn span_start(t: i64, w: i64) -> Option<i64> {
    let s = floor(t, w)?;
    s.checked_add(w).map(|_| s)
}

/// A stored level: its id in files and the width of its nodes, UTC-aligned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Level {
    /// Level id (`format-tree.md` T.11); 16 and 17 are reserved for calendar levels (Q-1425).
    pub id: u8,
    /// Node width in nanoseconds: a positive whole number of minutes.
    pub width: i64,
}

/// The levels written now: 1 minute (Q-1420), 15 minutes, and the 2-hour and 1-day roll-ups (Q-1421).
pub const LEVELS: [Level; 4] = [
    Level {
        id: 1,
        width: MINUTE,
    },
    Level {
        id: 2,
        width: 15 * MINUTE,
    },
    Level {
        id: 3,
        width: 120 * MINUTE,
    },
    Level {
        id: 4,
        width: 1_440 * MINUTE,
    },
];

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn extreme() -> impl Strategy<Value = i64> {
        prop_oneof![
            (0..=2 * 1_440 * MINUTE).prop_map(|d| i64::MIN + d),
            (0..=2 * 1_440 * MINUTE).prop_map(|d| i64::MAX - d),
            any::<i64>(),
        ]
    }

    fn width() -> impl Strategy<Value = i64> {
        prop_oneof![
            Just(MINUTE),
            Just(15 * MINUTE),
            Just(120 * MINUTE),
            Just(1_440 * MINUTE),
            Just(7 * 1_440 * MINUTE),
            1..=i64::MAX,
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4_096))]

        #[test]
        fn bucketing_never_overflows_and_agrees_with_wide_arithmetic(t in extreme(), w in width()) {
            let (t2, w2) = (i128::from(t), i128::from(w));
            let wide = t2 - t2.rem_euclid(w2);
            let fits = |x: i128| i64::try_from(x).ok();
            prop_assert_eq!(floor(t, w), fits(wide));
            prop_assert_eq!(floor_or_least(t, w), fits(wide).unwrap_or(i64::MIN));
            let span = fits(wide).filter(|_| fits(wide + w2).is_some());
            prop_assert_eq!(span_start(t, w), span);
            prop_assert_eq!(ceil(t, w), i64::try_from(t2 + (-t2).rem_euclid(w2)).unwrap_or(i64::MAX));
            if let Some(s) = span {
                prop_assert!(s <= t && t < s + w && s.rem_euclid(w) == 0);
            }
        }
    }

    #[test]
    fn the_first_day_is_the_least_day_and_nothing_before_it_has_one() {
        assert_eq!(FIRST_DAY.rem_euclid(DAY), 0);
        assert!(FIRST_DAY.checked_sub(DAY).is_none());
        assert_eq!(day_of(FIRST_DAY), Some(FIRST_DAY));
        assert_eq!(day_of(FIRST_DAY + DAY - 1), Some(FIRST_DAY));
        assert_eq!(day_of(FIRST_DAY - 1), None);
        assert_eq!(day_of(i64::MIN), None);
        assert_eq!(day_of(i64::MAX), floor(i64::MAX, DAY));
    }

    #[test]
    fn the_spans_reaching_past_either_end_of_i64_are_none() {
        let q = 15 * MINUTE;
        let first = i64::MIN + (q - i64::MIN.rem_euclid(q));
        assert_eq!(span_start(i64::MIN, q), None);
        assert_eq!(span_start(first - 1, q), None);
        assert_eq!(span_start(first, q), Some(first));
        assert_eq!(span_start(i64::MAX, q), None);
    }
}
