//! A held region (Q-13773) lost and read whole again while the tree's job has read facts it has not yet published: what
//! is left out is the same before and after, and what was read in between is not.

use std::sync::atomic::AtomicUsize;

use super::again::{assert_day, held_running, recorded_once, settle};
use super::found::{Region, checkpoints};
use super::*;
use crate::durable::pause::{Point, Run};
use crate::durable::tree::job::INTERVAL;
use crate::durable::tree::tests::a_find;

/// Steps the job a unit at a time until a read of its own meets the region lost, which then reads whole for the
/// process again.
fn read_without(st: &Store, region: &Region) {
    let job = st.w.tree.clone().unwrap();
    // Each step's budget holds one unit.
    job.unit_cost(Some(Duration::from_millis(30)));
    // The lookups then know the segment, so that only a read of the region's own hours meets it.
    let r = st.w.reader().unwrap();
    let v = r.snapshot().unwrap();
    let wanted = kvik_log::reader::Wanted {
        series_id: st.id.0,
        from: i64::MIN,
        to: i64::MAX,
    };
    assert!(!r.lookup(&v, &[wanted]).unwrap().is_empty());
    r.end(v).unwrap();
    let cleared = st.w.latch.held_cleared();
    region.lost(&st.fs, &st.dir);
    let met = (0..500).any(|_| {
        step(st, Duration::from_secs(1));
        st.w.latch.held_cleared() > cleared
    });
    assert!(met, "the job's lookups met the region");
    region.reads_whole(&st.fs, &st.dir);
    let r = reader(st);
    let v = r.snapshot().unwrap();
    let (first, last) = region.positions(&st.fs, &st.dir);
    st.w.latch.read_whole(v.lost_ranges(), first, last);
    r.end(v).unwrap();
    assert!(st.w.latch.holds_any());
}

#[test]
fn a_backfill_that_read_a_held_region_lost_publishes_nothing_once_it_reads_whole() {
    // Due: a checkpoint takes the place of the maintenance that would have dropped the walk.
    for due in [false, true] {
        let name = format!("walk-backfill-{due}");
        let (mut st, region, boot, before) = recorded_once(&name, Start::SameBoot);
        region.reads_whole(&st.fs, &st.dir);
        st.w = open(&st, boot);
        st.w.reader().unwrap();
        read_without(&st, &region);
        assert!(root(&st).covered.is_empty(), "nothing published yet");
        if due {
            step(&st, 2 * INTERVAL);
        }
        let published = (0..500).any(|_| {
            step(&st, Duration::from_secs(1));
            !root(&st).covered.is_empty()
        });
        assert!(published, "before the next checkpoint is due");
        assert_day(&st, false, "published");
        st.w.tree.as_ref().unwrap().unit_cost(None);
        checkpoints(&st);
        assert_eq!(assert_day(&st, true, &name), before);
        st.w.shutdown().unwrap();
    }
}

#[test]
fn a_repair_that_read_a_held_region_lost_publishes_nothing_once_it_reads_whole() {
    let (mut st, region, boot) = held_running("walk-repair");
    let before = assert_day(&st, true, "whole");
    st.w.shutdown().unwrap();
    let root = root(&st);
    for bad in &root.parts {
        let name = kvik_tree::write::part_name(root.header.generation, bad.file_id);
        let path = st.dir.join(kvik_tree::write::DIR).join(name);
        st.fs
            .poke(&path, (bad.byte_len / 2) as usize, &[0xff, 0, 0xff]);
    }
    st.w = open(&st, boot);
    st.w.reader().unwrap();
    st.emit(Intent::Normal, &[(0, None)]);
    read_without(&st, &region);
    st.w.tree.as_ref().unwrap().unit_cost(None);
    settle(&st);
    let after = assert_day(&st, true, "repaired");
    assert_eq!(after[0], before[0]);
    st.w.shutdown().unwrap();
}

#[test]
fn a_checkpoint_over_a_held_region_lost_and_read_whole_since_its_cut_begins_again() {
    let (mut st, region, _) = held_running("walk-cut");
    let (first, last) = region.positions(&st.fs, &st.dir);
    let recorded = st.w.latch.recorded();
    let (latch, cuts) = (st.w.latch.clone(), Arc::new(AtomicUsize::new(0)));
    let counted = cuts.clone();
    let between = Run::new(&st.dir, Point::TreeCut, move || {
        if counted.fetch_add(1, Ordering::Relaxed) == 0 {
            latch.read_lost([&a_find(first.generation, first.sequence, last.sequence)]);
            latch.read_whole(&recorded, first, last);
        }
    });
    let old = root(&st);
    st.emit(Intent::Normal, &[(1_800, Some(6.0))]);
    step(&st, 2 * INTERVAL);
    drop(between);
    assert_eq!(cuts.load(Ordering::Relaxed), 2);
    let new = root(&st);
    assert!(new.checkpoint > old.checkpoint && new.floor == old.floor);
    st.w.shutdown().unwrap();
}
