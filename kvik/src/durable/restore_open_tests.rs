//! `Store::open` of a restored directory (restore-83 R2a): a real store, backed up by the upload driver into an
//! in-memory bucket, restored and opened.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kvik_backup::LocalStore;
use kvik_backup::envelope::ChunkedXChaCha;
use kvik_backup::fake::{DirectPort, MemSink, block_on};
use kvik_backup::keys::Keys;
use kvik_backup::upload::{BackupDriver, Step, UploadConfig, Uploader};
use kvik_files::appender::{Appender, Opened};
use kvik_log::fs::MemFs;
use kvik_log::store::read_descriptor;
use kvik_log::writer::share::Background as _;

#[path = "restore_carried_tests.rs"]
mod carried;

use super::*;
use crate::durable::compact::job::Shared;
use crate::env::{BootId, FixedBootId, ManualClock};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::time::Timestamp;
use crate::types::{Fact, Reading, SeriesId, Value};
use crate::{LogConfig, Store, StoreConfig, View};

const KEY: [u8; 32] = [7; 32];
pub(crate) const SRC: &str = "source";
const DST: &str = "restored";

/// Settles `s`, again on `Failed`.
pub(crate) fn settle(s: &Store) {
    crate::settle_retry::settle_retrying(|| s.settle());
}

pub(crate) struct Rig {
    pub fs: MemFs,
    pub clock: ManualClock,
    /// Environments made: each draws ids of its own, as no two processes share one.
    pub envs: Arc<std::sync::atomic::AtomicU64>,
    pub boot: FixedBootId,
}

impl Rig {
    pub fn new() -> Self {
        Rig {
            fs: MemFs::new(),
            clock: ManualClock::new(Timestamp(1_767_225_600_000_000_000)),
            envs: Default::default(),
            boot: FixedBootId::new(Some([1; 16])),
        }
    }

    /// These files at this moment, on a machine of their own.
    pub fn copy(&self) -> Rig {
        self.with(&self.fs)
    }

    /// [`Rig::copy`] with the files of `fs`.
    pub fn with(&self, fs: &MemFs) -> Rig {
        Rig {
            fs: fs.snapshot(),
            clock: self.clock.clone(),
            envs: self.envs.clone(),
            boot: FixedBootId::new(self.boot.current()),
        }
    }

    pub fn env(&self) -> Env {
        let mut env = Env::test(self.clock.clone());
        env.fs = Arc::new(self.fs.clone());
        env.boot = Arc::new(self.boot.clone());
        env.background_timers = false;
        let made = self.envs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        env.entropy = Arc::new(crate::env::FixedEntropy::new((made << 24) + 1));
        env
    }

    pub fn config(&self, dir: &str) -> StoreConfig {
        let log = LogConfig {
            segment_size: 16 << 20,
            seal_interval: Duration::from_millis(20),
            ..LogConfig::default()
        };
        let mut c = StoreConfig::new(dir, "Etc/UTC")
            .create_if_missing(true)
            .log(log)
            .env(self.env());
        c.chunk_job = true;
        c
    }

    pub fn open(&self, dir: &str) -> Result<Store, OpenError> {
        block_on(Store::open(self.config(dir)))
    }

    /// Seals the open segment if it holds a batch, then waits until every position committed at the call lies in a
    /// listed sealed segment. A count of sealed segments is no target (Q-9010): the timer may have sealed the last
    /// batch already, leaving nothing to seal, and an earlier segment's seal may land after the count is taken.
    pub fn seal(&self, s: &Store, dir: &str) {
        let target = s.writer().unwrap().log().as_ref().unwrap().stats().durable;
        self.clock.advance(Duration::from_secs(1));
        s.tick().unwrap();
        self.listed(s, dir, target);
    }

