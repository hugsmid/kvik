use std::ops::Range;
use std::time::Duration;

use kvik_log::content::BatchContent;
use kvik_log::facts::FactFlags as LogFlags;
use kvik_log::reader::VoidCause;
use kvik_log::scan::{InvalidRegion, LossCause as ScanCause};

use std::sync::Arc;

use super::super::read::pmap::NODE;
use super::super::read::pmap::count::{self, Counts};
use super::*;
use crate::env::ManualClock;
use crate::series::{Kind, SeriesSpec, ValueType};

fn batch(first: u64, items: Vec<Item>) -> ReadEvent {
    let n: u64 = items.iter().map(Item::sequences).sum();
    let p = |sequence| LogPos {
        generation: 0,
        sequence,
    };
    ReadEvent::Batch(ReadBatch {
        file_id: 1,
        offset: 0,
        first: p(first),
        last: p(first + n - 1),
        commit_time: first as i64,
        content: BatchContent {
            first_sequence: first,
            received_at: first as i64,
            items,
        },
    })
}

const MARK: LogPos = LogPos {
    generation: 0,
    sequence: 100,
};

fn region(start: u64, before: Option<u64>, after: Option<u64>) -> ReadEvent {
    ReadEvent::Corruption {
        file_id: 1,
        generation: 0,
        earlier: false,
        region: InvalidRegion {
            start,
            end: start + 64,
            last_sequence_before: before,
            first_sequence_after: after,
            cause: ScanCause::Corruption,
        },
        through: None,
    }
}

fn fact(t: i64, v: f64) -> Item {
    Item::Fact(FactRow {
        series_id: 1,
        t,
        quality: LogQuality::Good,
        flags: LogFlags::default(),
        value: LogValue::F64(v.to_bits()),
        changed_at: None,
    })
}

fn fact_of(series_id: u32, t: i64) -> Item {
    match fact(t, 1.0) {
        Item::Fact(row) => Item::Fact(FactRow { series_id, ..row }),
        other => other,
    }
}

/// An index of `series` series with 20 facts each in 80 batches, published, then given one batch with one fact:
/// what that batch cost the map.
fn cost_of_one_fact(series: u32) -> Counts {
    let mut i = Index::default();
    let mut next = 1;
    for t in 0..20 {
        // Four batches each, so the commit times' map is the same size whatever the series.
        for ids in (1..=series).collect::<Vec<_>>().chunks(series as usize / 4) {
            let items: Vec<_> = ids.iter().map(|id| fact_of(*id, t)).collect();
            let n = items.len() as u64;
            i.apply(&[batch(next, items)], MARK);
            next += n;
        }
    }
    let published = i.clone();
    let ((), c) = count::during(|| {
        i.apply(&[batch(next, vec![fact_of(series / 2, 20)])], MARK);
    });
    assert_eq!(published.series_facts(series / 2).count(), 20);
    assert_eq!(i.series_facts(series / 2).count(), 21);
    assert_eq!(i.latest_t(series / 2), Some(20));
    c
}

#[test]
fn a_refresh_after_a_publish_costs_about_the_same_whatever_the_number_of_series() {
    let small = cost_of_one_fact(128);
    let large = cost_of_one_fact(16_384);
    // One node a level on each path it changes: one level more for 128 times the series, and a root that grows.
    assert!(
        large.copied <= small.copied + 2 * NODE as u64,
        "{small:?} {large:?}"
    );
    assert!(
        large.allocations <= small.allocations + 2,
        "{small:?} {large:?}"
    );
    assert!(
        large.bytes <= small.bytes + 2 * 1_024,
        "{small:?} {large:?}"
    );
    assert!(
        large.allocations <= 16 && large.bytes <= 24 * 1_024,
        "{large:?}"
    );
}

