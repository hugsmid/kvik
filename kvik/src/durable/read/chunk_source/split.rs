//! Chunks below C(g) and the log tail above it against the log alone on the same store (chunk design 5.4: V-1,
//! V-2, V-6; C2d's as-of bounds; C2e's lookups).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_chunk::file::Level;
use kvik_log::reader::{Wanted, WantedAt, Within};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::super::chunk_rig::{ChunkRig, T0};
use crate::durable::buckets;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::{at, facts_of};
use crate::read::{Resolution, View as ReadView};
use crate::time::{TimeRange, Timestamp};
use crate::types::{Fact, Position};

const H: i64 = 3_600_000_000_000;

/// One batch: whether a seal comes before it, whether a run compacts after it, and its rows.
pub(super) type Batch = (bool, bool, Vec<(usize, i64, i8)>);

pub(super) fn readers(rig: &ChunkRig) -> (Arc<DurableReader>, Arc<DurableReader>) {
    let oracle = rig.reader();
    oracle.log_only.store(true, Ordering::Relaxed);
    (Arc::new(rig.reader()), Arc::new(oracle))
}

pub(super) fn read(
    r: &Arc<DurableReader>,
    rig: &ChunkRig,
    range: TimeRange,
    view: ReadView,
) -> String {
    format!(
        "{:?}",
        facts_of(r.clone(), &rig.ids, range, view)
            .and_then(|s| s.collect::<Result<Vec<Fact>, _>>())
    )
}

/// Builds the store from `batches`; returns each batch's commit instant on the store clock.
fn build(rig: &mut ChunkRig, batches: &[Batch]) -> Vec<i64> {
    let mut times = Vec::new();
    for (k, (seal, compact, rows)) in batches.iter().enumerate() {
        let rows: Vec<_> = rows
            .iter()
            .map(|&(s, t, v)| (s, t * H / 8, f64::from(v)))
            .collect();
        if *seal && k > 0 {
            rig.seal_then(&rows);
        } else {
            rig.emit(&rows);
        }
        times.push(rig.clock.wall().0);
        if *compact {
            rig.compact();
        }
    }
    times
}

/// Every view and bound the differential reads, from the oracle's facts and the batches' commit instants.
fn views(oracle: &Arc<DurableReader>, rig: &ChunkRig, times: &[i64]) -> Vec<ReadView> {
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let facts = facts_of(oracle.clone(), &rig.ids, all, ReadView::History)
        .unwrap()
        .collect::<Result<Vec<Fact>, _>>()
        .unwrap();
    let mut out = vec![ReadView::Current, ReadView::History];
    let mut positions: Vec<Position> = facts.iter().map(|f| f.position).collect();
    positions.sort();
    positions.dedup();
    for p in positions {
        out.push(ReadView::AsOf(p));
        out.push(ReadView::AsOf(Position {
            sequence: p.sequence - 1,
            ..p
        }));
    }
    for &t in times {
        for d in [-1, 0, 1] {
            out.push(ReadView::AsOfTime(Timestamp(t + d)));
        }
    }
    out
}

fn differential(rig: &ChunkRig, times: &[i64]) -> Result<(), TestCaseError> {
    let (r, oracle) = readers(rig);
    agree(rig, times, &r, &oracle)
}

/// `r` answers every view, bound, chart and lookup as `oracle` does.
pub(super) fn agree(
    rig: &ChunkRig,
    times: &[i64],
    r: &Arc<DurableReader>,
    oracle: &Arc<DurableReader>,
) -> Result<(), TestCaseError> {
    let ranges = [
        TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX)),
        TimeRange::new(Timestamp(T0), Timestamp(T0 + H)),
        TimeRange::new(Timestamp(T0 + H + 1), Timestamp(T0 + 3 * H)),
    ];
    for view in views(oracle, rig, times) {
        for range in ranges {
            prop_assert_eq!(
                read(r, rig, range, view),
                read(oracle, rig, range, view),
                "{:?}",
                view
            );
        }
        for &id in &rig.ids {
            for t in [T0 - 1, T0, T0 + H / 8, T0 + H, T0 + 2 * H + 1, T0 + 6 * H] {
                prop_assert_eq!(
                    format!("{:?}", at(r, id, Timestamp(t), view)),
                    format!("{:?}", at(oracle, id, Timestamp(t), view)),
                    "{:?} {}",
                    view,
                    t
                );
            }
        }
    }
    charts_agree(rig, r, oracle)?;
    lookups_agree(r, oracle, rig)
}

