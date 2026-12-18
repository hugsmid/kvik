//! Static reads through a `Snapshot` (the query design's QE-1a, I1): each equals the typed call made at the snapshot's
//! cut and `now`, on both backends, and shows nothing written after it. `read(&Query)` equals the typed call (QE-1b).

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::{BACKENDS, block_on, reader_on, start, store_on};
use kvik::{
    Aggregate, Backend, CalendarPeriod, Kind, LiveOptions, LocalDate, Position, Query, QueryError,
    ReadAnswer, Reader, ReaderConfig, Reading, Resolution, Selection, SeriesId, SeriesSpec,
    Snapshot, Span, Store, TimeRange, Timestamp, Value, ValueType, View, Window,
};
use proptest::prelude::*;

fn at(secs: i64) -> Timestamp {
    start() + Span::from_secs(secs)
}

fn gauge(name: &str) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "",
    )
}

fn unique(b: Backend, name: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("snap-{b:?}-{name}-{}", N.fetch_add(1, Ordering::Relaxed))
}

fn all() -> TimeRange {
    TimeRange::from(at(-86_400)..at(86_400))
}

fn rows(f: Result<kvik::Facts, kvik::QueryError>) -> Result<Vec<kvik::Fact>, kvik::QueryError> {
    f?.collect()
}

/// Every snapshot shape over `ids`, in a fixed order, as text: what I1 compares.
type Reads = Vec<String>;

/// One shape's answer through either surface.
trait Surface {
    fn facts(&self, id: SeriesId, r: TimeRange, v: View) -> String;
    fn facts_of(&self, ids: &[SeriesId], r: TimeRange, v: View) -> String;
    fn at(&self, id: SeriesId, t: Timestamp, v: View) -> String;
    fn window(&self, id: SeriesId, w: Window) -> String;
    fn buckets(&self, id: SeriesId, r: TimeRange, res: Resolution) -> String;
    fn calendar(&self, id: SeriesId, p: CalendarPeriod) -> String;
}

impl Surface for Reader {
    fn facts(&self, id: SeriesId, r: TimeRange, v: View) -> String {
        format!("{:?}", rows(Reader::facts(self, id, r, v)))
    }
    fn facts_of(&self, ids: &[SeriesId], r: TimeRange, v: View) -> String {
        format!("{:?}", rows(Reader::facts_of(self, ids, r, v)))
    }
    fn at(&self, id: SeriesId, t: Timestamp, v: View) -> String {
        format!("{:?}", Reader::at(self, id, t, v))
    }
    fn window(&self, id: SeriesId, w: Window) -> String {
        format!("{:?}", Reader::window(self, id, w, Aggregate::Avg))
    }
    fn buckets(&self, id: SeriesId, r: TimeRange, res: Resolution) -> String {
        format!("{:?}", Reader::buckets(self, id, r, res))
    }
    fn calendar(&self, id: SeriesId, p: CalendarPeriod) -> String {
        format!("{:?}", Reader::calendar(self, id, p, Aggregate::Avg))
    }
}

impl Surface for Snapshot {
    fn facts(&self, id: SeriesId, r: TimeRange, v: View) -> String {
        format!("{:?}", rows(Snapshot::facts(self, id, r, v)))
    }
    fn facts_of(&self, ids: &[SeriesId], r: TimeRange, v: View) -> String {
        format!("{:?}", rows(Snapshot::facts_of(self, ids, r, v)))
    }
    fn at(&self, id: SeriesId, t: Timestamp, v: View) -> String {
        format!("{:?}", Snapshot::at(self, id, t, v))
    }
    fn window(&self, id: SeriesId, w: Window) -> String {
        format!("{:?}", Snapshot::window(self, id, w, Aggregate::Avg))
    }
    fn buckets(&self, id: SeriesId, r: TimeRange, res: Resolution) -> String {
        format!("{:?}", Snapshot::buckets(self, id, r, res))
    }
    fn calendar(&self, id: SeriesId, p: CalendarPeriod) -> String {
        format!("{:?}", Snapshot::calendar(self, id, p, Aggregate::Avg))
    }
}

/// A static read through `read(&Query)`, shown as the typed call shows its answer.
trait ReadQuery {
    fn ask(&self, q: &Query) -> Result<ReadAnswer, QueryError>;
}

impl ReadQuery for Reader {
    fn ask(&self, q: &Query) -> Result<ReadAnswer, QueryError> {
        self.read(q)
    }
}

