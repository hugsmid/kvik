//! Live reads in a reader process whose reader seeds again above facts it never read, over a release or a removed
//! segment the compacted files cover: nothing skipped is silent (Q-1011, Q-1013, Q-11661).

use std::collections::BTreeMap;

use kvik_log::directory::cadence::SERIES_INTERVAL;
use kvik_log::fs::FaultOp;

use super::executor::{At, DAY, appender, drive, present, releaser};
use super::tail_from::{history, last_released};
use super::*;
use crate::config::ReaderConfig;
use crate::durable::read::live::tests::{Held, apply};
use crate::env::Monotonic;
use crate::error::QueryError;
use crate::read::{
    Aggregate, CalendarPeriod, LiveId, LiveOptions, Query, ReadAnswer, Resolution, Selection,
    SessionOptions, View, Window,
};
use crate::store::Reader;
use crate::time::{LocalDate, TimeRange};
use crate::types::Position;

/// The clock's step between two calls: inside the default `cut_max_age`, so the session never closes `Idle`.
const STEP: Duration = Duration::from_secs(20 * 60);
pub(super) const TEN_HOURS: Duration = Duration::from_secs(10 * 3_600);

/// A session called at every [`STEP`], whose long batch interval keeps its reader from any round: the reader falls
/// behind and does not renew its lease.
pub(super) struct Called {
    s: crate::LiveSession,
    pub(super) ids: Vec<LiveId>,
    every: Duration,
    pub(super) held: BTreeMap<LiveId, Held>,
    opened: Position,
    pub(super) now: Timestamp,
    batches: usize,
    pub(super) errors: Vec<QueryError>,
}

impl Called {
    pub(super) fn open(r: &Rig, every: Duration, queries: &[Query]) -> Called {
        let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
        let mut s = reader
            .session_with(SessionOptions::new(every, Duration::from_millis(100)))
            .unwrap();
        let ids = queries
            .iter()
            .map(|q| s.open(q.clone(), LiveOptions::default()).unwrap())
            .collect();
        let mut c = Called {
            s,
            ids,
            every,
            held: BTreeMap::new(),
            opened: Position::ORIGIN,
            now: Timestamp(0),
            batches: 0,
            errors: Vec::new(),
        };
        let first = c.s.next(Duration::ZERO).unwrap().unwrap();
        (c.opened, c.now) = (first.durable, first.now);
        apply(&mut c.held, &first);
        while c.call() {}
        c
    }

    fn tail(r: &Rig, every: Duration) -> Called {
        let q = Query::Tail {
            sel: Selection::all(),
            start: crate::Start::Now,
        };
        Called::open(r, every, &[q])
    }

    /// Whether the call brought a batch.
    pub(super) fn call(&mut self) -> bool {
        match self.s.next(Duration::ZERO) {
            Ok(Some(b)) => {
                apply(&mut self.held, &b);
                assert!(self.held.values().all(|h| !h.closed), "{b:?}");
                self.now = b.now;
                self.batches += 1;
                true
            }
            Ok(None) => false,
            Err(e) => {
                self.errors.push(e);
                false
            }
        }
    }

    /// `span` passes with no batch and no round.
    fn quiet(&mut self, r: &Rig, span: Duration) {
        let mut left = span;
        while !left.is_zero() {
            let d = left.min(STEP);
            r.clock.advance(d);
            left -= d;
            assert!(!self.call());
        }
    }

    /// Time passes until the interval lets a batch through, and what follows it at once.
    pub(super) fn batch(&mut self, r: &Rig) {
        let started = r.clock.wall().0;
        loop {
            r.clock.advance(STEP);
            if self.call() {
                break;
            }
            let passed = Duration::from_nanos((r.clock.wall().0 - started) as u64);
            assert!(passed < self.every + 3 * STEP, "{:?}", self.errors);
        }
        while self.call() {}
    }

    /// Seals the open segment, the log's `sealed`-th, while the session is called with no round.
    fn seal(&mut self, r: &Rig, w: &Arc<Writer>, id: SeriesId, sealed: u64) {
        self.quiet(r, SEAL + Duration::from_secs(1));
        emit(w, id, DAY + sealed as i64, &format!("NEXT-{sealed}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            assert!(!self.call());
            w.log().as_ref().unwrap().stats().sealed_segments >= sealed
        });
    }

