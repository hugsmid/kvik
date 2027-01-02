use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use kvik_log::fs::Fs;
use kvik_model as km;
use kvik_tree::root::Root;
use kvik_tree::set::{self, DAY, Key, Seen};
use kvik_tree::write::{DIR, part_name};

use proptest::prelude::*;

use super::job::INTERVAL;
use super::tests::{
    HANG, Store, assert_t1, history, is_root, later, step_job_within, tree_state, wait_started,
};
use crate::durable::{lock, windows};
use crate::env::MemFs;
use crate::types::Intent;

/// Advances the clock an interval at a time until the newest root on disk satisfies `done`; returns the number of
/// intervals. With `lockstep`, each interval waits for the job to have stepped at the new time, so the count is the
/// job's (the job thread wakes about once a second, so only for short waits); without, the clock runs at most
/// [`LEAD`] intervals ahead of the job, so a slow runner sees the steps a fast one does.
fn advance_until(st: &Store, what: &str, lockstep: bool, done: impl Fn(&Root) -> bool) -> usize {
    let deadline = Instant::now() + HANG;
    let mut steps = 0;
    loop {
        steps += 1;
        step_job_within(st, if lockstep { 0 } else { LEAD }, deadline);
        let has_root = st
            .fs
            .read_dir(&st.dir.join(DIR))
            .is_ok_and(|es| es.iter().any(|e| is_root(&e.name)));
        if has_root && done(&newest_root(&st.fs, &st.dir)) {
            return steps;
        }
        assert!(
            Instant::now() < deadline,
            "no root where {what}: {:?}",
            st.w.health()
        );
    }
}

/// How far the clock may run ahead of the job without lockstep: about what one wake of the job thread spans when
/// a fast runner advances an interval every 30 ms.
const LEAD: u32 = 32;

pub(super) fn step_until(st: &Store, what: &str, done: impl Fn(&Root) -> bool) -> usize {
    advance_until(st, what, false, done)
}

/// The newest root in the directory; listed again where the job has replaced and removed it meanwhile.
pub(super) fn newest_root(fs: &MemFs, dir: &Path) -> Root {
    let tree = dir.join(DIR);
    loop {
        let names = fs.read_dir(&tree).unwrap().into_iter().map(|e| e.name);
        let name = names.filter(|n| is_root(n)).max().unwrap();
        match kvik_tree::write::read_file(fs, &tree.join(name), kvik_log::fs::NO_LIMIT) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            r => return Root::decode(&r.unwrap()).unwrap(),
        }
    }
}

fn model_params(st: &Store) -> km::summary::Params {
    let d = lock(&st.w.decider);
    windows::params(&d.registry.get(st.id.0).unwrap().def)
}

/// Every visible node equals the model's over the test's readings: levels 1 and 2 and the roll-ups (Q-1421); and
/// every non-empty model node of a level `root` covers is visible.
pub(super) fn assert_model(st: &Store, root: &Root, vis: &BTreeMap<Key, Seen>) {
    let rs: Vec<(i64, km::types::Value)> = st
        .current
        .iter()
        .filter_map(|(&t, v)| v.map(|v| (t, km::types::Value::Num(v))))
        .collect();
    let tree = km::tree::SeriesTree::build(model_params(st), &rs);
    for (&(_, level, start), seen) in vis {
        let got = crate::fold::model_node(seen.node.clone().expect("a node"), &[]);
        let want = match level {
            1 => Some(tree.node(0, start)),
            2 => Some(tree.node(1, start)),
            3 => tree.rollup(km::tree::ROLLUPS[0], start),
            4 => tree.rollup(km::tree::ROLLUPS[1], start),
            _ => None,
        };
        assert_eq!(Some(got), want, "level {level} at {start}");
    }
    let mut want: Vec<(u8, i64)> = Vec::new();
    for (model, level) in [(0, 1u8), (1, 2)] {
        if tree.stores(model) {
            want.extend(
                tree.stored(model)
                    .filter(|n| n.count > 0)
                    .map(|n| (level, n.start)),
            );
        }
    }
    if tree.stores(1) {
        for (w, level) in [(km::tree::ROLLUPS[0], 3u8), (km::tree::ROLLUPS[1], 4)] {
            want.extend(
                tree.stored(1)
                    .filter(|n| n.count > 0)
                    .map(|n| (level, n.start - n.start.rem_euclid(w))),
            );
        }
    }
    for (level, start) in want {
        let Some(w) = root.levels.iter().find(|x| x.id == level).map(|x| x.width) else {
            continue;
        };
        if set::covered(root, level, start, start + w) {
            assert!(
                vis.keys().any(|k| k.1 == level && k.2 == start),
                "level {level} at {start} is covered but missing"
            );
        }
    }
}