impl ReadQuery for Snapshot {
    fn ask(&self, q: &Query) -> Result<ReadAnswer, QueryError> {
        self.read(q)
    }
}

struct Via<'a, R>(&'a R);

impl<R: ReadQuery> Via<'_, R> {
    fn show(&self, q: Query) -> String {
        let answer = self.0.ask(&q);
        if let Ok(a) = &answer {
            let kind = match a {
                ReadAnswer::Latest(_) => "Latest",
                ReadAnswer::At(_) => "At",
                ReadAnswer::Facts(_) => "Facts",
                ReadAnswer::Window(_) => "Window",
                ReadAnswer::Buckets(_) => "Buckets",
                ReadAnswer::Calendar(_) => "Calendar",
                _ => "unknown",
            };
            let shape = format!("{q:?}");
            assert!(shape.starts_with(kind), "{shape} answered {kind}");
        }
        match answer {
            Err(e) => format!("{:?}", Err::<(), _>(e)),
            Ok(ReadAnswer::Facts(f)) => format!("{:?}", rows(Ok(f))),
            Ok(ReadAnswer::At(a)) => format!("{:?}", Ok::<_, QueryError>(a)),
            Ok(ReadAnswer::Window(w) | ReadAnswer::Calendar(w)) => {
                format!("{:?}", Ok::<_, QueryError>(w))
            }
            Ok(ReadAnswer::Buckets(c)) => format!("{:?}", Ok::<_, QueryError>(c)),
            Ok(other) => panic!("{q:?} answered {other:?}"),
        }
    }
}

impl<R: ReadQuery> Surface for Via<'_, R> {
    fn facts(&self, id: SeriesId, r: TimeRange, v: View) -> String {
        self.facts_of(&[id], r, v)
    }
    fn facts_of(&self, ids: &[SeriesId], range: TimeRange, view: View) -> String {
        self.show(Query::Facts {
            sel: Selection::from(kvik::Select::Ids(ids.to_vec())),
            range,
            view,
        })
    }
    fn at(&self, id: SeriesId, t: Timestamp, view: View) -> String {
        self.show(Query::At {
            series: id,
            t,
            view,
        })
    }
    fn window(&self, id: SeriesId, window: Window) -> String {
        self.show(Query::Window {
            series: id,
            window,
            aggregate: Aggregate::Avg,
        })
    }
    fn buckets(&self, id: SeriesId, range: TimeRange, resolution: Resolution) -> String {
        self.show(Query::Buckets {
            series: id,
            range,
            resolution,
        })
    }
    fn calendar(&self, id: SeriesId, period: CalendarPeriod) -> String {
        self.show(Query::Calendar {
            series: id,
            period,
            zone: None,
            aggregate: Aggregate::Avg,
        })
    }
}

/// `Latest` through `read` and through `select` then `live`, as text.
fn latest_both(s: &Snapshot, sel: Selection) -> (String, String) {
    let typed: Result<Vec<_>, QueryError> = s.select(&sel).and_then(|ids| {
        ids.into_iter()
            .map(|id| s.live(id).map(|l| (id, l)))
            .collect()
    });
    let read = match s.read(&Query::Latest(sel)) {
        Ok(ReadAnswer::Latest(v)) => format!("{:?}", Ok::<_, QueryError>(v)),
        Ok(other) => panic!("Latest answered {other:?}"),
        Err(e) => format!("{:?}", Err::<(), _>(e)),
    };
    (format!("{typed:?}"), read)
}

/// Every shape and view over `ids`, with `cut` the snapshot's durable position and `now` its time.
fn read_all(s: &impl Surface, ids: &[SeriesId], cut: Position, now: Timestamp) -> Reads {
    let mut views = vec![
        View::Current,
        View::History,
        View::AsOf(cut),
        View::AsOfTime(now),
    ];
    for p in 0..=cut.sequence.min(6) {
        views.push(View::AsOf(Position::new(cut.generation, p)));
    }
    for secs in [-1, 0, 30, 90] {
        views.push(View::AsOfTime(at(secs)));
    }
    let mut out = Vec::new();
    let ranges = [all(), TimeRange::from(at(10)..at(60))];
    for &v in &views {
        for &r in &ranges {
            out.push(s.facts_of(ids, r, v));
            for &id in ids {
                out.push(s.facts(id, r, v));
            }
        }
        for &id in ids {
            for t in [at(-1), at(25), at(200)] {
                out.push(s.at(id, t, v));
            }
        }
    }
    let day = LocalDate::new(2026, 1, 5);
    for &id in ids {
        out.push(s.window(id, Window::rolling(Duration::from_secs(60))));
        out.push(s.window(id, Window::absolute(at(0)..at(100))));
        out.push(s.calendar(id, CalendarPeriod::Day(day)));
        for res in [
            Resolution::Auto { max_points: 3 },
            Resolution::Auto { max_points: 1_000 },
            Resolution::Step(Duration::from_secs(60)),
        ] {
            out.push(s.buckets(id, TimeRange::from(at(0)..at(300)), res));
        }
    }
    out
}

