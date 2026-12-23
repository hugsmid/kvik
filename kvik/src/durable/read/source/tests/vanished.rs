//! Segments that vanish between the passes of one read (Q-1066, Q-12936).

use std::path::PathBuf;
use std::time::Duration;

use super::{Rig, all, at, collect, facts, reader_with, sealed_holding, seals, tiny, unpositioned};
use crate::durable::read::cache::{LEAST_MEMORY, Sizes};
use crate::error::QueryError;
use crate::read::View;
use crate::time::{TimeRange, Timestamp};
use crate::types::{Fact, Intent, Reading, Value};

const HOUR: i64 = 3_600_000_000_000;

/// Text readings of `id`, one call, and the segment they were sealed in.
fn sealed(rig: &mut Rig, id: crate::types::SeriesId, from: i64, n: i64, name: &str) -> PathBuf {
    let rs: Vec<Reading> = (0..n)
        .map(|k| {
            Reading::new(
                id,
                Timestamp(from + k),
                Value::Text(format!("{name}-{k:03}")),
            )
        })
        .collect();
    rig.emit_readings(&rs, Intent::Normal);
    sealed_holding(rig, format!("{name}-000").as_bytes())
}

/// The lowest segment with facts holds the last times, and a pass that takes nothing from it goes first.
#[test]
fn a_read_of_several_passes_ends_when_a_segment_vanishes_between_them() {
    let mut rig = Rig::log_only("vanished-between", seals(Duration::from_millis(20)));
    let id = rig.ids[2];
    let now = rig.clock.wall().0;
    let low = sealed(&mut rig, id, now - 1_000, 30, "VB-LAST");
    sealed(&mut rig, id, now - 10_000, 30, "VB-FIRST");
    sealed(&mut rig, id, now - 5_000, 30, "VB-SECOND");
    let reader = reader_with(&rig.env, &rig.dir, tiny(4));
    // So that the stream's first passes are sized by what the segments hold, and none meets the lowest's facts.
    let first = TimeRange {
        from: Timestamp(now - 10_000),
        to: Timestamp(now - 9_999),
    };
    let one = facts(reader.clone(), id, first, View::History).unwrap();
    assert_eq!(one.map(Result::unwrap).count(), 1);
    let mut s = facts(reader.clone(), id, all(), View::History).unwrap();
    for _ in 0..5 {
        s.next().unwrap().unwrap();
    }
    // With any that the definitions were sealed in before it, so that none is below.
    for p in rig.fs.paths() {
        if p.extension().is_some_and(|e| e == "kvl") && p <= low {
            crate::env::Fs::remove_file(&rig.fs, &p).unwrap();
        }
    }
    let rest: Vec<_> = s.collect();
    assert!(
        matches!(rest.last(), Some(Err(QueryError::NotAvailable { .. }))),
        "{rest:?}"
    );
    // So does a read that began after it went, while no record explains the bottom of the log (Q-13020).
    let later =
        facts(reader, id, all(), View::History).and_then(Iterator::collect::<Result<Vec<_>, _>>);
    assert!(
        matches!(later, Err(QueryError::NotAvailable { .. })),
        "{later:?}"
    );
    rig.shut();
}

/// As `at_ends_not_available_when_a_segment_an_earlier_span_listed_is_gone_at_a_later_span`: no compacted file holds the
/// facts of the segment (Q-12942).
#[test]
fn at_ends_not_available_when_a_segment_the_log_alone_holds_is_gone_at_a_later_span() {
    let mut rig = Rig::log_only("vanished-at", seals(Duration::from_millis(20)));
    let id = rig.ids[2];
    let now = rig.clock.wall().0;
    let pad = "o".repeat(240);
    sealed(&mut rig, id, now - 100 * HOUR, 20, &format!("VA-OLD-{pad}"));
    let five = sealed(&mut rig, id, now - 5 * HOUR, 1, "VA-FIVE");
    // The mark moves on to a later segment, so the removed one is not the segment the mark names.
    let other = [Reading::new(rig.ids[0], Timestamp(now), Value::F64(1.0))];
    rig.emit_readings(&other, Intent::Normal);
    let r = reader_with(&rig.env, &rig.dir, Sizes::of(LEAST_MEMORY));
    let (fs, mut five, mut n) = (rig.fs.clone(), Some(five), 0);
    // The first span, the probe, the second span.
    *r.after_lookup.0.lock().unwrap() = Some(Box::new(move || {
        n += 1;
        if n == 3
            && let Some(p) = five.take()
        {
            crate::env::Fs::remove_file(&fs, &p).unwrap();
        }
    }));
    let got = at(&r, id, Timestamp(now), View::Current);
    assert!(
        matches!(got, Err(QueryError::NotAvailable { .. })),
        "{got:?}"
    );
    rig.shut();
}

