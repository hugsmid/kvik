use std::collections::{BTreeMap, BTreeSet};

use kvik_log::header::{FileHeader, HEADER_LEN};

use super::merge_task::How;
use super::tests::{S, World, id, params, pos, t1};
use super::*;
use crate::level::{Level, MINUTE};
use crate::node::{Kind, Params, Value};
use crate::part::{self, Class, Entry, Part, Run};
use crate::root::{Covered, Floor, PartRef, Root};
use crate::set::{DAY, MERGE_INPUTS, Policy, QUARTER};

const POLICY: Policy = Policy {
    late_window: DAY,
    minute_keep: 7 * DAY,
};
/// Minutes kept, so that a merge's first winners are written.
const KEEP: Policy = Policy {
    late_window: DAY,
    minute_keep: 400 * DAY,
};

/// Three series every ten minutes over `days` UTC days, one checkpoint: a delta part per day.
fn days(days: i64) -> World {
    let mut w = World::new();
    let facts: Vec<(u64, i64, Option<f64>)> = (0..days * 144)
        .map(|i| (i as u64 % 3, i * 600 * S, Some(i as f64)))
        .collect();
    w.append(&facts);
    w.sync();
    w.checkpoint().unwrap();
    w.tick();
    w.wall += 20 * DAY;
    w
}

/// Every merge due, each stepped `budget` winners at a time; how many published.
fn merge_stepped(w: &mut World, policy: &Policy, budget: usize) -> usize {
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let mut n = 0;
    while let Some(mut m) = f.begin_merge(wall, policy, wall).unwrap() {
        while !f.merge_unit(&mut m, |_| Some(params()), budget).unwrap() {}
        assert!(f.finish_merge(m, |_| Some(params()), now).unwrap());
        n += 1;
    }
    n
}

#[test]
fn a_merge_stepped_one_winner_at_a_time_publishes_what_merge_due_publishes() {
    let mut a = days(9);
    let mut b = days(9);
    let (wall, now) = (a.wall, a.now);
    let n = a
        .files
        .as_mut()
        .unwrap()
        .merge_due(wall, &POLICY, |_| Some(params()), 64, wall, now)
        .unwrap();
    assert!(n >= 10, "day and week merges ran: {n}");
    assert_eq!(merge_stepped(&mut b, &POLICY, 1), n);
    assert_eq!(a.tree_files(), b.tree_files());
    b.check();
}

/// Three series every ten minutes over `days` UTC days in two checkpoints, so that each day has two deltas with
/// different `seq` and `through`.
fn days_in_two_checkpoints(days: i64) -> World {
    let mut w = World::new();
    for first in [true, false] {
        let facts: Vec<(u64, i64, Option<f64>)> = (0..days * 144)
            .map(|i| (i as u64 % 3, i * 600 * S, Some(i as f64)))
            .filter(|&(s, _, _)| (s == 0) == first)
            .collect();
        w.append(&facts);
        w.sync();
        w.checkpoint().unwrap();
    }
    w.tick();
    w.wall += 20 * DAY;
    w
}

/// Merges everything due at the world's wall time, checking each published part's header against its plan; the
/// number of merges and of those with several outputs.
fn merge_all_checking_headers(w: &mut World, policy: &Policy) -> (usize, usize) {
    let (wall, now) = (w.wall, w.now);
    let (mut merges, mut multi) = (0, 0);
    loop {
        let f = w.files.as_mut().unwrap();
        let Some(mut m) = f.begin_merge(wall, policy, wall).unwrap() else {
            return (merges, multi);
        };
        let inputs: Vec<Part> = m
            .plan()
            .inputs
            .iter()
            .map(|id| {
                let r = *f.root().parts.iter().find(|r| r.file_id == *id).unwrap();
                f.load(&r).unwrap()
            })
            .collect();
        let seq = inputs.iter().map(|p| p.seq).max().unwrap();
        let through = inputs.iter().map(|p| p.through).max().unwrap();
        let live: BTreeSet<u64> = f.root().parts.iter().map(|r| r.file_id).collect();
        while !f.merge_unit(&mut m, |_| Some(params()), 7).unwrap() {}
        assert!(f.finish_merge(m, |_| Some(params()), now).unwrap());
        let mut outs: Vec<PartRef> = f
            .root()
            .parts
            .iter()
            .filter(|r| !live.contains(&r.file_id))
            .copied()
            .collect();
        outs.sort_by_key(|r| r.period_start);
        for r in &outs {
            let p = f.load(r).unwrap();
            assert_eq!(
                (p.seq, p.through),
                (seq, through),
                "header of {}",
                r.file_id
            );
            assert_eq!(r.seq, seq);
        }
        assert!(outs.windows(2).all(|p| p[0].file_id < p[1].file_id));
        multi += usize::from(outs.len() > 1);
        merges += 1;
    }
}