fn readings(ids: &[SeriesId], batch: &[(usize, i64, i32)]) -> Vec<Reading> {
    batch
        .iter()
        .map(|&(k, secs, v)| Reading::new(ids[k % ids.len()], at(secs), Value::F64(f64::from(v))))
        .collect()
}

fn open(b: Backend, name: &str) -> (Store, kvik::env::ManualClock, Vec<SeriesId>) {
    let (s, clock) = store_on(b, name);
    let ids = ["a/b/one", "a/b/two"]
        .iter()
        .map(|n| block_on(s.define_series(gauge(n))).unwrap())
        .collect();
    (s, clock, ids)
}

/// I1: the history before the snapshot is written, the typed calls are made at once (same cut, same `now`), the
/// rest of the history is written and the clock moves on; every snapshot read then equals the typed call.
fn equal_at_cut(b: Backend, before: &[Vec<(usize, i64, i32)>], after: &[Vec<(usize, i64, i32)>]) {
    let name = unique(b, "i1");
    let (s, clock, ids) = open(b, &name);
    for batch in before {
        clock.advance(Duration::from_secs(7));
        block_on(s.emit(&readings(&ids, batch))).unwrap();
    }
    clock.advance(Duration::from_secs(1));
    let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
    r.refresh().unwrap();
    let snap = r.snapshot().unwrap();
    let cut = snap.state().durable;
    let typed = read_all(&r, &ids, cut, snap.now());
    let failed = typed.iter().filter(|t| t.starts_with("Err")).count();
    assert!(failed < typed.len() / 4, "{b:?}: {typed:?}");
    let asked = read_all(&Via(&r), &ids, cut, snap.now());
    for (k, (t, g)) in typed.iter().zip(&asked).enumerate() {
        assert_eq!(t, g, "{b:?} Reader::read {k}");
    }
    let latest = latest_both(&snap, Selection::all());
    let one = latest_both(&snap, Selection::from(kvik::Select::Ids(vec![ids[1]])));
    assert_eq!(one.0, one.1, "{b:?} Latest of one series");
    for batch in after {
        clock.advance(Duration::from_secs(5));
        block_on(s.emit(&readings(&ids, batch))).unwrap();
    }
    r.refresh().unwrap();
    let got = read_all(&snap, &ids, cut, snap.now());
    for (k, (t, g)) in typed.iter().zip(&got).enumerate() {
        assert_eq!(t, g, "{b:?} read {k}");
    }
    let asked = read_all(&Via(&snap), &ids, cut, snap.now());
    for (k, (t, g)) in typed.iter().zip(&asked).enumerate() {
        assert_eq!(t, g, "{b:?} Snapshot::read {k}");
    }
    assert_eq!(latest.0, latest.1, "{b:?} Latest");
    assert_eq!(
        latest_both(&snap, Selection::all()),
        latest,
        "{b:?} Latest at the cut"
    );
    drop((snap, r, s));
    common::forget_env(&name);
}

fn batch() -> impl Strategy<Value = Vec<(usize, i64, i32)>> {
    prop::collection::vec((0usize..2, -5i64..250, -50i32..50), 1..6)
}

proptest! {
    #[test]
    fn every_snapshot_read_equals_the_typed_call_at_its_cut_on_both_backends(
        before in prop::collection::vec(batch(), 0..5),
        after in prop::collection::vec(batch(), 0..4),
    ) {
        for b in BACKENDS {
            equal_at_cut(b, &before, &after);
        }
    }
}

