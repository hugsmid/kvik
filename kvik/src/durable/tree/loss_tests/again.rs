//! A recorded region that reads whole again, and one that is then lost again (Q-13773): what a root's nodes are taken
//! to leave out follows what the process has read, not the records alone.

use super::found::{Region, checkpoints, found_running, read_all};
use super::*;
use crate::durable::pause::{Point, Run};
use crate::durable::scan::{Gate, SCAN_GATES};
use crate::durable::seed::tests::world::write_directory;
use crate::durable::tree::job::INTERVAL;

/// [`whole`], its last batch but one lost and recorded by a start `how`, which discards the tree and writes none.
/// Gives the region, the boot and the day's reads before the loss.
pub(super) fn recorded_once(name: &str, how: Start) -> (Store, Region, u8, Vec<String>) {
    let mut st = whole(name);
    let (before, want, used) = day(&st, &reader(&st));
    assert!(used > 0);
    assert_eq!(before, want);
    let region = Region::batch(&st.fs, &st.dir, 1);
    region.lost(&st.fs, &st.dir);
    meet(&mut st, how);
    step(&st, Duration::ZERO);
    let now = root(&st);
    assert!(now.covered.is_empty(), "{now:?}");
    assert!(leaves_out_the_records(&st), "{now:?}");
    st.w.shutdown().unwrap();
    let boot = match how {
        Start::Rebooted => 2,
        Start::SameBoot => 1,
    };
    (st, region, boot, before)
}

pub(super) fn seeded(st: &Store) -> bool {
    crate::durable::lock(&st.w.counters).start_seeded
}

pub(super) fn settle(st: &Store) {
    st.w.reader().unwrap();
    st.w.settle_store().unwrap();
}

/// The day's reads equal the facts', from the store's own reader and a new reader process; `served`: from nodes.
pub(super) fn assert_day(st: &Store, served: bool, at: &str) -> Vec<String> {
    let mut facts = Vec::new();
    for (who, r) in [
        ("its own", st.w.reader().unwrap()),
        ("a new reader", reader(st)),
    ] {
        let (got, want, used) = day(st, &r);
        assert_eq!(got, want, "{at}: {who}");
        assert!(used > 0 || !served, "{at}: {who}: from the tree");
        facts = want;
    }
    facts
}

/// Opens the store; its reads equal the facts' before the job's first step, after it and once settled, then from
/// nodes. Gives them and shuts it.
pub(super) fn assert_run(st: &mut Store, boot: u8, at: &str) -> Vec<String> {
    st.w = open(st, boot);
    let first = assert_day(st, false, &format!("{at}, before the first step"));
    step(st, Duration::ZERO);
    assert_eq!(assert_day(st, false, &format!("{at}, after it")), first);
    settle(st);
    assert_eq!(assert_day(st, true, &format!("{at}, settled")), first);
    st.w.shutdown().unwrap();
    first
}

#[test]
fn a_region_lost_read_whole_and_lost_again_is_in_no_window_or_bucket() {
    for how in STARTS {
        let (mut st, region, boot, before) = recorded_once(&format!("again-{how:?}"), how);
        region.reads_whole(&st.fs, &st.dir);
        st.w = open(&st, boot);
        step(&st, Duration::ZERO);
        settle(&st);
        assert_eq!(assert_day(&st, true, "whole"), before);
        st.w.shutdown().unwrap();

        region.lost(&st.fs, &st.dir);
        let lost = assert_run(&mut st, boot, &format!("{how:?}, lost again"));
        assert!(lost[0].contains("count: 101"), "{}", lost[0]);
        region.reads_whole(&st.fs, &st.dir);
        let back = assert_run(&mut st, boot, &format!("{how:?}, whole again"));
        assert_eq!(back, before);
    }
}

#[test]
fn a_tree_written_while_the_region_was_lost_is_written_again_once_it_reads_whole() {
    for how in STARTS {
        let (mut st, region, boot, before) = recorded_once(&format!("again-mirror-{how:?}"), how);
        let lost = assert_run(&mut st, boot, &format!("{how:?}, lost"));
        assert_ne!(lost, before);
        assert!(leaves_out_the_records(&st));
        region.reads_whole(&st.fs, &st.dir);
        let back = assert_run(&mut st, boot, &format!("{how:?}, whole"));
        assert_eq!(back, before);
        assert_eq!(root(&st).lost, 0, "no recorded loss is left out");
    }
}

