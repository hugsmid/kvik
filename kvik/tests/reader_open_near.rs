//! What `Reader::open` reads of a long log: the sealed segments nearest the mark, by name, whatever the store's age
//! (`format.md` A.12, Q-12700, Q-12819).

mod common;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::durable::World;
use common::{at, block_on};
use kvik::env::{DirEntry, Fs, FsFile, OpenMode};
use kvik::{Kind, OpenError, QueryError, Reader, ReaderConfig, SeriesId, SeriesSpec, Store, View};
use kvik_log::content::Item;
use kvik_log::directory::Family;
use kvik_log::directory::cadence::READER_ALLOWANCE;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::Space;
use kvik_log::header::{FileHeader, HEADER_LEN, kind};
use kvik_log::mark::ResetStamp;
use kvik_log::name::SegmentName;
use kvik_log::sealed_check::NEAR;
use kvik_log::setaside::{RestoredEnd, SetAside};
use kvik_log::store::{LOG_DIR, MARK, StoreDir};
use kvik_log::writer::{
    GenerationStart, Log, LogWriter, StartOptions, SystemClock, WriterConfig, init_generation,
};

/// Facts a call of [`append`] carries; one call fills a segment.
const CALL: i64 = 10;

/// Records every path opened, measured and listed, and adds to the length of the files in `pads`.
#[derive(Debug)]
struct Recording {
    inner: Arc<dyn Fs>,
    opens: Mutex<Vec<PathBuf>>,
    lens: Mutex<Vec<PathBuf>>,
    listings: Mutex<Vec<PathBuf>>,
    pads: BTreeMap<PathBuf, u64>,
}

impl Recording {
    fn pad(&self, path: &Path) -> u64 {
        self.pads.get(path).copied().unwrap_or(0)
    }

    /// Opens, lengths taken and listings of `log/` so far.
    fn counts(&self) -> (usize, usize, usize) {
        let log = |v: &Mutex<Vec<PathBuf>>| {
            let v = v.lock().unwrap();
            v.iter().filter(|p| p.ends_with(LOG_DIR)).count()
        };
        (
            self.opens.lock().unwrap().len(),
            self.lens.lock().unwrap().len(),
            log(&self.listings),
        )
    }
}