#[test]
fn a_model_snapshot_read_after_later_writes_shows_none_of_them() {
    let first = vec![vec![(0, 10, 1), (1, 20, 2)], vec![(0, 30, 3)]];
    let later = vec![vec![(0, 15, 9), (0, 40, 9), (1, 25, 9)], vec![(1, 50, 9)]];
    for b in BACKENDS {
        equal_at_cut(b, &first, &later);
    }
}

#[test]
fn a_position_and_a_time_above_the_snapshots_cut_read_as_the_cut() {
    for b in BACKENDS {
        let name = unique(b, "clamp");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1), (0, 20, 2)]))).unwrap();
        clock.advance(Duration::from_secs(5));
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        let snap = r.snapshot().unwrap();
        let cut = snap.state().durable;
        clock.advance(Duration::from_secs(5));
        block_on(s.emit(&readings(&ids, &[(0, 10, 7), (0, 30, 8)]))).unwrap();
        r.refresh().unwrap();
        let at_cut = rows(snap.facts(ids[0], all(), View::AsOf(cut))).unwrap();
        assert_eq!(at_cut.len(), 2, "{b:?}");
        for view in [
            View::AsOf(Position::new(cut.generation, cut.sequence + 1_000)),
            View::AsOf(Position::new(u32::MAX, u64::MAX)),
            View::AsOfTime(at(10_000)),
            View::AsOfTime(Timestamp(i64::MAX)),
        ] {
            assert_eq!(
                rows(snap.facts(ids[0], all(), view)).unwrap(),
                at_cut,
                "{b:?} {view:?}"
            );
            assert_eq!(
                snap.at(ids[0], at(100), view).unwrap(),
                snap.at(ids[0], at(100), View::AsOf(cut)).unwrap(),
                "{b:?} {view:?}"
            );
        }
    }
}

#[test]
fn a_snapshot_stream_is_read_to_its_end_after_the_snapshot_is_dropped() {
    for b in BACKENDS {
        let name = unique(b, "outlive");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1), (0, 20, 2), (0, 30, 3)]))).unwrap();
        clock.advance(Duration::from_secs(1));
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        let snap = r.snapshot().unwrap();
        let stream = snap.facts(ids[0], all(), View::History).unwrap();
        drop(snap);
        block_on(s.emit(&readings(&ids, &[(0, 40, 4)]))).unwrap();
        let got: Vec<_> = stream.collect::<Result<_, _>>().unwrap();
        assert_eq!(got.len(), 3, "{b:?}");
    }
}

#[test]
fn a_snapshot_read_uses_the_snapshots_now_not_the_calls() {
    for b in BACKENDS {
        let name = unique(b, "now");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 1, 1), (0, 2, 2)]))).unwrap();
        clock.advance(Duration::from_secs(1));
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        let snap = r.snapshot().unwrap();
        let w = Window::rolling(Duration::from_secs(60));
        let before = snap.window(ids[0], w.clone(), Aggregate::Count).unwrap();
        clock.advance(Duration::from_secs(600));
        assert_eq!(
            snap.window(ids[0], w, Aggregate::Count).unwrap(),
            before,
            "{b:?}"
        );
    }
}

#[test]
fn a_snapshot_range_excludes_a_fact_at_its_end_and_includes_one_at_its_start() {
    for b in BACKENDS {
        let name = unique(b, "range-end");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1), (0, 20, 2)]))).unwrap();
        clock.advance(Duration::from_secs(1));
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        let snap = r.snapshot().unwrap();
        let got = rows(snap.facts(ids[0], TimeRange::from(at(10)..at(20)), View::History)).unwrap();
        assert_eq!(
            got.iter().map(|f| f.t).collect::<Vec<_>>(),
            vec![at(10)],
            "{b:?}"
        );
    }
}

#[test]
fn a_snapshot_at_returns_a_fact_at_exactly_the_asked_time() {
    for b in BACKENDS {
        let name = unique(b, "at-exact");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1), (0, 20, 2)]))).unwrap();
        clock.advance(Duration::from_secs(1));
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        let snap = r.snapshot().unwrap();
        let got = snap.at(ids[0], at(20), View::History).unwrap().unwrap();
        assert_eq!(got.t, at(20), "{b:?}");
    }
}

#[test]
fn a_snapshot_chart_with_zero_max_points_over_one_fact_gives_that_fact() {
    for b in BACKENDS {
        let name = unique(b, "zero-points");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1)]))).unwrap();
        clock.advance(Duration::from_secs(1));
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        let snap = r.snapshot().unwrap();
        let got = snap
            .buckets(ids[0], all(), Resolution::Auto { max_points: 0 })
            .unwrap();
        assert!(
            matches!(&got, kvik::ChartData::Facts(f) if f.len() == 1),
            "{b:?} {got:?}"
        );
    }
}