#[test]
fn streamed_merges_publish_parts_headed_by_their_inputs_highest_seq_and_through() {
    let mut w = days_in_two_checkpoints(9);
    let (merges, _) = merge_all_checking_headers(&mut w, &POLICY);
    assert!(merges >= 10, "{merges}");
}

#[test]
fn a_streamed_merge_of_a_part_over_several_days_publishes_ids_rising_with_the_period() {
    let mut w = World::new();
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let day = wall - wall.rem_euclid(DAY);
    let levels = f.root().levels.clone();
    let entries = (0..3)
        .map(|i| {
            let q = day + i * DAY + QUARTER;
            Entry {
                start: q,
                stale: false,
                as_of: Default::default(),
                node: Some(node(q, QUARTER)),
            }
        })
        .collect();
    let part = Part {
        header: FileHeader::new(part::KIND, 1, f.take_file_id(), wall, id().store_id),
        seq: 4,
        class: Class::Delta,
        period_start: day,
        period_len: 3 * DAY as u64,
        through: pos(9),
        levels,
        runs: vec![Run {
            series: 0,
            level: 2,
            entries,
        }],
    };
    let written = f.write_parts(&[part]).unwrap();
    let root = f.root().clone();
    f.publish(root, written, wall, now).unwrap();
    w.wall += 20 * DAY;
    let (merges, multi) = merge_all_checking_headers(&mut w, &KEEP);
    assert!(merges >= 1 && multi >= 1, "merges {merges}, multi {multi}");
}

#[test]
fn a_merge_whose_plan_no_longer_holds_publishes_nothing_and_is_planned_again() {
    let mut w = days(2);
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let mut m = f.begin_merge(wall, &KEEP, wall).unwrap().unwrap();
    let day = m.plan().periods[0].0;
    assert!(!f.merge_unit(&mut m, |_| Some(params()), 3).unwrap());
    assert!(w.temporaries() > 0, "the merge's part is open");
    w.append(&[(0, day + 5 * QUARTER + 7 * S, Some(-9.0))]);
    w.sync();
    w.checkpoint().unwrap();
    let f = w.files.as_mut().unwrap();
    let before = f.root().clone();
    while !f.merge_unit(&mut m, |_| Some(params()), 64).unwrap() {}
    assert!(!f.finish_merge(m, |_| Some(params()), now).unwrap());
    assert_eq!(*f.root(), before, "nothing published");
    assert_eq!(w.temporaries(), 0);
    assert!(merge_stepped(&mut w, &KEEP, 64) > 0);
    w.check();
}

#[test]
fn a_merge_whose_plan_still_holds_publishes_after_a_checkpoint_of_another_day() {
    let mut w = days(2);
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let mut m = f.begin_merge(wall, &KEEP, wall).unwrap().unwrap();
    let (day, len) = m.plan().periods[0];
    assert!(!f.merge_unit(&mut m, |_| Some(params()), 3).unwrap());
    w.append(&[(0, day + len as i64 + 5 * QUARTER + 7 * S, Some(-9.0))]);
    w.sync();
    w.checkpoint().unwrap();
    let f = w.files.as_mut().unwrap();
    while !f.merge_unit(&mut m, |_| Some(params()), 64).unwrap() {}
    assert!(f.finish_merge(m, |_| Some(params()), now).unwrap());
    assert!(
        f.root()
            .parts
            .iter()
            .any(|r| (r.period_start, r.period_len) == (day, len) && r.class == Class::Merged)
    );
    w.check();
    t1(&w, w.files.as_ref().unwrap());
}