#[test]
fn a_region_that_stays_readable_costs_one_discard_over_five_starts() {
    for rebuilt in [true, false] {
        let name = format!("again-stays-{rebuilt}");
        let (mut st, region, boot, _) = recorded_once(&name, Start::SameBoot);
        if rebuilt {
            assert_run(&mut st, boot, "lost");
        }
        let mut floors = vec![root(&st).floor];
        region.reads_whole(&st.fs, &st.dir);
        for run in 0..5 {
            let k = root(&st).checkpoint;
            st.w = open(&st, boot);
            st.emit(Intent::Normal, &[(1_800 - run, Some(run as f64))]);
            step(&st, Duration::ZERO);
            floors.push(root(&st).floor);
            settle(&st);
            assert!(root(&st).checkpoint > k, "run {run}: a checkpoint");
            assert_day(&st, true, &format!("run {run}"));
            floors.push(root(&st).floor);
            st.w.shutdown().unwrap();
        }
        assert!(floors[1] > floors[0], "the discard: {floors:?}");
        assert!(floors[1..].iter().all(|f| *f == floors[1]), "{floors:?}");
    }
}

#[test]
fn a_region_read_whole_and_lost_in_the_same_run_leaves_the_tree() {
    let (mut st, region, boot, before) = recorded_once("again-same-run", Start::SameBoot);
    region.reads_whole(&st.fs, &st.dir);
    st.w = open(&st, boot);
    settle(&st);
    assert_eq!(assert_day(&st, true, "whole"), before);
    let old = root(&st);
    region.lost(&st.fs, &st.dir);
    // As in Q-12662: a reader takes each batch once, so only a new one meets the damage.
    *crate::durable::lock(&st.w.reader) = None;
    let lost = assert_day(&st, false, "lost in the run");
    assert!(lost[0].contains("count: 101"), "{}", lost[0]);
    // With nothing to write a settle leaves the root as it is (Q-13291).
    st.emit(Intent::Normal, &[(1_800, Some(6.0))]);
    settle(&st);
    assert!(root(&st).floor > old.floor);
    assert_day(&st, true, "written again");
    st.w.shutdown().unwrap();
}

/// A shut store whose tree and series directory were written while the region was lost, which then reads whole.
pub(super) fn seeded_above(name: &str) -> (Store, Region, u8) {
    let (mut st, region, boot, _) = recorded_once(name, Start::SameBoot);
    assert_run(&mut st, boot, "lost");
    write_directory(&env(&st, boot), &st.dir, usize::MAX);
    region.reads_whole(&st.fs, &st.dir);
    (st, region, boot)
}

#[test]
fn a_start_seeded_above_a_region_that_reads_whole_discards_once() {
    let (mut st, _, boot) = seeded_above("again-seeded");
    let old = root(&st);
    st.w = open(&st, boot);
    assert!(seeded(&st));
    st.w.wait_scan();
    st.emit(Intent::Normal, &[(1_800, Some(6.0))]);
    step(&st, Duration::ZERO);
    settle(&st);
    let once = root(&st);
    assert!(once.floor > old.floor && once.lost == 0, "{once:?}");
    st.w.shutdown().unwrap();
    for run in 0..2 {
        st.w = open(&st, boot);
        assert!(!seeded(&st), "run {run}: the directory is void");
        step(&st, Duration::ZERO);
        settle(&st);
        assert_eq!(root(&st).floor, once.floor, "run {run}");
        let whole = assert_day(&st, true, &format!("run {run}"));
        assert!(whole[0].contains("count: 104"), "{}", whole[0]);
        st.w.shutdown().unwrap();
    }
}

#[test]
fn a_checkpoint_that_folds_the_region_before_the_scan_has_met_it_publishes_no_root_that_leaves_it_out()
 {
    let (mut st, region, boot) = seeded_above("again-gated");
    let old = root(&st);
    let gates = || crate::durable::lock(&SCAN_GATES);
    gates().insert(st.dir.clone(), Arc::new(Gate::default()));
    st.w = open(&st, boot);
    gates().remove(&st.dir);
    assert!(seeded(&st));
    step(&st, Duration::ZERO);
    assert_eq!(root(&st).floor, old.floor, "nothing has met the region");
    // The quarter-hour of the region's first fact.
    st.emit(Intent::Normal, &[(4 * 3_600 - 60, Some(6.0))]);
    settle(&st);
    let now = root(&st);
    assert_eq!(now.lost, 0, "its nodes hold the region: {now:?}");
    assert!(now.floor > old.floor);
    st.w.shutdown().unwrap();
    region.lost(&st.fs, &st.dir);
    let lost = assert_run(&mut st, boot, "lost again");
    assert!(lost[0].contains("count: 102"), "{}", lost[0]);
}