/// V-5: charts as the tree gives them equal those of the fact path on chunks and of the log alone.
fn charts_agree(
    rig: &ChunkRig,
    r: &Arc<DurableReader>,
    oracle: &Arc<DurableReader>,
) -> Result<(), TestCaseError> {
    let facts = Arc::new(rig.reader());
    facts.no_tree.store(true, Ordering::Relaxed);
    oracle.no_tree.store(true, Ordering::Relaxed);
    let range = TimeRange::new(Timestamp(T0 - H), Timestamp(T0 + 6 * H));
    for &id in &rig.ids {
        for step in [15 * 60, 3_600] {
            let res = Resolution::Step(Duration::from_secs(step));
            let tree = format!("{:?}", buckets(r, id, range, res));
            prop_assert_eq!(&tree, &format!("{:?}", buckets(&facts, id, range, res)));
            prop_assert_eq!(&tree, &format!("{:?}", buckets(oracle, id, range, res)));
        }
    }
    oracle.no_tree.store(false, Ordering::Relaxed);
    Ok(())
}

/// The lookups `latest` and `search_back` make (C2e) give the oracle's facts.
pub(super) fn lookups_agree(
    r: &DurableReader,
    oracle: &DurableReader,
    rig: &ChunkRig,
) -> Result<(), TestCaseError> {
    let (v, w) = (r.snapshot().unwrap(), oracle.snapshot().unwrap());
    for &id in &rig.ids {
        for (from, to) in [(i64::MIN, i64::MAX), (T0, T0 + H), (T0 + H / 4, T0 + 2 * H)] {
            let wanted = [Wanted {
                series_id: id.0,
                from,
                to,
            }];
            let found = r.lookup(&v, &wanted).unwrap();
            prop_assert_eq!(&found, &oracle.lookup(&w, &wanted).unwrap());
            let at: Vec<WantedAt> = found
                .iter()
                .map(|f| WantedAt {
                    series_id: id.0,
                    t: f.row.t,
                    position: f.position,
                })
                .collect();
            prop_assert_eq!(
                r.lookup_at(&v, &at).unwrap(),
                oracle.lookup_at(&w, &at).unwrap()
            );
            let mut bounds: Vec<_> = found.iter().map(|f| f.position).collect();
            bounds.push(v.cut().durable);
            for upto in bounds {
                for above in [None, Some(upto)] {
                    let within = Within {
                        budget: u64::MAX / 4,
                        above,
                        upto: Some(upto),
                        expect: 0,
                    };
                    prop_assert_eq!(
                        r.lookup_within(&v, &wanted, within).unwrap().0,
                        oracle.lookup_within(&w, &wanted, within).unwrap().0
                    );
                }
            }
        }
    }
    Ok(())
}

fn batches() -> impl Strategy<Value = Vec<Batch>> {
    prop::collection::vec(
        (
            any::<bool>(),
            prop::bool::weighted(0.3),
            prop::collection::vec((0usize..3, 0i64..40, any::<i8>()), 1..5),
        ),
        1..9,
    )
}