pub(super) fn remove_tree(fs: &MemFs, dir: &Path) {
    let tree = dir.join(DIR);
    for e in fs.read_dir(&tree).unwrap() {
        fs.remove_file(&tree.join(&e.name)).unwrap();
    }
}

fn day_of(st: &Store) -> i64 {
    let t = *st.current.keys().next().unwrap();
    t - t.rem_euclid(DAY)
}

#[test]
fn a_retired_series_is_rebuilt_at_the_next_step_and_served_again() {
    let mut st = Store::new("reserved");
    // A stop finding the files unstarted takes a whole interval step, whose maintenance rebuilds and closes the floor
    // pinned open at the stop (Q-1428); the thread's start before the retirement leaves the stop a checkpoint.
    wait_started(&st);
    history(&mut st);
    let p = st.params();
    let id = st.id;
    let t = st.clock.wall();
    crate::durable::read::chunk_rig::moving(&st.clock, || st.w.retire(id, t).unwrap());
    st.stop();
    assert!(tree_state(&st.fs, &st.dir).0.floors[0].rebuilding);
    st.reopen();
    step_until(&st, "the floor is closed", |r| {
        r.floors.iter().all(|f| !f.rebuilding)
    });
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert_eq!(root.floors.len(), 1);
    assert!(!vis.is_empty());
    assert_t1(&p, id.0, &st.current, &vis);
}

#[test]
fn a_damaged_part_is_rebuilt_at_the_first_scrub_after_a_start() {
    let mut st = Store::new("scrub");
    history(&mut st);
    let p = st.params();
    st.stop();
    let (root, _) = tree_state(&st.fs, &st.dir);
    let bad = root.parts[0];
    let path = st
        .dir
        .join(DIR)
        .join(part_name(root.header.generation, bad.file_id));
    st.fs
        .poke(&path, (bad.byte_len / 2) as usize, &[0xff, 0x00, 0xff]);
    st.reopen();
    let steps = advance_until(&st, "the damaged part is replaced", true, |r| {
        !r.parts.iter().any(|x| x.file_id == bad.file_id)
    });
    assert!(
        steps <= 4,
        "found by the scrub, not by a merge a day later: {steps} steps"
    );
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(
        root.retired.iter().any(|x| x.file_id == bad.file_id)
            || !root.parts.iter().any(|x| x.file_id == bad.file_id)
    );
    assert_t1(&p, st.id.0, &st.current, &vis);
}

/// T3 against the live store: checkpoints, merges with roll-ups, late data into a merged day and a kill, then the
/// same log backfilled into an empty tree; both equal the model.
#[test]
fn a_backfill_reaches_full_cover_and_equals_the_live_tree_after_merges_and_a_kill() {
    let mut st = Store::new("backfill");
    history(&mut st);
    let d0 = day_of(&st);
    st.w.reader().unwrap();
    step_until(&st, "the first day's roll-ups are written", |r| {
        set::covered(r, 4, d0, d0 + DAY)
    });
    let late = (st.clock.wall().0 - (d0 + 13 * 3_600_000_000_000)) / 1_000_000_000;
    let late = u64::try_from(late).unwrap();
    st.emit(
        Intent::Normal,
        &[(late, Some(42.0)), (late + 600, Some(-1.0))],
    );
    let copy = st.fs.snapshot();
    st.stop();
    st.fs = copy;
    st.reopen();
    st.w.reader().unwrap();
    st.emit(Intent::Revise, &[(late, Some(43.0))]);
    // The scan's checkpoint is due at once (Q-2521) and may already cover the revision: wait on K, not a newer root.
    let mark = st.synced();
    step_until(&st, "a checkpoint through the revision", |r| {
        r.checkpoint >= mark
    });
    st.stop();
    let (live_root, live) = tree_state(&st.fs, &st.dir);
    assert!(live.keys().any(|k| k.1 == 4), "a day roll-up is visible");
    assert_model(&st, &live_root, &live);

    let fresh = st.fs.snapshot();
    remove_tree(&fresh, &st.dir);
    st.fs = fresh;
    st.reopen();
    st.w.reader().unwrap();
    step_until(&st, "the quarter-hour level covers everything", |r| {
        set::covered(r, 2, i64::MIN / 2, i64::MAX / 2)
    });
    st.stop();
    let (root, rebuilt) = tree_state(&st.fs, &st.dir);
    assert_model(&st, &root, &rebuilt);
    let both = |m: &BTreeMap<Key, Seen>| -> BTreeMap<Key, Seen> {
        m.iter()
            .filter(|&(&(_, l, s), _)| {
                let w = root.levels.iter().find(|x| x.id == l).unwrap().width;
                set::covered(&root, l, s, s + w) && set::covered(&live_root, l, s, s + w)
            })
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    };
    assert_eq!(live_root.checkpoint, root.checkpoint);
    assert_eq!(both(&live), both(&rebuilt), "T3: as_of included");
    assert!(both(&live).keys().any(|k| k.1 == 4));
}

