//! `live`, a `Latest` and a live session's `Latest` over a released prefix: what the log gave before the release.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kvik_log::content::Item;
use kvik_log::directory::cadence::SERIES_INTERVAL;
use kvik_log::entries::Entry;
use kvik_log::fs::{DirEntry, FaultOp, Fs, FsFile, OpenMode, Space};

use super::executor::DAY;
use super::live_reseed::{Called, Gone, TEN_HOURS, pass_over};
use super::lost_file::{damage, live_compacted};
use super::replay::await_directory_through;
use super::tail_from::history;
use super::*;
use crate::ValueType;
use crate::config::ReaderConfig;
use crate::durable::live;
use crate::durable::read::latest::live_upto;
use crate::durable::reader::DurableReader;
use crate::durable::registry::definition_of;
use crate::error::QueryError;
use crate::read::{Live, Query, Selection};
use crate::series::{ChangedAtKind, IntervalLength};
use crate::store::Reader;
use crate::types::Quality;

mod after_loss;
mod broken;
mod directory;
mod histories;

type Answers = Vec<Result<Live, QueryError>>;

fn open_reader(r: &Rig) -> Reader {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap()
}

fn answers(reader: &Reader, ids: &[SeriesId]) -> Answers {
    ids.iter().map(|id| reader.live(*id)).collect()
}

/// The answers of the store's own reader.
fn own(w: &Writer, ids: &[SeriesId]) -> Answers {
    let r = w.reader().unwrap();
    ids.iter().map(|id| live(&r, *id)).collect()
}

/// Runs `f` while the clock runs, as commits that follow one another closely wait on it, and gives the next ones room.
pub(super) fn ticking<T>(r: &Rig, f: impl FnOnce() -> T) -> T {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                r.clock.advance(Duration::from_millis(10));
                std::thread::sleep(Duration::from_micros(50));
            }
        });
        let out = f();
        done.store(true, Ordering::Relaxed);
        r.clock.advance(Duration::from_secs(10));
        out
    })
}

/// Defines `specs` in batches of the log, as a definition is acknowledged one at a time, and opens the store again.
fn define_many(r: &Rig, w: Arc<Writer>, specs: &[SeriesSpec]) -> (Arc<Writer>, Vec<SeriesId>) {
    let first = w.log().as_ref().unwrap().stats().max_series_id + 1;
    let ids: Vec<u32> = (first..).take(specs.len()).collect();
    let entries: Vec<Item> = ids
        .iter()
        .zip(specs)
        .map(|(id, s)| definition_of(s, *id, Duration::ZERO).unwrap())
        .map(|d| Item::from(Entry::Definition(Box::new(d))))
        .collect();
    ticking(r, || {
        for part in entries.chunks(500) {
            let queued = w.log().as_ref().unwrap().submit(part.to_vec()).unwrap();
            queued.wait().unwrap();
        }
    });
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    (w, ids.into_iter().map(SeriesId).collect())
}

/// Voids the series directories: a reader opened since folds the kept log from its start. An open writer that meets the
/// marker removes them too, so a name may be gone by the time it is removed here.
fn void(r: &Rig) {
    loop {
        match kvik_log::directory::void_series(&r.fs, &r.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            done => return done.unwrap(),
        }
    }
}

/// [`void`] under a running writer, whose later writes of a series directory fail: one may be due or under way.
fn void_while_it_runs(r: &Rig) {
    for _ in 0..1_000 {
        r.fs.fail_nth(FaultOp::Rename, "series-", 0, io::ErrorKind::Other);
    }
    void(r);
}

fn durable(r: &Reader) -> Arc<DurableReader> {
    r.durable().unwrap().unwrap()
}

/// Has the delivery reader read the whole log. `kvik-deliver` reads after a seal in its own time, and its lease would
/// hold the job's release back until then; past a release by hand it reads no more, and the series directory stands
/// still for the rest of the run.
fn delivered(w: &Writer) {
    w.hub().unwrap().run(|d, c| d.pump(c));
}

