//! A start that wrote a recovery entry leaves the series directory under the mark's new reset stamp (`format.md` A.18
//! Cadence, Q-12707), so a new reader is seeded from it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use kvik_log::directory::Family;
use kvik_log::directory::series::SeriesDirectory;
use kvik_log::fs::{DirEntry, FaultOp, FileIdentity, Fs, FsFile, MemFs, OpenMode, Space};

use super::world::*;
use crate::durable::torn_tail_tests::killed_in_log_write;
use crate::health::{Health, LossCause};
use crate::time::{TimeRange, Timestamp};
use crate::types::{Position, Reading, SeriesId, Value};
use crate::{Reader, ReaderConfig};

/// Counts the bytes read of the files in `log/`.
#[derive(Debug)]
struct LogReads(MemFs, Arc<AtomicU64>);

#[derive(Debug)]
struct LogFile(Box<dyn FsFile>, Option<Arc<AtomicU64>>);

impl FsFile for LogFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        let n = self.0.read_at(buf, offset)?;
        if let Some(c) = &self.1 {
            c.fetch_add(n as u64, Ordering::SeqCst);
        }
        Ok(n)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        self.0.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        self.0.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        self.0.try_lock_exclusive()
    }
    fn identity(&self) -> std::io::Result<Option<FileIdentity>> {
        self.0.identity()
    }
    fn linked(&self) -> std::io::Result<bool> {
        self.0.linked()
    }
}

impl Fs for LogReads {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        let log = path.extension().is_some_and(|e| e == "kvl" || e == "open");
        let count = log.then(|| self.1.clone());
        Ok(Box::new(LogFile(self.0.open(path, mode)?, count)))
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.0.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.0.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.0.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.0.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.0.space(path)
    }
}

/// What a new reader in another process gives, and the bytes of the log its first refresh read.
fn new_reader(w: &World, fs: &MemFs) -> (String, u64) {
    let read = Arc::new(AtomicU64::new(0));
    let mut env = w.env.clone();
    env.fs = Arc::new(LogReads(fs.clone(), read.clone()));
    let r = Reader::open(ReaderConfig::new(&w.dir).env(env)).unwrap();
    // Counted from the state alone, with no lookup of a fact in the log.
    r.refresh().unwrap();
    let n = read.load(Ordering::SeqCst);
    let live: Vec<_> = (1..=SERIES).map(|id| r.live(SeriesId(id))).collect();
    let recent = TimeRange {
        from: Timestamp(T0 - 10 * S),
        to: Timestamp(i64::MAX),
    };
    let facts: Vec<_> = r
        .facts(SeriesId(1), recent, crate::read::View::History)
        .unwrap()
        .map(|f| f.map(|f| (f.position, f.t)))
        .collect();
    (format!("{live:?} {facts:?}"), n)
}

fn series_files(w: &World) -> Vec<(PathBuf, SeriesDirectory)> {
    let store_id = kvik_log::store::read_descriptor(&w.fs, &w.dir)
        .unwrap()
        .store_id;
    kvik_log::directory::generations(&w.fs, &w.dir, Family::Series)
        .into_iter()
        .filter_map(|(_, p)| {
            let d = SeriesDirectory::decode(&w.fs.read(&p)?, &store_id).ok()?;
            Some((p, d.1))
        })
        .collect()
}

/// The series directories under the mark's reset stamp.
fn under_the_mark(w: &World) -> Vec<PathBuf> {
    let log = reader(&w.env, &w.dir);
    let stamp = log.state().stamp;
    let _ = log.close();
    series_files(w)
        .into_iter()
        .filter(|(_, d)| d.stamp.unwrap_or_default() == stamp)
        .map(|(p, _)| p)
        .collect()
}

/// A store of two sealed segments with a series directory at its head, then killed inside the write of a later batch.
fn torn() -> World {
    let mut w = World::new();
    let n = 40_000;
    let readings: Vec<Reading> = (0..n)
        .map(|k| Reading::new(SeriesId(1), Timestamp(T0 - n * S + k * S), Value::F64(1.0)))
        .collect();
    for (chunk, at) in readings.chunks(20_000).zip(-3..) {
        block_on(w.store().emit(chunk)).unwrap();
        w.step(&Step::Seal);
        w.step(&Step::Emit(vec![(3, at, 1, 0, false)], false));
    }
    // The batch at `through` is read again: here not one of a large sealed segment.
    w.step(&Step::Emit(vec![(3, 0, 1, 0, false)], false));
    w.shut();
    write_directory(&w.env, &w.dir, usize::MAX);
    w.reopen();
    tear(&mut w, 1);
    w
}

fn tear(w: &mut World, j: i64) {
    let emit = |j: i64| {
        let r = Reading::new(SeriesId(1), Timestamp(T0 + j * S), Value::F64(j as f64));
        block_on(w.store().emit(&[r])).unwrap();
    };
    emit(2 * j);
    let killed = killed_in_log_write(&w.fs, &w.dir, 3, || emit(2 * j + 1));
    w.kill();
    w.fs = killed;
}

fn above(w: &World) -> u64 {
    w.store().stats().ingest.positions_above_seed
}