#[test]
fn a_damaged_part_of_a_merged_day_is_rebuilt_when_late_data_arrives() {
    let mut st = Store::new("late-damage");
    history(&mut st);
    let d0 = day_of(&st);
    st.w.reader().unwrap();
    step_until(&st, "the first day's roll-ups are written", |r| {
        set::covered(r, 4, d0, d0 + DAY)
    });
    let late = (st.clock.wall().0 - (d0 + 13 * 3_600_000_000_000)) / 1_000_000_000;
    let late = u64::try_from(late).unwrap();
    st.stop();
    let (root, _) = tree_state(&st.fs, &st.dir);
    let bad = *root
        .parts
        .iter()
        .find(|p| p.period_start <= d0 && d0 < p.period_start + p.period_len as i64)
        .unwrap();
    let path = st
        .dir
        .join(DIR)
        .join(part_name(root.header.generation, bad.file_id));
    st.fs
        .poke(&path, (bad.byte_len / 2) as usize, &[0xff, 0x00, 0xff]);
    st.reopen();
    st.w.reader().unwrap();
    st.emit(Intent::Normal, &[(late, Some(42.0))]);
    let k0 = root.checkpoint;
    step_until(
        &st,
        "the damaged part is replaced after a checkpoint",
        |r| r.checkpoint > k0 && !r.parts.iter().any(|x| x.file_id == bad.file_id),
    );
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert_model(&st, &root, &vis);
}

#[test]
fn a_checkpoint_that_meets_a_damaged_part_repairs_it_at_the_same_step_not_at_the_next_scrub() {
    let mut st = Store::new("live-damage");
    history(&mut st);
    let d0 = day_of(&st);
    st.w.reader().unwrap();
    step_until(&st, "the first day's roll-ups are written", |r| {
        set::covered(r, 4, d0, d0 + DAY)
    });
    let root = newest_root(&st.fs, &st.dir);
    let bad = *root
        .parts
        .iter()
        .find(|p| p.period_start <= d0 && d0 < p.period_start + p.period_len as i64)
        .unwrap();
    let path = st
        .dir
        .join(DIR)
        .join(part_name(root.header.generation, bad.file_id));
    let late_t = d0 + 13 * 3_600_000_000_000;
    // Block reads (Q-2431): the damage is put where the late reading's day roll-up reads its two-hour children.
    let file = kvik_tree::part::PartFile::open(
        st.fs.open(&path, kvik_log::fs::OpenMode::Read).unwrap(),
        &bad,
    )
    .unwrap();
    let block = file.blocks(u64::from(st.id.0), 3, d0, d0 + DAY).unwrap()[0];
    drop(file);
    st.fs.poke(
        &path,
        (block.offset + u64::from(block.len) / 2) as usize,
        &[0xff, 0x00, 0xff],
    );
    let late = (st.clock.wall().0 - late_t) / 1_000_000_000;
    st.emit(
        Intent::Normal,
        &[(u64::try_from(late).unwrap(), Some(42.0))],
    );
    let steps = advance_until(&st, "the damaged part is replaced", true, |r| {
        r.checkpoint > root.checkpoint && !r.parts.iter().any(|x| x.file_id == bad.file_id)
    });
    assert!(
        steps <= 2,
        "repaired by the checkpoint's step: {steps} steps"
    );
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert_model(&st, &root, &vis);
}