/// The other half of Q-12942: the compacted files hold its facts before it goes, so nothing is missed.
#[test]
fn a_segment_the_compacted_files_cover_gone_between_passes_leaves_the_answer_the_models() {
    // The first span of an `at`, or its probe, is the last lookup before it.
    for (stream, after) in [(false, 1), (false, 2), (true, 0)] {
        let mut rig = Rig::with_log("vanished-covered", seals(Duration::from_millis(20)));
        let id = rig.ids[2];
        let now = rig.clock.wall().0;
        let first = sealed(&mut rig, id, now - 100 * HOUR, 30, "VC-FIRST");
        let last = sealed(&mut rig, id, now - 5 * HOUR, 30, "VC-LAST");
        // The mark moves on to a later segment, so neither is the segment the mark names.
        let other = [Reading::new(rig.ids[0], Timestamp(now), Value::F64(1.0))];
        rig.emit_readings(&other, Intent::Normal);
        let covered = || {
            let r = reader_with(&rig.env, &rig.dir, Sizes::of(LEAST_MEMORY));
            let last = at(&r, id, Timestamp(now), View::Current).unwrap().unwrap();
            let at = kvik_log::writer::Position {
                generation: last.position.generation,
                sequence: last.position.sequence,
            };
            r.snapshot().unwrap().chunks().compacted(at)
        };
        let mut tries = 0;
        while !covered() {
            tries += 1;
            assert!(tries < 4_000, "never compacted");
            std::thread::sleep(Duration::from_millis(5));
        }
        let gone = [first, last];
        let mut both = Some(gone.clone());
        let fs = rig.fs.clone();
        let mut remove = move || {
            for p in both.take().into_iter().flatten() {
                crate::env::Fs::remove_file(&fs, &p).unwrap();
            }
        };
        // Above what they cover, so that every pass still reads the log.
        let other = [Reading::new(
            rig.ids[0],
            Timestamp(now + 1),
            Value::F64(2.0),
        )];
        rig.emit_readings(&other, Intent::Normal);
        let model = rig.model.reader();
        if stream {
            let r = reader_with(&rig.env, &rig.dir, tiny(4));
            let mut s = facts(r, id, all(), View::History).unwrap();
            let mut got: Vec<_> = s.by_ref().take(5).collect::<Result<_, _>>().unwrap();
            remove();
            got.extend(collect(s).unwrap());
            let want = collect(model.facts(id, all(), View::History).unwrap()).unwrap();
            assert_eq!((got.len(), unpositioned(got)), (60, unpositioned(want)));
        } else {
            let r = reader_with(&rig.env, &rig.dir, Sizes::of(LEAST_MEMORY));
            let mut n = 0;
            *r.after_lookup.0.lock().unwrap() = Some(Box::new(move || {
                n += 1;
                if n == after {
                    remove();
                }
            }));
            let got = at(&r, id, Timestamp(now), View::Current).unwrap();
            let want = model.at(id, Timestamp(now), View::Current).unwrap();
            assert!(want.is_some());
            let row = |f: Option<Fact>| unpositioned(f.into_iter().collect());
            assert_eq!(row(got), row(want));
        }
        assert!(gone.iter().all(|p| rig.fs.read(p).is_none()));
        rig.shut();
    }
}