#[test]
fn a_durable_snapshot_stream_ends_with_cut_expired_at_cut_max_age() {
    let b = Backend::Durable;
    let name = unique(b, "age");
    let (s, clock, ids) = open(b, &name);
    block_on(s.emit(&readings(&ids, &[(0, 10, 1)]))).unwrap();
    let config: ReaderConfig = reader_on(b, &name, &clock).cut_max_age(Duration::from_secs(30));
    let r = Reader::open(config).unwrap();
    let snap = r.snapshot().unwrap();
    let stream = snap.facts(ids[0], all(), View::History).unwrap();
    clock.advance(Duration::from_secs(31));
    let got: Vec<_> = stream.collect();
    assert!(
        matches!(got.last(), Some(Err(kvik::QueryError::CutExpired))),
        "{got:?}"
    );
    assert!(matches!(
        snap.window(
            ids[0],
            Window::rolling(Duration::from_secs(60)),
            Aggregate::Avg
        ),
        Err(kvik::QueryError::CutExpired)
    ));
}

fn nonzero_end(b: &[u8]) -> usize {
    b.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1)
}

/// The open segment of a one-segment store.
fn segment(w: &common::world::World) -> std::path::PathBuf {
    w.fs.paths()
        .into_iter()
        .find(|p| p.starts_with(&w.dir) && p.extension().is_some_and(|e| e == "open"))
        .expect("an open segment")
}

/// A power loss takes the last two facts and the mark's update; the next start writes a recovery entry and the store
/// takes new facts at the same positions: a reset under the snapshot (Q-8341).
#[test]
fn a_snapshot_read_after_a_reset_is_cut_expired_never_rows_of_the_new_epoch() {
    use common::world::World;
    let mut w = World::new("snapshot-reset");
    let s = w.open();
    let id = block_on(s.define_series(gauge("a/b/one"))).unwrap();
    for secs in [0, 1] {
        w.clock.advance(Duration::from_secs(1));
        block_on(s.emit(&[Reading::new(id, at(secs), Value::F64(1.0))])).unwrap();
    }
    w.clock.advance(Duration::from_secs(2));
    let _ = s.stats();
    let mark_path = w.path_with("log/MARK").unwrap();
    let mark = w.fs.read(&mark_path).unwrap();
    let seg_path = segment(&w);
    let end2 = nonzero_end(&w.fs.read(&seg_path).unwrap());
    for secs in [2, 3] {
        block_on(s.emit(&[Reading::new(id, at(secs), Value::F64(2.0))])).unwrap();
    }
    let r = Reader::open(ReaderConfig::new(&w.dir).env(w.config().env)).unwrap();
    let snap = r.snapshot().unwrap();
    let held = rows(snap.facts(id, all(), View::History)).unwrap();
    assert_eq!(held.len(), 4);
    w.crash(s, vec![], true);
    let end4 = nonzero_end(&w.fs.read(&seg_path).unwrap());
    w.fs.poke(&seg_path, end2, &vec![0u8; end4 - end2]);
    w.fs.poke(&mark_path, 0, &mark);
    let s = w.open();
    w.clock.advance(Duration::from_secs(1));
    block_on(s.emit(&[Reading::new(id, at(9), Value::F64(9.0))])).unwrap();
    let _ = s.stats();
    let _ = r.refresh();
    let typed = rows(r.facts(id, all(), View::History)).unwrap();
    assert_eq!(typed.len(), 3, "the typed call sees the new epoch");
    let got = rows(snap.facts(id, all(), View::History));
    assert!(
        matches!(got, Err(kvik::QueryError::CutExpired)),
        "facts {got:?}"
    );
    let expired = |what: &str, e: Option<kvik::QueryError>| {
        assert!(
            matches!(e, Some(kvik::QueryError::CutExpired)),
            "{what}: {e:?}"
        );
    };
    expired("at", snap.at(id, at(1), View::History).err());
    expired(
        "window",
        snap.window(id, Window::rolling(Duration::from_secs(60)), Aggregate::Avg)
            .err(),
    );
    expired(
        "buckets",
        snap.buckets(id, all(), Resolution::Auto { max_points: 10 })
            .err(),
    );
    expired(
        "calendar",
        snap.calendar(
            id,
            CalendarPeriod::Day(LocalDate::new(2026, 1, 1)),
            Aggregate::Avg,
        )
        .err(),
    );
    let fresh = Reader::open(ReaderConfig::new(&w.dir).env(w.config().env)).unwrap();
    let after: Vec<Timestamp> = rows(fresh.snapshot().unwrap().facts(id, all(), View::History))
        .unwrap()
        .iter()
        .map(|f| f.t)
        .collect();
    assert_eq!(
        after,
        vec![at(0), at(1), at(9)],
        "the reset took the two facts"
    );
}

