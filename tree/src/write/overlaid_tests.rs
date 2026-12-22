//! What late data over a settled period costs in rewritten bytes and in live parts (design tree-71b A1.3).

use std::collections::BTreeSet;

use super::merge_tests::partial_parts_of_walks;
use super::tests::{Current, S, World, params};
use super::*;
use crate::level::{Level, MINUTE};
use crate::root::PartRef;
use crate::set::{DAY, Policy, QUARTER};

/// The store's own settings.
const POLICY: Policy = Policy {
    late_window: DAY,
    minute_keep: 35 * DAY,
};
const SERIES: u64 = 4;
/// Every period's first day: a Monday that starts a week, a 13-week and a 52-week period.
const FIRST: i64 = 4;
const CHECKPOINTS: i64 = 132;

#[derive(Clone, Copy, PartialEq)]
enum Late {
    /// A whole day, another each checkpoint.
    Days,
    /// As `Days`, of a series that stores the minute level too.
    MinuteDays,
    /// One quarter-hour, another day each checkpoint.
    Quarters,
    /// The same whole day each checkpoint.
    SameDay,
}

#[derive(Default)]
struct Cost {
    base: u64,
    overlay: u64,
    merges: usize,
    base_merges: usize,
    base_bytes: u64,
    merge_bytes: u64,
    peak: usize,
}

struct Trickle {
    w: World,
    cur: Current,
    period: (i64, u64),
}

impl Trickle {
    /// One settled part over `days` days of quarter-hour readings.
    fn over(days: i64) -> Self {
        let mut t = Trickle {
            w: World::new(),
            cur: Current::new(),
            period: (FIRST * DAY, (days * DAY) as u64),
        };
        let facts: Vec<_> = (0..days * 96)
            .flat_map(|q| (0..SERIES).map(move |s| (s, FIRST * DAY + q * QUARTER)))
            .map(|(s, at)| (s, at, reading(s, at)))
            .collect();
        t.write(&facts, false);
        // Past this period's due time and before the next wider one's.
        t.w.wall = (FIRST + days + if days == 1 { 1 } else { 14 }) * DAY + DAY / 4;
        t.drain(&mut Cost::default(), None);
        assert_eq!(t.live().len(), 1, "the base rests as one part");
        t
    }

    /// A checkpoint of `facts` holding only the levels their density stores, as the store writes it (spec §5.1).
    fn write(&mut self, facts: &[(u64, i64, Option<f64>)], minutes: bool) {
        let w = &mut self.w;
        let from = w.log.len();
        w.append(facts);
        w.sync();
        w.tick();
        for &(p, s, t, v) in &w.log[from..] {
            self.cur.insert((s, t), (p, v));
        }
        let levels: Vec<Level> = folded_levels(&LEVELS)
            .into_iter()
            .filter(|l| minutes || l.width != MINUTE)
            .collect();
        let keys: Vec<(u64, i64)> = std::mem::take(&mut w.dirty).into_keys().collect();
        let planned: Vec<Planned> = keys.iter().map(|&(s, q)| (s, q, true)).collect();
        let files = w.files.as_mut().unwrap();
        let mut c = files
            .begin_checkpoint(w.synced, w.synced, &planned, w.wall)
            .unwrap();
        for g in keys.chunk_by(|a, b| a.0 == b.0) {
            let qs: Vec<i64> = g.iter().map(|k| k.1).collect();
            c.write_series::<WriteError>(files, g[0].0, &params(), &levels, &qs, |a, b| {
                Ok(World::facts_in(&self.cur, g[0].0, a, b))
            })
            .unwrap();
        }
        files.finish_checkpoint(c, &BTreeSet::new(), w.now).unwrap();
    }

    fn live(&self) -> &[PartRef] {
        &self.w.files.as_ref().unwrap().root().parts
    }

    /// Every merge due; `base` follows the part that holds the settled period.
    fn drain(&mut self, cost: &mut Cost, mut base: Option<u64>) -> Option<u64> {
        let (wall, now) = (self.w.wall, self.w.now);
        let f = self.w.files.as_mut().unwrap();
        while let Some(mut m) = f.begin_merge(wall, &POLICY, wall).unwrap() {
            let inputs = m.plan().inputs.clone();
            let before: BTreeSet<u64> = f.root().parts.iter().map(|r| r.file_id).collect();
            while !f.merge_unit(&mut m, |_| Some(params()), 4_096).unwrap() {}
            assert!(f.finish_merge(m, |_| Some(params()), now).unwrap());
            let new = || {
                let made = |r: &&PartRef| !before.contains(&r.file_id);
                f.root().parts.iter().filter(made)
            };
            let bytes: u64 = new().map(|r| r.byte_len).sum();
            cost.merges += 1;
            cost.merge_bytes += bytes;
            if base.is_some_and(|b| inputs.contains(&b)) {
                cost.base_merges += 1;
                cost.base_bytes += bytes;
                base = new().map(|r| r.file_id).next();
            }
        }
        base
    }
}