/// An index of one gauge with `n` facts at seconds 1 to `n`: what a live-state read at the end costs the map.
fn cost_of_live(n: i64) -> Counts {
    let spec = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    );
    let def = super::super::registry::definition_of(&spec, 1, Duration::from_secs(300)).unwrap();
    let mut i = Index::default();
    i.apply(
        &[batch(
            1,
            vec![Item::Entry(Box::new(Entry::Definition(Box::new(def))))],
        )],
        MARK,
    );
    let mut next = 2;
    for first in (1..=n).step_by(10_000) {
        let items: Vec<_> = (first..(first + 10_000).min(n + 1))
            .map(|t| fact(t * 1_000_000_000, t as f64))
            .collect();
        let len = items.len() as u64;
        i.apply(&[batch(next, items)], MARK);
        next += len;
    }
    let clocks = super::super::clock::Clocks::new(Arc::new(ManualClock::new(Timestamp(0))));
    let now = (n + 1) * 1_000_000_000;
    let (live, c) = count::during(|| super::super::windows::live_in(&i, &clocks, SeriesId(1), now));
    assert!(matches!(live, Ok(crate::read::Live::Value(_))), "{live:?}");
    c
}

#[test]
fn a_live_read_visits_a_path_whatever_the_length_of_the_series() {
    let (short, long) = (cost_of_live(1_000), cost_of_live(200_000));
    assert!(long.visited <= short.visited + 4, "{short:?} {long:?}");
    assert_eq!(long.allocations, short.allocations, "{short:?} {long:?}");
    assert!(long.visited <= 16, "{long:?}");
}

#[test]
fn a_void_cuts_facts_and_entries_back_and_rebuilds_the_registry() {
    let spec = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    );
    let def = super::super::registry::definition_of(&spec, 1, Duration::from_secs(300)).unwrap();
    let mut i = Index::default();
    i.apply(
        &[
            batch(1, vec![Item::from(Entry::Definition(Box::new(def)))]),
            batch(2, vec![fact(10, 1.0), fact(20, 2.0)]),
            batch(
                4,
                vec![Item::from(Entry::Alias {
                    id: 1,
                    name: "a/b/d".into(),
                })],
            ),
        ],
        MARK,
    );
    assert!(i.registry().resolve("a/b/d").is_some());
    assert_eq!(i.series_facts(1).count(), 2);
    // A start truncated everything above position 2: the second fact and the alias are void.
    i.apply(
        &[ReadEvent::Void {
            above: LogPos {
                generation: 0,
                sequence: 2,
            },
            cause: VoidCause::Rewritten,
        }],
        MARK,
    );
    assert!(i.registry().resolve("a/b/d").is_none());
    assert!(i.registry().resolve("a/b/c").is_some());
    let left: Vec<_> = i.series_facts(1).map(|s| s.row.t).collect();
    assert_eq!(left, vec![10]);
    assert_eq!(i.latest_t(1), Some(10));
    assert_eq!(i.first().map(|p| p.sequence), Some(1));
    // Positions above the void are taken again.
    i.apply(&[batch(3, vec![fact(30, 3.0)])], MARK);
    assert_eq!(i.latest_t(1), Some(30));
    // Everything void.
    i.apply(
        &[ReadEvent::Void {
            above: LogPos::default(),
            cause: VoidCause::Rewritten,
        }],
        MARK,
    );
    assert!(i.registry().get(1).is_none());
    assert_eq!(i.series_facts(1).count(), 0);
    assert_eq!(
        i.fact_series().count(),
        0,
        "a series the void emptied is gone"
    );
    assert_eq!(i.first(), None);
    i.apply(&[batch(5, vec![fact(40, 4.0)])], MARK);
    assert_eq!(i.first().map(|p| p.sequence), Some(5));
}