    /// Every position above the opening is delivered once or inside a `Lagged` or a `Gap`, and one was skipped.
    fn owes_nothing(&self, r: &Rig, ids: &[SeriesId]) {
        let h = &self.held[&self.ids[0]];
        let told = |p: Position| {
            h.lagged
                .iter()
                .chain(&h.gaps)
                .any(|(a, b)| *a <= p && p <= *b)
        };
        let mut owed: Vec<_> = ids.iter().flat_map(|id| history(r, *id)).collect();
        owed.retain(|f| f.position > self.opened && !told(f.position));
        owed.sort_by_key(|f| f.position);
        assert_eq!(h.tail, owed, "lagged {:?} gaps {:?}", h.lagged, h.gaps);
        assert!(!h.lagged.is_empty());
    }
}

/// How a segment the reader has still to read leaves the log.
#[derive(Clone, Copy, Debug)]
pub(super) enum Gone {
    Released,
    /// Compacted, with no record of a release (Q-11661).
    Removed,
}

/// A store with one sealed segment and a session on it.
pub(super) fn opened(
    name: &str,
    queries: impl Fn(SeriesId, SeriesId) -> Vec<Query>,
) -> (Rig, Arc<Writer>, [SeriesId; 2], Called) {
    let (r, w, id) = sealed_store(name, 1);
    let other = w
        .define(&SeriesSpec::new("a/c/other", Kind::Text, ""))
        .unwrap();
    let c = Called::open(&r, TEN_HOURS, &queries(id, other));
    (r, w, [id, other], c)
}

/// Has the session take a first fact of each series, commits more of each, and takes away the segments above the one
/// its reader stands in: with that one when released, the next alone when removed, as the reader holds its own open.
pub(super) fn pass_over(
    r: &Rig,
    w: &Arc<Writer>,
    [id, other]: [SeriesId; 2],
    c: &mut Called,
    how: Gone,
) {
    emit(w, id, 11, "HELD");
    emit(w, other, r.clock.wall().0, "OTHER-HELD");
    c.batch(r);
    let batches = c.batches;
    c.seal(r, w, id, 2);
    emit(w, id, 14, "SKIPPED");
    let skipped = history(r, id).last().unwrap().position;
    c.seal(r, w, id, 3);
    c.seal(r, w, id, 4);
    emit(w, other, r.clock.wall().0, "OTHER-SKIPPED");
    let kept = history(r, other).last().unwrap().position;
    c.seal(r, w, id, 5);
    // The directory of the seal before may have been written this late.
    c.quiet(r, SERIES_INTERVAL);
    until("a directory above every skipped fact", || {
        r.clock.advance(Duration::from_secs(1));
        assert!(!c.call());
        let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
        reader.refresh().unwrap();
        let d = reader.durable().unwrap().unwrap();
        d.seeded_through() >= Some(kept)
    });
    let recorded = matches!(how, Gone::Released);
    let gone = compact_and_release(r, w, 3, recorded);
    // Outside the spans the shapes read of `id`, so that it brings none of them right by itself.
    emit(w, id, DAY * 2, "ABOVE");
    let (_, through) = gone[2].range.unwrap();
    assert!((skipped.generation, skipped.sequence) <= through);
    unlink(r, if recorded { &gone } else { &gone[2..] });
    assert_eq!(c.batches, batches);
}

fn tail(_: SeriesId, _: SeriesId) -> Vec<Query> {
    vec![Query::Tail {
        sel: Selection::all(),
        start: crate::Start::Now,
    }]
}

