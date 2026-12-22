//! The merge planner (design 7.1b section 5 Merges): a pure function of the root, `now` and the policy, as
//! compaction's.

use std::collections::BTreeSet;

use super::{cover_levels, covered, interleaved, rollups};
use crate::level::MINUTE;
use crate::part::Class;
use crate::root::{PartRef, Root};

/// One UTC day in nanoseconds.
pub const DAY: i64 = 1_440 * MINUTE;
const WEEK: i64 = 7 * DAY;
/// 1970-01-05T00:00Z, the first Monday: weeks, and the 13- and 52-week periods, count from it (Q-1552).
const MONDAY: i64 = 4 * DAY;
/// Deltas of one day that merge whatever their age.
const DELTAS: usize = 8;
/// Two deltas merge once the oldest's last entry ends this long before `now` (Q-1551).
const DELTA_AGE: i64 = 120 * MINUTE;
/// A merged period overlaid by at most this many parts is never merged again: a whole late day is over an eighth of
/// a week part (Q-12766).
const OVERLAID: usize = 4;
/// A merged period overlaid by more parts than this is merged again whatever their bytes (Q-12766).
const OVERLAID_MOST: usize = 32;
/// Overlaying parts of at least one part in this many of the merged part's bytes merge it again (Q-12766).
const OVERLAID_SHARE: u128 = 8;
/// The most inputs one merge of a merged period overlaid by more parts takes, each holding a file open while it runs
/// (Q-3135): beyond it a run of at most this many merges first, without roll-ups, and the rest next pass.
pub const MERGE_INPUTS: usize = 64;
/// Weeks and longer periods merge this long after they end.
const SETTLE: i64 = 2 * WEEK;

/// The periods a merged part spans (section 5 Merges).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// A UTC day.
    Day,
    /// A week from a Monday.
    Week,
    /// 13 weeks.
    Weeks13,
    /// 52 weeks.
    Weeks52,
}

impl Tier {
    const ALL: [Tier; 4] = [Tier::Day, Tier::Week, Tier::Weeks13, Tier::Weeks52];

    fn len(self) -> i64 {
        match self {
            Tier::Day => DAY,
            Tier::Week => WEEK,
            Tier::Weeks13 => 13 * WEEK,
            Tier::Weeks52 => 52 * WEEK,
        }
    }

    /// The period of this tier holding `t`, as `(start, length)`; `None` when its start is before the least
    /// instant.
    pub fn period(self, t: i64) -> Option<(i64, u64)> {
        let (len, origin) = match self {
            Tier::Day => (DAY, 0),
            _ => (self.len(), MONDAY),
        };
        let rem = (i128::from(t) - i128::from(origin)).rem_euclid(i128::from(len)) as i64;
        Some((t.checked_sub(rem)?, len as u64))
    }

    fn of(start: i64, len: u64) -> Option<Tier> {
        Tier::ALL
            .into_iter()
            .find(|t| t.len() as u64 == len && t.period(start).is_some_and(|p| p.0 == start))
    }

    fn due(self, start: i64, policy: &Policy) -> i64 {
        let wait = match self {
            Tier::Day => policy.late_window,
            _ => SETTLE,
        };
        start.saturating_add(self.len()).saturating_add(wait)
    }
}

/// The planner's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// After a day ends, how long late data is awaited before its day part is written.
    pub late_window: i64,
    /// How long entries finer than a quarter-hour are kept (`tree.minute_keep`, Q-1420).
    pub minute_keep: i64,
}

/// One merge: the inputs, the output periods (one part per period that keeps an entry), whether roll-ups are
/// recomputed, and the end at or before which finer-than-quarter-hour entries are dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Input `file_id`s, ascending.
    pub inputs: Vec<u64>,
    /// Output periods `(start, length)`, ascending and disjoint.
    pub periods: Vec<(i64, u64)>,
    /// Recompute every roll-up of the periods (T2); the inputs are then every live part of the periods.
    pub rollups: bool,
    /// Finer-than-quarter-hour entries ending at or before this are dropped.
    pub minute_from: i64,
}