/// Q-13582.
#[test]
fn a_found_loss_withdrawn_after_a_checkpoint_answered_it_discards_the_tree_once_and_the_nodes_hold_the_region_again()
 {
    let (mut st, region, before) = found_running("again-withdrawn");
    checkpoints(&st);
    let lost = assert_day(&st, false, "answered");
    assert!(lost[0].contains("count: 101"), "{}", lost[0]);
    let old = root(&st);
    region.reads_whole(&st.fs, &st.dir);
    region.withdrawn(&st.w.latch);
    let r = st.w.reader().unwrap();
    let (got, want, used) = day(&st, &r);
    assert_eq!((&got, &want, used), (&before, &before, 0), "from the facts");
    checkpoints(&st);
    let once = root(&st);
    assert!(once.floor > old.floor, "discarded");
    let (got, want, used) = day(&st, &r);
    assert_eq!((&got, &want), (&before, &before));
    assert!(used > 0, "from nodes");
    st.emit(Intent::Normal, &[(1_800, Some(6.0))]);
    checkpoints(&st);
    assert_eq!(root(&st).floor, once.floor, "once");
    assert_day(&st, true, "after a checkpoint more");
    st.w.shutdown().unwrap();
}

/// Q-13777.
#[test]
fn a_loss_the_job_folded_without_and_withdrawn_before_any_answer_discards_the_tree() {
    let mut st = whole("again-between");
    st.w = open(&st, 1);
    step(&st, Duration::ZERO);
    let r = st.w.reader().unwrap();
    let (before, _, _) = day(&st, &r);
    let region = Region::batch(&st.fs, &st.dir, 1);
    // One of another segment, for which the next checkpoint writes the tree again.
    let mut other = crate::durable::tree::tests::a_find(0, 1, 1);
    other.report.file_id = Some(u64::MAX);
    st.w.latch.note(&[other]);
    let (fs, dir, latch) = (st.fs.clone(), st.dir.clone(), st.w.latch.clone());
    let late = {
        let region = region.clone();
        Run::new(&st.dir, Point::TreeCut, move || {
            region.lost(&fs, &dir);
            assert_eq!(read_all(&fs, &dir, &latch), 1);
        })
    };
    step(&st, 2 * INTERVAL);
    drop(late);
    let without = root(&st);
    assert!(!without.covered.is_empty());
    region.reads_whole(&st.fs, &st.dir);
    region.withdrawn(&st.w.latch);
    let (got, want, used) = day(&st, &r);
    assert_eq!((&got, &want, used), (&before, &before, 0), "from the facts");
    checkpoints(&st);
    assert!(root(&st).floor > without.floor, "discarded");
    assert_eq!(assert_day(&st, true, "written again"), before);
    st.w.shutdown().unwrap();
}

/// Q-13776: a build that counted the records alone wrote no loss in the root, though its nodes leave the region out.
#[test]
fn a_reader_takes_no_root_from_before_a_discard_once_the_region_reads_whole() {
    let (mut st, region, before) = found_running("again-older-root");
    checkpoints(&st);
    let answered = root(&st);
    assert!(!answered.covered.is_empty());
    st.w.shutdown().unwrap();
    rewrite_roots(&st, |r| r.lost = 0);
    meet(&mut st, Start::SameBoot);
    step(&st, Duration::ZERO);
    let discarded = root(&st);
    assert!(discarded.floor > answered.floor);
    assert!(leaves_out_the_records(&st));
    region.reads_whole(&st.fs, &st.dir);
    let (got, want, used) = day(&st, &reader(&st));
    assert_eq!((&got, &want, used), (&before, &before, 0));
    st.w.shutdown().unwrap();
}