    /// Waits until every position up to `target` lies in a listed sealed segment.
    pub fn listed(&self, s: &Store, dir: &str, target: kvik_log::writer::Position) {
        let fs: Arc<dyn Fs> = Arc::new(self.fs.clone());
        let dir = Path::new(dir);
        let id = read_descriptor(&*fs, dir).unwrap().store_id;
        let sealed = || {
            crate::durable::manifest::listing::sealed_in_log(&*fs, dir, id)
                .unwrap()
                .kept
        };
        let listed = || {
            let b = fs
                .open(
                    &dir.join(kvik_log::store::MANIFEST),
                    kvik_log::fs::OpenMode::Read,
                )
                .and_then(|f| kvik_log::fs::read_whole(&*f, kvik_log::fs::NO_LIMIT))
                .unwrap();
            let m = kvik_log::manifest::read_manifest(&b, &id).unwrap();
            kvik_log::manifest::listed_segments(&b, &m)
        };
        // The seal and its description land off the caller's thread; settle lists only what has arrived.
        for _ in 0..5000 {
            settle(s);
            // A settle lists nothing with compaction off. The job's own turns wait out its share of the time, 6 s if a
            // test moved the log's clock on during a step.
            if let Some(job) = &s.writer().unwrap().job_task {
                Shared(job.clone()).step();
            }
            // Listed in order, so the newest that is listed tells for those below it.
            if covers(&*fs, dir, id, &(&sealed() & &listed()), target) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the positions committed at the call were never sealed and listed");
    }

    /// Whether every position up to `target` lies in a sealed segment, listed or not.
    pub fn sealed_through(&self, dir: &str, target: kvik_log::writer::Position) -> bool {
        let dir = Path::new(dir);
        let id = read_descriptor(&self.fs, dir).unwrap().store_id;
        let sealed = crate::durable::manifest::listing::sealed_in_log(&self.fs, dir, id).unwrap();
        covers(&self.fs, dir, id, &sealed.kept, target)
    }

    /// Uploads every sealed segment and record of the closed store in `dir` to `sink`, as a backup would.
    pub fn upload(&self, dir: &str, sink: &Arc<MemSink>) {
        let fs: Arc<dyn Fs> = Arc::new(self.fs.clone());
        let id = read_descriptor(&*fs, Path::new(dir)).unwrap().store_id;
        let wall = self.clock.wall().0;
        let Opened::Ready(app) = Appender::open(&*fs, Path::new(dir), id, 0).unwrap() else {
            panic!("the source manifest does not open");
        };
        let local = LocalStore {
            fs,
            dir: dir.into(),
        };
        let mut d = Uploader::new(
            sink.clone(),
            ChunkedXChaCha::new(KEY, id),
            Keys::new(id),
            local.clone(),
            DirectPort::new(*app, local, id, wall),
            UploadConfig {
                max_object: 1 << 30,
                retry_first: Duration::from_secs(1),
                retry_max: Duration::from_secs(60),
            },
        );
        static ATTACH_NONCE: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0xa77a_c400_0000_0000);
        block_on(d.probe(&mut || ATTACH_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
            .unwrap();
        for _ in 0..10_000 {
            match block_on(d.step(Duration::from_secs(1))) {
                Step::Progress => {}
                Step::Idle => return,
                s => panic!("{s:?}"),
            }
        }
        panic!("the upload does not end");
    }

    pub fn restore(&self, dir: &str, sink: Arc<MemSink>) -> Result<Position, BackupError> {
        self.restore_report(dir, sink, RestoreMode::Full)
            .map(|r| r.restored_end)
    }

    pub fn restore_report(
        &self,
        dir: &str,
        sink: Arc<MemSink>,
        mode: RestoreMode,
    ) -> Result<RestoreReport, BackupError> {
        block_on(restore(
            dir.into(),
            sink,
            &Encryption::Key(KEY),
            &mode.into(),
            &self.env(),
            &ThreadPause,
        ))
    }
}

/// Whether the newest of the `sealed` segments of the generation of `target`, in the store in `dir`, ends at or above
/// `target`.
fn covers(
    fs: &dyn Fs,
    dir: &Path,
    store_id: [u8; 16],
    sealed: &std::collections::BTreeSet<(u32, u64)>,
    target: kvik_log::writer::Position,
) -> bool {
    let newest = sealed.iter().filter(|(g, _)| *g == target.generation).max();
    newest.is_some_and(|&(generation, file_id)| {
        let seg = kvik_log::batch::SegmentIdentity {
            store_id,
            file_id,
            generation,
        };
        kvik_log::writer::describe_sealed(fs, &dir.join(kvik_log::store::LOG_DIR), &seg)
            .is_ok_and(|f| f.sequences.is_some_and(|(_, last)| last >= target.sequence))
    })
}

pub(crate) fn gauge(name: &str) -> SeriesSpec {
    SeriesSpec::new(
        name,
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
}

pub(crate) fn emit(s: &Store, id: SeriesId, secs: i64, v: f64) {
    let t = Timestamp(1_767_225_600_000_000_000 + secs * 1_000_000_000);
    block_on(s.emit(&[Reading::new(id, t, Value::F64(v))])).unwrap();
}

pub(crate) fn history(s: &Store, id: SeriesId) -> Vec<Fact> {
    let lo = Timestamp(0);
    let hi = Timestamp(i64::MAX / 2);
    s.reader()
        .facts(id, lo..hi, View::History)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

pub(crate) fn shut(s: Store) {
    block_on(s.shutdown()).unwrap();
    drop(s);
}

/// A source store with two series, `n` facts each, sealed after every `per` facts; closed.
pub(crate) fn source(r: &Rig, n: i64, per: i64) -> (SeriesId, SeriesId) {
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let b = block_on(s.define_series(gauge("site/b/power"))).unwrap();
    for i in 0..n {
        emit(&s, a, i, i as f64);
        emit(&s, b, i, -(i as f64));
        if (i + 1) % per == 0 {
            r.seal(&s, SRC);
        }
    }
    shut(s);
    (a, b)
}

#[test]
fn a_restored_store_opens_in_its_generation_and_serves_the_restored_log() {
    let r = Rig::new();
    let (a, b) = source(&r, 12, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let end = r.restore(DST, sink).unwrap();
    let src = r.open(SRC).unwrap();
    let dst = r.open(DST).unwrap();
    for id in [a, b] {
        let want: Vec<Fact> = history(&src, id)
            .into_iter()
            .filter(|f| f.position <= end)
            .collect();
        assert!(!want.is_empty());
        assert_eq!(history(&dst, id), want);
    }
    let st = dst.stats().restore;
    let st = st.report.unwrap();
    assert!(st.generation >= 1 && !st.drill, "{st:?}");
    assert_eq!(st.restored_end, end);
    let id = block_on(dst.define_series(gauge("site/c/power"))).unwrap();
    emit(&dst, id, 100, 1.0);
    let f = history(&dst, id);
    assert_eq!(f[0].position.generation, st.generation, "{f:?}");
}

#[test]
fn open_refuses_a_restored_directory_without_its_first_mark() {
    let r = Rig::new();
    source(&r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    r.fs.remove_file(
        &Path::new(DST)
            .join(kvik_log::store::LOG_DIR)
            .join(kvik_log::store::MARK),
    )
    .unwrap();
    assert!(matches!(
        r.open(DST),
        Err(OpenError::RestoreUnfinished { files_left: 0 })
    ));
}

/// restore-83 A.5 under I-4: a restore of a restored store serves both generations' facts, opens in a later
/// generation and keeps the first restore's end among its own.
#[test]
fn a_restore_of_a_restored_store_keeps_carried_ends_and_set_aside() {
    const THIRD: &str = "third";
    let r = Rig::new();
    let (a, _) = source(&r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let first = r.restore(DST, sink.clone()).unwrap();
    let dst = r.open(DST).unwrap();
    let c = block_on(dst.define_series(gauge("site/c/power"))).unwrap();
    for i in 0..4 {
        emit(&dst, c, 100 + i, i as f64);
    }
    r.seal(&dst, DST);
    let (want_a, want_c) = (history(&dst, a), history(&dst, c));
    let g1 = dst.stats().restore.report.unwrap().generation;
    shut(dst);
    // The restored store backs up to the sink its generation was claimed in.
    r.upload(DST, &sink);
    let second = r.restore(THIRD, sink).unwrap();
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let ends: Vec<_> = super::state(&fs, Path::new(THIRD))
        .unwrap()
        .unwrap()
        .start
        .set_aside
        .ends()
        .iter()
        .map(|e| (e.generation, e.end))
        .collect();
    let third = r.open(THIRD).unwrap();
    let st = third.stats().restore.report.unwrap();
    assert!(st.generation > g1, "{st:?}");
    assert_eq!(st.restored_end, second);
    assert!(
        ends.contains(&(g1, (first.generation, first.sequence))),
        "{ends:?}"
    );
    assert!(
        ends.contains(&(st.generation, (second.generation, second.sequence))),
        "{ends:?}"
    );
    assert_eq!(history(&third, a), want_a);
    let got_c: Vec<Fact> = history(&third, c);
    assert_eq!(
        got_c,
        want_c
            .into_iter()
            .filter(|f| f.position <= second)
            .collect::<Vec<_>>()
    );
    assert!(!got_c.is_empty());
}

/// Settles `s` until a series directory and a registry file of generation `g` through at least the durable position
/// exist: what a new reader seeds from instead of the kept log.
pub(crate) fn settle_seed_files(r: &Rig, s: &Store, dir: &str, g: u32) {
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let path = Path::new(dir);
    let id = read_descriptor(&*fs, path).unwrap().store_id;
    let target = s.writer().unwrap().log().as_ref().unwrap().stats().durable;
    for _ in 0..5000 {
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        let d = kvik_log::directory::read_latest(
            &*fs,
            path,
            kvik_log::directory::Family::Series,
            |b| kvik_log::directory::series::SeriesDirectory::decode(b, &id),
        )
        .ok()
        .flatten()
        .filter(|(f, d)| f.generation == g && d.through >= target);
        let reg = kvik_log::registry::read_latest(&*fs, path, &id)
            .ok()
            .flatten();
        if let (Some((_, d)), Some((_, f))) = (d, reg)
            && f.generation == g
            && f.through >= d.through.sequence
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let d =
        kvik_log::directory::read_latest(&*fs, path, kvik_log::directory::Family::Series, |b| {
            kvik_log::directory::series::SeriesDirectory::decode(b, &id)
        })
        .ok()
        .flatten()
        .map(|(f, d)| (f.generation, d.through));
    let reg = kvik_log::registry::read_latest(&*fs, path, &id)
        .ok()
        .flatten()
        .map(|(_, f)| (f.generation, f.through));
    panic!("no seed files of generation {g} at {target:?}: {d:?} {reg:?}");
}

/// A restored store in `DST` whose generation's own series directory and registry file are written, reopened: the
/// facts of the restored series `a` the source held up to the restore's end, `a`, the restored store and its generation.
fn restored_with_seed_files(r: &Rig) -> (Vec<Fact>, SeriesId, Store, u32) {
    let (a, _) = source(r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let end = r.restore(DST, sink).unwrap();
    let src = r.open(SRC).unwrap();
    let want: Vec<Fact> = history(&src, a)
        .into_iter()
        .filter(|f| f.position <= end)
        .collect();
    shut(src);
    assert!(!want.is_empty());
    let dst = r.open(DST).unwrap();
    let g = dst.stats().restore.report.unwrap().generation;
    let c = block_on(dst.define_series(gauge("site/c/power"))).unwrap();
    for i in 0..4 {
        emit(&dst, c, 100 + i, i as f64);
    }
    r.seal(&dst, DST);
    shut(dst);
    // A start writes its first series directory through what it found sealed, here the generation's own entries.
    let dst = r.open(DST).unwrap();
    settle_seed_files(r, &dst, DST, g);
    (want, a, dst, g)
}

/// Q-9020: a reader seeded from a restored generation's series directory and registry file still knows the series
/// the generations before it defined, whose entries lie below the seed.
#[test]
fn a_reader_seeded_in_a_restored_generation_knows_the_series_restored_below_the_seed() {
    let r = Rig::new();
    let (want, a, dst, _) = restored_with_seed_files(&r);
    let hour = Duration::from_secs(3_600);
    let reader = Arc::new(
        crate::durable::reader::DurableReader::open(Path::new(DST), &r.env(), hour, hour).unwrap(),
    );
    let got: Vec<Fact> = crate::durable::reader::facts::facts(
        reader,
        a,
        (Timestamp(0)..Timestamp(i64::MAX / 2)).into(),
        View::History,
    )
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap();
    assert_eq!(got, want);
    shut(dst);
}

/// Q-9020: a start seeded from a restored generation's series directory and registry file still knows the series
/// the generations before it defined.
#[test]
fn a_seeded_start_in_a_restored_generation_knows_the_series_restored_below_the_seed() {
    let r = Rig::new();
    let (want, a, dst, g) = restored_with_seed_files(&r);
    shut(dst);
    let dst = r.open(DST).unwrap();
    assert_eq!(dst.stats().restore.report.unwrap().generation, g);
    assert_eq!(history(&dst, a), want);
    emit(&dst, a, 1_000, 1.0);
    assert_eq!(history(&dst, a).len(), want.len() + 1);
    shut(dst);
}

#[test]
fn a_full_restores_generation_starts_above_every_segment_its_catalogue_lists() {
    let r = Rig::new();
    source(&r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let dir = Path::new(DST);
    let id = read_descriptor(&*fs, dir).unwrap().store_id;
    let b = fs
        .open(
            &dir.join(kvik_log::store::MANIFEST),
            kvik_log::fs::OpenMode::Read,
        )
        .and_then(|f| kvik_log::fs::read_whole(&*f, kvik_log::fs::NO_LIMIT))
        .unwrap();
    let m = kvik_log::manifest::read_manifest(&b, &id).unwrap();
    let top = kvik_log::manifest::listed_segments(&b, &m)
        .iter()
        .map(|&(_, f)| f)
        .max()
        .unwrap();
    let st = super::state(&fs, dir).unwrap().unwrap();
    assert_eq!(st.start.first_file_id, top + 1);
}

/// I-4 against the model: the restored store serves the facts the model's `restore_from` serves for the same log.
#[test]
fn a_restored_store_serves_what_the_model_restores() {
    use kvik_model::engine::{Config, Model};
    use kvik_model::registry::SeriesOptions;
    const S: i64 = 1_000_000_000;
    const T0: i64 = 1_767_225_600 * S;
    let r = Rig::new();
    let (a, _) = source(&r, 8, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    let dst = r.open(DST).unwrap();
    let got: Vec<(i64, f64)> = history(&dst, a)
        .iter()
        .map(|f| match f.value {
            Value::F64(v) => (f.t.0, v),
            ref other => panic!("{other:?}"),
        })
        .collect();

    let mut m = Model::new(Config::default(), vec![], T0 + 3600 * S);
    let opts = || SeriesOptions::expected(S);
    let ma = m
        .define_with(
            "site/a/power",
            kvik_model::types::Kind::Gauge,
            kvik_model::types::ValueType::Number,
            "W",
            10 * S,
            opts(),
        )
        .unwrap();
    let mb = m
        .define_with(
            "site/b/power",
            kvik_model::types::Kind::Gauge,
            kvik_model::types::ValueType::Number,
            "W",
            10 * S,
            opts(),
        )
        .unwrap();
    for i in 0..8 {
        m.ingest(vec![kvik_model::types::Reading::num(
            ma,
            T0 + i * S,
            i as f64,
        )])
        .unwrap();
        m.ingest(vec![kvik_model::types::Reading::num(
            mb,
            T0 + i * S,
            -(i as f64),
        )])
        .unwrap();
        if (i + 1) % 4 == 0 {
            m.seal_active();
        }
    }
    m.upload();
    let wall = m.wall;
    let restored =
        Model::restore_from(m.config.clone(), vec![], &mut m.disk.bucket, wall, false).unwrap();
    let want: Vec<(i64, f64)> = restored
        .facts()
        .unwrap()
        .iter()
        .filter(|f| f.series == ma)
        .map(|f| match f.value {
            kvik_model::types::Value::Num(v) => (f.t, v),
            ref other => panic!("{other:?}"),
        })
        .collect();
    assert!(!want.is_empty());
    assert_eq!(got, want);
}

/// restore-83 I-6 at store level: a file-scoped loss the source recorded and acknowledged comes back with its
/// identity, range, file and acknowledged state.
#[test]
fn a_restored_store_keeps_each_carried_file_scoped_loss() {
    let r = Rig::new();
    let (a, _) = source(&r, 8, 4);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let id = read_descriptor(&*fs, Path::new(SRC)).unwrap().store_id;
    let (g, file_id) = *crate::durable::manifest::listing::sealed_in_log(&*fs, Path::new(SRC), id)
        .unwrap()
        .kept
        .first()
        .unwrap();
    let s = r.open(SRC).unwrap();
    let facts: Vec<Position> = history(&s, a)
        .iter()
        .map(|f| f.position)
        .filter(|p| p.generation == g)
        .take(2)
        .collect();
    shut(s);
    let (first, last) = (facts[0], facts[1]);
    let lost = |identity: Position, first: Position, last: Position| {
        kvik_files::record::Body::LostRange(kvik_log::manifest::LostRange {
            identity: (identity.generation, identity.sequence),
            first: (first.generation, first.sequence),
            last: (last.generation, last.sequence),
            file_id,
            offset: 0,
            length: 0,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: Some(1),
        })
    };
    {
        let Opened::Ready(mut app) = Appender::open(&*fs, Path::new(SRC), id, 0).unwrap() else {
            panic!("the source manifest does not open");
        };
        app.append(lost(first, first, first), 13).unwrap();
        app.append(lost(last, last, last), 13).unwrap();
    }
    // Manual: a record written at wall 13 is long past its wait, and the engine would close it.
    let manual = crate::config::RepairConfig::default()
        .acknowledge(crate::config::RepairAcknowledge::Manual);
    let s = block_on(Store::open(r.config(SRC).repair(manual))).unwrap();
    block_on(s.acknowledge_losses(&[first])).unwrap();
    let key = |l: &crate::LossReport| (l.identity, l.first, l.last, l.file_id, l.acknowledged);
    let mut want: Vec<_> = s.losses().iter().filter(|l| l.recorded).map(key).collect();
    want.sort();
    shut(s);
    assert_eq!(
        want,
        vec![
            (first, Some(first), Some(first), Some(file_id), true),
            (last, Some(last), Some(last), Some(file_id), false)
        ]
    );
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    let dst = r.open(DST).unwrap();
    let mut got: Vec<_> = dst
        .losses()
        .iter()
        .filter(|l| l.recorded)
        .map(key)
        .collect();
    got.sort();
    assert_eq!(got, want);
    // I-18: a restored store has a backup, so its copy may still come and the wait does not close the loss.
    r.clock.advance(Duration::from_secs(2 * 24 * 3600));
    dst.tick().unwrap();
    let open: Vec<_> = dst
        .losses()
        .iter()
        .filter(|l| l.identity == last)
        .map(key)
        .collect();
    assert_eq!(
        open,
        vec![(last, Some(last), Some(last), Some(file_id), false)]
    );
}

/// At least `n` deliveries of `c`, settling `s` between tries; background timers are off.
fn drain(r: &Rig, s: &Store, c: &mut crate::Consumer, n: usize) -> Vec<crate::consume::Delivery> {
    let mut got = Vec::new();
    for _ in 0..5000 {
        r.clock.advance(Duration::from_millis(10));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        while let Some(d) = c.try_next().unwrap() {
            got.push(d);
        }
        if got.len() >= n {
            return got;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("{} deliveries of {n}: {got:?}", got.len());
}

/// restore-83 consumer events: a consumer dormant across a full restore is told of the new generation, then
/// resynced for it.
#[test]
fn a_dormant_consumer_in_a_restored_store_gets_generation_changed_then_a_resync() {
    use crate::consume::{DeliveryKind, ResyncCause, Select, Start};
    let r = Rig::new();
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let mut c = block_on(s.consumer("watch", Start::Now, Select::None)).unwrap();
    while c.try_next().unwrap().is_some() {}
    block_on(c.route(crate::Funnel::facts(Select::Ids(vec![a])))).unwrap();
    emit(&s, a, 0, 1.0);
    let d = drain(&r, &s, &mut c, 1).remove(0);
    block_on(c.confirm(d.id)).unwrap();
    drop(c);
    r.seal(&s, SRC);
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    let dst = r.open(DST).unwrap();
    let to = dst.stats().restore.report.unwrap().generation;
    let mut c = block_on(dst.consumer("watch", Start::Now, Select::None)).unwrap();
    let mut got = drain(&r, &dst, &mut c, 2);
    let first = got.remove(0);
    assert!(
        matches!(first.kind, DeliveryKind::GenerationChanged { from: 0, to: t } if t == to),
        "{first:?}"
    );
    let second = got.remove(0);
    assert!(
        matches!(&second.kind, DeliveryKind::Resync(p) if p.cause == ResyncCause::GenerationChanged),
        "{second:?}"
    );
}

/// A restored store whose log also holds the source's segments past the restored end (format A.14 field 9): the
/// rig, series `a`, the restored end and the positions past it.
fn restored_with_set_aside() -> (Rig, SeriesId, Position, Vec<Position>) {
    set_aside_in(RestoreMode::Full)
}

/// A restore of `mode` into `DST`, then the source's later sealed segments copied beside it: set aside.
fn set_aside_in(mode: RestoreMode) -> (Rig, SeriesId, Position, Vec<Position>) {
    set_aside_of(mode, 4)
}

/// [`set_aside_in`] over a source of `n` facts a series, four to a segment.
fn set_aside_of(mode: RestoreMode, n: i64) -> (Rig, SeriesId, Position, Vec<Position>) {
    use kvik_log::fs::OpenMode;
    let r = Rig::new();
    let (a, _) = source(&r, n, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let end = block_on(restore(
        DST.into(),
        sink,
        &Encryption::Key(KEY),
        &mode.into(),
        &r.env(),
        &ThreadPause,
    ))
    .unwrap()
    .restored_end;
    let s = r.open(SRC).unwrap();
    for i in n..n + 4 {
        emit(&s, a, i, i as f64);
    }
    r.seal(&s, SRC);
    let past: Vec<Position> = history(&s, a)
        .iter()
        .map(|f| f.position)
        .filter(|p| *p > end)
        .collect();
    shut(s);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    for p in r.fs.paths() {
        let Ok(name) = p.strip_prefix(Path::new(SRC).join("log")) else {
            continue;
        };
        let to = Path::new(DST).join("log").join(name);
        if p.extension().is_some_and(|e| e == "kvl") && !r.fs.paths().contains(&to) {
            let b = kvik_log::fs::read_whole(
                &*fs.open(&p, OpenMode::Read).unwrap(),
                kvik_log::fs::NO_LIMIT,
            )
            .unwrap();
            let f = fs.open(&to, OpenMode::CreateNew).unwrap();
            f.write_at(&b, 0).unwrap();
            f.sync_all().unwrap();
        }
    }
    (r, a, end, past)
}

fn set_aside_reports(s: &Store) -> Vec<crate::health::SetAsideReport> {
    match s.health() {
        crate::health::Health::Degraded { reasons } => reasons
            .into_iter()
            .filter_map(|r| match r {
                crate::health::Reason::SetAside(x) => Some(x),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn the_start_of_a_restored_store_counts_no_set_aside_fact() {
    let (r, a, end, _) = restored_with_set_aside();
    let dst = r.open(DST).unwrap();
    let kept = history(&dst, a)
        .iter()
        .filter(|f| f.position <= end)
        .count() as u64;
    assert_eq!(dst.series_stats(a).unwrap().recorded, kept);
}

#[test]
fn reads_of_a_restored_store_serve_no_set_aside_fact_before_or_after_a_reopen() {
    let (r, a, end, past) = restored_with_set_aside();
    assert!(!past.is_empty());
    for _ in 0..2 {
        let dst = r.open(DST).unwrap();
        crate::durable::reasons::tests::agree(dst.writer().unwrap());
        assert!(!set_aside_reports(&dst).is_empty() && !dst.health().needs_attention());
        let served: Vec<Position> = history(&dst, a).iter().map(|f| f.position).collect();
        assert!(!served.is_empty());
        assert!(served.iter().all(|p| *p <= end), "{served:?}");
        shut(dst);
    }
}

#[test]
fn health_of_a_restored_store_reports_its_set_aside_positions_once() {
    let (r, _, _, past) = restored_with_set_aside();
    let dst = r.open(DST).unwrap();
    let reports = set_aside_reports(&dst);
    assert_eq!(reports.len(), 1, "{reports:?}");
    let x = &reports[0];
    assert_eq!((x.first, x.last), (past[0], *past.last().unwrap()));
    assert_eq!(x.facts, past.len() as u64);
    assert!(x.commit_time_first <= x.commit_time_last && x.commit_time_first > Timestamp(0));
}

#[test]
fn the_set_aside_scan_finds_the_same_facts_one_item_at_a_time() {
    let (r, _, _, past) = restored_with_set_aside();
    shut(r.open(DST).unwrap());
    let env = r.env();
    let aside = super::state(&env.fs, Path::new(DST))
        .unwrap()
        .unwrap()
        .start
        .set_aside;
    let at = |part| -> Vec<Position> {
        crate::durable::set_aside::scan(Path::new(DST), &env, &aside, part)
            .unwrap()
            .iter()
            .map(|a| a.fact.position)
            .collect()
    };
    let whole = at(crate::durable::start::PART);
    assert!(past.iter().all(|p| whole.contains(p)), "{whole:?}");
    assert_eq!(at(1), whole);
}

/// restore-83 set-aside export: a segment of the source generation past the restored end, installed in the restored
/// store's log (as a restore that fetched it would), is exported with its series names; facts at or below the end
/// are not.
#[test]
fn export_set_aside_returns_the_facts_past_the_restored_end() {
    let (r, _, end, past) = restored_with_set_aside();
    let dst = r.open(DST).unwrap();
    let all = Position {
        generation: 0,
        sequence: 0,
    }..=Position {
        generation: u32::MAX,
        sequence: u64::MAX,
    };
    let got = dst.export_set_aside(all).unwrap();
    assert!(!past.is_empty());
    assert_eq!(
        got.iter()
            .filter(|(n, _)| n == "site/a/power")
            .map(|(_, f)| f.position)
            .collect::<Vec<_>>(),
        past,
        "{got:?}"
    );
    assert!(got.iter().all(|(_, f)| f.position > end), "{got:?}");
    assert_eq!(dst.export_set_aside(past[0]..=past[0]).unwrap().len(), 1);
    assert!(dst.export_set_aside(end..=end).unwrap().is_empty());
}

#[test]
fn a_restored_log_read_one_item_at_a_time_reads_what_a_whole_read_does() {
    let r = Rig::new();
    let _ = source(&r, 4, 4);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    shut(r.open(DST).unwrap());
    let env = r.env();
    // Holds every position of generation 0, so the scan returns each restored fact.
    let all = kvik_log::setaside::SetAside::new(vec![kvik_log::setaside::RestoredEnd {
        generation: 1,
        end: (0, 0),
    }]);
    let at = |part| {
        crate::durable::set_aside::scan(Path::new(DST), &env, &all, part)
            .unwrap()
            .len()
    };
    let whole = at(crate::durable::start::PART);
    assert!(whole > 2);
    assert_eq!((at(1), at(2)), (whole, whole));
}

/// Two carried ends: the earlier restore's past the later one's (a restore of a restored store that backed up
/// nothing of its own generation). A position both hold is reported under the earlier restore.
#[test]
fn a_position_two_restores_set_aside_is_reported_under_the_earlier_restore() {
    let (r, a, end, past) = restored_with_set_aside();
    let dst = r.open(DST).unwrap();
    let kept: Vec<Position> = history(&dst, a).iter().map(|f| f.position).collect();
    shut(dst);
    let env = r.env();
    let aside = super::state(&env.fs, Path::new(DST))
        .unwrap()
        .unwrap()
        .start
        .set_aside;
    let first = aside.ends()[0].clone();
    let lower = kept[kept.len() - 2];
    let later = kvik_log::setaside::RestoredEnd {
        generation: first.generation + 1,
        end: (lower.generation, lower.sequence),
    };
    let both = kvik_log::setaside::SetAside::new(vec![first, later]);
    let reports = crate::durable::set_aside::reports(Path::new(DST), &env, &both).unwrap();
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(
        reports[0].first > lower && reports[0].last <= end,
        "{reports:?}"
    );
    assert_eq!(
        (reports[1].first, reports[1].last),
        (past[0], *past.last().unwrap())
    );
}

#[path = "restore_mark_tests.rs"]
mod mark_tests;

#[path = "restore_compact_tests.rs"]
mod compact_tests;

#[path = "restore_loss_tests.rs"]
mod loss_tests;

#[path = "restore_damage_tests.rs"]
mod damage_tests;

#[path = "restore_parts_tests.rs"]
mod parts_tests;

#[path = "restore_full_size_tests.rs"]
mod full_size_tests;

#[path = "restore_drill_tests.rs"]
mod drill_tests;

#[path = "restore_again_tests.rs"]
mod again_tests;

#[path = "restore_report_tests.rs"]
mod report_tests;
