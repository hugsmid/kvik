//! Lookups that choose their segments by the summary of the sealed segments, against the walk over every index.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use super::continuity::{record_lost_in, record_released, record_released_through};
use super::lookup_properties::World;
use super::*;
use crate::block::{BLOCK_HEADER_LEN, BlockHeader, block_type, encode_block, read_block};
use crate::body::{END_MARKER_LEN, IndexRecord, SegmentIndex, Trailer, decode_end_marker};
use crate::facts::{FactFlags, FactRow, Quality, Value};
use crate::fs::{DirEntry, Fs};
use crate::mark::{MarkSlot, ResetStamp, encode_mark_file, read_mark};
use crate::setaside::{RestoredEnd, SetAside};
use crate::store::{LOG_DIR, MARK, StoreDir};
use crate::writer::{
    Clock, GenerationStart, Log, LogWriter, StartOptions, SystemClock, WriterConfig,
    init_generation,
};

mod floor;
mod recorded;
pub(super) mod replaced;
mod summary;
mod vanished;
mod walk;

const NONE: fn(u64, u64, u64) -> bool = |_, _, _| false;

fn all_of(series_id: u32) -> Wanted {
    Wanted {
        series_id,
        from: i64::MIN,
        to: i64::MAX,
    }
}

/// A wall clock moved by hand.
#[derive(Debug, Default)]
struct Stepping {
    inner: SystemClock,
    wall: AtomicI64,
}

impl Clock for Stepping {
    fn monotonic(&self) -> Duration {
        self.inner.monotonic()
    }
    fn wall(&self) -> i64 {
        self.wall.load(Ordering::SeqCst)
    }
}

/// A world whose facts are timed by its clock, a minute a call.
struct Timed {
    w: World,
    clock: Arc<Stepping>,
    first_file_id: u64,
}

impl std::ops::Deref for Timed {
    type Target = World;
    fn deref(&self) -> &World {
        &self.w
    }
}

impl std::ops::DerefMut for Timed {
    fn deref_mut(&mut self) -> &mut World {
        &mut self.w
    }
}

/// Calls are not spaced out: thousands of segments are written.
fn config() -> WriterConfig {
    WriterConfig {
        min_sync_interval: Duration::ZERO,
        ..World::config()
    }
}

const MINUTE: i64 = 60_000_000_000;

impl Timed {
    fn new() -> Timed {
        let clock = Arc::new(Stepping::default());
        clock
            .wall
            .store(1_700_000_000_000_000_000, Ordering::SeqCst);
        let w = World::on(clock.clone(), config());
        Timed {
            w,
            clock,
            first_file_id: 0,
        }
    }

    fn mark(&self) -> MarkSlot {
        let bytes = self.fs.read(&self.path_of(MARK)).unwrap();
        read_mark(&bytes, &[1; 16]).unwrap().unwrap().1
    }

    /// One call of `facts` facts of the series in turn.
    fn advance(&mut self, facts: u64) {
        let now = self.clock.wall.fetch_add(MINUTE, Ordering::SeqCst) + MINUTE;
        let items = (0..facts).map(|i| {
            self.w.next += 1;
            let k = self.w.next;
            fact_at((k % self.w.series) as u32, now + i as i64, k)
        });
        let items = items.collect();
        self.submit(items);
    }

    /// Writes until `sealed` segments are sealed, no more, in calls of `facts`.
    fn seal_in(&mut self, sealed: usize, facts: u64) {
        let mut now = self.sealed().len();
        while now < sealed {
            let open = self.log.stats().open_file_id;
            self.advance(facts);
            now += usize::from(open.is_some() && self.log.stats().open_file_id != open);
        }
        while self.sealed().len() < now {
            std::thread::yield_now();
        }
    }

    fn seal(&mut self, sealed: usize) {
        self.seal_in(sealed, 100);
    }
}

fn fact_at(series_id: u32, t: i64, bits: u64) -> Item {
    Item::Fact(FactRow {
        series_id,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(bits),
        changed_at: None,
    })
}

/// The ranges of every series over the event times of segment `n`.
fn times_of(w: &World, n: SegmentName) -> Vec<Wanted> {
    let (.., index, _) = index_of(w, n);
    let from = index.records.iter().map(|r| r.min_t).min().unwrap();
    let to = index.records.iter().map(|r| r.max_t).max().unwrap();
    let of = |series_id| Wanted {
        series_id,
        from,
        to,
    };
    (0..4).map(of).collect()
}