/// The widest period holding `t` that has settled at `now` (its merge would be due): a rebuild writes one part per
/// such period, so the planner finds it already merged (section 5 Rebuild). A day when none has.
pub fn settled_period(t: i64, now: i64, policy: &Policy) -> Option<(i64, u64)> {
    Tier::ALL
        .into_iter()
        .rev()
        .filter_map(|tier| Some((tier, tier.period(t)?)))
        .find(|(tier, (start, _))| tier.due(*start, policy) <= now)
        .map(|(_, p)| p)
        .or_else(|| Tier::Day.period(t))
}

fn end(r: &PartRef) -> i64 {
    r.period_start.saturating_add(r.period_len as i64)
}

fn overlaps(r: &PartRef, start: i64, len: u64) -> bool {
    r.period_start < start.saturating_add(len as i64) && start < end(r)
}

fn inside(r: &PartRef, start: i64, len: u64) -> bool {
    start <= r.period_start && end(r) <= start.saturating_add(len as i64)
}

fn tier(r: &PartRef) -> Option<Tier> {
    (r.class != Class::Delta)
        .then(|| Tier::of(r.period_start, r.period_len))
        .flatten()
}

fn day(r: &PartRef) -> Option<i64> {
    let d = Tier::Day.period(r.period_start)?;
    inside(r, d.0, d.1).then_some(d.0)
}

/// Whether day `d`'s roll-ups are written: every roll-up span inside the day that the finest cover level covers is
/// covered at its own level. A day with nothing covered counts as merged, so it never waits on a day part (Q-1555).
fn merged(root: &Root, d: i64) -> bool {
    let Some(base) = cover_levels(&root.levels).last().copied() else {
        return true;
    };
    rollups(&root.levels)
        .into_iter()
        .filter(|(p, _)| DAY % p.width == 0)
        .all(|(p, _)| {
            (0..DAY / p.width)
                .filter_map(|i| {
                    let x = d.checked_add(i * p.width)?;
                    Some((x, x.checked_add(p.width)?))
                })
                .filter(|&(x, e)| covered(root, base.id, x, e))
                .all(|(x, e)| covered(root, p.id, x, e))
        })
}