/// Releases every sealed segment but the last, with a fact committed above them.
fn release(r: &Rig, w: &Arc<Writer>, main: SeriesId) {
    delivered(w);
    let gone = compact_and_release(r, w, sealed_names(r).len() - 1, true);
    emit(w, main, 1_000, "ABOVE");
    // The loss watch reads on: its lease would hold the job's release back.
    w.losses();
    unlink(r, &gone);
}

/// Until a series directory reaches the newest fact of `kept`: that of the seal before may have been written so late that
/// the next is due only [`SERIES_INTERVAL`] later.
fn covered(r: &Rig, kept: SeriesId) {
    let at = history(r, kept).last().unwrap().position;
    r.clock.advance(SERIES_INTERVAL);
    until("a directory through the fact", || {
        r.clock.advance(Duration::from_secs(1));
        let reader = open_reader(r);
        reader.refresh().unwrap();
        durable(&reader).seeded_through() >= Some(at)
    });
}

/// Until a start can be seeded: a stop before the start's work has ended writes no series directory, and the kept log
/// must hold the last batch the directory covers.
fn directory_in_the_kept_log(r: &Rig, w: &Writer) {
    let lowest = describe(r, w.store_id, &sealed_names(r)[0]);
    let (generation, sequence) = lowest.range.unwrap().0;
    let first = kvik_log::writer::Position {
        generation,
        sequence,
    };
    await_directory_through(r, w, first);
}

/// Stops the store and opens it again, without its series directories unless `seeded`.
fn restart(r: &Rig, w: Arc<Writer>, seeded: bool) -> Arc<Writer> {
    if seeded {
        directory_in_the_kept_log(r, &w);
    }
    w.shutdown().unwrap();
    drop(w);
    if !seeded {
        void(r);
    }
    let w = Writer::open(&r.config).unwrap();
    assert_eq!(w.stats().ingest.start_seeded, seeded);
    w
}

/// One fact of each of `ids`, the k-th at `k`.
fn emit_quiet(r: &Rig, w: &Arc<Writer>, ids: &[SeriesId]) {
    for (k, part) in ids.chunks(1_000).enumerate() {
        let rs: Vec<Reading> = part
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let t = (k * 1_000 + i) as i64;
                Reading::new(*id, Timestamp(t), Value::Text(format!("QUIET-{t}")))
            })
            .collect();
        ticking(r, || wait(w.emit(&rs, Intent::Normal, true).unwrap()));
    }
}

/// `n` series whose only facts lie in the first of three sealed segments; the newest fact of [`kept`] lies in the last.
fn quiet_store(name: &str, n: usize) -> (Rig, Arc<Writer>, SeriesId, Vec<SeriesId>) {
    let (r, w, main) = sealed_store(name, 0);
    let specs: Vec<SeriesSpec> = (0..=n)
        .map(|k| SeriesSpec::new(format!("q/s/{k}"), Kind::Text, ""))
        .collect();
    let (w, mut ids) = define_many(&r, w, &specs);
    let kept = ids.pop().unwrap();
    emit_quiet(&r, &w, &ids);
    seal_one(&r, &w, main, 0);
    seal_one(&r, &w, main, 1);
    ticking(&r, || emit(&w, kept, 500, "KEPT"));
    seal_one(&r, &w, main, 2);
    (r, w, main, ids)
}

/// Every answer is that of `before`; a failure names the kinds alone, as there may be 10,000.
fn same(what: &str, got: &Answers, before: &Answers) {
    let equal = got
        .iter()
        .zip(before)
        .filter(|(g, b)| g.as_ref().ok() == Some(b.as_ref().unwrap()))
        .count();
    let none = got.iter().filter(|x| matches!(x, Ok(Live::None))).count();
    let error = got.iter().find_map(|x| x.as_ref().err());
    assert!(
        equal == before.len() && got.len() == before.len(),
        "{what}: {equal} of {} equal, {none} none, {error:?}",
        got.len()
    );
}

fn kept(ids: &[SeriesId]) -> SeriesId {
    SeriesId(ids.last().unwrap().0 + 1)
}