#[test]
fn a_merge_whose_periods_covered_changed_publishes_nothing() {
    let mut w = days(2);
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let mut m = f.begin_merge(wall, &KEEP, wall).unwrap().unwrap();
    let (day, _) = m.plan().periods[0];
    assert!(!f.merge_unit(&mut m, |_| Some(params()), 3).unwrap());
    let mut next = f.root().clone();
    next.covered.retain(|c| c.level != 1);
    next.covered.push(Covered {
        level: 1,
        from: day,
        to: day + QUARTER,
    });
    next.covered.sort_by_key(|c| (c.level, c.from));
    f.publish(next, Vec::new(), wall, now).unwrap();
    let before = f.root().clone();
    while !f.merge_unit(&mut m, |_| Some(params()), 64).unwrap() {}
    assert!(!f.finish_merge(m, |_| Some(params()), now).unwrap());
    assert_eq!(*f.root(), before);
    assert_eq!(w.temporaries(), 0);
}

/// Plans the first merge of `w`, steps it, publishes `change` of the root, and finishes: nothing may publish.
fn merge_abandoned_by(w: &mut World, change: impl FnOnce(&mut Root)) {
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let mut m = f.begin_merge(wall, &KEEP, wall).unwrap().unwrap();
    assert!(!f.merge_unit(&mut m, |_| Some(params()), 3).unwrap());
    let mut next = f.root().clone();
    change(&mut next);
    f.publish(next, Vec::new(), wall, now).unwrap();
    let before = f.root().clone();
    while !f.merge_unit(&mut m, |_| Some(params()), 64).unwrap() {}
    assert!(!f.finish_merge(m, |_| Some(params()), now).unwrap());
    assert_eq!(*f.root(), before);
    assert_eq!(w.temporaries(), 0);
}

#[test]
fn a_merge_whose_series_floors_changed_publishes_nothing() {
    let mut w = days(2);
    merge_abandoned_by(&mut w, |r| {
        r.floors.push(Floor {
            series: 0,
            seq: 1,
            rebuilding: false,
        });
    });
}

#[test]
fn a_merge_whose_global_floor_changed_publishes_nothing() {
    let mut w = days(2);
    merge_abandoned_by(&mut w, |r| r.floor += 1);
}

#[test]
fn holds_refuses_a_part_whose_seq_lies_between_the_inputs_when_completeness_is_unchanged() {
    let mut w = days_in_two_checkpoints(1);
    let f = w.files.as_mut().unwrap();
    let plan = crate::set::plan(f.root(), w.wall, &KEEP).remove(0);
    let mut parts = f.root().parts.clone();
    assert_eq!(plan.inputs.len(), 2, "{plan:?}");
    let (a, b) = (parts[0], parts[1]);
    assert!(a.seq < b.seq);
    let mut old = f.root().clone();
    let outside = PartRef {
        file_id: 100,
        seq: b.seq + 5,
        ..b
    };
    parts.push(outside);
    old.parts = parts;
    assert!(super::merge_task::holds(&old, &old, &plan));
    let mut now = old.clone();
    now.parts.push(PartRef {
        file_id: 101,
        seq: b.seq,
        least_series: a.least_series,
        greatest_series: a.greatest_series,
        ..b
    });
    assert!(!super::merge_task::holds(&old, &now, &plan));
}

