//! A reader open across a restore into its directory (`docs/spec.md` §7 Readers, §8 Restore) answers as one opened
//! after it: by the restored store, with every series and none of the facts the restore set aside.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_backup::fake::{MemSink, block_on};
use kvik_log::fs::{DirEntry, Fs, FsFile, OpenMode, Space};
use proptest::prelude::*;

use crate::durable::lock;
use crate::durable::read::cut;
use crate::durable::read::live::tests::{Held, apply};
use crate::durable::restore::open_tests::{Rig, SRC, emit, gauge, settle_seed_files, shut, source};
use crate::read::{LiveId, LiveOptions, Query, Selection};
use crate::time::Timestamp;
use crate::types::{Fact, Position, SeriesId};
use crate::{
    Aggregate, LiveSession, Reader, ReaderConfig, Resolution, Start, Store, TimeRange, View, Window,
};

const T0: i64 = 1_767_225_600_000_000_000;
const HOUR: i64 = 3_600_000_000_000;
const END: Position = Position {
    generation: u32::MAX,
    sequence: u64::MAX,
};
/// More series than any history here defines.
const SERIES: u32 = 7;
/// Past both a session's poll interval and the second it goes on the mark alone.
const TICK: Duration = Duration::from_secs(2);

fn range() -> TimeRange {
    TimeRange::from(Timestamp(T0 - HOUR)..Timestamp(T0 + 2 * HOUR))
}

fn reader(r: &Rig) -> Reader {
    Reader::open(ReaderConfig::new(SRC).env(r.env())).unwrap()
}

fn facts(r: &Reader, id: SeriesId) -> Vec<Fact> {
    r.facts(id, range(), View::History)
        .map(|f| f.collect::<Result<Vec<_>, _>>().unwrap())
        .unwrap_or_default()
}

fn every_fact(r: &Reader) -> Vec<Fact> {
    let mut all: Vec<Fact> = (1..=SERIES).flat_map(|i| facts(r, SeriesId(i))).collect();
    all.sort_by_key(|f| f.position);
    all
}

/// Everything a reader answers, one line a question.
fn seen(r: &Reader) -> Vec<String> {
    let mut out = Vec::new();
    for id in (1..=SERIES).map(SeriesId) {
        out.push(format!("series {id:?} {:?}", r.series(id)));
        out.push(format!("live {id:?} {:?}", r.live(id)));
        for v in [View::History, View::Current] {
            let f = r
                .facts(id, range(), v)
                .map(|f| f.collect::<Result<Vec<_>, _>>());
            out.push(format!("facts {id:?} {v:?} {f:?}"));
        }
        for s in [0, 3, 6, 11] {
            let at = r.at(id, Timestamp(T0 + s * 1_000_000_000), View::Current);
            out.push(format!("at {id:?} {s} {at:?}"));
        }
        for a in [Aggregate::Count, Aggregate::Max] {
            let w = r.window(id, Window::Absolute(range()), a.clone());
            out.push(format!("window {id:?} {a:?} {:?}", w.map(|w| w.value)));
        }
        let b = r.buckets(id, range(), Resolution::Step(Duration::from_secs(3_600)));
        out.push(format!("buckets {id:?} {b:?}"));
    }
    out.push(format!("losses {:?}", r.losses()));
    out.push(format!("health {:?}", r.health()));
    out
}

/// Where a kept reader's answers are not a new one's.
fn differ(kept: &Reader, new: &Reader) -> Vec<String> {
    seen(kept)
        .into_iter()
        .zip(seen(new))
        .filter(|(a, b)| a != b)
        .map(|(a, b)| format!("KEPT {a}\nNEW  {b}"))
        .collect()
}

fn same(kept: &Reader, new: &Reader) {
    let d = differ(kept, new);
    assert!(d.is_empty(), "{}", d.join("\n"));
}

fn wipe(r: &Rig) {
    for p in r.fs.paths() {
        if p.starts_with(SRC) {
            r.fs.remove_file(&p).unwrap();
        }
    }
}

fn image(r: &Rig) -> Vec<(PathBuf, Vec<u8>)> {
    let paths = r.fs.paths().into_iter().filter(|p| p.starts_with(SRC));
    paths.map(|p| (p.clone(), r.fs.read(&p).unwrap())).collect()
}