fn before(r: &Rig, ids: &[SeriesId]) -> Answers {
    let b = answers(&open_reader(r), ids);
    assert!(b.iter().all(|x| matches!(x, Ok(Live::Value(_)))));
    b
}

fn value(l: &Result<Live, QueryError>) -> Option<(i64, Value)> {
    match l.as_ref().unwrap() {
        Live::Value(v) => Some((v.fact.t.0, v.fact.value.clone())),
        Live::None => None,
        Live::Unknown => panic!("no restore runs"),
    }
}

fn note(t: i64, text: &str) -> Option<(i64, Value)> {
    Some((t, Value::Text(text.into())))
}

#[test]
fn live_of_n_quiet_series_over_a_released_prefix_is_as_before_the_release() {
    for n in [1, 100, 10_000] {
        for seeded in [true, false] {
            let (r, w, main, ids) = quiet_store(&format!("live-released-{n}-{seeded}"), n);
            if seeded {
                covered(&r, kept(&ids));
            }
            let want = before(&r, &ids);
            let (held, opened) = (open_reader(&r), open_reader(&r));
            same("held", &answers(&held, &ids), &want);
            release(&r, &w, main);
            if !seeded {
                void_while_it_runs(&r);
            }
            let what = |of: &str| format!("{of}, n {n}, seeded {seeded}");
            for (of, reader) in [
                ("held", &held),
                ("opened before", &opened),
                ("opened before, again", &opened),
                ("new", &open_reader(&r)),
            ] {
                same(&what(of), &answers(reader, &ids), &want);
                assert_eq!(value(&reader.live(main)), note(1_000, "ABOVE"));
            }
            assert_eq!(durable(&opened).seeded(), seeded);
            same(&what("own"), &own(&w, &ids), &want);
            w.shutdown().unwrap();
        }
    }
}

/// The readers of an unseeded start are those opened in its run (Q-13609).
#[test]
fn live_after_a_restart_over_a_released_prefix_is_as_before_the_release() {
    for n in [1, 100, 10_000] {
        for seeded in [true, false] {
            let (r, w, main, ids) = quiet_store(&format!("live-restart-{n}-{seeded}"), n);
            let want = before(&r, &ids);
            release(&r, &w, main);
            let w = restart(&r, w, seeded);
            let new = open_reader(&r);
            let what = |of: &str| format!("{of}, n {n}, seeded {seeded}");
            same(&what("own"), &own(&w, &ids), &want);
            same(&what("new"), &answers(&new, &ids), &want);
            same(&what("new, again"), &answers(&new, &ids), &want);
            w.shutdown().unwrap();
        }
    }
}

/// Q-13610.
#[test]
fn the_latest_t_of_a_series_counts_its_released_facts() {
    let (r, w, main, ids) = quiet_store("live-released-info", 3);
    release(&r, &w, main);
    let w = restart(&r, w, false);
    let reader = open_reader(&r);
    for (k, id) in ids.iter().enumerate() {
        let info = reader.series(format!("q/s/{k}").as_str()).unwrap();
        assert_eq!((info.id, info.latest_t), (*id, Some(Timestamp(k as i64))));
    }
    w.shutdown().unwrap();
}

fn session_over_a_reseed(n: usize, how: Gone, seeded: bool) {
    let what = format!("n {n}, {how:?}, seeded {seeded}");
    let name = format!("live-released-session-{n}-{how:?}-{seeded}");
    let (r, w, id) = sealed_store(&name, 0);
    let names = std::iter::once("a/c/other".into()).chain((0..n).map(|k| format!("q/s/{k}")));
    let specs: Vec<_> = names.map(|x| SeriesSpec::new(x, Kind::Text, "")).collect();
    let (w, mut quiet) = define_many(&r, w, &specs);
    let other = quiet.remove(0);
    seal_one(&r, &w, id, 0);
    let mut c = Called::open(&r, TEN_HOURS, &[Query::Latest(Selection::all())]);
    emit_quiet(&r, &w, &quiet);
    pass_over(&r, &w, [id, other], &mut c, how);
    if !seeded {
        void(&r);
    }
    for t in [1_001, 1_002] {
        let mut batches = 0;
        for _ in 0..60 {
            r.clock.advance(Duration::from_secs(1_200));
            batches += u32::from(c.call());
            assert!(c.errors.is_empty(), "{what}: {:?}", c.errors);
        }
        assert!(batches > 0, "{what}");
        let reader = open_reader(&r);
        let snap = reader.snapshot().unwrap();
        let ids = [id, other].into_iter().chain(quiet.iter().copied());
        let want: Vec<_> = ids.map(|x| (x, snap.live(x).unwrap())).collect();
        assert!(
            c.held[&c.ids[0]].latest.as_ref() == Some(&want),
            "{what}: the session holds what a snapshot gives"
        );
        for (k, (_, l)) in want[2..].iter().enumerate() {
            let k = k as i64;
            assert_eq!(value(&Ok(l.clone())), note(k, &format!("QUIET-{k}")));
        }
        emit(&w, id, DAY * 2 + t, "LATER");
    }
    w.shutdown().unwrap();
}