/// The merges due under `root` at `now`, in order, each input in at most one (section 5 Merges): a part whose
/// period crosses a day boundary and is no merged period is split by day (Q-1553); a merged period past its late
/// window or settling time is merged again once overlaid by more than 32 parts, or by more than four of at least
/// an eighth of its largest part's bytes (Q-12766); a day past its late window and not merged gets its day part,
/// whatever its parts' class (Q-1820); eight deltas of a day, or two once the oldest is two hours old, merge into
/// one; weeks, 13 and 52 weeks merge two weeks after they end.
pub fn plan(root: &Root, now: i64, policy: &Policy) -> Vec<Plan> {
    let minute_from = now.saturating_sub(policy.minute_keep);
    let mut used: BTreeSet<u64> = BTreeSet::new();
    let mut plans: Vec<Plan> = Vec::new();
    let take = |plans: &mut Vec<Plan>,
                used: &mut BTreeSet<u64>,
                mut inputs: Vec<u64>,
                periods: Vec<(i64, u64)>,
                rollups: bool| {
        inputs.sort_unstable();
        used.extend(&inputs);
        plans.push(Plan {
            inputs,
            periods,
            rollups,
            minute_from,
        });
    };

    for r in &root.parts {
        if tier(r).is_some() || day(r).is_some() {
            continue;
        }
        let periods = if r.least_start < r.greatest_end {
            let Some((mut d, _)) = Tier::Day.period(r.least_start) else {
                continue;
            };
            let mut v = Vec::new();
            while d < r.greatest_end {
                v.push((d, DAY as u64));
                let Some(next) = d.checked_add(DAY) else {
                    break;
                };
                d = next;
            }
            v
        } else {
            Vec::new()
        };
        if interleaved(root, &[r.file_id], &periods).is_some() {
            continue;
        }
        take(&mut plans, &mut used, vec![r.file_id], periods, false);
    }

    for m in &root.parts {
        let Some(t) = tier(m) else { continue };
        if used.contains(&m.file_id) || now < t.due(m.period_start, policy) {
            continue;
        }
        if overlaid(root, m)
            && let Some(inputs) = whole(root, &used, m.period_start, m.period_len)
        {
            let period = vec![(m.period_start, m.period_len)];
            match oldest(root, &inputs, m) {
                Some(batch) => take(&mut plans, &mut used, batch, period, false),
                None => take(&mut plans, &mut used, inputs, period, true),
            }
        }
    }

    let days: BTreeSet<i64> = root
        .parts
        .iter()
        .filter(|r| !used.contains(&r.file_id))
        .filter_map(day)
        .collect();
    for d in days {
        let span = (d, DAY as u64);
        if !merged(root, d) && now >= Tier::Day.due(d, policy) {
            if let Some(inputs) = whole(root, &used, d, DAY as u64) {
                take(&mut plans, &mut used, inputs, vec![span], true);
            }
            continue;
        }
        if let Some(inputs) = deltas(root, &used, d, now) {
            take(&mut plans, &mut used, inputs, vec![span], false);
        }
    }

    for t in [Tier::Week, Tier::Weeks13, Tier::Weeks52] {
        let periods: BTreeSet<i64> = root
            .parts
            .iter()
            .filter(|r| !used.contains(&r.file_id) && tier(r).is_none_or(|x| x < t))
            .filter_map(|r| t.period(r.period_start).map(|p| p.0))
            .collect();
        for p in periods {
            let len = t.len() as u64;
            if now < t.due(p, policy) {
                continue;
            }
            let Some(inputs) = whole(root, &used, p, len) else {
                continue;
            };
            let parts: Vec<&PartRef> = root
                .parts
                .iter()
                .filter(|r| inputs.contains(&r.file_id))
                .collect();
            if parts.len() >= 2 && parts.iter().all(|r| tier(r) != Some(t)) {
                take(&mut plans, &mut used, inputs, vec![(p, len)], true);
            }
        }
    }
    plans
}

/// Whether the live parts inside `m`'s period are enough to merge it again. Of several merged parts of one period only
/// the largest is asked: a small one, such as a run of late deltas merged, would count the real base as its overlay. A
/// delta is never the base, however large (Q-12767).
fn overlaid(root: &Root, m: &PartRef) -> bool {
    let (mut parts, mut bytes) = (0, 0);
    for r in root.parts.iter().filter(|r| r.file_id != m.file_id) {
        let same = (r.period_start, r.period_len) == (m.period_start, m.period_len);
        // Of equal parts the one of the lowest id, so that the plan does not hang on the order of `root.parts`.
        let larger = (r.byte_len, m.file_id) > (m.byte_len, r.file_id);
        if same && r.class != Class::Delta && larger {
            return false;
        }
        if inside(r, m.period_start, m.period_len) {
            parts += 1;
            bytes += u128::from(r.byte_len);
        }
    }
    parts > OVERLAID_MOST || (parts > OVERLAID && bytes * OVERLAID_SHARE >= u128::from(m.byte_len))
}