/// Ends the log and starts the next generation in its directory, as a restore of its sealed segments leaves one.
fn restore(w: Timed, generation: u32) -> (Timed, SetAside) {
    let open = w.log.stats().open_file_id.unwrap_or(0);
    let first_file_id = w.first_file_id.max(open + 3);
    let Timed { w, clock, .. } = w;
    let end = w
        .sealed()
        .iter()
        .rev()
        .map(|&n| (n.generation, w.sequences(n).1))
        .find(|end| end.1 > 0)
        .unwrap_or((generation - 1, 0));
    let World {
        fs,
        log,
        next,
        reader_id,
        series,
        ..
    } = w;
    log.shutdown().unwrap();
    let dir = Path::new("s").join(LOG_DIR);
    for e in fs.read_dir(&dir).unwrap() {
        if e.name == MARK || e.name.ends_with(".open") {
            fs.remove_file(&dir.join(&e.name)).unwrap();
        }
    }
    let aside = SetAside::new(vec![RestoredEnd { generation, end }]);
    let start = GenerationStart {
        generation,
        stamp: ResetStamp {
            sequence: 1,
            nonce: u64::from(generation) + 7,
        },
        set_aside: aside.clone(),
        // Above any id given out, one of a segment removed since included.
        first_file_id,
    };
    let store = StoreDir::open(fs.clone(), Path::new("s"), None).unwrap();
    init_generation(&store, &start, 0).unwrap();
    let opts = StartOptions {
        generation: Some(start),
        ..StartOptions::default()
    };
    let now = Duration::ZERO;
    let writer = LogWriter::open_with(store, config(), Some([2; 16]), now, 0, opts).unwrap();
    let w = World {
        fs,
        log: Log::start(writer, clock.clone()).unwrap(),
        next,
        segment: (1, None),
        reader_id,
        series,
    };
    let w = Timed {
        w,
        clock,
        first_file_id,
    };
    (w, aside)
}

/// What a reader's files are asked for, and the faults it meets.
#[derive(Debug, Default)]
pub(super) struct Seen {
    /// Opens of a segment under either name, found or not; reads of an index; listings of `log/`.
    opens: AtomicU64,
    indexes: AtomicU64,
    listings: AtomicU64,
    /// Names the next so many listings lack.
    hidden: Mutex<(usize, Vec<String>)>,
    /// The next so many listings fail.
    failing: AtomicU64,
    /// A segment that is there for its first open only.
    fleeting: Mutex<Option<(String, bool)>>,
    /// The mark as every reader finds it.
    mark: Mutex<Option<Vec<u8>>>,
    /// Opening a segment name with no file is refused rather than not found.
    pub(super) refusing: AtomicBool,
    at_open: AtOpen,
    /// Once asked for: the file, the offset and the length of each read.
    reads: Mutex<Option<Vec<(String, u64, usize)>>>,
}

/// Run with the name of each file about to be opened.
#[derive(Default)]
struct AtOpen(Mutex<Option<Hook>>);

type Hook = Box<dyn FnMut(&str) + Send>;

impl std::fmt::Debug for AtOpen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AtOpen")
    }
}

impl Seen {
    /// The counts since the last call.
    pub(super) fn take(&self) -> (u64, u64, u64) {
        let of = |a: &AtomicU64| a.swap(0, Ordering::SeqCst);
        (of(&self.opens), of(&self.indexes), of(&self.listings))
    }

    fn hide(&self, listings: usize, names: &[SegmentName]) {
        let names = names.iter().map(|n| n.to_string()).collect();
        *self.hidden.lock().unwrap() = (listings, names);
    }
}

#[derive(Debug)]
pub(super) struct Watching {
    pub(super) inner: Arc<dyn Fs>,
    pub(super) seen: Arc<Seen>,
}

#[derive(Debug)]
struct Watched {
    inner: Box<dyn FsFile>,
    seen: Arc<Seen>,
    name: String,
    mark: Option<Vec<u8>>,
}

impl FsFile for Watched {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if let Some(mark) = &self.mark {
            let from = mark.get(offset as usize..).unwrap_or_default();
            let n = from.len().min(buf.len());
            buf[..n].copy_from_slice(&from[..n]);
            return Ok(n);
        }
        let n = self.inner.read_at(buf, offset)?;
        if let Some(reads) = &mut *self.seen.reads.lock().unwrap() {
            reads.push((self.name.clone(), offset, n));
        }
        let head = buf.first_chunk::<BLOCK_HEADER_LEN>();
        let index = head.and_then(BlockHeader::decode).is_some_and(|h| {
            h.block_type == block_type::SEGMENT_INDEX && h.block_len() == buf.len() as u64
        });
        self.seen.indexes.fetch_add(index.into(), Ordering::SeqCst);
        Ok(n)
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
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.inner.try_lock_exclusive()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
}