/// Q-10420: the lookups of the process have passed the region over, and the record still names it.
#[test]
fn a_recorded_loss_withdrawn_in_the_run_that_found_it_is_in_the_facts_and_the_nodes_again() {
    let mut st = whole("again-recorded-withdrawn");
    let (before, _, _) = day(&st, &reader(&st));
    let region = Region::batch(&st.fs, &st.dir, 1);
    region.lost(&st.fs, &st.dir);
    meet(&mut st, Start::SameBoot);
    settle(&st);
    let lost = assert_day(&st, true, "recorded");
    assert!(lost[0].contains("count: 101"), "{}", lost[0]);
    region.reads_whole(&st.fs, &st.dir);
    region.withdrawn(&st.w.latch);
    let (got, want, _) = day(&st, &st.w.reader().unwrap());
    assert_eq!((&got, &want), (&before, &before), "withdrawn");
    st.emit(Intent::Normal, &[(1_800, Some(6.0))]);
    settle(&st);
    assert_eq!(root(&st).lost, 0);
    assert_day(&st, true, "written again");
    st.w.shutdown().unwrap();
}

/// A running store whose tree holds the region, which it recorded lost and its start then read whole.
pub(super) fn held_running(name: &str) -> (Store, Region, u8) {
    let (mut st, region, boot, _) = recorded_once(name, Start::SameBoot);
    region.reads_whole(&st.fs, &st.dir);
    st.w = open(&st, boot);
    settle(&st);
    assert_eq!(root(&st).lost, 0);
    (st, region, boot)
}

#[test]
fn a_held_region_lost_in_the_run_and_met_only_by_a_lookup_is_in_no_window_or_bucket() {
    for own in [true, false] {
        let (st, region, _) = held_running(&format!("again-lookup-{own}"));
        let r = if own {
            st.w.reader().unwrap()
        } else {
            reader(&st)
        };
        r.end(r.snapshot().unwrap()).unwrap();
        region.lost(&st.fs, &st.dir);
        // Nothing of the process has read the damage before the lookups of these.
        let (_, facts, _) = day(&st, &r);
        assert!(facts[0].contains("count: 101"), "{}", facts[0]);
        let (got, want, used) = day(&st, &r);
        assert_eq!((&got, &want, used), (&facts, &facts, 0), "own {own}");
        st.w.shutdown().unwrap();
    }
}

#[test]
fn a_quarter_hour_written_again_over_a_held_region_lost_in_the_run_leaves_no_root_that_has_it_whole()
 {
    let (mut st, region, boot) = held_running("again-rewrite");
    let whole = root(&st);
    region.lost(&st.fs, &st.dir);
    // The quarter-hour of the region's first fact.
    st.emit(Intent::Normal, &[(4 * 3_600 - 60, Some(6.0))]);
    settle(&st);
    let after = root(&st);
    assert!(after.floor > whole.floor, "{after:?}");
    assert!(leaves_out_the_records(&st), "{after:?}");
    let lost = assert_day(&st, true, "written again");
    assert!(lost[0].contains("count: 102"), "{}", lost[0]);
    st.w.shutdown().unwrap();
    region.reads_whole(&st.fs, &st.dir);
    let back = assert_run(&mut st, boot, "whole again");
    assert!(back[0].contains("count: 104"), "{}", back[0]);
}

/// The deliverer's lookups keep the region they passed over, which another read of the process finds whole.
#[test]
fn a_region_put_back_untold_after_the_deliverer_passed_it_over_costs_one_discard() {
    let (mut st, region, boot, _) = recorded_once("again-untold", Start::SameBoot);
    st.w = open(&st, boot);
    settle(&st);
    let wide = |st: &Store| {
        let (day, now) = (26 * 3_600_000_000_000, st.clock.wall().0);
        let hub = st.w.hub.as_ref().unwrap();
        hub.run(|d, _| d.window_from_facts(st.id.0, day, now).unwrap())
    };
    let lost = wide(&st);
    region.reads_whole(&st.fs, &st.dir);
    *crate::durable::lock(&st.w.reader) = None;
    let r = st.w.reader().unwrap();
    r.end(r.snapshot().unwrap()).unwrap();
    let mut floors = vec![root(&st).floor];
    for run in 0..5 {
        st.emit(Intent::Normal, &[(1_800 - run, Some(run as f64))]);
        assert_ne!(wide(&st), lost, "{run}");
        settle(&st);
        floors.push(root(&st).floor);
    }
    floors.dedup();
    assert!(floors.len() == 2, "{floors:?}");
    st.w.shutdown().unwrap();
}
