//! Holes in an open store: what history, health and the losses say until the records speak and after.

use super::*;
use crate::durable::restore::open_tests::shut;
use crate::health::{Health, LossKind, Reason};
use crate::{QueryError, Store, View};
use kvik_backup::fake::block_on;

/// Off is neither the chunk job nor compaction, so nothing lists a segment.
fn open(b: &Base, compact: bool, scrub: bool) -> Store {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let mut c = b.config.clone().env(b.env.clone());
    (c.chunk_job, c.compaction.enabled) = (compact, false);
    if !scrub {
        c.scrub.period = None;
    }
    block_on(Store::open(c)).unwrap()
}

fn history(b: &Base, s: &Store) -> Result<usize, QueryError> {
    let mut n = 0;
    for &id in &b.series {
        let all = crate::Timestamp(0)..crate::Timestamp(i64::MAX / 2);
        let facts = s.reader().facts(crate::SeriesId(id), all, View::History)?;
        n += facts.collect::<Result<Vec<_>, _>>()?.len();
    }
    Ok(n)
}

/// Moves the store's time on until `f`, a turn of its thread at a time.
fn until(b: &Base, what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..4_000 {
        if f() {
            return;
        }
        b.clock.advance(Duration::from_millis(500));
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("{what}: {:?}", b.records());
}

fn data_lost(s: &Store) -> Vec<((u64, u64), bool)> {
    let of = |l: crate::health::LossReport| {
        let (a, z) = (l.first.unwrap().sequence, l.last.unwrap().sequence);
        ((a, z), l.recorded)
    };
    let lost = s.losses().into_iter();
    lost.filter(|l| l.kind == LossKind::DataLost)
        .map(of)
        .collect()
}

fn reasons(s: &Store) -> Vec<Reason> {
    match s.health() {
        Health::Ok => Vec::new(),
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
        Health::Closed => panic!("closed"),
    }
}

/// History fails until the loss is recorded; no loss is shown before.
fn fails_until_recorded(b: &Base, s: &Store, lost: (u64, u64)) {
    until(b, "recorded", || {
        // Read first: a record between the two reads would fail what was right.
        let read = history(b, s);
        let shown = data_lost(s);
        assert!(shown.iter().all(|l| l.0 == lost), "{shown:?}");
        if shown.is_empty() {
            assert!(
                matches!(read, Err(QueryError::NotAvailable { .. })),
                "{read:?}"
            );
        }
        shown == [(lost, true)]
    });
    let named =
        |r: &Reason| matches!(r, Reason::DataLost(l) if l.first.unwrap().sequence == lost.0);
    assert!(reasons(s).iter().any(named));
}

/// As [`fails_until_recorded`]; then history answers without the facts that are gone.
fn fails_then_answers(b: &Base, s: &Store, lost: (u64, u64), left: usize) {
    fails_until_recorded(b, s, lost);
    let mut read = history(b, s);
    until(b, "history", || {
        read = history(b, s);
        read.is_ok()
    });
    assert_eq!(read.unwrap(), left);
}

const SETTINGS: [(bool, bool); 4] = [(false, true), (false, false), (true, true), (true, false)];

fn kept(compact: bool) -> Kept {
    if compact {
        Kept::Listed
    } else {
        Kept::Unlisted
    }
}

/// Of seven batches of two readings.
const FACTS: usize = 14;

#[test]
fn a_zeroed_segment_is_recorded_lost_when_nothing_serves_it() {
    for (compact, scrub) in SETTINGS {
        let b = base("store-zeroed", kept(compact));
        let (f, lost) = b.segments[2];
        b.zero(f);
        let s = open(&b, compact, scrub);
        fails_then_answers(&b, &s, lost, FACTS - 2);
        shut(s);
        assert_eq!(b.records()[0].file_id, f);
    }
}

#[test]
fn a_gone_segment_is_recorded_lost_when_nothing_serves_it() {
    for (compact, scrub) in SETTINGS {
        let b = base("store-gone", kept(compact));
        let (f, lost) = b.segments[2];
        b.remove(f);
        let s = open(&b, compact, scrub);
        fails_then_answers(&b, &s, lost, FACTS - 2);
        shut(s);
        assert_eq!(b.lost(), [lost]);
    }
}

/// The definitions go with the first segment: a series defined after it stands for the reads.
#[test]
fn history_over_a_gone_lowest_segment_fails_until_the_loss_is_recorded() {
    for harm in [Base::zero, |b: &Base, f| drop(b.remove(f))] {
        let mut b = base("store-lowest", Kept::Unlisted);
        let (f, lost) = b.segments[0];
        harm(&b, f);
        let s = open(&b, false, false);
        let id = crate::durable::read::chunk_rig::moving(&b.clock, || {
            let id = block_on(s.define_series(crate::durable::restore::open_tests::gauge("c/d/e")));
            let id = id.unwrap();
            crate::durable::restore::open_tests::emit(&s, id, 1_000, 1.0);
            id
        });
        b.series = vec![id.0];
        fails_then_answers(&b, &s, lost, 1);
        shut(s);
    }
}

#[test]
fn harm_that_compacted_files_serve_is_no_loss_and_leaves_history_whole() {
    for harm in [Base::zero, |b: &Base, f| drop(b.remove(f))] {
        let b = base("store-served", Kept::Compacted);
        harm(&b, b.segments[1].0);
        let s = open(&b, true, true);
        for _ in 0..200 {
            assert_eq!(history(&b, &s).unwrap(), FACTS);
            assert_eq!(data_lost(&s), []);
            b.clock.advance(Duration::from_millis(500));
            std::thread::sleep(Duration::from_millis(1));
        }
        shut(s);
        assert_eq!(b.lost(), []);
    }
}

/// The store read every fact of it before it went, and answers in the same run once the loss is recorded (Q-13254).
#[test]
fn a_series_read_from_a_gone_segment_answers_again_once_its_loss_is_recorded() {
    for (compact, scrub) in SETTINGS {
        let b = base("store-read-gone", kept(compact));
        let (f, lost) = b.segments[2];
        let s = open(&b, compact, scrub);
        assert_eq!(history(&b, &s).unwrap(), FACTS);
        b.remove(f);
        fails_then_answers(&b, &s, lost, FACTS - 2);
        assert_eq!(data_lost(&s), [(lost, true)]);
        let unknown = |r: &Reason| matches!(r, Reason::LossesUnknown { .. });
        until(&b, "health", || !reasons(&s).iter().any(unknown));
        shut(s);
        assert_eq!(b.lost(), [lost]);
    }
}

/// The store's time stands still, so that it examines nothing and the records are the test's alone.
#[test]
fn a_series_read_from_a_gone_segment_stays_unavailable_while_a_position_is_unrecorded() {
    let b = base("store-read-short", Kept::Unlisted);
    let (f, (first, last)) = b.segments[2];
    assert!(first < last);
    let s = open(&b, false, false);
    assert_eq!(history(&b, &s).unwrap(), FACTS);
    b.remove(f);
    let refused = || {
        for _ in 0..3 {
            let read = history(&b, &s);
            assert!(
                matches!(read, Err(QueryError::NotAvailable { .. })),
                "{read:?}"
            );
        }
    };
    refused();
    b.lose(f, (first, last - 1));
    refused();
    b.lose(f, (last, last));
    until(&b, "history", || history(&b, &s).is_ok());
    assert_eq!(history(&b, &s).unwrap(), FACTS - 2);
    shut(s);
}

#[test]
fn a_lookup_that_meets_a_hole_has_it_examined() {
    let b = base("store-lookup", Kept::Unlisted);
    let (f, lost) = b.segments[2];
    let s = open(&b, false, false);
    assert_eq!(history(&b, &s).unwrap(), FACTS);
    b.remove(f);
    // No reader but the lookup goes back there.
    fails_until_recorded(&b, &s, lost);
    shut(s);
    assert_eq!(b.lost(), [lost]);
    let s = open(&b, false, false);
    assert_eq!(history(&b, &s).unwrap(), FACTS - 2);
    shut(s);
}