#[test]
fn a_session_holding_latest_on_n_quiet_series_keeps_answering_after_a_reseed() {
    for n in [1, 100, 10_000] {
        for how in [Gone::Released, Gone::Removed] {
            for seeded in [true, false] {
                session_over_a_reseed(n, how, seeded);
            }
        }
    }
}

/// The first call reads every candidate the fold did not meet, the released one among them; it may fail alone.
#[test]
fn one_released_series_does_not_fail_the_latest_of_the_others() {
    for damaged in [false, true] {
        let (r, w, main, ids) = quiet_store(&format!("live-released-others-{damaged}"), 1);
        covered(&r, kept(&ids));
        release(&r, &w, main);
        if damaged {
            for f in live_compacted(&w) {
                damage(&r, &f);
            }
        }
        let reader = open_reader(&r);
        for _ in 0..2 {
            assert_eq!(value(&reader.live(kept(&ids))), note(500, "KEPT"));
            let got = reader.live(ids[0]);
            if damaged {
                assert!(matches!(got, Err(QueryError::Corrupt { .. })), "{got:?}");
            } else {
                assert_eq!(value(&got), note(0, "QUIET-0"));
            }
        }
        w.shutdown().unwrap();
    }
}

/// Damages the batch of the log that holds `text`.
fn damage_log(r: &Rig, text: &str) {
    for p in r.fs.paths() {
        if p.starts_with(r.dir.join(LOG_DIR))
            && let Some(at) =
                r.fs.read(&p)
                    .and_then(|b| b.windows(text.len()).position(|w| w == text.as_bytes()))
        {
            r.fs.poke(&p, at, b"X");
        }
    }
}

const HOUR: i64 = 3_600_000_000_000;