#[test]
fn a_damaged_block_in_an_input_stops_the_merge_and_publishes_nothing() {
    let mut w = days(2);
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let plan = crate::set::plan(f.root(), wall, &POLICY).remove(0);
    let bad = plan.inputs[0];
    let path = f.dir().join(part_name(1, bad));
    let at = HEADER_LEN + 24;
    let byte = w.fs.read(&path).unwrap()[at];
    w.fs.poke(&path, at, &[byte ^ 0x5a]);
    let before = f.root().clone();
    let r = f.merge_due(wall, &POLICY, |_| Some(params()), 1, wall, now);
    assert!(
        matches!(r, Err(WriteError::Damaged(id)) if id == bad),
        "{r:?}"
    );
    assert_eq!(*f.root(), before);
    assert_eq!(w.temporaries(), 0);
}

#[test]
fn a_merge_dropped_in_hand_leaves_no_temporary_file() {
    let mut w = days(2);
    let wall = w.wall;
    let f = w.files.as_mut().unwrap();
    let mut m = f.begin_merge(wall, &KEEP, wall).unwrap().unwrap();
    assert!(!f.merge_unit(&mut m, |_| Some(params()), 5).unwrap());
    assert!(w.temporaries() > 0);
    drop(m);
    assert_eq!(w.temporaries(), 0);
}

fn node(start: i64, width: i64) -> crate::node::Node {
    let p = Params::new(Kind::Gauge, Some(width));
    crate::fold::fold(&p, start, start + width, &[(start + 1, Value::F64(1.0))])
}

#[test]
fn a_level_table_with_a_roll_up_below_its_child_is_merged_whole() {
    let levels = vec![
        Level {
            id: 1,
            width: 120 * MINUTE,
        },
        Level {
            id: 2,
            width: QUARTER,
        },
    ];
    assert!(!crate::set::merge_stream::streams(&levels));
    let mut w = World::new();
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let day = wall - wall.rem_euclid(DAY);
    let parts: Vec<Part> = (0..2)
        .map(|i| {
            let q = day + i * QUARTER;
            Part {
                header: FileHeader::new(part::KIND, 1, f.take_file_id(), wall, id().store_id),
                seq: 1 + i as u64,
                class: Class::Delta,
                period_start: day,
                period_len: DAY as u64,
                through: Default::default(),
                levels: levels.clone(),
                runs: vec![Run {
                    series: 0,
                    level: 2,
                    entries: vec![Entry {
                        start: q,
                        stale: false,
                        as_of: Default::default(),
                        node: Some(node(q, QUARTER)),
                    }],
                }],
            }
        })
        .collect();
    let written = f.write_parts(&parts).unwrap();
    let mut root = f.root().clone();
    root.levels = levels;
    root.covered = vec![Covered {
        level: 2,
        from: day,
        to: day + DAY,
    }];
    f.publish(root, written, wall, now).unwrap();
    let at = day + 12 * 60 * MINUTE;
    let m = f.begin_merge(at, &POLICY, at).unwrap().unwrap();
    assert!(matches!(m.how, How::Whole(_)));
    assert!(f.finish_merge(m, |_| Some(params()), now).unwrap());
    let live: BTreeSet<u64> = f.root().parts.iter().map(|r| r.file_id).collect();
    assert_eq!(live.len(), 1, "the deltas merged into one part");
    let r = f.root().parts[0];
    assert!(f.load(&r).is_some());
}

/// [`partial_parts_of_walks`] with a walk a day.
fn partial_parts_of_a_year(n: i64) -> World {
    partial_parts_of_walks(&vec![1; usize::try_from(n).unwrap()])
}

