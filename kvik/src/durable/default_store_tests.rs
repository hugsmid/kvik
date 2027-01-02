//! A store on the default configuration over weeks of a stepped clock: it compacts, merges and releases its log
//! (spec §7), and nothing a reader, a consumer or a caller sees changes for it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileRef, kind};
use kvik_log::fs::{Fs, MemFs};
use kvik_log::name::SegmentName;
use kvik_log::writer::share::{Background as _, Next};

use super::compact::final_path;
use super::compact::job::{RETRY, Shared};
use crate::config::{ReaderConfig, StoreConfig};
use crate::consume::{DeliveryKind, Funnel, ResyncCause, Select, Start};
use crate::env::{Env, ManualClock};
use crate::read::{Aggregate, View, Window};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::store::{Reader, Store};
use crate::time::Timestamp;
use crate::types::{Position, Reading, SeriesId, Value};

const HOUR: Duration = Duration::from_secs(3_600);
/// Past the default `log.seal_interval`.
const SEAL: Duration = Duration::from_secs(301);
const DAY: Duration = Duration::from_secs(24 * 3_600);
/// The start of a UTC week as the merge planner counts them.
const T0: i64 = 2_900 * 7 * 86_400 * 1_000_000_000;

fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::yield_now();
    }
}

/// A file system and a clock that several stores may share.
struct World {
    fs: MemFs,
    clock: ManualClock,
}

impl World {
    fn new() -> Self {
        Self {
            fs: MemFs::new(),
            clock: ManualClock::new(Timestamp(T0)),
        }
    }

    fn env(&self) -> Env {
        let mut env = Env::test(self.clock.clone());
        env.fs = Arc::new(self.fs.clone());
        env
    }

    /// The default configuration, but for its directory and environment; `log_only` turns compaction off.
    fn open(&self, dir: &str, log_only: bool) -> Store {
        let mut c = StoreConfig::new(dir, "Etc/UTC")
            .create_if_missing(true)
            .env(self.env());
        c.compaction.enabled = !log_only;
        super::LOG_ON_ENV_CLOCK.set(true);
        let s = block_on(Store::open(c)).unwrap();
        super::LOG_ON_ENV_CLOCK.set(false);
        s
    }

    fn reader(&self, dir: &str) -> Reader {
        Reader::open(ReaderConfig::new(dir).env(self.env())).unwrap()
    }

    fn segments(&self, dir: &str) -> Vec<SegmentName> {
        self.fs
            .read_dir(&Path::new(dir).join("log"))
            .unwrap()
            .into_iter()
            .filter_map(|e| SegmentName::parse(&e.name).filter(|n| n.sealed))
            .collect()
    }

    fn has(&self, dir: &str, generation: u32, f: FileRef) -> bool {
        let p = final_path(Path::new(dir), generation, f.file_id);
        self.fs.paths().contains(&p)
    }

    /// Moves the clock on by `by`, a retry of the job at a time near the end so that what waits a minute runs.
    fn pass(&self, s: &Store, by: Duration) {
        self.clock.advance(by.saturating_sub(RETRY * 5));
        for _ in 0..5 {
            self.clock.advance(RETRY);
            s.tick().unwrap();
            step_job(s);
        }
    }

    /// Emits `r` to each store at one instant and moves the clock on until its segment is sealed.
    fn seal(&self, stores: &[&Store], r: &[Reading]) {
        let sealed = |s: &Store| s.stats().log.sealed_segments;
        let before: Vec<u64> = stores
            .iter()
            .map(|s| {
                let n = sealed(s);
                block_on(s.emit(r)).unwrap();
                n
            })
            .collect();
        self.clock.advance(SEAL);
        for (s, n) in stores.iter().zip(before) {
            // The log waits for its timers in real time; a mark sync has it look at the stepped clock.
            until("a segment sealed", || {
                let w = s.writer().unwrap();
                w.log().as_ref().unwrap().sync_mark().unwrap();
                sealed(s) > n
            });
        }
    }
}

