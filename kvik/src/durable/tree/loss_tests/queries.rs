//! What a query's lookup returns from the log of a recorded region says that the region reads whole (Q-13775 item 8),
//! and a change of the region costs one discard however many queries follow it.

use kvik_log::reader::{FoundFact, Wanted, WantedAt, Within};

use super::again::{seeded, seeded_above, settle};
use super::found::Region;
use super::*;
use crate::durable::loss::Served;
use crate::durable::read::view::View as Cut;
use crate::durable::reader::facts::facts_of;
use crate::durable::scan::{Gate, SCAN_GATES};
use crate::durable::seed::tests::world::write_directory;

/// Opens a seeded store whose scan below the seed does not begin.
pub(super) fn open_unscanned(st: &mut Store, boot: u8) {
    let gates = || crate::durable::lock(&SCAN_GATES);
    gates().insert(st.dir.clone(), Arc::new(Gate::default()));
    st.w = open(st, boot);
    gates().remove(&st.dir);
    assert!(seeded(st));
}

/// Five rounds of `query`, a late fact and a settle; gives the root's floor after each.
fn rounds(st: &mut Store, ago: u64, mut query: impl FnMut(&Store)) -> Vec<u64> {
    (0..5)
        .map(|run| {
            query(st);
            st.emit(Intent::Normal, &[(ago - run, Some(run as f64))]);
            settle(st);
            root(st).floor
        })
        .collect()
}

#[test]
fn a_seeded_reader_process_stops_taking_nodes_without_a_region_once_a_lookup_returned_its_facts() {
    for own in [true, false] {
        let (mut st, _, boot) = seeded_above(&format!("queries-seeded-{own}"));
        open_unscanned(&mut st, boot);
        let r = if own {
            st.w.reader().unwrap()
        } else {
            reader(&st)
        };
        let (got, want, used) = day(&st, &r);
        assert!(own || r.seeded());
        assert!(used > 0 && got[0].contains("count: 101"), "{}", got[0]);
        assert!(want[0].contains("count: 103"), "{}", want[0]);
        let (got, facts, used) = day(&st, &r);
        assert_eq!((&got, &facts, used), (&want, &want, 0), "own {own}");
        st.w.shutdown().unwrap();
    }
}

#[test]
fn each_kind_of_lookup_that_returns_a_fact_of_the_region_says_that_it_reads_whole() {
    let (st, _, _) = seeded_above("queries-kinds");
    let now = st.clock.wall();
    let (from, to) = ((now + Span::from_secs(-15_000)).0, now.0);
    let wanted = [Wanted {
        series_id: st.id.0,
        from,
        to,
    }];
    let looked = |by: &dyn Fn(&DurableReader, &Cut) -> Vec<FoundFact>| {
        let r = reader(&st);
        let v = r.snapshot().unwrap();
        assert!(r.seeded() && !r.latch().holds_any());
        let facts = by(&r, &v);
        assert!(facts.len() >= 2);
        let left_out = r.latch().left_out(v.lost_ranges(), Served::By(v.chunks()));
        assert!(left_out.log().is_empty());
        r.end(v).unwrap();
        facts
    };
    let facts = looked(&|r, v| r.lookup(v, &wanted).unwrap());
    looked(&|r, v| {
        let within = r.lookup_within(v, &wanted, Within::default());
        within.unwrap().0.unwrap()
    });
    let at = |f: &FoundFact| WantedAt {
        series_id: f.row.series_id,
        t: f.row.t,
        position: f.position,
    };
    let at: Vec<_> = facts.iter().map(at).collect();
    looked(&|r, v| r.lookup_at(v, &at).unwrap());
}

#[test]
fn queries_over_a_region_that_reads_whole_cost_one_discard_however_many() {
    let (mut st, region, boot) = seeded_above("queries-discards");
    let old = root(&st).floor;
    open_unscanned(&mut st, boot);
    let r = st.w.reader().unwrap();
    let query = |st: &Store| drop(day(st, &r));
    let whole = rounds(&mut st, 1_800, query);
    assert!(whole[0] > old, "{old} {whole:?}");
    assert!(whole.iter().all(|f| *f == whole[0]), "{whole:?}");
    region.lost(&st.fs, &st.dir);
    let lost = rounds(&mut st, 1_700, query);
    assert!(lost[0] > whole[0], "{whole:?} {lost:?}");
    assert!(lost.iter().all(|f| *f == lost[0]), "{lost:?}");
    let (got, want, used) = day(&st, &r);
    assert_eq!(got, want);
    assert!(used > 0, "from nodes");
    st.w.shutdown().unwrap();
}