/// Three series every ten minutes over days of the 52-week period from day 4, checkpointed, then each walk of
/// `walks` days rebuilt into a part of that settled period retiring its deltas, as a backfill leaves it (Q-3071).
pub(super) fn partial_parts_of_walks(walks: &[i64]) -> World {
    let n: i64 = walks.iter().sum();
    let mut w = World::new();
    let facts: Vec<(u64, i64, Option<f64>)> = (10 * 144..(10 + n) * 144)
        .map(|i| (i as u64 % 3, i * 600 * S, Some(i as f64)))
        .collect();
    w.append(&facts);
    w.sync();
    w.checkpoint().unwrap();
    w.wall = 400 * DAY;
    let year = (4 * DAY, (364 * DAY) as u64);
    let mut d = 10;
    for &days in walks {
        let f = w.files.as_ref().unwrap();
        let root = f.root().clone();
        let retire: Vec<u64> = root
            .parts
            .iter()
            .filter(|r| {
                (d * DAY..(d + days) * DAY).contains(&r.period_start) && r.period_len == DAY as u64
            })
            .map(|r| r.file_id)
            .collect();
        let cur = w.current(root.checkpoint);
        let mut r = Rebuild {
            retire,
            ..Rebuild::default()
        };
        for s in 0..3 {
            let facts = World::facts_in(&cur, s, d * DAY, (d + days) * DAY);
            let levels = folded_levels(&root.levels);
            for (l, e) in series_entries(&root.levels, &levels, &params(), &facts, |l, a, b| {
                crate::set::covered(&root, l, a, b)
            }) {
                r.add(year, s, l, e);
            }
        }
        let (wall, now) = (w.wall, w.now);
        w.files
            .as_mut()
            .unwrap()
            .rebuild(root.checkpoint, r, wall, now)
            .unwrap();
        d += days;
    }
    w
}

/// The visible state of `w` after one merge of every live part of `period` with roll-ups, whatever their number.
fn merged_uncapped(w: &World, period: (i64, u64)) -> BTreeMap<crate::set::Key, crate::set::Seen> {
    let f = w.files.as_ref().unwrap();
    let root = f.root().clone();
    let parts: Vec<Part> = f
        .read_parts()
        .into_iter()
        .map(|(_, p)| p.unwrap())
        .collect();
    let plan = crate::set::Plan {
        inputs: root.parts.iter().map(|r| r.file_id).collect(),
        periods: vec![period],
        rollups: true,
        minute_from: w.wall - POLICY.minute_keep,
    };
    let out =
        crate::set::merge(&root, &parts, &plan, &parts[0].header, |_| Some(params())).unwrap();
    let refs: Vec<PartRef> = out
        .iter()
        .map(|p| crate::set::part_ref(p, &p.encode().unwrap()))
        .collect();
    let next = crate::set::next_root(&root, &plan, &refs, w.wall);
    crate::set::visible(&next, &out).unwrap()
}

fn year(r: &PartRef) -> bool {
    r.period_len == (364 * DAY) as u64
}

/// `n` partial parts of a settled 52-week period merge as [`capped`] says.
fn merges_in_capped_batches_to_the_uncapped_result(n: i64) {
    let w = partial_parts_of_a_year(n);
    assert_eq!(
        w.files
            .as_ref()
            .unwrap()
            .root()
            .parts
            .iter()
            .filter(|r| year(r))
            .count(),
        usize::try_from(n).unwrap()
    );
    capped(w);
}

/// Q-3135: the parts of the settled 52-week period merge in batches of at most [`MERGE_INPUTS`] inputs to the visible
/// state one uncapped merge gives, in one part, and T1. The inputs of each merge.
fn capped(mut w: World) -> Vec<Vec<u64>> {
    let uncapped = merged_uncapped(&w, (4 * DAY, (364 * DAY) as u64));
    let (wall, now) = (w.wall, w.now);
    let f = w.files.as_mut().unwrap();
    let mut merges = Vec::new();
    loop {
        let plans = crate::set::plan(f.root(), wall, &POLICY);
        let Some(mut m) = f.begin_merge(wall, &POLICY, wall).unwrap() else {
            break;
        };
        while !f.merge_unit(&mut m, |_| Some(params()), 64).unwrap() {}
        assert!(f.finish_merge(m, |_| Some(params()), now).unwrap());
        merges.push(plans[0].inputs.clone());
    }
    let widest = merges.iter().map(Vec::len).max().unwrap();
    assert!(
        widest <= MERGE_INPUTS,
        "a merge planned {widest} inputs, above {MERGE_INPUTS}"
    );
    assert!(merges.len() >= 2, "merged in batches: {merges:?}");
    let parts: Vec<Part> = f
        .read_parts()
        .into_iter()
        .map(|(_, p)| p.unwrap())
        .collect();
    assert_eq!(crate::set::visible(f.root(), &parts).unwrap(), uncapped);
    assert_eq!(f.root().parts.iter().filter(|r| year(r)).count(), 1);
    w.check();
    merges
}