#[test]
fn a_region_found_by_a_read_is_a_latched_loss_between_its_batches() {
    let mut i = Index::default();
    let found = i.apply(
        &[
            batch(1, vec![fact(10, 1.0)]),
            region(100, Some(1), Some(4)),
            batch(4, vec![fact(40, 4.0)]),
        ],
        MARK,
    );
    assert_eq!(found.len(), 1);
    let l = &i.losses(&[])[0];
    assert_eq!(
        (l.identity, l.first, l.last),
        (
            Position::new(0, 2),
            Some(Position::new(0, 2)),
            Some(Position::new(0, 3))
        )
    );
    assert_eq!(
        (l.commit_time_before, l.commit_time_after),
        (Some(Timestamp(1)), Some(Timestamp(4)))
    );
    assert!(!l.recorded);
    // Found again by a later pass: one loss.
    assert!(i.apply(&[region(100, Some(1), Some(4))], MARK).is_empty());
    assert_eq!(i.losses(&[]).len(), 1);
}

#[test]
fn a_region_at_the_tail_runs_to_the_marks_position_and_a_record_replaces_it() {
    let mut i = Index::default();
    i.apply(
        &[batch(1, vec![fact(10, 1.0)]), region(100, Some(1), None)],
        MARK,
    );
    let l = &i.losses(&[])[0];
    assert_eq!(l.last, Some(Position::new(0, MARK.sequence)));
    let record = LostRange {
        positions: None,
        identity: (0, 2),
        first: (0, 2),
        last: (0, MARK.sequence),
        file_id: 1,
        offset: 100,
        length: 64,
        cause: LogCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: Some(1),
        time_after: None,
        extends: false,
        stamp: None,
    };
    let losses = i.losses(&[record]);
    assert_eq!(losses.len(), 1);
    assert!(losses[0].recorded);
}

#[test]
fn a_region_that_held_no_position_is_no_loss() {
    let mut i = Index::default();
    let found = i.apply(
        &[
            batch(1, vec![fact(10, 1.0)]),
            region(100, Some(1), Some(2)),
            batch(2, vec![fact(20, 2.0)]),
        ],
        MARK,
    );
    assert!(found.is_empty());
}

fn label_change() -> Entry {
    Entry::Label(kvik_log::entries::Label {
        id: 1,
        from: None,
        items: vec![("k".into(), kvik_log::entries::LabelOp::Remove)],
    })
}

#[test]
fn no_index_map_or_registry_file_holds_a_label_change() {
    let alias = Entry::Alias {
        id: 1,
        name: "x".into(),
    };
    let at = |sequence| LogPos {
        generation: 0,
        sequence,
    };
    let mut i = Index::default();
    i.apply(
        &[batch(
            1,
            vec![Item::from(label_change()), Item::from(alias.clone())],
        )],
        MARK,
    );
    let held: Vec<_> = i.entries.iter().map(|(_, (_, e))| e.clone()).collect();
    assert_eq!(held, vec![alias.clone()]);
    let seeded = Index::seeded(
        at(2),
        [(at(1), 0, &label_change()), (at(2), 0, &alias)],
        &[],
    );
    assert_eq!(seeded.entries.len(), 1);
    let mut below = Index::default();
    below.restore_below([(at(1), 0, label_change())]);
    assert_eq!(below.entries.len(), 0);
    let mut m = PMap::default();
    m.insert(at(1), (0, label_change()));
    m.insert(at(2), (0, alias));
    assert_eq!(
        registry_file(&m, &Registry::default(), MARK, 0)
            .entries
            .len(),
        1
    );
}