fn torn_tails(w: &World) -> usize {
    let losses = w.store().losses();
    let tails = losses
        .iter()
        .filter(|l| l.cause == LossCause::TruncatedTail);
    tails.count()
}

#[test]
fn a_new_reader_after_a_torn_start_reads_the_log_above_the_series_directory_only() {
    let mut w = torn();
    for kill in 1..=3 {
        w.reopen();
        assert!(w.store().stats().ingest.start_seeded, "kill {kill}");
        assert_eq!(torn_tails(&w), kill as usize, "the kill tore the tail");
        // At once: the copy does not race the first read.
        let (seeded, read) = new_reader(&w, &w.fs);
        // As a reader that opens before the copy exists finds the files.
        let before = w.fs.snapshot();
        for p in under_the_mark(&w) {
            before.remove_file(&p).unwrap();
        }
        let (unseeded, whole) = new_reader(&w, &before);
        assert!(whole > 1 << 19, "kill {kill}: {whole} bytes read");
        assert!(
            read < whole / 10,
            "kill {kill}: {read} of {whole} bytes read"
        );
        assert_eq!(seeded, unseeded, "kill {kill}");
        w.shut();
        w.reopen();
        tear(&mut w, kill + 1);
    }
}

/// A start that cannot write the registry file is read-only.
#[test]
fn a_read_only_start_after_a_torn_kill_answers_as_the_next_start_does() {
    let mut w = torn();
    w.fs.fail_nth(FaultOp::Create, "registry", 0, std::io::ErrorKind::Other);
    w.reopen();
    assert!(matches!(w.store().health(), Health::ReadOnly { .. }));
    let (first, _) = new_reader(&w, &w.fs);
    let own = w.store().reader();
    let live: Vec<_> = (1..=SERIES).map(|id| own.live(SeriesId(id))).collect();
    assert!(first.starts_with(&format!("{live:?}")));
    w.shut();
    w.reopen();
    assert!(!matches!(w.store().health(), Health::ReadOnly { .. }));
    assert_eq!(new_reader(&w, &w.fs).0, first);
    w.shut();
}

#[test]
fn the_stats_say_how_many_positions_follow_the_seed_of_a_start() {
    let mut w = World::new();
    assert_eq!(above(&w), 0, "no seed");
    let emit = |w: &World, n: i64| {
        for k in 0..n {
            let r = Reading::new(SeriesId(1), Timestamp(T0 + k * S), Value::F64(n as f64));
            block_on(w.store().emit(&[r])).unwrap();
        }
    };
    emit(&w, 3);
    w.shut();
    write_directory(&w.env, &w.dir, usize::MAX);
    w.reopen();
    assert!(w.store().stats().ingest.start_seeded);
    assert_eq!(above(&w), 0, "nothing above the seed");
    let r = |k: i64| Reading::new(SeriesId(1), Timestamp(T0 + k * S), Value::F64(0.5));
    block_on(w.store().emit(&[r(10), r(11), r(12)])).unwrap();
    block_on(w.store().emit(&[r(13)])).unwrap();
    assert_eq!(above(&w), 0, "the start's, not the run's");
    w.shut();
    w.reopen();
    assert!(w.store().stats().ingest.start_seeded);
    assert_eq!(above(&w), 4);
    w.shut();
    for (_, p) in kvik_log::directory::generations(&w.fs, &w.dir, Family::Series) {
        w.fs.remove_file(&p).unwrap();
    }
    w.reopen();
    assert!(!w.store().stats().ingest.start_seeded);
    assert_eq!(above(&w), 0, "no seed");
    w.shut();
}

#[test]
fn the_positions_above_the_seed_include_those_recorded_as_lost() {
    for (what, rebooted) in [("the same boot", false), ("another boot", true)] {
        let mut w = World::new();
        let emit = |w: &World, k: i64, n: i64| {
            let r = |k: i64| Reading::new(SeriesId(1), Timestamp(T0 + k * S), Value::F64(k as f64));
            block_on(w.store().emit(&(k..k + n).map(r).collect::<Vec<_>>())).unwrap();
        };
        emit(&w, 0, 3);
        w.shut();
        write_directory(&w.env, &w.dir, usize::MAX);
        w.reopen();
        let seed = w.store().stats().log.durable.sequence;
        emit(&w, 3, 2);
        emit(&w, 5, 4);
        w.step(&Step::SyncMark);
        w.kill();
        damage(&w.fs, &w.env, &w.dir, newest_batch(&w.env, &w.dir));
        if rebooted {
            w.boot += 1;
        }
        w.reopen();
        assert!(w.store().stats().ingest.start_seeded, "{what}");
        let losses = w.store().losses();
        let ranges: Vec<_> = losses.iter().map(|l| (l.first, l.last)).collect();
        let at = |sequence| {
            Some(Position {
                generation: 0,
                sequence,
            })
        };
        assert_eq!(ranges, [(at(seed + 3), at(seed + 6))], "{what}");
        // Two kept, four lost, and the recovery entry a start in another boot writes.
        assert_eq!(above(&w), 6 + u64::from(rebooted), "{what}");
        w.shut();
    }
}