#[test]
fn versioned_corrected_and_absent_facts_give_what_the_log_gave_before_the_release() {
    for seeded in [true, false] {
        let (r, w, main) = sealed_store(&format!("live-released-facts-{seeded}"), 0);
        let text = |name: &str| SeriesSpec::new(name, Kind::Text, "");
        let versioned = |name: &str| text(name).versioned(ChangedAtKind::Version);
        let energy = Kind::Interval {
            value: ValueType::F64,
            length: IntervalLength::Fixed {
                d: Duration::from_nanos(8 * HOUR as u64),
                phase: Duration::ZERO,
            },
        };
        let specs = [
            versioned("f/v/below"),
            versioned("f/v/above"),
            text("f/t/corrected"),
            text("f/t/absent"),
            text("f/t/ahead"),
            SeriesSpec::new("f/i/energy", energy, "kWh"),
        ];
        let (w, ids) = define_many(&r, w, &specs);
        let start = r.clock.wall().0;
        let morning = start - start.rem_euclid(8 * HOUR);
        let due = start + 10 * HOUR;
        let at =
            |k: usize, t: i64, s: &str| Reading::new(ids[k], Timestamp(t), Value::Text(s.into()));
        let ranked = |k, s, c| {
            let mut x = at(k, 50, s);
            x.changed_at = Some(c);
            x
        };
        let put = |rs: &[Reading], intent| {
            let ack = ticking(&r, || match w.emit(rs, intent, true).unwrap() {
                Emitted::Ready(a) => a,
                Emitted::Queued(mut q) => loop {
                    let mut cx = Context::from_waker(Waker::noop());
                    if let Poll::Ready(x) = q.poll(&mut cx) {
                        break q.finish(x).unwrap();
                    }
                },
            });
            assert_eq!(ack.recorded(), rs.len(), "{ack:?}");
        };
        let reading = |t, v| Reading::new(ids[5], Timestamp(t), Value::F64(v));
        put(
            &[
                ranked(0, "HIGH", 5),
                ranked(1, "LOW", 5),
                at(2, 10, "OLD"),
                at(2, 20, "WRONG"),
                at(3, 10, "OLD"),
                at(4, 10, "OLD"),
                at(4, due, "AHEAD"),
                reading(morning - 8 * HOUR, 1.0),
                reading(morning, 2.0),
            ],
            Intent::Normal,
        );
        let mut bad = vec![at(2, 20, "WRONG").with_quality(Quality::Bad)];
        put(&bad, Intent::Revise);
        bad[0] = Reading::new(ids[3], Timestamp(20), Value::Absent);
        put(&bad, Intent::Normal);
        seal_one(&r, &w, main, 0);
        seal_one(&r, &w, main, 1);
        put(&[ranked(0, "LOW", 3), ranked(1, "HIGH", 7)], Intent::Normal);
        seal_one(&r, &w, main, 2);
        let now = [
            note(50, "HIGH"),
            note(50, "HIGH"),
            note(10, "OLD"),
            note(10, "OLD"),
            note(10, "OLD"),
            Some((morning - 8 * HOUR, Value::F64(1.0))),
        ];
        let mut later = now.clone();
        later[4] = note(due, "AHEAD");
        later[5] = Some((morning, Value::F64(2.0)));
        let values =
            |reader: &Reader| -> Vec<_> { answers(reader, &ids).iter().map(value).collect() };
        assert!(r.clock.wall().0 < morning + 8 * HOUR);
        assert_eq!(values(&open_reader(&r)), now, "before the release");
        release(&r, &w, main);
        let w = restart(&r, w, seeded);
        let reader = open_reader(&r);
        for _ in 0..2 {
            assert_eq!(values(&reader), now, "seeded {seeded}");
        }
        r.clock.advance(Duration::from_nanos(9 * HOUR as u64));
        for _ in 0..2 {
            assert_eq!(values(&reader), later, "seeded {seeded}");
        }
        assert_eq!(values(&open_reader(&r)), later, "seeded {seeded}");
        w.shutdown().unwrap();
    }
}

#[test]
fn a_damaged_compacted_file_makes_live_of_a_quiet_series_an_error_and_leaves_a_live_series_answering()
 {
    for seeded in [true, false] {
        let (r, w, main, ids) = quiet_store(&format!("live-released-damaged-{seeded}"), 3);
        let late = r.clock.wall().0;
        release(&r, &w, main);
        emit(&w, main, late, "NOW");
        let w = restart(&r, w, seeded);
        let reader = open_reader(&r);
        // An unseeded reader takes its definitions from the file at its first round.
        reader.refresh().unwrap();
        for f in live_compacted(&w) {
            damage(&r, &f);
        }
        for _ in 0..2 {
            assert_eq!(value(&reader.live(main)), note(late, "NOW"));
            for id in &ids {
                let got = reader.live(*id);
                assert!(matches!(got, Err(QueryError::Corrupt { .. })), "{got:?}");
            }
        }
        w.shutdown().unwrap();
    }
}

/// The index fails once, after the read of the file's entries: the file then stands for every series of its period.
#[test]
fn a_compacted_index_that_could_not_be_read_is_never_absence() {
    let (r, w, main, ids) = quiet_store("live-released-index", 3);
    let want = before(&r, &ids);
    release(&r, &w, main);
    let w = restart(&r, w, false);
    let files = live_compacted(&w);
    for skip in 0..12 {
        let reader = open_reader(&r);
        let name = final_path(&r.dir, files[0].generation, files[0].file_id);
        let name = name.file_name().unwrap().to_string_lossy().into_owned();
        r.fs.fail_nth(FaultOp::Read, &name, skip, io::ErrorKind::Other);
        for _ in 0..2 {
            for (got, want) in answers(&reader, &ids).iter().zip(&want) {
                if let Ok(got) = got {
                    assert_eq!(got, want.as_ref().unwrap(), "skip {skip}");
                }
            }
        }
        same("once it reads", &answers(&reader, &ids), &want);
    }
    w.shutdown().unwrap();
}