/// Q-13233: the first batch taken above a position answers for it only where nothing between the two is missing.
#[test]
fn the_next_batch_has_a_commit_time_only_where_it_follows_the_position() {
    let at = |generation, sequence| LogPos {
        generation,
        sequence,
    };
    let p = |sequence| at(0, sequence);
    let two = |first| batch(first, vec![fact(0, 1.0), fact(1, 1.0)]);
    let mut i = Index::without_facts();
    i.apply(&[two(5), two(7), two(20)], MARK);
    let after = |i: &Index| {
        (3..=22)
            .map(|s| i.commit_time_after(p(s)).told())
            .collect::<Vec<_>>()
    };
    let mut want = vec![None; 20];
    want[1..5].copy_from_slice(&[Some(5), Some(5), Some(7), Some(7)]);
    want[16..18].copy_from_slice(&[Some(20); 2]);
    assert_eq!(after(&i), want);
    let void = |above| ReadEvent::Void {
        above,
        cause: VoidCause::Rewritten,
    };
    i.apply(&[void(p(8)), batch(9, vec![fact(2, 1.0); 13])], MARK);
    assert_eq!(i.commit_time_after(p(8)).told(), Some(9));
    assert_eq!(i.commit_time_after(p(20)).told(), Some(9));
    i.apply(&[void(p(8))], MARK);
    assert_eq!(i.commit_time_after(p(8)).told(), None);
    assert_eq!(i.commit_time_after(p(6)).told(), Some(7));
}

#[test]
fn the_origin_is_followed_by_the_first_batch_of_the_log_and_by_no_later_one() {
    let mut i = Index::without_facts();
    assert_eq!(i.commit_time_after(LogPos::default()).told(), None);
    i.apply(&[batch(1, vec![fact(0, 1.0)])], MARK);
    assert_eq!(i.commit_time_after(LogPos::default()).told(), Some(1));
    let mut released = Index::without_facts();
    released.apply(&[batch(2, vec![fact(0, 1.0)])], MARK);
    assert_eq!(released.commit_time_after(LogPos::default()).told(), None);
}

/// `batch` in `generation`, committed at 100.
fn batch_of(generation: u32, first: u64) -> ReadEvent {
    let ReadEvent::Batch(mut b) = batch(first, vec![fact(0, 1.0)]) else {
        unreachable!()
    };
    (b.first.generation, b.last.generation) = (generation, generation);
    b.commit_time = 100;
    ReadEvent::Batch(b)
}

/// Every generation starts at sequence 1 (`spec.md` §2.3), so only its first batch follows the end of the one before.
#[test]
fn the_last_batch_of_a_generation_is_followed_by_the_first_of_the_next() {
    let p = |sequence| LogPos {
        generation: 0,
        sequence,
    };
    for (generation, first, want) in [(1, 1, Some(100)), (1, 2, None), (2, 1, None)] {
        let at = format!("{generation}:{first}");
        let mut i = Index::without_facts();
        i.apply(
            &[batch(5, vec![fact(0, 1.0)]), batch_of(generation, first)],
            MARK,
        );
        assert_eq!(i.commit_time_after(p(5)).told(), want, "{at}");
        assert_eq!(i.commit_time_after(p(6)).told(), None, "{at}: 6 is missing");
    }
}

/// A cursor file may name any position.
#[test]
fn the_last_position_there_can_be_has_no_batch_that_follows_it() {
    let last = |generation| LogPos {
        generation,
        sequence: u64::MAX,
    };
    let mut i = Index::without_facts();
    i.apply(&[batch(5, vec![fact(0, 1.0)]), batch_of(1, 1)], MARK);
    assert_eq!(i.commit_time_after(last(0)).told(), None);
    assert_eq!(i.commit_time_after(last(1)).told(), None);
}

fn p(sequence: u64) -> LogPos {
    LogPos {
        generation: 0,
        sequence,
    }
}

fn void_above(above: LogPos) -> ReadEvent {
    ReadEvent::Void {
        above,
        cause: VoidCause::Rewritten,
    }
}

/// An index that lets go of all but the newest `n` batches, and the whole one, both without facts.
fn bounded(n: usize) -> [Index; 2] {
    commits::KEEP_AT_OPEN.set(Some(n));
    let i = Index::without_facts();
    commits::KEEP_AT_OPEN.set(None);
    let whole = Index {
        no_facts: true,
        ..Index::whole()
    };
    [i, whole]
}