/// The run of at most [`MERGE_INPUTS`] of `inputs`, every live part of the period of base `m`, to merge first when there
/// are more: the lowest in `seq`, or, where that would rewrite the base with less than its own bytes, the lowest on the
/// longer side of the base (Q-12768). It splits no `seq`, so no part outside it lies between its seqs. `None` to merge
/// them all.
fn oldest(root: &Root, inputs: &[u64], m: &PartRef) -> Option<Vec<u64>> {
    if inputs.len() <= MERGE_INPUTS {
        return None;
    }
    let mut parts: Vec<&PartRef> = root
        .parts
        .iter()
        .filter(|r| inputs.contains(&r.file_id))
        .collect();
    parts.sort_by_key(|r| (r.seq, r.file_id));
    // Q-3145, Q-12768: more than `OVERLAID_MOST` stay out besides the output, so whatever their bytes the period is
    // merged again, at last whole with roll-ups.
    let most = MERGE_INPUTS.min(parts.len() - OVERLAID_MOST - 1);
    let mut run = lowest(&parts, most)?;
    let rest = run.iter().filter(|r| r.file_id != m.file_id);
    let rest: u128 = rest.map(|r| u128::from(r.byte_len)).sum();
    if run.iter().any(|r| r.file_id == m.file_id) && u128::from(m.byte_len) > rest {
        let below = &parts[..parts.partition_point(|r| r.seq < m.seq)];
        let above = &parts[parts.partition_point(|r| r.seq <= m.seq)..];
        let side = if below.len() > above.len() {
            below
        } else {
            above
        };
        run = lowest(side, most)?;
    }
    Some(run.iter().map(|r| r.file_id).collect())
}

/// The first `most` of `parts`, in `seq` order, less those of a `seq` that goes on past them; `None` under two.
fn lowest<'a, 'r>(parts: &'a [&'r PartRef], most: usize) -> Option<&'a [&'r PartRef]> {
    let mut n = most.min(parts.len());
    while n > 1 && parts.get(n).is_some_and(|r| r.seq == parts[n - 1].seq) {
        n -= 1;
    }
    (n > 1).then(|| &parts[..n])
}

/// Every live part overlapping the period, when all are unused and inside it.
fn whole(root: &Root, used: &BTreeSet<u64>, start: i64, len: u64) -> Option<Vec<u64>> {
    let near: Vec<&PartRef> = root
        .parts
        .iter()
        .filter(|r| overlaps(r, start, len))
        .collect();
    let ok = !near.is_empty()
        && near
            .iter()
            .all(|r| !used.contains(&r.file_id) && inside(r, start, len));
    ok.then(|| near.iter().map(|r| r.file_id).collect())
}

/// The largest run of the day's unused deltas, consecutive in `seq` among the parts overlapping the day, when it is
/// due: eight, or two with the oldest's last entry two hours before `now`.
fn deltas(root: &Root, used: &BTreeSet<u64>, d: i64, now: i64) -> Option<Vec<u64>> {
    let mut near: Vec<&PartRef> = root
        .parts
        .iter()
        .filter(|r| overlaps(r, d, DAY as u64))
        .collect();
    near.sort_by_key(|r| (r.seq, r.file_id));
    let ok = |r: &PartRef| {
        r.class == Class::Delta && !used.contains(&r.file_id) && inside(r, d, DAY as u64)
    };
    let mut best: Vec<&PartRef> = Vec::new();
    let mut run: Vec<&PartRef> = Vec::new();
    for (i, r) in near.iter().enumerate() {
        let tied_with_blocker = near
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && o.seq == r.seq && !ok(o));
        if ok(r) && !tied_with_blocker {
            run.push(r);
        } else {
            run.clear();
        }
        if run.len() > best.len() {
            best = run.clone();
        }
    }
    let due = best.len() >= DELTAS
        || (best.len() >= 2 && best[0].greatest_end <= now.saturating_sub(DELTA_AGE));
    due.then(|| best.iter().map(|r| r.file_id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::set::QUARTER;

    #[test]
    fn weeks_start_on_monday_and_each_period_lies_inside_the_next() {
        let monday_2026_01_05 = 1_767_571_200_000_000_000;
        assert_eq!(
            Tier::Week.period(monday_2026_01_05 + DAY),
            Some((monday_2026_01_05, WEEK as u64))
        );
        let (s52, l52) = Tier::Weeks52.period(monday_2026_01_05).unwrap();
        let (s13, _) = Tier::Weeks13.period(monday_2026_01_05).unwrap();
        assert!(s52 <= s13 && s13 < s52 + l52 as i64);
        assert_eq!(QUARTER * 96, DAY);
    }
}