fn tail() -> Query {
    Query::Tail {
        sel: Selection::all(),
        start: kvik::Start::Now,
    }
}

/// Charts and calendars, served live as well as statically.
fn chart_shapes(id: SeriesId) -> Vec<Query> {
    vec![
        Query::Buckets {
            series: id,
            range: all(),
            resolution: Resolution::Auto { max_points: 10 },
        },
        Query::Calendar {
            series: id,
            period: CalendarPeriod::Day(LocalDate::new(2026, 1, 5)),
            zone: None,
            aggregate: Aggregate::Avg,
        },
    ]
}

fn static_shapes(id: SeriesId) -> Vec<Query> {
    vec![
        Query::At {
            series: id,
            t: at(0),
            view: View::AsOf(kvik::Position::ORIGIN),
        },
        Query::Facts {
            sel: Selection::from(kvik::Select::Ids(vec![id])),
            range: all(),
            view: View::AsOf(kvik::Position::ORIGIN),
        },
        Query::Window {
            series: id,
            window: Window::between(Span::from_secs(-60), Span::from_secs(-1)),
            aggregate: Aggregate::Avg,
        },
    ]
}

#[test]
fn tail_given_to_a_static_read_is_not_live_and_static_shapes_opened_live_are_not_live_but_charts_are()
 {
    for b in BACKENDS {
        let name = unique(b, "notlive");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1)]))).unwrap();
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        r.refresh().unwrap();
        let snap = r.snapshot().unwrap();
        for e in [
            r.read(&tail()).unwrap_err(),
            snap.read(&tail()).unwrap_err(),
        ] {
            assert!(
                matches!(e, QueryError::NotLive { shape: "Tail", .. }),
                "{b:?}: {e:?}"
            );
        }
        let mut session = r.session();
        for q in static_shapes(ids[0]) {
            let e = session.open(q.clone(), LiveOptions::default()).unwrap_err();
            assert!(
                matches!(e, QueryError::NotLive { .. }),
                "{b:?} {q:?}: {e:?}"
            );
            assert!(r.read(&q).is_ok(), "{b:?} {q:?} is served statically");
        }
        for q in chart_shapes(ids[0])
            .into_iter()
            .chain([Query::Latest(Selection::all())])
        {
            session.open(q, LiveOptions::default()).unwrap();
        }
        drop((session, snap, r, s));
        common::forget_env(&name);
    }
}

#[test]
fn read_of_facts_hands_back_the_typed_calls_stream_ungathered() {
    for b in BACKENDS {
        let name = unique(b, "stream");
        let (s, clock, ids) = open(b, &name);
        block_on(s.emit(&readings(&ids, &[(0, 10, 1), (0, 20, 2), (1, 30, 3)]))).unwrap();
        let r = Reader::open(reader_on(b, &name, &clock)).unwrap();
        r.refresh().unwrap();
        let snap = r.snapshot().unwrap();
        let q = Query::Facts {
            sel: Selection::from(kvik::Select::Ids(ids.clone())),
            range: all(),
            view: View::Current,
        };
        let typed = [
            r.facts_of(&ids, all(), View::Current).unwrap().size_hint(),
            snap.facts_of(&ids, all(), View::Current)
                .unwrap()
                .size_hint(),
        ];
        let read = [r.read(&q).unwrap(), snap.read(&q).unwrap()].map(|a| match a {
            ReadAnswer::Facts(f) => f.size_hint(),
            other => panic!("{other:?}"),
        });
        assert_eq!(typed, read, "{b:?}");
        if b == Backend::Durable {
            assert_eq!(read, [(0, None); 2], "a durable read streams");
        }
        drop((snap, r, s));
        common::forget_env(&name);
    }
}