#[test]
fn a_floor_close_over_a_merged_day_equals_the_model_with_rollups() {
    let mut st = Store::new("floor-model");
    history(&mut st);
    let d0 = day_of(&st);
    st.w.reader().unwrap();
    step_until(&st, "the first day's roll-ups are written", |r| {
        set::covered(r, 4, d0, d0 + DAY)
    });
    let id = st.id;
    let t = st.clock.wall();
    crate::durable::read::chunk_rig::moving(&st.clock, || st.w.retire(id, t).unwrap());
    step_until(&st, "the floor is opened and closed", |r| {
        r.floors.len() == 1 && r.floors.iter().all(|f| !f.rebuilding)
    });
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(set::covered(&root, 4, d0, d0 + DAY));
    assert!(vis.keys().any(|k| k.1 == 4), "the day's roll-up is rebuilt");
    assert_model(&st, &root, &vis);
}

/// A store of readings every 20 minutes over `[0, 3)` and `[8, 9)` days before now whose tree is removed, reopened so
/// that the walk backfills it, the gap included.
fn without_tree(name: &str) -> Store {
    let mut st = Store::new(name);
    let rs: Vec<(u64, Option<f64>)> = (0..216u64)
        .chain(576..648)
        .map(|k| (k * 1_200 + 7, (k % 11 != 3).then_some(k as f64 / 8.0)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.stop();
    remove_tree(&st.fs, &st.dir);
    st.reopen();
    st
}

pub(super) fn covers_everything(r: &Root) -> bool {
    set::covered(r, 2, i64::MIN / 2, i64::MAX / 2)
}

/// Steps until the tree covers everything and the job rests.
pub(super) fn walk_to_rest(st: &Store) {
    let j = st.w.tree.clone().unwrap();
    st.w.reader().unwrap();
    let mut now = later(2 * INTERVAL);
    for i in 0.. {
        assert!(i < 20_000, "the walk never ended: {:?}", st.w.health());
        j.step(st.synced(), now, false);
        let has_root = st
            .fs
            .read_dir(&st.dir.join(DIR))
            .is_ok_and(|es| es.iter().any(|e| is_root(&e.name)));
        if j.in_hand().is_none() && has_root && covers_everything(&newest_root(&st.fs, &st.dir)) {
            return;
        }
        now = later(Duration::from_secs(1));
    }
}

#[test]
fn a_backfill_walk_in_bounded_units_crosses_a_gap_and_equals_the_model() {
    let st = without_tree("walk-gap");
    let j = st.w.tree.clone().unwrap();
    j.unit_cost(Some(Duration::from_millis(10)));
    walk_to_rest(&st);
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(covers_everything(&root));
    assert!(vis.keys().any(|k| k.1 == 4), "a day roll-up is visible");
    assert_model(&st, &root, &vis);
}

proptest! {
    #[test]
    fn a_backfill_walk_stopped_or_killed_anywhere_with_late_facts_between_ends_equal_to_the_model(
        unit_ms in prop::sample::select(vec![0u64, 3, 10, 30]),
        plan in prop::collection::vec((any::<bool>(), 0u8..4), 0..40),
        kill in any::<bool>(),
    ) {
        let mut st = without_tree("walk-any");
        let j = st.w.tree.clone().unwrap();
        j.unit_cost((unit_ms > 0).then(|| Duration::from_millis(unit_ms)));
        st.w.reader().unwrap();
        let mut now = later(2 * INTERVAL);
        for (i, &(interval, commit)) in plan.iter().enumerate() {
            j.step(st.synced(), now, false);
            let i = i as u64;
            match commit {
                1 => st.emit(Intent::Normal, &[(86_400 + i * 977, Some(i as f64))]),
                2 => st.emit(Intent::Normal, &[(9 + i, Some(-(i as f64)))]),
                3 => st.emit(Intent::Normal, &[(20 * 86_400 + i, Some(0.5))]),
                _ => {}
            }
            now = later(if interval { INTERVAL } else { Duration::from_millis(500) });
        }
        if kill {
            let copy = st.fs.snapshot();
            st.w.shutdown().unwrap();
            st.fs = copy;
        } else {
            st.w.shutdown().unwrap();
        }
        st.reopen();
        st.w.tree.clone().unwrap().unit_cost(None);
        walk_to_rest(&st);
        st.stop();
        let (root, vis) = tree_state(&st.fs, &st.dir);
        prop_assert!(covers_everything(&root));
        assert_model(&st, &root, &vis);
    }
}

#[test]
fn a_late_fact_below_a_probe_answered_by_the_latest_time_drops_the_walk() {
    late_fact_while_probing_8_days("late-below-probe", |wall, _| {
        wall - (5 * 86_400 + 1_000) * 1_000_000_000
    });
}

#[test]
fn a_late_fact_in_the_lowest_quarter_of_a_probe_answered_by_the_latest_time_drops_the_walk() {
    late_fact_while_probing_8_days("late-lowest-quarter", |_, from| {
        from - 8 * DAY + 1_000_000_000
    });
}

/// Steps a backfill over 1 d of facts until it probes the 8 d window, writes one fact at `at(wall, from)` and
/// checks the walk's result holds it.
fn late_fact_while_probing_8_days(name: &str, at: impl Fn(i64, i64) -> i64) {
    let mut st = Store::new(name);
    let rs: Vec<(u64, Option<f64>)> = (576..648u64)
        .map(|k| (k * 1_200 + 7, Some(k as f64 / 8.0)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.stop();
    remove_tree(&st.fs, &st.dir);
    st.reopen();
    let j = st.w.tree.clone().unwrap();
    j.unit_cost(Some(Duration::from_millis(30)));
    st.w.reader().unwrap();
    let mut now = later(2 * INTERVAL);
    let from = (0..)
        .find_map(|i| {
            assert!(i < 5_000, "never probed the 8 day window");
            j.step(st.synced(), now, false);
            now = later(Duration::from_secs(1));
            j.probed()
                .and_then(|(w, n, from)| (w == 8 * DAY && n >= 1).then_some(from))
        })
        .unwrap();
    let wall = st.clock.wall().0;
    let t = at(wall, from);
    let ago = u64::try_from((wall - t).div_euclid(1_000_000_000)).unwrap();
    st.emit(Intent::Normal, &[(ago, Some(42.0))]);
    walk_to_rest(&st);
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(covers_everything(&root));
    let t = wall - i64::try_from(ago).unwrap() * 1_000_000_000;
    let has = |level: u8, w: i64| {
        vis.keys()
            .any(|k| k.1 == level && k.2 == t - t.rem_euclid(w))
    };
    let got = (has(2, set::QUARTER), has(3, 8 * set::QUARTER), has(4, DAY));
    assert_eq!(
        got,
        (true, true, true),
        "(quarter, 2 h, day) nodes over the late fact"
    );
    assert_model(&st, &root, &vis);
}

/// The visible nodes `live` and `rebuilt` both cover, which must be equal, `as_of` included (T3).
pub(super) fn assert_t3(live: &(Root, BTreeMap<Key, Seen>), rebuilt: &(Root, BTreeMap<Key, Seen>)) {
    assert_eq!(live.0.checkpoint, rebuilt.0.checkpoint);
    assert_same_nodes(live, rebuilt);
}

/// [`assert_t3`] for trees whose checkpoints only entries that are not facts lie between.
pub(super) fn assert_same_nodes(
    live: &(Root, BTreeMap<Key, Seen>),
    rebuilt: &(Root, BTreeMap<Key, Seen>),
) {
    let both = |m: &BTreeMap<Key, Seen>| -> BTreeMap<Key, Seen> {
        m.iter()
            .filter(|&(&(_, l, s), _)| {
                let w = rebuilt.0.levels.iter().find(|x| x.id == l).unwrap().width;
                set::covered(&rebuilt.0, l, s, s + w) && set::covered(&live.0, l, s, s + w)
            })
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    };
    assert!(!both(&live.1).is_empty());
    assert_eq!(both(&live.1), both(&rebuilt.1), "T3: as_of included");
}

/// The same store backfilled from no tree, to full cover of the quarter-hour level.
pub(super) fn rebuilt(st: &mut Store) -> (Root, BTreeMap<Key, Seen>) {
    let fresh = st.fs.snapshot();
    remove_tree(&fresh, &st.dir);
    st.fs = fresh;
    st.reopen();
    st.w.reader().unwrap();
    step_until(st, "the rebuild covers the quarter-hour level", |r| {
        set::covered(r, 2, i64::MIN / 2, i64::MAX / 2)
    });
    st.stop();
    tree_state(&st.fs, &st.dir)
}

#[test]
fn a_store_written_with_the_tree_on_then_off_then_on_ends_equal_to_a_rebuild() {
    let mut st = Store::new("on-off-on");
    history(&mut st);
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.clock.advance(Duration::from_secs(600));
    st.reopen_with(false);
    st.emit(Intent::Normal, &[(7_000, Some(5.0)), (5, Some(6.0))]);
    st.emit(Intent::Revise, &[(7_300 - 61, Some(-8.0)), (6_000, None)]);
    st.stop();
    assert_eq!(
        tree_state(&st.fs, &st.dir).0.seq,
        first.seq,
        "no root while off"
    );
    st.reopen();
    st.emit(Intent::Normal, &[(2, Some(1.25))]);
    st.stop();
    let live = tree_state(&st.fs, &st.dir);
    assert!(live.0.checkpoint > first.checkpoint);
    assert_t1(&st.params(), st.id.0, &st.current, &live.1);
    assert_model(&st, &live.0, &live.1);
    let rebuilt = rebuilt(&mut st);
    assert_model(&st, &rebuilt.0, &rebuilt.1);
    assert_t3(&live, &rebuilt);
}

#[test]
fn a_start_past_scan_max_discards_it() {
    let mut st = Store::new("far-behind");
    history(&mut st);
    st.stop();
    let (first, _) = tree_state(&st.fs, &st.dir);
    st.reopen_with(false);
    let rs: Vec<(u64, Option<f64>)> = (0..200u64)
        .map(|k| (4_000 - k * 7, Some(k as f64)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.stop();
    super::job::STRETCH_MAX_AT_OPEN.set(3);
    st.reopen();
    super::job::STRETCH_MAX_AT_OPEN.set(super::read::STRETCH_MAX);
    st.w.reader().unwrap();
    step_until(&st, "the tree is discarded", |r| r.floor > first.floor);
    step_until(&st, "the backfill covers the quarter-hour level", |r| {
        set::covered(r, 2, i64::MIN / 2, i64::MAX / 2)
    });
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(root.floor > first.floor, "the old tree was discarded");
    assert_t1(&st.params(), st.id.0, &st.current, &vis);
    assert_model(&st, &root, &vis);
}
/// Readings `ks` (one per 20 minutes) behind a wall of 2026-11-30T12:00Z, the tree removed and reopened hand-stepped
/// with every unit costing 100 ms while a reading arrives at the head every minute; steps the backfill to full
/// quarter-hour cover within `bound` steps, then to rest, and checks the model, one cover range and one part for the
/// settled 52-week period ending 2026-10-26 (Q-2970).
fn backfill_under_head_ingest_covers_within(name: &str, ks: impl Iterator<Item = u64>, bound: u64) {
    let mut st = Store::new_hand(name);
    let wall: jiff::Timestamp = "2026-11-30T12:00:00Z".parse().unwrap();
    let ahead = i64::try_from(wall.as_nanosecond()).unwrap() - st.clock.wall().0;
    st.clock
        .advance(Duration::from_nanos(u64::try_from(ahead).unwrap()));
    let rs: Vec<(u64, Option<f64>)> = ks.map(|k| (k * 1_200 + 7, Some(k as f64 / 8.0))).collect();
    st.emit(Intent::Normal, &rs);
    st.stop();
    remove_tree(&st.fs, &st.dir);
    st.reopen();
    let j = st.w.tree.clone().unwrap();
    j.unit_cost(Some(Duration::from_millis(100)));
    st.w.reader().unwrap();
    let mut now = later(2 * INTERVAL);
    let mut covered = false;
    for i in 0..bound {
        j.step(st.synced(), now, false);
        now = later(Duration::from_secs(1));
        st.clock.advance(Duration::from_secs(1));
        if i % 60 == 0 {
            st.emit(Intent::Normal, &[(0, Some(i as f64))]);
            let has_root = st
                .fs
                .read_dir(&st.dir.join(DIR))
                .is_ok_and(|es| es.iter().any(|e| is_root(&e.name)));
            if has_root && covers_everything(&newest_root(&st.fs, &st.dir)) {
                covered = true;
                break;
            }
        }
    }
    assert!(covered, "no full quarter-hour cover within {bound} steps");
    j.unit_cost(None);
    let mut quiet = 0;
    for _ in 0..20_000 {
        j.step(st.synced(), now, false);
        now = later(Duration::from_secs(1));
        st.clock.advance(Duration::from_secs(1));
        quiet = if j.in_hand().is_none() && !j.merging() {
            quiet + 1
        } else {
            0
        };
        if quiet > 1_200 {
            break;
        }
    }
    assert!(quiet > 1_200, "the job did not come to rest");
    st.stop();
    let (root, vis) = tree_state(&st.fs, &st.dir);
    assert!(covers_everything(&root));
    assert_model(&st, &root, &vis);
    let ranges = root.covered.iter().filter(|c| c.level == 2).count();
    assert_eq!(ranges, 1, "one quarter-hour cover range");
    let year = root
        .parts
        .iter()
        .filter(|p| p.period_len == 364 * DAY as u64)
        .count();
    assert_eq!(year, 1, "one part for the settled 52-week period");
}

#[test]
fn a_long_history_below_a_settled_year_reaches_full_cover_in_bounded_steps_under_head_ingest() {
    backfill_under_head_ingest_covers_within("long-history", 0..60 * 72, 7_200);
}

/// Q-2970: the walk a probe names reads one day.
#[test]
fn a_week_without_readings_above_a_settled_year_reaches_full_cover_in_bounded_steps_under_head_ingest()
 {
    backfill_under_head_ingest_covers_within(
        "gap-above-year",
        (0..28 * 72).chain(36 * 72..60 * 72),
        7_200,
    );
}

/// Q-2970: the walk a probe names stops at the day of the fact it found.
#[test]
fn one_reading_far_below_the_rest_reaches_full_cover_in_bounded_steps_under_head_ingest() {
    backfill_under_head_ingest_covers_within(
        "one-old-reading",
        (0..20 * 72).chain([400 * 72]),
        7_200,
    );
}

/// Q-3070: stops every 97 steps fall inside a seven-day walk and outside a one-day one; each stop drops the walk in
/// hand, so the cover moves down only by walks published between stops.
#[test]
fn a_store_stopped_more_often_than_a_seven_day_walk_takes_covers_every_day_of_its_history() {
    const DAYS: u64 = 60;
    const EVERY: u64 = 97;
    const BOUND: u64 = 12_000;
    let unit = Duration::from_millis(100);
    let mut st = Store::new_hand("restart-loop");
    let wall: jiff::Timestamp = "2026-11-30T12:00:00Z".parse().unwrap();
    let w = i64::try_from(wall.as_nanosecond()).unwrap();
    st.clock.advance(Duration::from_nanos(
        u64::try_from(w - st.clock.wall().0).unwrap(),
    ));
    let rs: Vec<(u64, Option<f64>)> = (0..DAYS * 72)
        .map(|k| (k * 1_200 + 7, Some(k as f64 / 8.0)))
        .collect();
    st.emit(Intent::Normal, &rs);
    st.stop();
    remove_tree(&st.fs, &st.dir);
    st.reopen();
    let mut j = st.w.tree.clone().unwrap();
    j.unit_cost(Some(unit));
    st.w.reader().unwrap();
    let lowest = |st: &Store| {
        newest_root(&st.fs, &st.dir)
            .covered
            .iter()
            .filter(|c| c.level == 2)
            .map(|c| c.from)
            .min()
    };
    let target = w - DAYS as i64 * DAY;
    let mut now = later(2 * INTERVAL);
    for i in 0..BOUND {
        j.step(st.synced(), now, false);
        now = later(Duration::from_secs(1));
        st.clock.advance(Duration::from_secs(1));
        if i % EVERY == EVERY - 1 {
            st.w.shutdown().unwrap();
            super::job::UNITS_AT_OPEN.set(Some(unit));
            st.reopen();
            super::job::UNITS_AT_OPEN.set(None);
            j = st.w.tree.clone().unwrap();
            j.unit_cost(Some(unit));
            st.w.reader().unwrap();
            if lowest(&st).is_some_and(|f| f <= target) {
                return;
            }
        }
        if i % 60 == 0 {
            st.emit(Intent::Normal, &[(0, Some(i as f64))]);
        }
    }
    let days = lowest(&st).map(|f| (w - f) / DAY);
    panic!("quarter-hour cover reaches {days:?} days below the wall in {BOUND} steps, not {DAYS}");
}