#[test]
fn the_index_holds_the_newest_batches_and_says_below_for_the_rest() {
    let [mut i, mut whole] = bounded(3);
    // Two positions a batch, one batch missing between 5 and 8.
    let batches = [1, 3, 8, 10, 12, 14].map(|s| batch(s, vec![fact(0, 1.0), fact(1, 1.0)]));
    for (k, b) in batches.iter().enumerate() {
        for x in [&mut i, &mut whole] {
            x.apply(std::slice::from_ref(b), MARK);
        }
        assert_eq!(i.commits.held(), (k + 1).min(3));
        let floor = i.commits.floor();
        // The last position let go, not one more or less.
        let want = [None, None, None, Some(2), Some(4), Some(9)][k];
        assert_eq!(floor.map(|f| f.at.sequence), want);
        assert!(floor.is_none_or(|f| f.ended));
        for s in 0..=16 {
            let got = i.commit_time_after(p(s));
            match floor.filter(|f| p(s) < f.at) {
                Some(f) => assert_eq!(got, Known::Below(f)),
                None => assert_eq!(got, whole.commit_time_after(p(s)), "after {s}"),
            }
        }
        for at in 0..=15 {
            let got = i.commit_at(at);
            let want = whole.commit_at(at);
            match (floor, want) {
                (Some(f), Known::Held(q)) if q.is_none_or(|q| q <= f.at) => {
                    assert_eq!(got, Known::Below(f), "at {at}")
                }
                _ => assert_eq!(got, want, "at {at}"),
            }
        }
    }
}

#[test]
fn the_index_holds_a_fixed_number_of_batches_however_many_it_takes() {
    let mut i = Index::without_facts();
    let mut most = 0;
    for s in 1..=60_000u64 {
        let ReadEvent::Batch(mut b) = batch(1, Vec::new()) else {
            unreachable!()
        };
        // Every other one after a gap, so that both maps fill.
        (b.first, b.last, b.commit_time) = (p(3 * s + s % 2), p(3 * s + 2), s as i64);
        i.batch(&b);
        most = most.max(i.commits.held());
    }
    assert_eq!(most, commits::KEEP + commits::KEEP / 16);
    assert!(i.commits.held() >= commits::KEEP);
}

#[test]
fn a_void_below_what_is_held_moves_the_floor_and_marks_the_summaries_stale() {
    let one = |s| batch(s, vec![fact(s as i64, 1.0)]);
    let taken = |upto| {
        let [mut i, _] = bounded(2);
        i.apply(&(1..=upto).map(one).collect::<Vec<_>>(), MARK);
        i
    };
    let floor = |i: &Index| i.commits.floor().map(|f| (f.at.sequence, f.ended));
    let mut i = taken(6);
    assert_eq!(floor(&i), Some((4, true)));
    i.apply(&[void_above(p(6))], MARK);
    assert!(!i.summary_stale(), "nothing lies above it");
    i.apply(&[void_above(p(5))], MARK);
    assert_eq!((floor(&i), i.commits.held()), (Some((4, true)), 1));
    assert!(i.summary_stale());

    let mut i = taken(6);
    i.apply(&[void_above(p(2))], MARK);
    assert_eq!((floor(&i), i.commits.held()), (Some((2, false)), 0));
    assert!(i.summary_stale());
    // Nothing is held now, and batches up to 2 were still taken.
    i.set_summary(ById::default());
    i.apply(&[void_above(p(2))], MARK);
    assert!(!i.summary_stale());
    i.apply(&[void_above(p(1))], MARK);
    assert!(i.summary_stale());
    assert_eq!(floor(&i), Some((1, false)));
}