impl Fs for Recording {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.opens.lock().unwrap().push(path.into());
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.listings.lock().unwrap().push(path.into());
        let mut v = self.inner.read_dir(path)?;
        for e in &mut v {
            e.len += self.pad(&path.join(&e.name));
        }
        Ok(v)
    }
    fn file_len(&self, path: &Path) -> io::Result<u64> {
        self.lens.lock().unwrap().push(path.into());
        Ok(self.inner.file_len(path)? + self.pad(path))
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

fn recorded(w: &World, pads: BTreeMap<PathBuf, u64>) -> (Arc<Recording>, ReaderConfig) {
    let fs = Arc::new(Recording {
        inner: w.fs.clone(),
        opens: Mutex::default(),
        lens: Mutex::default(),
        listings: Mutex::default(),
        pads,
    });
    let mut env = w.env();
    env.fs = fs.clone();
    (fs, ReaderConfig::new(&w.dir).env(env))
}

/// The log's own writer, which writes no directory, on segments [`CALL`] facts fill.
fn writer(w: &World, seal_interval: Duration, generation: Option<GenerationStart>) -> Log {
    let store = StoreDir::open(w.fs.clone(), Path::new(&w.dir), None).unwrap();
    let cfg = WriterConfig {
        segment_size: 4096,
        seal_interval,
        max_batch_bytes: 4096,
        min_sync_interval: Duration::ZERO,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    };
    let opts = StartOptions {
        generation,
        ..StartOptions::default()
    };
    let writer =
        LogWriter::open_with(store, cfg, Some([1; 16]), Duration::ZERO, at(0).0, opts).unwrap();
    Log::start(writer, Arc::new(SystemClock::default())).unwrap()
}

/// Appends `calls` calls of [`CALL`] facts of `g`, each filling a segment, the first fact `from` seconds in.
fn append(w: &World, g: SeriesId, calls: i64, from: i64, generation: Option<GenerationStart>) {
    let log = writer(w, Duration::from_secs(3_600), generation);
    for c in 0..calls {
        let items = (0..CALL)
            .map(|k| from + c * CALL + k)
            .map(|k| {
                Item::Fact(FactRow {
                    series_id: g.0,
                    t: at(k).0,
                    quality: Quality::Good,
                    flags: FactFlags::default(),
                    value: Value::Text(format!("{k:0>250}")),
                    changed_at: None,
                })
            })
            .collect();
        log.submit(items).unwrap().wait().unwrap();
    }
    log.shutdown().unwrap();
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Seals the segment the mark names, and removes the empty ones created ahead of use: a longer one would take many
/// calls.
fn seal_last(w: &World) {
    let log = writer(w, Duration::from_millis(1), None);
    let mark = w.mark();
    wait("no seal", || {
        w.fs.read(&path(w, mark.generation, mark.file_id)).is_some()
    });
    log.shutdown().unwrap();
    for (p, _) in w.segments() {
        if p.extension().is_some_and(|e| e == "open") {
            w.fs.remove_file(&p).unwrap();
        }
    }
}

fn series_directories(w: &World) -> Vec<PathBuf> {
    kvik_log::directory::list(&*w.fs, Path::new(&w.dir))
        .unwrap()
        .into_iter()
        .filter(|(family, ..)| *family == Family::Series)
        .map(|(.., p)| p)
        .collect()
}

/// A store of one text series, its definition in a sealed segment.
fn created(name: &str) -> (World, SeriesId) {
    let w = World::new(name);
    let s = w.open();
    let g = block_on(s.define_series(SeriesSpec::new("a/b/note", Kind::Text, ""))).unwrap();
    block_on(s.shutdown()).unwrap();
    seal_last(&w);
    (w, g)
}

/// A shut store of one series: `calls` segments under a series directory, then `tail` segments it does not cover.
fn store(name: &str, calls: i64, tail: i64) -> (World, SeriesId) {
    let (w, g) = created(name);
    append(&w, g, calls, 0, None);
    seal_last(&w);
    // The first directory of a store with sealed segments is due at once (A.18 Cadence).
    let s = w.open();
    wait("no series directory", || !series_directories(&w).is_empty());
    block_on(s.shutdown()).unwrap();
    seal_last(&w);
    append(&w, g, tail, calls * CALL, None);
    (w, g)
}

fn path(w: &World, generation: u32, file_id: u64) -> PathBuf {
    let n = SegmentName {
        generation,
        file_id,
        sealed: true,
    };
    Path::new(&w.dir).join(LOG_DIR).join(n.to_string())
}

/// The sealed segments, lowest file id first, with their lengths.
fn sealed(w: &World) -> Vec<(PathBuf, u64)> {
    let mut v: Vec<_> = w
        .segments()
        .into_iter()
        .filter(|(p, _)| p.extension().is_some_and(|e| e == "kvl"))
        .map(|(p, b)| (p, b.len() as u64))
        .collect();
    v.sort_by_key(|(p, _)| {
        SegmentName::parse(p.file_name().unwrap().to_str().unwrap())
            .unwrap()
            .file_id
    });
    v
}

/// Makes the header at `path` name a file id no segment has.
fn misname(w: &World, path: &Path) {
    let mut h = FileHeader::decode(&w.fs.read(path).unwrap()[..HEADER_LEN]).unwrap();
    h.file_id += 1 << 32;
    w.fs.poke(path, 0, &h.encode());
}

fn count(r: &Reader, g: SeriesId) -> Result<i64, QueryError> {
    let mut n = 0;
    for f in r.facts(g, at(0)..at(1 << 30), View::History)? {
        f?;
        n += 1;
    }
    Ok(n)
}

fn assert_misnamed_at_open(r: Result<Reader, OpenError>, path: &Path) {
    match r {
        Err(OpenError::Misnamed { file, .. }) => {
            assert_eq!(Path::new(&file).file_name(), path.file_name());
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
}

#[test]
fn the_opens_at_reader_open_and_first_snapshot_are_equal_at_1_000_and_10_000_seals() {
    let counts = [1_000, 10_000].map(|calls| {
        let (w, _) = store(&format!("near-{calls}"), calls, 3);
        assert!(sealed(&w).len() as i64 >= calls);
        let (fs, cfg) = recorded(&w, BTreeMap::new());
        let r = Reader::open(cfg).unwrap();
        r.snapshot().unwrap();
        let (opens, lens, listings) = fs.counts();
        assert_eq!(listings, 0, "log/ listed at {calls} seals");
        assert!(opens as u64 >= NEAR, "{opens}");
        println!("{calls} seals: {opens} opens, {lens} lengths");
        (opens, lens)
    });
    assert_eq!(counts[0], counts[1]);
}

#[test]
fn a_misnamed_segment_far_below_the_mark_is_refused_at_first_use_not_at_open() {
    let (w, g) = store("near-far-below", NEAR as i64 + 20, 1);
    let far = path(&w, 0, w.mark().file_id - NEAR - 5);
    let r = w.reader();
    misname(&w, &far);
    let opened_after = w.reader();
    for r in [r, opened_after] {
        let first = match r.facts(g, at(0)..at(1 << 30), View::History) {
            Ok(mut s) => s.next().expect("an answer").map(|_| ()),
            Err(e) => Err(e),
        };
        match first {
            Err(QueryError::Misnamed { file, .. }) => assert_eq!(file, far),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_misnamed_segment_within_64_ids_of_the_mark_is_refused_at_open() {
    let (w, _) = store("near-window", NEAR as i64 + 20, 1);
    let mark = w.mark().file_id;
    let outside = path(&w, 0, mark - 64);
    let whole = w.fs.read(&outside).unwrap();
    misname(&w, &outside);
    Reader::open(ReaderConfig::new(&w.dir).env(w.env())).unwrap();
    w.fs.poke(&outside, 0, &whole[..HEADER_LEN]);
    let inside = path(&w, 0, mark - 63);
    misname(&w, &inside);
    assert_misnamed_at_open(
        Reader::open(ReaderConfig::new(&w.dir).env(w.env())),
        &inside,
    );
}

/// Pads `path`, one of the `ahead` a reader reads, so that they hold `total` bytes in all.
fn padded_to(total: u64, ahead: &[(PathBuf, u64)], path: &Path) -> BTreeMap<PathBuf, u64> {
    let real: u64 = ahead.iter().map(|(_, len)| len).sum();
    BTreeMap::from([(path.to_path_buf(), total - real)])
}

#[test]
fn a_store_past_the_allowance_is_still_refused() {
    let (w, g) = store("near-allowance", 10, 4);
    // The mark then names a sealed segment, which counts.
    seal_last(&w);
    let whole = 14 * CALL;
    let all = sealed(&w);
    let refused = |cfg: ReaderConfig, seeded: bool| match count(&Reader::open(cfg).unwrap(), g) {
        Err(QueryError::DirectoryUnavailable { through, bytes }) => {
            assert_eq!(through.is_some(), seeded);
            assert_eq!(bytes, READER_ALLOWANCE + 1);
        }
        other => panic!("{other:?}"),
    };
    // The segment the reader starts in is the first whose length it takes.
    let (fs, cfg) = recorded(&w, BTreeMap::new());
    assert_eq!(count(&Reader::open(cfg).unwrap(), g).unwrap(), whole);
    let first = fs.lens.lock().unwrap()[0].clone();
    let from = all.iter().position(|(p, _)| *p == first).unwrap();
    assert!(from > 5 && all.len() - from >= 3, "{from} of {}", all.len());
    // Two segments share the padding, so that neither alone passes the allowance (Q-11321).
    let half = |ahead: &[(PathBuf, u64)], total: u64| {
        let mut pads = padded_to(total, ahead, &ahead[0].0);
        let pad = pads.values().sum::<u64>();
        pads.insert(ahead[0].0.clone(), pad / 2);
        pads.insert(ahead[1].0.clone(), pad - pad / 2);
        pads
    };
    for (ahead, seeded) in [(&all[from..], true), (&all[..], false)] {
        if !seeded {
            for p in series_directories(&w) {
                w.fs.remove_file(&p).unwrap();
            }
        }
        let (_, cfg) = recorded(&w, half(ahead, READER_ALLOWANCE));
        assert_eq!(count(&Reader::open(cfg).unwrap(), g).unwrap(), whole);
        let (_, cfg) = recorded(&w, half(ahead, READER_ALLOWANCE + 1));
        refused(cfg, seeded);
    }
}

#[test]
fn a_file_far_above_the_mark_is_refused_by_the_writer_and_never_read_by_a_reader() {
    type Case = (
        &'static str,
        u32,
        fn(&mut FileHeader),
        fn(&OpenError) -> bool,
    );
    let cases: [Case; 3] = [
        (
            "newer",
            0,
            |h| h.format_major = kvik_log::FORMAT_MAJOR + 1,
            |e| matches!(e, OpenError::UnsupportedFormat { .. }),
        ),
        (
            "kind",
            0,
            |h| h.kind = kind::CURSOR,
            |e| matches!(e, OpenError::UnsupportedFormat { .. }),
        ),
        // Misnamed before a generation mismatch.
        (
            "misnamed",
            1,
            |h| h.generation = 0,
            |e| matches!(e, OpenError::Misnamed { .. }),
        ),
    ];
    for (name, generation, edit, refusal) in cases {
        let (w, g) = store(&format!("near-far-above-{name}"), 5, 1);
        let store_id = kvik_log::store::read_descriptor(&*w.fs, Path::new(&w.dir))
            .unwrap()
            .store_id;
        let file_id = w.mark().file_id + 150;
        let far = path(&w, generation, file_id);
        let mut h = FileHeader::new(kind::LOG_SEGMENT, generation, file_id, 0, store_id);
        edit(&mut h);
        let f = w.fs.open(&far, OpenMode::CreateNew).unwrap();
        f.write_at(&h.encode(), 0).unwrap();
        f.sync_all().unwrap();

        let (fs, cfg) = recorded(&w, BTreeMap::new());
        let r = Reader::open(cfg).unwrap();
        r.snapshot().unwrap();
        assert_eq!(count(&r, g).unwrap(), 6 * CALL, "{name}");
        assert!(!fs.opens.lock().unwrap().contains(&far), "{name}");
        let e = block_on(Store::open(w.config())).map(|_| ()).unwrap_err();
        assert!(refusal(&e), "{name}: {e:?}");
    }
}

#[test]
fn the_near_check_follows_a_restore_into_the_older_generation() {
    let (w, g) = created("near-restore");
    append(&w, g, 10, 0, None);
    seal_last(&w);
    let end = w.mark().last_sequence;
    let older = sealed(&w).last().unwrap().0.clone();
    // A restore installs sealed segments only, and writes its own mark.
    w.fs.remove_file(&Path::new(&w.dir).join(LOG_DIR).join(MARK))
        .unwrap();
    let start = GenerationStart {
        generation: 1,
        stamp: ResetStamp {
            sequence: 1,
            nonce: 9,
        },
        set_aside: SetAside::new(vec![RestoredEnd {
            generation: 1,
            end: (0, end),
        }]),
        first_file_id: 0,
    };
    let dir = StoreDir::open(w.fs.clone(), Path::new(&w.dir), None).unwrap();
    init_generation(&dir, &start, at(0).0).unwrap();
    drop(dir);
    append(&w, g, 5, 10 * CALL, Some(start));
    let mark = w.mark();
    assert_eq!(mark.generation, 1);
    let name = SegmentName::parse(older.file_name().unwrap().to_str().unwrap()).unwrap();
    assert_eq!(name.generation, 0, "{older:?}");
    assert_eq!(older.parent(), Some(&*Path::new(&w.dir).join(LOG_DIR)));
    Reader::open(ReaderConfig::new(&w.dir).env(w.env())).unwrap();
    misname(&w, &older);
    assert_misnamed_at_open(Reader::open(ReaderConfig::new(&w.dir).env(w.env())), &older);
}
