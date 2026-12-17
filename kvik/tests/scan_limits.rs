//! `max_scan` and `TooLarge`, and `DirectoryUnavailable` past the reader's allowance (the query design's A1.6 QE-3c).

mod common;

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::durable::{World, gauge, num};
use common::{at, block_on};
use kvik::env::{DirEntry, Fs, FsFile, OpenMode};
use kvik::{OpenError, QueryError, Reader, ReaderConfig, SeriesId, Store, View};
use kvik_log::directory::Family;
use kvik_log::directory::cadence::READER_ALLOWANCE;
use kvik_log::fs::{FileIdentity, Space};

/// A file system that counts reads of log segments and reports the sealed log segments `pad` bytes longer in all.
#[derive(Debug)]
struct Padded {
    inner: Arc<dyn Fs>,
    reads: Arc<AtomicU64>,
    pad: AtomicU64,
}

#[derive(Debug)]
struct Counted {
    inner: Box<dyn FsFile>,
    reads: Option<Arc<AtomicU64>>,
}

impl Fs for Padded {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let name = path.to_string_lossy();
        let counted = path.parent().is_some_and(|d| d.ends_with("log")) && !name.ends_with("mark");
        Ok(Box::new(Counted {
            inner: self.inner.open(path, mode)?,
            reads: counted.then(|| self.reads.clone()),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut v = self.inner.read_dir(path)?;
        if path.ends_with("log")
            && let Some(e) = v.iter_mut().find(|e| e.name.ends_with(".kvl"))
        {
            e.len += self.pad.load(Ordering::SeqCst);
        }
        Ok(v)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.inner.space(path)
    }
}

impl FsFile for Counted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if let Some(r) = &self.reads {
            r.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.inner.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.inner.try_lock_exclusive()
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        self.inner.identity()
    }
}

/// A shut store of one series: 100 facts in a sealed segment, then 100 in the open one; with `directories` false
/// its series directories are removed.
fn store(name: &str, directories: bool) -> (World, SeriesId) {
    let w = World::new(name);
    let mut c = w.config();
    c.log.seal_interval = Duration::from_millis(300);
    let s = block_on(Store::open(c)).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let first: Vec<_> = (0..100).map(|i| num(g, i, i as f64)).collect();
    block_on(s.emit(&first)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while sealed_bytes(&w) == 0 {
        assert!(Instant::now() < deadline, "no sealed segment");
        std::thread::sleep(Duration::from_millis(20));
    }
    let second: Vec<_> = (100..200).map(|i| num(g, i, i as f64)).collect();
    block_on(s.emit(&second)).unwrap();
    block_on(s.shutdown()).unwrap();
    if !directories {
        for (family, _, p) in kvik_log::directory::list(&*w.fs, Path::new(&w.dir)).unwrap() {
            if family == Family::Series {
                w.fs.remove_file(&p).unwrap();
            }
        }
    }
    (w, g)
}

fn padded(w: &World) -> (Arc<Padded>, ReaderConfig) {
    let fs = Arc::new(Padded {
        inner: w.fs.clone(),
        reads: Arc::new(AtomicU64::new(0)),
        pad: AtomicU64::new(0),
    });
    let mut env = w.env();
    env.fs = fs.clone();
    (fs, ReaderConfig::new(&w.dir).env(env))
}

fn sealed_bytes(w: &World) -> u64 {
    w.fs.read_dir(&Path::new(&w.dir).join("log"))
        .unwrap()
        .iter()
        .filter(|e| e.name.ends_with(".kvl"))
        .map(|e| e.len)
        .sum()
}

fn count(r: &Reader, g: SeriesId) -> Result<usize, QueryError> {
    let mut n = 0;
    for f in r.facts(g, at(0)..at(200), View::History)? {
        f?;
        n += 1;
    }
    Ok(n)
}

fn reads(fs: &Padded) -> u64 {
    fs.reads.load(Ordering::SeqCst)
}

#[test]
fn a_read_estimated_above_max_scan_is_refused_before_its_first_pass_and_one_at_it_is_not() {
    let (w, g) = store("scan-estimate", true);
    let (fs, cfg) = padded(&w);
    let r = Reader::open(cfg.clone()).unwrap();
    assert_eq!(count(&r, g).unwrap(), 200);
    for (max, refused) in [(199, true), (200, false)] {
        let r = Reader::open(cfg.clone().max_scan(Some(max))).unwrap();
        // The estimate covers the segments a lookup of this reader listed: a narrow read lists them (Q-11170).
        assert_eq!(r.facts(g, at(0)..at(1), View::History).unwrap().count(), 1);
        let before = reads(&fs);
        match r.facts(g, at(0)..at(200), View::History) {
            Err(QueryError::TooLarge { facts }) => {
                assert!(refused, "refused at max_scan {max}");
                assert_eq!(facts, 200);
                assert_eq!(reads(&fs), before, "a refused read read a block");
            }
            Ok(s) => {
                assert!(!refused, "admitted at max_scan {max}");
                assert_eq!(s.map(Result::unwrap).count(), 200);
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

#[test]
fn a_first_read_with_no_estimate_ends_mid_stream_at_the_count_read_and_holds_nothing_after() {
    let (w, g) = store("scan-midstream", true);
    let (_, cfg) = padded(&w);
    let r = Reader::open(cfg.max_scan(Some(150))).unwrap();
    let mut s = r.facts(g, at(0)..at(200), View::History).unwrap();
    let mut rows = 0;
    let end = loop {
        match s.next() {
            Some(Ok(_)) => rows += 1,
            Some(Err(e)) => break e,
            None => panic!("ended without TooLarge after {rows} rows"),
        }
    };
    assert!(
        matches!(end, QueryError::TooLarge { facts } if facts > 150),
        "{end:?}"
    );
    assert!(rows <= 150);
    assert!(s.next().is_none());
    drop(s);
    assert_eq!(
        r.facts(g, at(0)..at(50), View::History).unwrap().count(),
        50
    );
}

#[test]
fn max_scan_zero_is_refused_at_open() {
    let (w, _) = store("scan-zero", true);
    let (_, cfg) = padded(&w);
    assert!(matches!(
        Reader::open(cfg.max_scan(Some(0))),
        Err(OpenError::Config {
            key: "max_scan",
            ..
        })
    ));
}

#[test]
fn a_read_without_directories_past_the_allowance_is_refused_and_one_with_scan_reads_it() {
    let (w, g) = store("scan-allowance", false);
    let (fs, cfg) = padded(&w);
    let real = sealed_bytes(&w);
    fs.pad.store(READER_ALLOWANCE - real, Ordering::SeqCst);
    let at_allowance = Reader::open(cfg.clone()).unwrap();
    assert_eq!(count(&at_allowance, g).unwrap(), 200);
    fs.pad.store(READER_ALLOWANCE - real + 1, Ordering::SeqCst);
    let past = Reader::open(cfg.clone()).unwrap();
    match count(&past, g) {
        Err(QueryError::DirectoryUnavailable { through, bytes }) => {
            assert_eq!(through, None);
            assert_eq!(bytes, READER_ALLOWANCE + 1);
        }
        other => panic!("not DirectoryUnavailable: {other:?}"),
    }
    let scanning = Reader::open(cfg.scan(true)).unwrap();
    assert_eq!(count(&scanning, g).unwrap(), 200);
}

#[test]
fn sealed_bytes_a_series_directory_covers_do_not_count_against_the_allowance() {
    let (w, g) = store("scan-covered", true);
    let (fs, cfg) = padded(&w);
    fs.pad.store(READER_ALLOWANCE, Ordering::SeqCst);
    let r = Reader::open(cfg).unwrap();
    assert_eq!(count(&r, g).unwrap(), 200);
}

proptest::proptest! {
    /// Any `max_scan` and read window: the read gives every fact in the window, or rows then `TooLarge` above the limit.
    #[test]
    fn a_read_under_max_scan_is_whole_or_ends_with_too_large_above_the_limit(
        max in 1u64..260,
        from in 0i64..200,
        width in 1i64..220,
        warm in proptest::bool::ANY,
    ) {
        let (w, g) = shared();
        let (_, cfg) = padded(w);
        let r = Reader::open(cfg.max_scan(Some(max))).unwrap();
        if warm {
            let _ = r.facts(*g, at(0)..at(1), View::History).map(|s| s.count());
        }
        let to = (from + width).min(200);
        let mut rows = 0u64;
        let end = match r.facts(*g, at(from)..at(to), View::History) {
            Err(e) => Some(e),
            Ok(s) => s.map_while(|f| match f { Ok(_) => { rows += 1; Some(None) }, Err(e) => Some(Some(e)) })
                .flatten().next(),
        };
        match end {
            None => proptest::prop_assert_eq!(rows, (to - from) as u64),
            Some(QueryError::TooLarge { facts }) => {
                proptest::prop_assert!(facts > max);
                proptest::prop_assert!(rows <= max);
            }
            Some(e) => proptest::prop_assert!(false, "{e:?}"),
        }
    }
}

fn shared() -> &'static (World, SeriesId) {
    static S: std::sync::OnceLock<(World, SeriesId)> = std::sync::OnceLock::new();
    S.get_or_init(|| store("scan-property", true))
}