#[test]
fn a_batch_after_such_a_void_follows_the_position_it_follows() {
    let [mut i, _] = bounded(2);
    let one = |s| batch(s, vec![fact(s as i64, 1.0)]);
    i.apply(&(1..=6).map(one).collect::<Vec<_>>(), MARK);
    i.apply(&[void_above(p(3)), batch(4, vec![fact(0, 1.0); 2])], MARK);
    for s in [3, 4] {
        assert_eq!(i.commit_time_after(p(s)), Known::Held(Some(4)), "{s}");
    }
    assert_eq!(i.commit_time_after(p(5)), Known::Held(None));
    assert!(matches!(i.commit_time_after(p(2)), Known::Below(_)));
    // One that leaves a gap after the void does not follow it.
    i.apply(&[void_above(p(3)), one(5)], MARK);
    assert_eq!(i.commit_time_after(p(3)), Known::Held(None));
    assert_eq!(i.commit_time_after(p(4)), Known::Held(Some(5)));
}

#[test]
fn the_first_batch_of_the_next_generation_follows_a_floor_only_where_a_batch_ends_there() {
    // At a seed, or where a batch was let go, one ends.
    let mut seeded = Index::seeded(p(5), [], &[]);
    let [mut trimmed, _] = bounded(1);
    trimmed.apply(&[batch(5, vec![fact(0, 1.0)])], MARK);
    for i in [&mut seeded, &mut trimmed] {
        i.apply(&[batch_of(1, 1)], MARK);
        assert_eq!(i.commits.floor().map(|f| f.at), Some(p(5)));
        assert_eq!(i.commit_time_after(p(5)), Known::Held(Some(100)));
        assert_eq!(i.commit_time_after(p(6)), Known::Held(None));
    }
    // A void may end anywhere: the log tells.
    let [mut voided, _] = bounded(1);
    voided.apply(
        &[
            batch(4, vec![fact(0, 1.0); 3]),
            batch(7, vec![fact(0, 1.0)]),
        ],
        MARK,
    );
    voided.apply(&[void_above(p(5)), batch_of(1, 1)], MARK);
    assert!(matches!(voided.commit_time_after(p(5)), Known::Below(f) if !f.ended));
    for next in [batch_of(1, 2), batch_of(2, 1)] {
        let mut i = Index::seeded(p(5), [], &[]);
        i.apply(&[next], MARK);
        assert_eq!(i.commit_time_after(p(5)), Known::Held(None));
    }
}

/// Batches a store of the home workload commits in an hour, at a reading a batch: 37 series, a reading a second each.
const AN_HOUR: u64 = 37 * 3_600;

#[test]
fn sixteen_hours_of_batches_hold_under_one_mebibyte() {
    let take = |i: &mut Index, hours: Range<u64>, scale: u64| {
        let mut most = 0;
        for s in hours.start * AN_HOUR * scale + 1..=hours.end * AN_HOUR * scale {
            let ReadEvent::Batch(mut b) = batch(1, Vec::new()) else {
                unreachable!()
            };
            (b.first, b.last, b.commit_time) = (p(s), p(s), s as i64);
            i.batch(&b);
            if s % 101 == 0 {
                most = most.max(i.commits.bytes());
            }
        }
        most
    };
    for scale in [1, 2] {
        let mut running = Index::without_facts();
        let first = take(&mut running, 0..8, scale);
        let mut whole = Index::without_facts();
        take(&mut whole, 0..8, scale);
        let seeded = Index::seeded(p(8 * AN_HOUR * scale), [], &[]);
        for (way, mut i) in [("running", running), ("whole", whole), ("seeded", seeded)] {
            let most = first.max(take(&mut i, 8..16, scale));
            assert!(most < 1 << 20, "{way}, x{scale}: {most} bytes");
            assert!(i.commits.held() >= commits::KEEP, "{way}, x{scale}");
        }
    }
}

/// Only the deliverer asks for commit times, of an index without facts.
#[test]
fn an_index_of_facts_holds_no_commit_times() {
    commits::OF_FACTS.set(false);
    let mut held = [Index::default(), Index::without_facts()];
    for i in &mut held {
        i.apply(&[batch(1, vec![fact(0, 1.0)])], MARK);
    }
    commits::OF_FACTS.set(true);
    assert_eq!(held.map(|i| i.commits.held()), [0, 1]);
}