/// `late`: the reader's last round before the release stands in the segment after the one its opening read last.
fn released_under_a_tail(name: &str, late: bool) {
    let (r, w, id) = sealed_store(name, 1);
    let mut c = Called::tail(&r, TEN_HOURS);
    emit(&w, id, 100, "HELD");
    if !late {
        c.batch(&r);
    }
    c.seal(&r, &w, id, 2);
    if late {
        c.batch(&r);
    }
    for k in 3..6 {
        emit(&w, id, 100 * k as i64, &format!("SEG-{k}"));
        c.seal(&r, &w, id, k);
    }
    let batches = c.batches;
    let gone = compact_and_release(&r, &w, 4, true);
    emit(&w, id, 1_000, "ABOVE");
    unlink(&r, &gone);
    c.batch(&r);
    assert_eq!(c.batches, batches + 1);
    emit(&w, id, 1_001, "AFTER");
    c.batch(&r);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    c.owes_nothing(&r, &[id]);
    let h = &c.held[&c.ids[0]];
    let (from, to) = h.lagged[0];
    let through = last_released(&r);
    // The last fact taken before stands below the last released, so a released one was skipped.
    assert!(
        from <= through && through <= to,
        "{from:?} {through:?} {to:?}"
    );
    assert_eq!(h.tail.last().map(|f| f.t), Some(Timestamp(1_001)));
    w.shutdown().unwrap();
}

#[test]
fn a_live_tail_is_told_what_its_reader_skips_after_a_release() {
    released_under_a_tail("live-reseed-released", false);
    released_under_a_tail("live-reseed-released-late", true);
}

#[test]
fn a_live_tail_is_told_what_the_real_release_removes_once_its_lease_expired() {
    let days = Duration::from_nanos(8 * DAY as u64);
    let (r, w, id) = sealed_store("live-reseed-executor", 1);
    let mut c = Called::tail(&r, days + 2 * TEN_HOURS);
    emit(&w, id, 100, "HELD");
    c.batch(&r);
    for k in 2..5 {
        emit(&w, id, 100 * k as i64, &format!("SEG-{k}"));
        c.seal(&r, &w, id, k);
    }
    let compacted = compact_and_release(&r, &w, 3, false);
    w.shutdown().unwrap();
    drop(w);
    c.quiet(&r, days);
    let (mut a, mut rel) = (appender(&r), releaser());
    for hour in 2..5 {
        let at = At {
            now: r.clock.wall().0,
            synchronised: true,
            monotonic: Monotonic(hour * 3_600_000_000_000 + hour),
        };
        drive(&mut rel, &mut a, &r, &at);
    }
    drop(a);
    assert!(compacted.iter().all(|d| !present(&r, d)));
    let w = Writer::open(&r.config).unwrap();
    emit(&w, id, 1_000, "ABOVE");
    c.batch(&r);
    emit(&w, id, 1_001, "AFTER");
    c.batch(&r);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    c.owes_nothing(&r, &[id]);
    w.shutdown().unwrap();
}

#[test]
fn a_live_tail_is_told_what_its_reader_skips_over_a_removed_covered_segment() {
    let (r, w, ids, mut c) = opened("live-reseed-removed", tail);
    pass_over(&r, &w, ids, &mut c, Gone::Removed);
    c.batch(&r);
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    c.owes_nothing(&r, &ids);
    w.shutdown().unwrap();
}

const WIDTH: Duration = Duration::from_secs(30 * 24 * 3_600);

/// One read of every other live shape, each with a skipped fact to show.
fn shapes(id: SeriesId, other: SeriesId) -> Vec<Query> {
    vec![
        Query::Facts {
            sel: Selection::all(),
            range: (Timestamp(i64::MIN)..Timestamp(i64::MAX)).into(),
            view: View::History,
        },
        Query::At {
            series: id,
            t: Timestamp(15),
            view: View::Current,
        },
        Query::Buckets {
            series: id,
            range: TimeRange::new(Timestamp(0), Timestamp(3_000)),
            resolution: Resolution::Step(Duration::from_nanos(500)),
        },
        Query::Calendar {
            series: id,
            period: CalendarPeriod::Day(LocalDate::new(1970, 1, 1)),
            zone: None,
            aggregate: Aggregate::Count,
        },
        Query::Window {
            series: other,
            window: Window::rolling(WIDTH),
            aggregate: Aggregate::Count,
        },
        Query::Latest(Selection::all()),
    ]
}