#[test]
fn chunks_and_tail_equal_the_log_alone_in_every_view_lookup_and_bound() {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(32u32)
        .min(1024);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 64,
        ..ProptestConfig::default()
    });
    let n = std::sync::atomic::AtomicU64::new(0);
    runner
        .run(&batches(), |batches| {
            let k = n.fetch_add(1, Ordering::Relaxed);
            let mut rig = ChunkRig::new(&format!("split-{k}"), 3);
            let times = build(&mut rig, &batches);
            rig.compact();
            rig.emit(&[(0, 5 * H, 1.0), (1, H / 8, 2.0)]);
            differential(&rig, &times)
        })
        .unwrap();
}

/// Q-7401: seed 3333's shrunk case; the last sealed batch repeats the first, so it writes nothing to seal behind.
#[test]
fn a_seal_before_a_batch_of_only_duplicates_waits_for_no_seal() {
    let mut rig = ChunkRig::new("split-dup-seal", 3);
    let batches: Vec<Batch> = vec![
        (false, false, vec![(2, 30, -84)]),
        (true, false, vec![(0, 0, 0)]),
        (true, false, vec![(2, 30, -84)]),
    ];
    let times = build(&mut rig, &batches);
    rig.compact();
    rig.emit(&[(0, 5 * H, 1.0), (1, H / 8, 2.0)]);
    differential(&rig, &times).unwrap();
}

/// A fixed history with revisions over two runs and a tail, so files exist on both sides of every bound.
fn revised(name: &str) -> (ChunkRig, Vec<i64>) {
    let mut rig = ChunkRig::new(name, 3);
    let batches: Vec<Batch> = vec![
        (false, false, vec![(0, 0, 1), (1, 0, 2), (2, 3, 3)]),
        (false, false, vec![(0, 0, 4), (1, 8, 5)]),
        (true, true, vec![(0, 8, 6), (2, 3, 7), (1, 0, 8)]),
        (true, false, vec![(0, 16, 9), (1, 8, 10)]),
        (true, true, vec![(2, 3, 11), (0, 24, 12)]),
        (true, false, vec![(0, 0, 13), (1, 32, 14)]),
    ];
    let times = build(&mut rig, &batches);
    (rig, times)
}

#[test]
fn revisions_across_two_runs_read_the_same_from_chunks_as_from_the_log_in_every_view() {
    let (rig, times) = revised("revised");
    let (r, _) = readers(&rig);
    let v = r.snapshot().unwrap();
    assert!(v.chunks().files().len() >= 2);
    assert!(
        v.chunks()
            .files()
            .iter()
            .any(|f| f.range.1 < v.cut().durable)
    );
    differential(&rig, &times).unwrap();
}

#[test]
fn chunks_merged_to_hours_then_days_and_tail_equal_the_log_alone_in_every_view_lookup_and_bound() {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(32u32)
        .min(1024);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 64,
        ..ProptestConfig::default()
    });
    let n = std::sync::atomic::AtomicU64::new(0);
    runner
        .run(&batches(), |batches| {
            let k = n.fetch_add(1, Ordering::Relaxed);
            let mut rig = ChunkRig::new(&format!("split-merged-{k}"), 3);
            let times = build(&mut rig, &batches);
            rig.compact();
            rig.merge(Level::Hour);
            rig.emit(&[(0, 5 * H, 1.0), (1, H / 8, 2.0)]);
            differential(&rig, &times)?;
            rig.compact();
            rig.merge(Level::Day);
            differential(&rig, &times)
        })
        .unwrap();
}

/// C4d1: the two-backend differential across the week and sparse levels, each taking files of a lower level. The
/// sparse step merges dense files at the sparse level, so it covers the reader, not the sparse shape (Q-7671).
#[test]
fn chunks_merged_up_to_weeks_and_sparse_files_equal_the_log_alone_in_every_view_lookup_and_bound() {
    const WEEK: i64 = 168 * H;
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(32u32)
        .min(1024);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        max_shrink_iters: 64,
        ..ProptestConfig::default()
    });
    let n = std::sync::atomic::AtomicU64::new(0);
    runner
        .run(&batches(), |batches| {
            let k = n.fetch_add(1, Ordering::Relaxed);
            let mut rig = ChunkRig::new(&format!("split-upper-{k}"), 3);
            let times = build(&mut rig, &batches);
            rig.compact();
            rig.merge(Level::Day);
            rig.emit(&[(0, 5 * H, 1.0), (1, H / 8, 2.0)]);
            rig.compact();
            rig.merge_into(Level::Week, Some(WEEK));
            differential(&rig, &times)?;
            rig.emit(&[(2, 2 * H, 3.0), (0, H / 4, 4.0)]);
            rig.compact();
            rig.merge_into(Level::Sparse, Some(13 * WEEK));
            differential(&rig, &times)
        })
        .unwrap();
}