/// Steps the store's own chunk job until nothing is due.
fn step_job(s: &Store) {
    let Some(job) = s.writer().unwrap().job_task.clone() else {
        return;
    };
    let mut job = Shared(job);
    while job.next() != Next::Idle {
        job.step();
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn catalogue(s: &Store) -> Catalogue {
    let slot = s.writer().unwrap().manifest.as_ref().unwrap().slot.clone();
    slot.unwrap().wait().unwrap().appender().catalogue().clone()
}

/// The live compacted files by level.
fn levels(s: &Store) -> BTreeMap<u8, usize> {
    let c = catalogue(s);
    let mut out = BTreeMap::new();
    for e in c.live().filter(|e| e.description.kind == kind::COMPACTED) {
        *out.entry(c.layout(e.description.file_ref()).unwrap().level)
            .or_insert(0) += 1;
    }
    out
}

fn series(s: &Store) -> [SeriesId; 2] {
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    [
        block_on(s.define_series(SeriesSpec::new("a/b/level", gauge, "m"))).unwrap(),
        block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap(),
    ]
}

fn at(hours: i64) -> Timestamp {
    Timestamp(T0 + hours * 3_600_000_000_000)
}

fn level(id: SeriesId, h: i64, v: f64) -> Reading {
    Reading::new(id, at(h), Value::F64(v))
}

/// What a reader answers over the first weeks: facts in three views, `at`, windows and live state.
fn answers(
    who: &str,
    r: &Reader,
    ids: [SeriesId; 2],
    cut: Position,
    then: Timestamp,
) -> Vec<String> {
    let all = at(-1)..at(24 * 30);
    let mut out = Vec::new();
    for id in ids {
        for view in [
            View::Current,
            View::History,
            View::AsOf(cut),
            View::AsOfTime(then),
        ] {
            let facts: Vec<_> = r
                .facts(id, all.clone(), view)
                .unwrap_or_else(|e| panic!("{who}: {view:?}: {e}"))
                .map(|f| f.unwrap_or_else(|e| panic!("{who}: {view:?}: {e}")))
                .collect();
            assert!(!facts.is_empty(), "{view:?}");
            out.push(format!("{id:?} {view:?} {facts:?}"));
            let one = r
                .at(id, at(30), view)
                .unwrap_or_else(|e| panic!("{who}: at {view:?}: {e}"));
            out.push(format!("{one:?}"));
        }
        out.push(format!("{:?}", r.live(id).unwrap()));
    }
    for (from, to) in [(0, 24), (20, 70), (0, 24 * 7)] {
        for a in [
            Aggregate::Avg,
            Aggregate::Max,
            Aggregate::Count,
            Aggregate::Last,
        ] {
            let w = Window::absolute(at(from)..at(to));
            out.push(format!("{:?}", r.window(ids[0], w, a).unwrap()));
        }
    }
    out
}

/// Three days of an hourly reading and a note a day, a correction and a late reading; the last position before them,
/// and its time.
fn three_days(w: &World, stores: &[&Store]) -> ([SeriesId; 2], Position, Timestamp) {
    let ids = stores.iter().map(|s| series(s)).collect::<Vec<_>>();
    let ids = ids[0];
    let mut before = None;
    for h in 0..72 {
        let mut batch = vec![level(ids[0], h, h as f64)];
        if h % 24 == 5 {
            batch.push(Reading::new(ids[1], at(h), Value::Text(format!("day {h}"))));
        }
        w.seal(stores, &batch);
        w.clock.advance(HOUR - SEAL);
        if h == 60 {
            let s = stores[0].stats().log.durable;
            before = Some((s, w.clock.wall()));
            w.clock.advance(Duration::from_secs(1));
            w.seal(stores, &[level(ids[0], 30, -1.0)]);
            let late = Timestamp(at(31).0 + 1);
            w.seal(stores, &[Reading::new(ids[0], late, Value::F64(-2.0))]);
        }
        for s in stores {
            step_job(s);
        }
    }
    let (cut, then) = before.unwrap();
    (ids, cut, then)
}

#[test]
fn a_default_store_compacts_merges_and_releases_after_seven_days_and_every_answer_stays_the_same() {
    let w = World::new();
    // The oracle: the same calls at the same times over the log alone.
    let (s, oracle) = (w.open("default/on", false), w.open("default/log", true));
    let (ids, cut, then) = three_days(&w, &[&s, &oracle]);
    let other = w.reader("default/on");
    let same = |s: &Store, stage: &str| {
        let want = answers("the log alone", &oracle.reader(), ids, cut, then);
        for (who, r) in [("the store", &s.reader()), ("another reader", &other)] {
            let who = format!("{stage}: {who}");
            for (got, want) in answers(&who, r, ids, cut, then).iter().zip(&want) {
                assert_eq!(got, want, "{who}");
            }
        }
    };
    same(&s, "after the load");
    let first = *w
        .segments("default/on")
        .iter()
        .min_by_key(|n| n.file_id)
        .unwrap();
    let mut merged = false;
    for day in 3..45 {
        w.pass(&s, DAY);
        merged |= levels(&s).contains_key(&2);
        if day < 7 {
            assert_eq!(s.stats().maintenance.released_segments, 0, "day {day}");
            assert!(w.segments("default/on").contains(&first), "day {day}");
        }
        if day % 6 == 0 {
            same(&s, &format!("day {day}"));
        }
        // A quiet store seals nothing, and the release needs the registry file of a later seal (Q-10196).
        if day % 5 == 0 {
            w.seal(&[&s, &oracle], &[level(ids[0], 24 * 40 + day, 0.0)]);
        }
    }
    assert!(merged, "a day merge");
    let m = s.stats().maintenance;
    assert!(m.released_segments > 60, "{m:?}");
    assert!(!w.segments("default/on").contains(&first));
    assert_eq!(s.losses(), []);
    same(&s, "at the end");
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open("default/on", false);
    same(&s, "after a restart");
    assert_eq!(s.losses(), []);
    block_on(s.shutdown()).unwrap();
    block_on(oracle.shutdown()).unwrap();
}

/// Q-12874: the last reading of a series that then falls quiet is in a segment the store releases.
#[test]
fn live_state_and_as_of_time_of_a_quiet_series_stay_readable_once_its_segment_is_released() {
    let w = World::new();
    let s = w.open("default/quiet", false);
    let ids = series(&s);
    w.seal(
        &[&s],
        &[Reading::new(ids[1], at(0), Value::Text("on".into()))],
    );
    let then = w.clock.wall();
    let early = w.reader("default/quiet");
    let read = |r: &Reader| {
        let of_time = r.at(ids[1], at(1), View::AsOfTime(then));
        (r.live(ids[1]).unwrap(), of_time.unwrap())
    };
    let before = read(&early);
    assert!(before.1.is_some());
    for day in 1..12 {
        w.seal(
            &[&s],
            &[Reading::new(
                ids[0],
                w.clock.wall(),
                Value::F64(f64::from(day)),
            )],
        );
        w.pass(&s, DAY);
    }
    assert!(s.stats().maintenance.released_segments > 0);
    for r in [&s.reader(), &early, &w.reader("default/quiet")] {
        assert_eq!(read(r), before);
    }
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open("default/quiet", false);
    assert_eq!(read(&s.reader()), before);
}

/// Q-12875: a day of segments falls due at once, and each residence record waits for every lease to pass it.
#[test]
fn a_default_store_releases_a_day_of_segments_within_hours_of_their_hold() {
    let w = World::new();
    let s = w.open("default/rate", false);
    let ids = series(&s);
    for k in 0..288 {
        let r = Reading::new(ids[0], w.clock.wall(), Value::F64(f64::from(k)));
        w.seal(&[&s], &[r]);
        step_job(&s);
    }
    w.pass(&s, DAY * 8);
    // A quiet store seals nothing, and the release needs the registry file of a later seal (Q-10196).
    w.seal(&[&s], &[level(ids[0], 24 * 9, 0.0)]);
    for _ in 0..12 {
        w.pass(&s, HOUR / 4);
    }
    let m = s.stats().maintenance;
    assert!(m.released_segments >= 288, "{m:?}");
    block_on(s.shutdown()).unwrap();
}

/// The deliveries a consumer that stopped after its first fact finds `days` later, one reading an hour between, in
/// the store that ran on or in a restarted one; and the times of those readings.
fn behind(name: &str, days: u32, restart: bool) -> (Vec<DeliveryKind>, Vec<Timestamp>) {
    let w = World::new();
    let mut s = w.open(name, false);
    let [id, _] = series(&s);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    while c.try_next().unwrap().is_some() {}
    block_on(c.route(Funnel::facts(Select::Ids(vec![id])))).unwrap();
    w.seal(&[&s], &[level(id, 0, 0.0)]);
    while let Some(d) = c.try_next().unwrap() {
        block_on(c.confirm(d.id)).unwrap();
    }
    drop(c);
    let mut sent = Vec::new();
    for h in 1..=i64::from(days) * 24 {
        w.pass(&s, HOUR);
        w.seal(&[&s], &[level(id, h, h as f64)]);
        step_job(&s);
        sent.push(at(h));
    }
    let released = s.stats().maintenance.released_segments;
    assert_eq!(released > 0, days > 8, "{released} released");
    if restart {
        block_on(s.shutdown()).unwrap();
        drop(s);
        s = w.open(name, false);
    }
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut kinds = Vec::new();
    while let Some(d) = c.try_next().unwrap() {
        kinds.push(d.kind.clone());
        block_on(c.confirm(d.id)).unwrap();
    }
    let all: Vec<_> = s
        .reader()
        .facts(id, at(1)..at(24 * 60), View::Current)
        .unwrap()
        .map(|f| f.unwrap().t)
        .collect();
    assert_eq!(all, sent, "a reader returns every fact, released or not");
    block_on(s.shutdown()).unwrap();
    (kinds, sent)
}

fn facts_of(kinds: &[DeliveryKind]) -> Vec<Timestamp> {
    let fact = |k: &DeliveryKind| match k {
        DeliveryKind::Fact(f) => Some(f.t),
        _ => None,
    };
    kinds.iter().filter_map(fact).collect()
}

fn behind_log(k: &DeliveryKind) -> bool {
    matches!(k, DeliveryKind::Resync(r) if r.cause == ResyncCause::CursorBehindLog)
}

#[test]
fn a_consumer_seven_days_behind_resumes_through_released_positions_with_every_fact_and_no_reset() {
    for (name, days, restart) in [
        ("default/behind-kept", 7, true),
        ("default/behind-running", 10, false),
    ] {
        let (kinds, sent) = behind(name, days, restart);
        assert_eq!(facts_of(&kinds), sent, "{name}");
        assert!(!kinds.iter().any(behind_log), "{name}: {kinds:?}");
    }
}

/// X-7, Q-12874: the release waits for no consumer, and a restarted store replays from the kept log alone.
#[test]
fn a_consumer_behind_the_release_of_a_restarted_store_is_told_first_and_replays_nothing() {
    let (kinds, _) = behind("default/behind-restart", 10, true);
    assert!(behind_log(&kinds[0]), "{:?}", kinds[0]);
    assert_eq!(facts_of(&kinds), []);
}

/// X-6: day 0's segments fall due for release as day 7's hour files fall due for their day merge.
#[test]
fn a_reader_holding_a_cut_keeps_its_segments_and_merged_inputs_until_its_lease_ends() {
    let w = World::new();
    let s = w.open("default/cut", false);
    let ids = series(&s);
    let mut merged = None;
    for h in 0..24 * 8 {
        if !(24..24 * 7).contains(&h) {
            w.seal(&[&s], &[level(ids[0], h, h as f64)]);
            step_job(&s);
            w.clock.advance(HOUR - SEAL);
        } else if merged.is_some() {
            w.pass(&s, HOUR);
        } else {
            for _ in 0..12 {
                w.pass(&s, RETRY * 5);
                let day = levels(&s).contains_key(&2);
                merged = merged.or(day.then(|| w.clock.wall().0));
            }
        }
    }
    let since = Duration::from_nanos((w.clock.wall().0 - merged.unwrap()) as u64);
    // The merge is known to a pass of five retries: three at least are left before the release is due.
    w.clock.advance((DAY * 7).saturating_sub(since + RETRY * 8));
    let files = |s: &Store| -> Vec<FileRef> {
        catalogue(s)
            .live()
            .filter(|e| e.description.kind == kind::COMPACTED)
            .map(|e| e.description.file_ref())
            .collect()
    };
    let reader = w.reader("default/cut");
    let snapshot = reader.snapshot().unwrap();
    let all = || -> Vec<_> {
        let rows = snapshot
            .facts(ids[0], at(-1)..at(24 * 9), View::Current)
            .unwrap();
        rows.map(|f| f.unwrap()).collect()
    };
    let (before, segments, inputs) = (all(), w.segments("default/cut"), files(&s));
    assert_eq!(before.len(), 48);
    assert_eq!(s.stats().maintenance.released_segments, 0);
    let recorded = catalogue(&s).released().len();
    assert_eq!(
        recorded, 0,
        "the release holds for no cut taken after its record"
    );
    let mut waited = false;
    // Within the reader's `cut_max_age` of half an hour.
    for _ in 0..5 {
        w.pass(&s, RETRY * 5);
        assert_eq!(all(), before);
        let now = w.segments("default/cut");
        assert!(segments.iter().all(|n| now.contains(n)));
        assert!(inputs.iter().all(|f| w.has("default/cut", 0, *f)));
        waited |= s.stats().maintenance.awaiting_release.as_deref() == Some("Leases");
    }
    assert!(waited, "{:?}", s.stats().maintenance);
    assert!(
        inputs.iter().any(|f| !files(&s).contains(f)),
        "a merge replaced an input"
    );
    drop(snapshot);
    for _ in 0..24 {
        w.pass(&s, HOUR / 6);
        reader.live(ids[0]).unwrap();
    }
    assert!(s.stats().maintenance.released_segments >= 20);
    assert!(inputs.iter().any(|f| !w.has("default/cut", 0, *f)));
    block_on(s.shutdown()).unwrap();
}