#[test]
fn a_broken_state_over_a_released_prefix_still_finds_the_released_fact() {
    for seeded in [true, false] {
        let (r, w, main, ids) = quiet_store(&format!("live-released-broken-{seeded}"), 3);
        let want = before(&r, &ids);
        let held = open_reader(&r);
        same("held", &answers(&held, &ids), &want);
        release(&r, &w, main);
        if !seeded {
            void_while_it_runs(&r);
        }
        let new = open_reader(&r);
        new.refresh().unwrap();
        held.refresh().unwrap();
        damage_log(&r, "SEG-2");
        for (of, reader) in [("held", &held), ("new", &new)] {
            durable(reader).find_losses().unwrap();
            reader.refresh().unwrap();
            assert!(durable(reader).footprint().1, "{of}: a fact index");
            for _ in 0..2 {
                same(of, &answers(reader, &ids), &want);
                assert_eq!(value(&reader.live(main)), note(1_000, "ABOVE"));
            }
        }
        w.shutdown().unwrap();
    }
}

#[test]
fn live_upto_inside_a_round_over_a_released_prefix_finds_the_released_fact() {
    for seeded in [true, false] {
        let (r, w, main, ids) = quiet_store(&format!("live-released-upto-{seeded}"), 3);
        let want = before(&r, &ids);
        release(&r, &w, main);
        if !seeded {
            void_while_it_runs(&r);
        }
        let reader = open_reader(&r);
        let d = durable(&reader);
        let v = d.snapshot().unwrap();
        let above = history(&r, main).last().unwrap().position;
        let upto = kvik_log::writer::Position {
            generation: above.generation,
            sequence: above.sequence - 1,
        };
        let at = |id| live_upto(&d, &v, id, (d.now(), upto));
        same("upto", &ids.iter().map(|id| at(*id)).collect(), &want);
        assert_eq!(value(&at(main)), note(21, "NEXT-2"));
        w.shutdown().unwrap();
    }
}

/// Counts the files opened for reading.
#[derive(Debug)]
struct Opens {
    fs: MemFs,
    compacted: AtomicU64,
    log: AtomicU64,
}