#[test]
fn revisions_across_two_runs_read_the_same_after_their_merge() {
    let (mut rig, times) = revised("revised-merged");
    assert!(rig.merge(Level::Hour) >= 1);
    let (r, _) = readers(&rig);
    let v = r.snapshot().unwrap();
    assert!(
        v.chunks()
            .files()
            .iter()
            .any(|f| f.range.1 < v.cut().durable)
    );
    differential(&rig, &times).unwrap();
}

/// V-6: a read whose bound is at or below C(g) lists no log segment.
#[test]
fn a_read_wholly_below_c_g_lists_no_log_segment() {
    let (rig, _) = revised("below");
    let (r, oracle) = readers(&rig);
    let v = r.snapshot().unwrap();
    let (&generation, &sequence) = v.chunks().through().iter().next().unwrap();
    let below = ReadView::AsOf(Position {
        generation,
        sequence,
    });
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let before = (r.listed(), r.lookups());
    let rows = read(&r, &rig, all, below);
    assert_eq!(
        (r.listed(), r.lookups()),
        before,
        "a pass at or below C(g) read the log"
    );
    assert!(rows.starts_with("Ok([Fact"));
    let reads_log = oracle.lookups();
    assert_eq!(rows, read(&oracle, &rig, all, below));
    assert!(oracle.lookups() > reads_log, "the oracle reads the log");
    let after = r.lookups();
    read(&r, &rig, all, ReadView::Current);
    assert!(
        r.lookups() > after,
        "the tail above C(g) is read from the log"
    );
}

/// V-6 for the writer's own reader, opened before the publish it follows (reader cuts design 3.3).
#[test]
fn the_writers_own_reader_lists_no_log_segment_below_c_g_after_a_publish() {
    // The tree job's day pass reads the tail through this same reader and would move its counts.
    let mut rig = ChunkRig::with_tree("own-below", 3, false);
    let own = rig.w.reader().unwrap();
    own.refresh().unwrap();
    let batches: Vec<Batch> = vec![
        (false, false, vec![(0, 0, 1), (1, 0, 2), (2, 3, 3)]),
        (true, true, vec![(0, 8, 6), (2, 3, 7), (1, 0, 8)]),
        (true, false, vec![(0, 16, 9), (1, 8, 10)]),
    ];
    build(&mut rig, &batches);
    own.refresh().unwrap();
    let v = own.snapshot().unwrap();
    let (&generation, &sequence) = v
        .chunks()
        .through()
        .iter()
        .next()
        .expect("C(g) after the publish");
    let below = ReadView::AsOf(Position {
        generation,
        sequence,
    });
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let before = (own.listed(), own.lookups());
    let rows = read(&own, &rig, all, below);
    assert_eq!(
        (own.listed(), own.lookups()),
        before,
        "a pass at or below C(g) read the log"
    );
    assert!(rows.starts_with("Ok([Fact"));
    let oracle = readers(&rig).1;
    assert_eq!(rows, read(&oracle, &rig, all, below));
}