fn put(r: &Rig, p: &Path, bytes: &[u8]) {
    let f = r.fs.open(p, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

fn sealed(image: Vec<(PathBuf, Vec<u8>)>) -> Vec<(PathBuf, Vec<u8>)> {
    let log = Path::new(SRC).join("log");
    let kvl = |p: &Path| p.starts_with(&log) && p.extension().is_some_and(|e| e == "kvl");
    image.into_iter().filter(|(p, _)| kvl(p)).collect()
}

/// Restores the bucket into the emptied directory of the closed store. With `aside` the sealed segments it held past
/// the bucket's are put back beside the restored ones, where a restore finds them set aside. `between` runs with the
/// directory empty and again once it is restored.
fn restore_over(r: &Rig, sink: &Arc<MemSink>, aside: bool, mut between: impl FnMut()) {
    let held = sealed(image(r));
    wipe(r);
    between();
    r.restore(SRC, sink.clone()).unwrap();
    if aside {
        for (p, b) in held {
            if !r.fs.paths().contains(&p) {
                put(r, &p, &b);
            }
        }
    }
    r.clock.advance(TICK);
    between();
}

/// A closed store of two series backed up, then more facts of the first and a third series, sealed after the upload:
/// what a restore from the bucket does not hold.
fn backed_up_then_more(r: &Rig) -> Arc<MemSink> {
    let (a, _) = source(r, 4, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let s = r.open(SRC).unwrap();
    for i in 4..8 {
        emit(&s, a, i, 100.0 + i as f64);
    }
    let c = block_on(s.define_series(gauge("site/c/power"))).unwrap();
    emit(&s, c, 5, 55.0);
    r.seal(&s, SRC);
    shut(s);
    sink
}

/// Facts of the restored store's own generation, on a series of before and a new one.
fn write_on(r: &Rig) -> Store {
    let s = r.open(SRC).unwrap();
    let d = block_on(s.define_series(gauge("site/d/power"))).unwrap();
    for i in 4..7 {
        emit(&s, SeriesId(1), i, 1_000.0 + i as f64);
        emit(&s, d, i, 7.0);
    }
    s
}

fn watch(r: &Reader, start: Start, rows: usize) -> (LiveSession, LiveId, LiveId) {
    let mut s = r.session();
    let l = s
        .open(Query::Latest(Selection::all()), LiveOptions::default())
        .unwrap();
    let sel = Selection::all();
    let o = LiveOptions::default().max_rows(rows);
    let t = s.open(Query::Tail { sel, start }, o).unwrap();
    (s, l, t)
}

/// Polls `s` until it gives nothing more.
fn drain(r: &Rig, s: &mut LiveSession, held: &mut BTreeMap<LiveId, Held>) {
    let mut idle = 0;
    while idle < 3 {
        r.clock.advance(TICK);
        match s.next(Duration::ZERO).unwrap() {
            Some(b) => {
                apply(held, &b);
                idle = 0;
            }
            None => idle += 1,
        }
    }
}

/// The `Latest` shows what a new reader reads; the `Tail` holds only facts that one serves, and was told `Lagged` of
/// each other above its last `Reset`.
fn session_holds_what_a_new_reader_serves(
    held: &BTreeMap<LiveId, Held>,
    l: LiveId,
    t: LiveId,
    new: &Reader,
) {
    let snap = new.snapshot().unwrap();
    let ids = snap.select(&Selection::all()).unwrap();
    let want: Vec<_> = ids
        .into_iter()
        .map(|i| (i, snap.live(i).unwrap()))
        .collect();
    assert_eq!(held[&l].latest.as_ref(), Some(&want));
    let all = every_fact(new);
    let h = &held[&t];
    for f in &h.tail {
        assert!(
            all.contains(f),
            "the tail holds {f:?}, which no reader serves"
        );
    }
    if !h.resets.is_empty() {
        for f in all.iter().filter(|f| !h.tail.contains(f)) {
            let told = h
                .lagged
                .iter()
                .any(|(a, b)| *a <= f.position && f.position <= *b);
            assert!(told, "{f:?} neither delivered nor lagged: {h:?}");
        }
    }
}

#[test]
fn a_reader_open_across_a_restore_into_its_directory_knows_every_series() {
    let r = Rig::new();
    let sink = backed_up_then_more(&r);
    let s = r.open(SRC).unwrap();
    settle_seed_files(&r, &s, SRC, 0);
    shut(s);
    let kept = reader(&r);
    assert!(kept.series(SeriesId(1)).is_ok());
    let d = kept.durable().unwrap().unwrap();
    assert!(d.seeded(), "the reader read its series from the files");
    drop(d);
    restore_over(&r, &sink, false, || {});
    let s = write_on(&r);
    r.clock.advance(TICK);
    for id in [1, 2] {
        let w = kept.window(SeriesId(id), Window::Absolute(range()), Aggregate::Count);
        assert!(w.is_ok(), "{w:?}");
    }
    same(&kept, &reader(&r));
    shut(s);
}

#[test]
fn a_reader_open_across_a_restore_into_its_directory_serves_no_set_aside_fact() {
    let r = Rig::new();
    let sink = backed_up_then_more(&r);
    let kept = reader(&r);
    let before = every_fact(&kept);
    let (mut live, l, t) = watch(&kept, Start::Now, 100);
    let mut held = BTreeMap::new();
    drain(&r, &mut live, &mut held);
    restore_over(&r, &sink, true, || {});
    let s = write_on(&r);
    assert!(
        !s.export_set_aside(Position::ORIGIN..=END)
            .unwrap()
            .is_empty(),
        "the restore set facts aside"
    );
    r.clock.advance(TICK);
    let new = reader(&r);
    let after = every_fact(&new);
    assert!(before.iter().any(|f| !after.contains(f)));
    same(&kept, &new);
    drain(&r, &mut live, &mut held);
    session_holds_what_a_new_reader_serves(&held, l, t, &new);
    assert_eq!(held[&t].resets, [Position::ORIGIN]);
    shut(s);
}

#[test]
fn a_catch_up_begun_before_a_restore_sends_no_set_aside_fact() {
    for begun in [0, 1, 2, 4] {
        let r = Rig::new();
        let sink = backed_up_then_more(&r);
        let kept = reader(&r);
        let (mut live, l, t) = watch(&kept, Start::Time(Timestamp(0)), 2);
        let mut held = BTreeMap::new();
        for _ in 0..begun {
            r.clock.advance(TICK);
            if let Some(b) = live.next(Duration::ZERO).unwrap() {
                apply(&mut held, &b);
            }
        }
        restore_over(&r, &sink, true, || {});
        let s = write_on(&r);
        drain(&r, &mut live, &mut held);
        let new = reader(&r);
        session_holds_what_a_new_reader_serves(&held, l, t, &new);
        assert!(held[&t].lagged.is_empty(), "begun {begun}");
        assert_eq!(held[&t].tail, every_fact(&new), "begun {begun}");
        shut(s);
    }
}

/// The new log reader gives cut ids again: a view of before that ends later releases none of the new one's cuts, and
/// a read under it keeps nothing for the calls of the restored store, whose manifest epochs start again.
#[test]
fn a_view_of_before_a_restore_neither_releases_a_cut_nor_keeps_a_read_after_it() {
    let r = Rig::new();
    let sink = backed_up_then_more(&r);
    let kept = reader(&r);
    let d = kept.durable().unwrap().unwrap();
    for _ in 0..8 {
        r.clock.advance(TICK);
        d.snapshot().unwrap();
    }
    let old = d.snapshot().unwrap();
    restore_over(&r, &sink, false, || {});
    let s = write_on(&r);
    let new = (0..20)
        .map(|_| {
            r.clock.advance(TICK);
            d.snapshot().unwrap()
        })
        .find(|v| v.cut().id == old.cut().id)
        .expect("the new log reader gives the id again");
    let live = || cut::check(d.lock().log.as_mut().unwrap(), new.cut());
    assert!(live().is_ok());
    let _ = d.compacted_latest(&old, 1);
    assert!(lock(&d.compacted_latest).is_none());
    drop(old);
    d.release_dropped();
    assert!(live().is_ok());
    d.compacted_latest(&new, 1).unwrap();
    assert!(lock(&d.compacted_latest).is_some());
    shut(s);
}

#[test]
fn losses_found_before_a_restore_are_not_told_of_the_restored_store() {
    let r = Rig::new();
    let sink = backed_up_then_more(&r);
    // With compaction off, so that the facts are read from the log and the damage in it is met.
    let mut config = r.config(SRC);
    config.chunk_job = false;
    let s = block_on(Store::open(config)).unwrap();
    for i in 8..12 {
        emit(&s, SeriesId(1), i, 100.0 + i as f64);
    }
    let target = s.writer().unwrap().log().as_ref().unwrap().stats().durable;
    r.clock.advance(Duration::from_secs(1));
    s.tick().unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(60);
    while !r.sealed_through(SRC, target) {
        assert!(std::time::Instant::now() < end, "never sealed");
        std::thread::sleep(Duration::from_millis(1));
    }
    shut(s);
    let newest = sealed(image(&r)).pop().unwrap();
    let at = newest.1.len() / 3;
    r.fs.poke(&newest.0, at, &[newest.1[at] ^ 0x5A]);
    let kept = reader(&r);
    let (mut live, _, t) = watch(&kept, Start::Now, 100);
    let mut held = BTreeMap::new();
    let _ = every_fact(&kept);
    assert!(!kept.losses().is_empty(), "the damage is found");
    drain(&r, &mut live, &mut held);
    let told = held[&t].gaps.len();
    restore_over(&r, &sink, false, || {});
    let s = write_on(&r);
    r.clock.advance(TICK);
    let new = reader(&r);
    assert_eq!(new.losses(), []);
    same(&kept, &new);
    drain(&r, &mut live, &mut held);
    assert_eq!(held[&t].gaps.len(), told, "{held:?}");
    shut(s);
}

type Hook = Box<dyn FnMut(usize) + Send>;

/// Runs its hook before each file is opened for reading, with how many were before.
struct Opens {
    inner: Arc<dyn Fs>,
    hook: Mutex<(usize, Hook)>,
}

impl std::fmt::Debug for Opens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opens")
    }
}

impl Fs for Opens {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        if mode == OpenMode::Read {
            let mut h = self.hook.lock().unwrap();
            let n = h.0;
            h.0 += 1;
            (h.1)(n);
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn file_len(&self, path: &Path) -> std::io::Result<u64> {
        self.inner.file_len(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.inner.space(path)
    }
}

/// The store is replaced by its restored one, but for the mark, before the `k`-th file a reader opens, and the
/// generation's mark is there from the `k + d`-th: whichever record and mark an open or an adoption met, the reader's
/// next answers are the restored store's.
#[test]
fn a_reader_opened_between_the_restore_record_and_its_first_mark_adopts_the_generation() {
    let r = Rig::new();
    let sink = backed_up_then_more(&r);
    let old = image(&r);
    restore_over(&r, &sink, true, || {});
    shut(write_on(&r));
    let restored = image(&r);
    let mark = Path::new(SRC).join("log").join("MARK");
    let new = reader(&r);
    let (want, facts) = (seen(&new), every_fact(&new));
    drop(new);
    for k in 0..24 {
        for d in [0, 1, 2, 5] {
            wipe(&r);
            for (p, b) in &old {
                put(&r, p, b);
            }
            let (fs, image, mark_at) = (r.fs.clone(), restored.clone(), mark.clone());
            let swap = move |n: usize| {
                let write = |p: &Path, b: &[u8]| {
                    let f = fs.open(p, OpenMode::CreateNew).unwrap();
                    f.write_at(b, 0).unwrap();
                };
                if n == k {
                    for p in fs.paths().iter().filter(|p| p.starts_with(SRC)) {
                        fs.remove_file(p).unwrap();
                    }
                    for (p, b) in image.iter().filter(|(p, _)| *p != mark_at) {
                        write(p, b);
                    }
                }
                if n == k + d {
                    let (p, b) = image.iter().find(|(p, _)| *p == mark_at).unwrap();
                    write(p, b);
                }
            };
            let mut env = r.env();
            env.fs = Arc::new(Opens {
                inner: Arc::new(r.fs.clone()),
                hook: Mutex::new((0, Box::new(swap))),
            });
            let open = || Reader::open(ReaderConfig::new(SRC).env(env.clone()));
            // An open that met the emptied log is refused, and the next one is of the restored store.
            let kept = (0..30).find_map(|_| open().ok()).expect("a reader");
            for _ in 0..30 {
                let _ = kept.refresh();
            }
            let got = every_fact(&kept);
            assert_eq!(got, facts, "k {k} d {d}");
            assert_eq!(seen(&kept), want, "k {k} d {d}");
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Emit(u32, i64),
    Define,
    Seal,
    Shutdown,
    Upload,
    /// Whether later segments are set aside, and whether the kept reader and its session are polled with the
    /// directory empty and once restored, before the store opens.
    Restore(bool, bool, bool),
    Poll,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        5 => (0..3u32, 0..12i64).prop_map(|(s, t)| Op::Emit(s, t)),
        1 => Just(Op::Define),
        2 => Just(Op::Seal),
        1 => Just(Op::Shutdown),
        1 => Just(Op::Upload),
        2 => Just(Op::Poll),
    ]
}

fn history() -> impl Strategy<Value = Vec<Op>> {
    let ops = || prop::collection::vec(op(), 0..7);
    let restore =
        (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(a, b, c)| Op::Restore(a, b, c));
    let leg = (ops(), any::<bool>(), ops(), restore).prop_map(|(mut a, up, b, r)| {
        if up {
            a.push(Op::Upload);
        }
        a.extend(b);
        a.push(r);
        a
    });
    (prop::collection::vec(leg, 1..=3), ops()).prop_map(|(legs, last)| {
        let mut all = legs.concat();
        all.extend(last);
        all
    })
}

fn run(ops: &[Op]) {
    let r = Rig::new();
    source(&r, 2, 2);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let mut s = Some(r.open(SRC).unwrap());
    let kept = reader(&r);
    let (mut live, l, t) = watch(&kept, Start::Now, 3);
    let mut held = BTreeMap::new();
    drain(&r, &mut live, &mut held);
    let (mut defined, mut value) = (2u32, 0.0);
    for o in ops {
        let store = s.as_ref().unwrap();
        match o {
            Op::Emit(k, at) => {
                value += 1.0;
                emit(store, SeriesId(1 + k % defined.min(3)), *at, value);
            }
            Op::Define if defined < SERIES => {
                defined += 1;
                block_on(store.define_series(gauge(&format!("site/n{defined}/power")))).unwrap();
            }
            Op::Define => {}
            // A generation nothing was written in holds nothing to seal.
            Op::Seal => {
                let writer = store.writer().unwrap();
                let written = writer.log().as_ref().unwrap().stats().durable.sequence > 0;
                if written {
                    r.seal(store, SRC);
                }
            }
            Op::Shutdown | Op::Upload => {
                shut(s.take().unwrap());
                if matches!(o, Op::Upload) {
                    r.upload(SRC, &sink);
                }
                s = Some(r.open(SRC).unwrap());
            }
            Op::Restore(aside, empty, unopened) => {
                shut(s.take().unwrap());
                let mut poll = [*empty, *unopened].into_iter();
                restore_over(&r, &sink, *aside, || {
                    if poll.next().unwrap() {
                        let _ = seen(&kept);
                        if let Ok(Some(b)) = live.next(Duration::ZERO) {
                            apply(&mut held, &b);
                        }
                    }
                });
                s = Some(r.open(SRC).unwrap());
                defined = (1..=SERIES)
                    .take_while(|i| s.as_ref().unwrap().reader().series(SeriesId(*i)).is_ok())
                    .count() as u32;
            }
            Op::Poll => {
                r.clock.advance(TICK);
                same(&kept, &reader(&r));
            }
        }
    }
    r.clock.advance(TICK);
    let new = reader(&r);
    same(&kept, &new);
    drain(&r, &mut live, &mut held);
    session_holds_what_a_new_reader_serves(&held, l, t, &new);
    shut(s.unwrap());
}

proptest! {
    // A case takes over a second.
    #![proptest_config(ProptestConfig::with_cases((ProptestConfig::default().cases / 8).clamp(16, 512)))]
    #[test]
    fn a_kept_reader_answers_as_a_new_one_over_restores_into_the_same_directory(ops in history()) {
        run(&ops);
    }
}
