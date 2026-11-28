use std::collections::BTreeSet;

use kvik_log::header::{FileHeader, HEADER_LEN};

use super::merge_task::How;
use super::tests::{S, World, id, params, t1};
use super::*;
use crate::level::{Level, MINUTE};
use crate::node::{Kind, Params, Value};
use crate::part::{self, Class, Entry, Part, Run};
use crate::root::Covered;
use crate::set::{DAY, Policy, QUARTER};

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