/// The lookups read the compacted files below C(g): a damaged file is their error, never fewer facts (V-4, C2e).
#[test]
fn a_damaged_file_fails_the_lookups_below_c_g() {
    let (rig, _) = revised("lookup-damage");
    for path in rig.files().values() {
        let bytes = rig.fs.read(path).unwrap();
        let k = bytes.len() - 1;
        rig.fs.poke(path, k, &[bytes[k] ^ 0x40]);
    }
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let wanted = [Wanted {
        series_id: rig.ids[0].0,
        from: i64::MIN,
        to: i64::MAX,
    }];
    assert!(r.lookup(&v, &wanted).is_err());
    let at = [WantedAt {
        series_id: rig.ids[0].0,
        t: T0,
        position: kvik_log::writer::Position {
            generation: 0,
            sequence: 1,
        },
    }];
    assert!(r.lookup_at(&v, &at).is_err());
}

/// A lookup by position over a compacted (series, t) holding two facts returns the one named.
#[test]
fn a_lookup_at_one_of_two_facts_at_one_t_below_c_g_returns_that_fact_alone() {
    let mut rig = ChunkRig::new("lookup-at-revised", 1);
    rig.emit(&[(0, 0, 1.0)]);
    rig.emit(&[(0, 0, 2.0)]);
    rig.seal_then(&[(0, H, 3.0)]);
    assert!(rig.compact() > 0);
    let (r, oracle) = readers(&rig);
    let v = r.snapshot().unwrap();
    let wanted = [Wanted {
        series_id: rig.ids[0].0,
        from: T0,
        to: T0,
    }];
    let both = oracle.lookup(&oracle.snapshot().unwrap(), &wanted).unwrap();
    assert_eq!(both.len(), 2);
    assert!(both.iter().all(|f| v.chunks().compacted(f.position)));
    for f in &both {
        let at = [WantedAt {
            series_id: rig.ids[0].0,
            t: T0,
            position: f.position,
        }];
        assert_eq!(r.lookup_at(&v, &at).unwrap(), vec![f.clone()]);
    }
}

fn fact_bytes() -> u64 {
    std::mem::size_of::<kvik_log::reader::FoundFact>() as u64
}