impl Fs for Watching {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let segment = SegmentName::parse(&name).is_some();
        if segment {
            self.seen.opens.fetch_add(1, Ordering::SeqCst);
        }
        if let Some((_, opened)) =
            (self.seen.fleeting.lock().unwrap().as_mut()).filter(|f| f.0 == name)
            && std::mem::replace(opened, true)
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        if let Some(f) = &mut *self.seen.at_open.0.lock().unwrap() {
            f(&name);
        }
        let refusing = segment && self.seen.refusing.load(Ordering::SeqCst);
        let mark = self.seen.mark.lock().unwrap().clone();
        Ok(Box::new(Watched {
            inner: self.inner.open(path, mode).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound if refusing => io::ErrorKind::PermissionDenied.into(),
                _ => e,
            })?,
            seen: self.seen.clone(),
            mark: mark.filter(|_| name == MARK),
            name: name.into_owned(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut all = self.inner.read_dir(path)?;
        if path.ends_with(LOG_DIR) {
            self.seen.listings.fetch_add(1, Ordering::SeqCst);
            let left = |n: u64| n.checked_sub(1);
            let failing = &self.seen.failing;
            if failing
                .try_update(Ordering::SeqCst, Ordering::SeqCst, left)
                .is_ok()
            {
                return Err(io::Error::other("a failed listing"));
            }
            let mut hidden = self.seen.hidden.lock().unwrap();
            if hidden.0 > 0 {
                hidden.0 -= 1;
                all.retain(|e| !hidden.1.contains(&e.name));
            }
        }
        Ok(all)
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
    fn space(&self, path: &Path) -> io::Result<crate::fs::Space> {
        self.inner.space(path)
    }
}

fn watched(w: &mut World, aside: SetAside) -> (LogReader, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    w.reader_id += 1;
    let fs = Watching {
        inner: w.fs.clone(),
        seen: seen.clone(),
    };
    let clock = Arc::new(SystemClock::default());
    let mut cfg = ReaderConfig::new("s", Arc::new(fs), clock, Some([2; 16]), [w.reader_id; 16]);
    cfg.set_aside = aside;
    (LogReader::open(cfg).unwrap(), seen)
}

fn remove(w: &World, names: &[SegmentName]) {
    for &n in names {
        w.fs.remove_file(&w.path(n)).unwrap();
    }
}

fn put_back(w: &World, n: SegmentName, bytes: &[u8]) {
    let f = w.fs.open(&w.path(n), OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
}

fn index_of(w: &World, n: SegmentName) -> (PathBuf, usize, SegmentIndex, u32) {
    let bytes = w.fs.read(&w.path(n)).unwrap();
    let at = decode_end_marker(&bytes[bytes.len() - END_MARKER_LEN..]).unwrap();
    let trailer = read_block(&bytes, at, bytes.len() as u64).unwrap();
    let trailer = Trailer::decode(trailer.body).unwrap();
    let block = read_block(&bytes, trailer.index_offset, at).unwrap();
    let index = SegmentIndex::decode(block.body).unwrap();
    let len = block.header.block_len() as u32;
    (w.path(n), trailer.index_offset as usize, index, len)
}

/// Rewrites the index records of sealed segment `n` in place, its checksums valid.
fn rewrite_index(w: &World, n: SegmentName, edit: impl FnOnce(&mut Vec<IndexRecord>)) {
    let (path, at, mut index, len) = index_of(w, n);
    edit(&mut index.records);
    let mut out = Vec::new();
    encode_block(block_type::SEGMENT_INDEX, 1, &index.encode(), &mut out).unwrap();
    assert_eq!(out.len(), len as usize);
    w.fs.poke(&path, at, &out);
}

/// Q-12826, Q-12939: neither the summary, the walk nor a listed read takes an exclusion from such an index.
#[test]
fn an_untrusted_index_leaves_its_segment_read_for_every_range() {
    let edits: [fn(&mut Vec<IndexRecord>); 2] = [
        |r| r.swap(0, 1),
        // It still meets the range that holds the segment's facts.
        |r| {
            for r in r {
                (r.min_t, r.max_t) = (r.max_t, r.min_t);
            }
        },
    ];
    for (edit, walks) in edits.into_iter().flat_map(|e| [(e, false), (e, true)]) {
        let mut w = World::new();
        while w.sealed().len() < 3 {
            w.call(1);
        }
        let none = [Wanted {
            from: 100,
            to: 200,
            ..all_of(1)
        }];
        let reader = |w: &mut World| {
            let mut r = w.reader();
            if walks {
                r.caches.spans_off();
            }
            r
        };
        let read = |r: &mut LogReader, wanted: &[Wanted]| {
            let got = r.lookup(wanted, &NONE).unwrap();
            assert_eq!(got.complete, [true]);
            (got.segments_read, got.segments_listed, got.facts)
        };
        let (reads, _, _) = read(&mut reader(&mut w), &none);
        let (_, listed, facts) = read(&mut reader(&mut w), &[all_of(1)]);
        rewrite_index(&w, w.sealed()[1], edit);
        let mut r = reader(&mut w);
        for _ in 0..2 {
            assert_eq!(read(&mut r, &none), (reads + 1, 0, vec![]));
            let got = read(&mut r, &[all_of(1)]);
            assert_eq!((got.1, &got.2), (listed - 1, &facts));
        }
    }
}
