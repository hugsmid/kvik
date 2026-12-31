//! Changes of what the nodes leave out that move no count of recorded losses (Q-13775 items 1 and 2, Q-13776).

use kvik_log::directory::generations;

use super::again::{assert_day, assert_run, settle};
use super::found::{Region, checkpoints, found_running};
use super::queries::{open_unscanned, two_lost};
use super::*;

/// So that the next start reads the whole log.
fn remove_directories(st: &Store) {
    for (_, p) in generations(&st.fs, &st.dir, Family::Series) {
        st.fs.remove_file(&p).unwrap();
    }
}

/// A run over a change of the regions made while the store was shut: its reads equal the facts' throughout, its first
/// step discards the tree, and the run after it does not. Gives its first read of the day.
fn assert_one_discard(st: &mut Store, at: &str) -> String {
    remove_directories(st);
    let old = root(st).floor;
    let given = assert_run(st, 1, at);
    let once = root(st).floor;
    assert!(once > old, "{at}: discarded");
    remove_directories(st);
    assert_eq!(assert_run(st, 1, at), given);
    assert_eq!(root(st).floor, once, "{at}: once");
    given[0].clone()
}

#[test]
fn two_recorded_regions_that_change_places_between_starts_discard_the_tree() {
    let mut st = whole("swapped-two");
    st.w = open(&st, 1);
    let one = Region::batch(&st.fs, &st.dir, 1);
    for (ago, v) in [(1_800, 7.0), (1_500, 8.0), (1_200, 9.0)] {
        st.emit(Intent::Normal, &[(ago, Some(v))]);
    }
    let two = Region::batch(&st.fs, &st.dir, 1);
    st.w.shutdown().unwrap();
    for r in [&one, &two] {
        r.lost(&st.fs, &st.dir);
    }
    remove_directories(&st);
    st.w = open(&st, 1);
    assert_eq!(recorded(&st.w), 2);
    settle(&st);
    st.w.shutdown().unwrap();

    one.reads_whole(&st.fs, &st.dir);
    let first = assert_one_discard(&mut st, "the first whole");
    assert!(first.contains("count: 105"), "{first}");
    one.lost(&st.fs, &st.dir);
    two.reads_whole(&st.fs, &st.dir);
    let second = assert_one_discard(&mut st, "the second whole");
    assert!(second.contains("count: 104"), "{second}");
}

#[test]
fn a_range_of_two_batches_of_which_more_or_fewer_read_whole_later_discards_the_tree() {
    let (mut st, regions, _) = two_lost("swapped-partly");
    let [late, early] = &regions;
    early.reads_whole(&st.fs, &st.dir);
    let half = assert_one_discard(&mut st, "one of two");
    late.reads_whole(&st.fs, &st.dir);
    let both = assert_one_discard(&mut st, "more");
    assert_ne!(half, both);
    early.lost(&st.fs, &st.dir);
    let other = assert_one_discard(&mut st, "fewer");
    assert!(other != half && other != both);
    early.reads_whole(&st.fs, &st.dir);
    late.lost(&st.fs, &st.dir);
    assert_eq!(assert_one_discard(&mut st, "the other of the two"), half);
}

/// Q-13776.
#[test]
fn a_loss_answered_but_never_recorded_whose_region_the_next_start_reads_whole_discards_once() {
    let (mut st, region, before) = found_running("swapped-unrecorded");
    checkpoints(&st);
    assert!(assert_day(&st, false, "answered")[0].contains("count: 101"));
    st.w.shutdown().unwrap();
    region.reads_whole(&st.fs, &st.dir);
    let (got, want, used) = day(&st, &reader(&st));
    assert_eq!((&got, &want, used), (&before, &before, 0), "a reader first");
    assert_eq!(assert_one_discard(&mut st, "whole"), before[0]);
}

#[test]
fn a_found_loss_the_next_start_records_costs_no_second_discard() {
    let (mut st, _, before) = found_running("swapped-recorded");
    let old = root(&st).floor;
    checkpoints(&st);
    let answered = root(&st);
    assert!(answered.floor > old && !answered.covered.is_empty());
    st.w.shutdown().unwrap();
    meet(&mut st, Start::SameBoot);
    assert_ne!(
        assert_day(&st, true, "before the job's first step"),
        before,
        "a reader process takes the nodes at once"
    );
    step(&st, Duration::ZERO);
    st.emit(Intent::Normal, &[(1_800, Some(6.0))]);
    settle(&st);
    assert_eq!(root(&st).floor, answered.floor);
    assert!(leaves_out_the_records(&st));
    assert_day(&st, true, "settled");
    st.w.shutdown().unwrap();
}

/// A round of a reader that takes a batch at a time.
#[test]
fn a_range_cut_by_a_scans_parts_changes_the_answer_once() {
    let (mut st, regions, _) = two_lost("swapped-parts");
    for r in &regions {
        r.reads_whole(&st.fs, &st.dir);
    }
    open_unscanned(&mut st, 1);
    let latch = st.w.latch.clone();
    assert!(!latch.holds_any());
    // Read above its seed, the region would be met by no round.
    remove_directories(&st);
    *crate::durable::lock(&st.w.reader) = None;
    let r = st.w.reader().unwrap();
    r.set_part(1);
    let changes = latch.changes();
    r.end(r.snapshot().unwrap()).unwrap();
    assert!(r.parts_taken() > 2 && latch.holds_any());
    assert_eq!(latch.changes(), changes + 1);
    st.w.shutdown().unwrap();
}