/// Q-12768: late facts over the days of one large part, each checkpoint's over the last's too, merge among themselves
/// first, the large part once at the end.
#[test]
fn late_parts_over_a_large_part_merge_first_without_it_to_the_uncapped_result() {
    let mut w = partial_parts_of_walks(&[340]);
    let base = *w
        .files
        .as_ref()
        .unwrap()
        .root()
        .parts
        .iter()
        .find(|r| year(r))
        .unwrap();
    for i in 0..70 {
        let at = |k: i64| (10 + i / 2) * DAY + k * 3 * 3_600 * S;
        let facts: Vec<_> = (0..6)
            .map(|k| {
                (
                    k as u64 % 3,
                    at(k),
                    (k != 5).then_some((1_000 * i + k) as f64),
                )
            })
            .collect();
        w.append(&facts);
        w.sync();
        w.checkpoint().unwrap();
    }
    let merges = capped(w);
    let (last, first) = merges.split_last().unwrap();
    assert!(last.contains(&base.file_id));
    assert!(
        first.iter().all(|m| !m.contains(&base.file_id)),
        "{merges:?}"
    );
}

#[test]
fn the_partial_parts_of_a_period_merge_in_capped_batches_to_the_uncapped_result() {
    merges_in_capped_batches_to_the_uncapped_result(100);
}

/// Q-3145: a first batch of the cap would leave a few small parts, too few to merge the period again.
#[test]
fn parts_just_over_the_cap_merge_in_batches_to_the_uncapped_result() {
    for n in [65, 66, 68] {
        merges_in_capped_batches_to_the_uncapped_result(n);
    }
}

/// Q-3145: two full batches would leave as few.
#[test]
fn parts_just_over_twice_the_cap_merge_in_batches_to_the_uncapped_result() {
    merges_in_capped_batches_to_the_uncapped_result(130);
}

/// The first merge `set::plan` gives over the year's parts of `w` with their `seq`s set by `seq(rank)`, rank by
/// ascending `seq`: its input count and whether it recomputes roll-ups.
fn first_plan(w: &World, seq: impl Fn(usize) -> u64) -> (usize, bool) {
    let mut root = w.files.as_ref().unwrap().root().clone();
    root.parts.sort_by_key(|r| r.seq);
    for (i, r) in root.parts.iter_mut().enumerate() {
        r.seq = seq(i);
    }
    root.parts.sort_by_key(|r| r.file_id);
    let p = crate::set::plan(&root, w.wall, &POLICY).remove(0);
    (p.inputs.len(), p.rollups)
}

/// Q-3135: a batch stops short of a tie in `seq` rather than split it; exactly `MERGE_INPUTS` parts, or one tie of
/// them all, merge whole with roll-ups.
#[test]
fn a_capped_batch_splits_no_seq_and_the_cap_or_one_tie_merges_whole() {
    let w = partial_parts_of_a_year(100);
    let base = 1_000;
    let tied = |i: usize| {
        base + if i == MERGE_INPUTS {
            i as u64 - 1
        } else {
            i as u64
        }
    };
    assert_eq!(first_plan(&w, tied), (MERGE_INPUTS - 1, false));
    assert_eq!(first_plan(&w, |_| base), (100, true));
    let at_cap = partial_parts_of_a_year(MERGE_INPUTS as i64);
    assert_eq!(
        first_plan(&at_cap, |i| base + i as u64),
        (MERGE_INPUTS, true)
    );
}