fn reading(s: u64, t: i64) -> Option<f64> {
    Some(((t / (60 * S)) % 997) as f64 / 8.0 + s as f64)
}

fn trickle(days: i64, late: Late, series: u64) -> Cost {
    let mut t = Trickle::over(days);
    let mut base = Some(t.live()[0].file_id);
    let mut cost = Cost {
        base: t.live()[0].byte_len,
        peak: 1,
        ..Cost::default()
    };
    for i in 0..CHECKPOINTS {
        // 37 shares no factor with any period's length in days, so no day repeats within a period's length.
        let day = FIRST
            + if late == Late::SameDay {
                0
            } else {
                i * 37 % days
            };
        let (from, to, step) = match late {
            Late::Quarters => (i * 29 % 96, i * 29 % 96 + 1, QUARTER),
            Late::MinuteDays => (0, 1_440, MINUTE),
            _ => (0, 96, QUARTER),
        };
        // New facts: offset inside the reading's step, and by the round over the days.
        let offset = if step == MINUTE { 1 + i % 59 } else { 7 + i } * S;
        let facts: Vec<_> = (from..to)
            .flat_map(|q| (0..series).map(move |s| (s, day * DAY + q * step + offset)))
            .map(|(s, at)| (s, at, reading(s, at)))
            .collect();
        let before: BTreeSet<u64> = t.live().iter().map(|r| r.file_id).collect();
        t.write(&facts, late == Late::MinuteDays);
        let new = |r: &&PartRef| !before.contains(&r.file_id);
        cost.overlay += t.live().iter().filter(new).map(|r| r.byte_len).sum::<u64>();
        base = t.drain(&mut cost, base);
        let (start, len) = t.period;
        let over = |r: &&PartRef| {
            start <= r.period_start && r.period_start < start.saturating_add(len as i64)
        };
        cost.peak = cost.peak.max(t.live().iter().filter(over).count());
    }
    cost
}

/// Measured, not pinned: one checkpoint of late data at a time over one settled part, every merge due after each.
/// Run with `--ignored --nocapture` on an optimised build.
#[test]
#[ignore = "a measurement"]
fn measure_bytes_rewritten_per_late_day() {
    println!(
        "tier|late|series late|base B|overlay B|merges|of base|base merge B|all merge B|B per checkpoint|peak parts"
    );
    for (tier, days) in [("day", 1), ("week", 7), ("13 weeks", 91), ("52 weeks", 364)] {
        for (name, late) in [
            ("a day", Late::Days),
            ("a day, minutes", Late::MinuteDays),
            ("a quarter-hour", Late::Quarters),
            ("the same day", Late::SameDay),
        ] {
            for series in [SERIES, 1] {
                let c = trickle(days, late, series);
                println!(
                    "{tier}|{name}|{series}|{}|{}|{}|{}|{}|{}|{}|{}",
                    c.base,
                    c.overlay,
                    c.merges,
                    c.base_merges,
                    c.base_bytes,
                    c.merge_bytes,
                    c.merge_bytes / CHECKPOINTS as u64,
                    c.peak
                );
            }
        }
    }
}

/// Q-12769: a long backfill walk and five short ones, together under an eighth of it, rest unmerged: their roll-ups
/// stay uncovered, so reads take the quarter-hours, which T1 checks.
#[test]
fn partial_parts_under_an_eighth_of_the_largest_rest_with_their_roll_ups_uncovered() {
    let mut w = partial_parts_of_walks(&[60, 1, 1, 1, 1, 1]);
    let root = w.files.as_ref().unwrap().root();
    assert_eq!(root.parts.len(), 6);
    assert_eq!(crate::set::plan(root, w.wall, &POLICY), []);
    let (from, to) = (10 * DAY, 75 * DAY);
    assert!(crate::set::covered(root, 2, from, to));
    for d in 10..75 {
        for level in [3, 4] {
            assert!(!crate::set::covered(root, level, d * DAY, (d + 1) * DAY));
        }
    }
    w.check();
    let mut w = partial_parts_of_walks(&[30, 1, 1, 1, 1, 1]);
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    assert_eq!(
        f.merge_due(wall, &POLICY, |_| Some(params()), 64, wall, now)
            .unwrap(),
        1,
        "five days are over an eighth of thirty"
    );
    assert!(crate::set::covered(f.root(), 4, from, 45 * DAY));
    w.check();
}