fn probe(
    r: &DurableReader,
    rig: &ChunkRig,
    facts: u64,
) -> Option<Vec<kvik_log::reader::FoundFact>> {
    let v = r.snapshot().unwrap();
    let wanted = [Wanted {
        series_id: rig.ids[0].0,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let within = Within {
        budget: facts * fact_bytes() * 2,
        above: None,
        upto: Some(v.cut().durable),
        expect: 0,
    };
    r.lookup_within(&v, &wanted, within).unwrap().0
}

/// A bounded lookup keeps the compacted rows within its budget too: past it, it cannot tell (the probe of
/// `search_back`), as the log alone cannot.
#[test]
fn a_bounded_lookup_past_its_budget_in_the_compacted_rows_cannot_tell() {
    let mut rig = ChunkRig::new("probe-chunks", 1);
    rig.emit(&(0..40).map(|k| (0, k * H / 40, 1.0)).collect::<Vec<_>>());
    rig.seal_then(&[(0, 2 * H, 2.0)]);
    assert!(rig.compact() > 0);
    let (r, oracle) = readers(&rig);
    assert!(
        r.snapshot().unwrap().chunks().compacted(
            r.lookup(
                &r.snapshot().unwrap(),
                &[Wanted {
                    series_id: rig.ids[0].0,
                    from: T0,
                    to: T0
                }]
            )
            .unwrap()[0]
                .position
        )
    );
    assert_eq!(probe(&oracle, &rig, 4), None);
    assert_eq!(probe(&r, &rig, 4), None);
    assert_eq!(probe(&r, &rig, 400), probe(&oracle, &rig, 400));
}

/// A bounded lookup whose log tail passes its budget cannot tell, whatever the compacted rows hold.
#[test]
fn a_bounded_lookup_past_its_budget_in_the_tail_cannot_tell() {
    let mut rig = ChunkRig::new("probe-tail", 1);
    rig.emit(&[(0, 0, 1.0)]);
    rig.seal_then(&[(0, H, 2.0)]);
    assert!(rig.compact() > 0);
    rig.emit(&(0..40).map(|k| (0, 2 * H + k, 3.0)).collect::<Vec<_>>());
    let (r, oracle) = readers(&rig);
    assert_eq!(probe(&oracle, &rig, 8), None);
    assert_eq!(probe(&r, &rig, 8), None);
}

/// The log segments of the rig, oldest first.
pub(super) fn segments(rig: &ChunkRig) -> Vec<std::path::PathBuf> {
    let log = rig.path().join(kvik_log::store::LOG_DIR);
    let mut s: Vec<_> = rig
        .fs
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(&log))
        .collect();
    s.sort();
    s
}

fn flip_middle(rig: &ChunkRig, path: &std::path::Path) {
    let bytes = rig.fs.read(path).unwrap();
    let k = bytes.len() * 3 / 4;
    rig.fs.poke(path, k, &[bytes[k] ^ 0x40]);
}

/// Damage in the log above C(g) gives the same answer through chunks and tail as through the log alone.
#[test]
fn damage_in_the_tail_reads_the_same_through_chunks_as_through_the_log() {
    let (rig, times) = revised("tail-damage");
    flip_middle(&rig, segments(&rig).last().unwrap());
    let (r, oracle) = readers(&rig);
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    for view in [ReadView::Current, ReadView::History] {
        assert_eq!(read(&r, &rig, all, view), read(&oracle, &rig, all, view));
    }
    differential(&rig, &times).unwrap();
}

/// Damage in a log segment under compacted files: reads and lookups through chunks stay whole, and the log alone does
/// not. A lookup needs no read before it that met the damage (Q-13724).
#[test]
fn damage_in_a_compacted_log_segment_leaves_chunk_reads_and_lookups_whole() {
    let (rig, _) = revised("compacted-damage");
    let (r, _) = readers(&rig);
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let before = read(&r, &rig, all, ReadView::History);
    let wanted = [Wanted {
        series_id: rig.ids[0].0,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let looked = r.lookup(&r.snapshot().unwrap(), &wanted).unwrap();
    flip_middle(&rig, &segments(&rig)[0]);
    let (first, _) = readers(&rig);
    let got = first.lookup(&first.snapshot().unwrap(), &wanted);
    assert_eq!(got.unwrap(), looked);
    let (r, oracle) = readers(&rig);
    assert_eq!(read(&r, &rig, all, ReadView::History), before);
    assert_ne!(read(&oracle, &rig, all, ReadView::History), before);
    assert_eq!(r.lookup(&r.snapshot().unwrap(), &wanted).unwrap(), looked);
}

/// A cut held across a publish reads the same rows through chunks and tail as the log alone at that cut (V-3).
#[test]
fn a_cut_held_across_a_publish_reads_what_the_log_alone_reads_at_it() {
    let mut rig = ChunkRig::new("held", 2);
    rig.emit(&[(0, 0, 1.0), (1, 0, 2.0)]);
    rig.seal_then(&[(0, H, 3.0), (0, 0, 4.0)]);
    assert!(rig.compact() > 0);
    rig.seal_then(&[(1, 2 * H, 5.0)]);
    let (r, oracle) = readers(&rig);
    let (v, w) = (r.snapshot().unwrap(), oracle.snapshot().unwrap());
    let held = v.chunks().clone();
    assert!(rig.compact() > 0);
    rig.emit(&[(0, 3 * H, 6.0)]);
    assert_eq!(v.chunks(), &held);
    for &id in &rig.ids {
        let wanted = [Wanted {
            series_id: id.0,
            from: i64::MIN,
            to: i64::MAX,
        }];
        let at_cut = r.lookup(&v, &wanted).unwrap();
        assert!(!at_cut.is_empty());
        assert_eq!(at_cut, oracle.lookup(&w, &wanted).unwrap());
    }
    lookups_agree(&r, &oracle, &rig).unwrap();
}