impl Fs for Opens {
    fn open(&self, p: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let under = |d: &str| p.components().any(|c| c.as_os_str() == d);
        self.compacted
            .fetch_add(u64::from(under("data")), Ordering::Relaxed);
        self.log
            .fetch_add(u64::from(under(LOG_DIR)), Ordering::Relaxed);
        self.fs.open(p, mode)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.fs.create_dir_all(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<DirEntry>> {
        self.fs.read_dir(p)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.fs.rename(from, to)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.fs.remove_file(p)
    }
    fn sync_dir(&self, p: &Path) -> io::Result<()> {
        self.fs.sync_dir(p)
    }
    fn space(&self, p: &Path) -> io::Result<Space> {
        self.fs.space(p)
    }
}

/// A reader whose opens are counted.
/// A copy of the files that no writer changes: a directory voided there stays void.
fn apart(r: &Rig) -> Rig {
    Rig {
        fs: r.fs.snapshot(),
        clock: r.clock.clone(),
        dir: r.dir.clone(),
        config: r.config.clone(),
    }
}

fn counted(r: &Rig) -> (Reader, Arc<Opens>) {
    let fs = Arc::new(Opens {
        fs: r.fs.clone(),
        compacted: AtomicU64::new(0),
        log: AtomicU64::new(0),
    });
    let mut env = r.config.env.clone();
    env.fs = fs.clone();
    (
        Reader::open(ReaderConfig::new(&r.dir).env(env)).unwrap(),
        fs,
    )
}

/// What `f` costs: compacted files and log segments opened, and lookups made.
fn cost(reader: &Reader, fs: &Opens, f: impl FnOnce()) -> [u64; 3] {
    let now = || {
        [
            fs.compacted.load(Ordering::Relaxed),
            fs.log.load(Ordering::Relaxed),
            durable(reader).lookups(),
        ]
    };
    let was = now();
    f();
    let is = now();
    std::array::from_fn(|k| is[k] - was[k])
}

/// The figures of the log and of the lookups are those from before live state was read from the compacted files. Two of
/// the opens look for the highest released segment under both its names, from which the search starts.
#[test]
fn live_of_a_series_above_the_compacted_files_opens_no_compacted_file() {
    let (r, w, main, ids) = quiet_store("live-released-cost", 1);
    let kept = kept(&ids);
    // No candidate of the directory is released, so that the first read is of the kept log alone.
    ticking(&r, || {
        emit(&w, ids[0], 600, "KEPT-TOO");
        emit(&w, main, 100, "NEXT");
    });
    seal_one(&r, &w, main, 3);
    covered(&r, ids[0]);
    let gone = compact_and_release(&r, &w, 2, true);
    unlink(&r, &gone);
    let mut got = Vec::new();
    for seeded in [true, false] {
        let r = apart(&r);
        if !seeded {
            void(&r);
        }
        let (reader, fs) = counted(&r);
        reader.refresh().unwrap();
        assert_eq!(durable(&reader).seeded(), seeded);
        for _ in 0..2 {
            got.push(cost(&reader, &fs, || {
                assert_eq!(value(&reader.live(kept)), note(500, "KEPT"));
            }));
        }
    }
    assert_eq!(got, [[0, 13, 1], [0; 3], [0; 3], [0; 3]]);
    w.shutdown().unwrap();
}

#[test]
fn the_first_live_of_10000_quiet_series_opens_as_many_files_as_that_of_100() {
    let costs = |n: usize, seeded: bool| {
        let (r, w, main, ids) = quiet_store(&format!("live-released-opens-{n}-{seeded}"), n);
        let want = before(&r, &ids);
        release(&r, &w, main);
        let w = restart(&r, w, seeded);
        let (reader, fs) = counted(&r);
        reader.refresh().unwrap();
        let first = cost(&reader, &fs, || {
            same("first", &answers(&reader, &ids), &want)
        });
        let then = cost(&reader, &fs, || {
            same("then", &answers(&reader, &ids), &want)
        });
        assert_eq!(then, [0; 3], "n {n}, seeded {seeded}");
        w.shutdown().unwrap();
        first
    };
    for seeded in [true, false] {
        let few = costs(100, seeded);
        let many = costs(10_000, seeded);
        assert_eq!((many[0], many[2]), (few[0], few[2]), "seeded {seeded}");
        // How often the log's files are opened depends on the threads' timing too, but not on the series.
        assert!(
            few[1].max(many[1]) < 20,
            "seeded {seeded}: {many:?}, {few:?}"
        );
        assert!(few[0] > 0 && few[2] <= 2, "{few:?}");
    }
}

/// Compacted files over a log still kept whole; the seed opens each once for its definitions (Q-4401).
#[test]
fn a_reader_whose_fold_read_every_position_opens_no_compacted_file_at_its_seed() {
    let (r, w, main, ids) = quiet_store("live-released-whole", 3);
    compact_and_release(&r, &w, 2, false);
    emit(&w, main, 1_000, "ABOVE");
    let files = live_compacted(&w).len() as u64;
    for seeded in [true, false] {
        let r = apart(&r);
        if !seeded {
            void(&r);
        }
        let (reader, fs) = counted(&r);
        let seed = cost(&reader, &fs, || {
            reader.refresh().unwrap();
        });
        assert_eq!(seed[0], if seeded { 0 } else { files }, "seeded {seeded}");
        if !seeded {
            assert_eq!(cost(&reader, &fs, || drop(answers(&reader, &ids))), [0; 3]);
        }
    }
    w.shutdown().unwrap();
}