/// The shapes whose held result is not what a reader opened now reads.
fn unequal(r: &Rig, [id, other]: [SeriesId; 2], c: &Called) -> Vec<&'static str> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let snap = reader.snapshot().unwrap();
    let q = shapes(id, other);
    let held = |k: usize| &c.held[&c.ids[k]];
    let facts: Vec<_> = reader
        .facts_of(
            &[id, other],
            Timestamp(i64::MIN)..Timestamp(i64::MAX),
            View::History,
        )
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let ReadAnswer::Buckets(chart) = snap.read(&q[2]).unwrap() else {
        unreachable!()
    };
    let ReadAnswer::Calendar(day) = snap.read(&q[3]).unwrap() else {
        unreachable!()
    };
    // The window as of the last batch's `now`, which a consumer holds until the next (Q-11830).
    let as_of = Query::Window {
        series: other,
        window: Window::Absolute(TimeRange::new(
            Timestamp(c.now.0 - WIDTH.as_nanos() as i64),
            c.now,
        )),
        aggregate: Aggregate::Count,
    };
    let ReadAnswer::Window(window) = snap.read(&as_of).unwrap() else {
        unreachable!()
    };
    let latest: Vec<_> = [id, other]
        .into_iter()
        .map(|x| (x, snap.live(x).unwrap()))
        .collect();
    let at = reader.at(id, Timestamp(15), View::Current).unwrap();
    [
        ("facts", held(0).facts.as_ref() == Some(&facts)),
        ("at", held(1).at.as_ref() == Some(&at)),
        ("buckets", held(2).chart.as_ref() == Some(&chart)),
        ("calendar", held(3).window.as_ref() == Some(&day)),
        ("window", held(4).window.as_ref() == Some(&window)),
        ("latest", held(5).latest.as_ref() == Some(&latest)),
    ]
    .into_iter()
    .filter(|(_, equal)| !equal)
    .map(|(what, _)| what)
    .collect()
}

#[test]
fn live_facts_at_and_buckets_equal_the_static_reads_after_a_reseed() {
    for (name, how) in [
        ("live-reseed-shapes-released", Gone::Released),
        ("live-reseed-shapes-removed", Gone::Removed),
    ] {
        let (r, w, ids, mut c) = opened(name, shapes);
        assert_eq!(unequal(&r, ids, &c), [""; 0], "{how:?}");
        pass_over(&r, &w, ids, &mut c, how);
        c.batch(&r);
        assert!(c.errors.is_empty(), "{how:?} {:?}", c.errors);
        assert_eq!(unequal(&r, ids, &c), [""; 0], "{how:?}");
        w.shutdown().unwrap();
    }
}

#[test]
fn a_reseed_whose_seed_fails_still_lags_the_tail() {
    let (r, w, ids, mut c) = opened("live-reseed-seed-fails", tail);
    pass_over(&r, &w, ids, &mut c, Gone::Released);
    w.shutdown().unwrap();
    drop(w);
    r.fs.fail_nth(FaultOp::ReadDir, "registry", 0, io::ErrorKind::Other);
    c.batch(&r);
    assert_eq!(c.errors.len(), 1, "{:?}", c.errors);
    c.owes_nothing(&r, &ids);
}

#[test]
fn a_reseed_with_no_session_records_no_round() {
    let (r, w, id) = sealed_store("live-reseed-no-session", 2);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    reader.refresh().unwrap();
    let d = reader.durable().unwrap().unwrap();
    let seeds = || d.seeds.load(std::sync::atomic::Ordering::Relaxed);
    let before = seeds();
    emit(&w, id, 100, "SKIPPED");
    r.clock.advance(SEAL + Duration::from_secs(1));
    emit(&w, id, 101, "NEXT");
    until("a segment sealed", || {
        r.clock.advance(Duration::from_millis(100));
        w.log().as_ref().unwrap().stats().sealed_segments > 2
    });
    let gone = compact_and_release(&r, &w, 3, true);
    unlink(&r, &gone);
    reader.refresh().unwrap();
    assert_eq!(seeds(), before + 1, "the release was met by a reseed");
    assert_eq!(d.hub().held(), (0, 0, 0));
    w.shutdown().unwrap();
}