/// A shut store with a series directory, two adjacent batches of it lost under one record, and a range of event time
/// that holds the facts of each alone, later batch first.
pub(super) fn two_lost(name: &str) -> (Store, [Region; 2], [TimeRange; 2]) {
    let mut st = whole(name);
    let regions = [1, 2].map(|after| Region::batch(&st.fs, &st.dir, after));
    let ends = regions.each_ref().map(|r| r.of_batch);
    assert_eq!(ends[1].1.sequence + 1, ends[0].0.sequence, "adjacent");
    for r in &regions {
        r.lost(&st.fs, &st.dir);
    }
    // One record holds both: `meet` checks it.
    meet(&mut st, Start::SameBoot);
    step(&st, Duration::ZERO);
    settle(&st);
    assert!(leaves_out_the_records(&st));
    st.w.shutdown().unwrap();
    write_directory(&env(&st, 1), &st.dir, usize::MAX);
    let now = st.clock.wall();
    let hours = |a: i64, z: i64| {
        TimeRange::new(
            now + Span::from_secs(-a * 1_800),
            now + Span::from_secs(-z * 1_800),
        )
    };
    let ranges = [hours(9, 5), hours(20, 13)];
    (st, regions, ranges)
}

fn count_of(st: &Store, r: &Arc<DurableReader>, range: TimeRange) -> usize {
    let facts = facts_of(r.clone(), &[st.id], range, View::Current).unwrap();
    facts.map(Result::unwrap).count()
}

#[test]
fn a_range_of_two_batches_put_back_costs_one_discard_when_queries_read_one_batch_each() {
    let (mut st, regions, ranges) = two_lost("queries-two");
    let old = root(&st).floor;
    for r in &regions {
        r.reads_whole(&st.fs, &st.dir);
    }
    open_unscanned(&mut st, 1);
    let r = st.w.reader().unwrap();
    let mut turn = 0;
    let floors = rounds(&mut st, 1_800, |st| {
        assert!(count_of(st, &r, ranges[turn % 2]) >= 2);
        turn += 1;
    });
    assert!(floors[0] > old, "{old} {floors:?}");
    assert!(floors.iter().all(|f| *f == floors[0]), "{floors:?}");
    let (got, want, used) = day(&st, &r);
    assert_eq!(got, want);
    assert!(used > 0, "from nodes");
    st.w.shutdown().unwrap();
}

#[test]
fn a_range_with_one_batch_whole_and_one_lost_does_not_change_at_queries_of_either() {
    for back in [0, 1] {
        let (mut st, regions, ranges) = two_lost(&format!("queries-half-{back}"));
        let old = root(&st).floor;
        for r in &regions {
            r.reads_whole(&st.fs, &st.dir);
        }
        open_unscanned(&mut st, 1);
        let r = st.w.reader().unwrap();
        // Its first round ends above the seed, as one that meets the damage would read the whole log.
        r.end(r.snapshot().unwrap()).unwrap();
        assert!(!st.w.latch.holds_any());
        regions[1 - back].lost(&st.fs, &st.dir);
        let both = |st: &Store| {
            assert!(count_of(st, &r, ranges[back]) >= 2);
            assert_eq!(count_of(st, &r, ranges[1 - back]), 0);
        };
        both(&st);
        let changes = st.w.latch.changes();
        let floors = rounds(&mut st, 1_800, both);
        assert_eq!(st.w.latch.changes(), changes, "batch {back} back");
        assert!(floors[0] > old, "{old} {floors:?}");
        assert!(floors.iter().all(|f| *f == floors[0]), "{floors:?}");
        st.w.shutdown().unwrap();
    }
}

/// Q-13775 item 6: a withdrawal does not say where the batches lie, the lookup after it does.
#[test]
fn a_region_held_from_a_withdrawal_and_lost_again_is_taken_away_by_a_lookup() {
    let mut st = whole("queries-withdrawn");
    let region = Region::batch(&st.fs, &st.dir, 1);
    region.lost(&st.fs, &st.dir);
    meet(&mut st, Start::SameBoot);
    settle(&st);
    region.reads_whole(&st.fs, &st.dir);
    region.withdrawn(&st.w.latch);
    let r = st.w.reader().unwrap();
    assert!(day(&st, &r).1[0].contains("count: 103"));
    st.emit(Intent::Normal, &[(1_800, Some(6.0))]);
    settle(&st);
    assert_eq!(root(&st).lost, 0);
    region.lost(&st.fs, &st.dir);
    let (_, facts, _) = day(&st, &r);
    assert!(facts[0].contains("count: 102"), "{}", facts[0]);
    let (got, want, used) = day(&st, &r);
    assert_eq!((&got, &want, used), (&facts, &facts, 0));
    st.w.shutdown().unwrap();
}
