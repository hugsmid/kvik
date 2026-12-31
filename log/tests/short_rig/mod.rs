//! A writer over a [`MemFs`] whose open segment a test cuts, and what its files and readers then hold.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::{Entry, Recovery};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::{LossCause, LostRange, read_manifest};
use kvik_log::mark::{MarkSlot, read_mark};
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, CallSource as _, Clock, FoundLoss, IngestQueue, LogWriter, LossKind, StartReport,
    WriterConfig, create_segment, seal_segment_described,
};

pub const STORE_ID: [u8; 16] = [7; 16];
pub const T0: i64 = 1_767_225_600_000_000_000;
pub const HEADER: u64 = HEADER_LEN as u64;
/// A commit block, its header included (`format.md` A.7).
pub const COMMIT_BLOCK: u64 = 64;
pub const SEAL_INTERVAL: Duration = Duration::from_secs(300);

pub fn dir() -> PathBuf {
    PathBuf::from("store")
}

pub fn cfg() -> WriterConfig {
    WriterConfig {
        segment_size: 16 << 10,
        max_batch_bytes: 4 << 10,
        seal_interval: SEAL_INTERVAL,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    }
}

pub fn fact(t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: 1 + (t % 3) as u32,
        t: T0 + t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

pub fn alias(id: u32) -> Item {
    Item::from(Entry::Alias {
        id,
        name: format!("a{id}"),
    })
}

pub fn identity(n: &SegmentName) -> SegmentIdentity {
    SegmentIdentity {
        store_id: STORE_ID,
        file_id: n.file_id,
        generation: n.generation,
    }
}

#[derive(Debug, Default)]
pub struct ManualClock(Mutex<Duration>);

impl ManualClock {
    pub fn advance(&self, d: Duration) {
        *self.0.lock().unwrap() += d;
    }
}

impl Clock for ManualClock {
    fn monotonic(&self) -> Duration {
        *self.0.lock().unwrap()
    }
    fn wall(&self) -> i64 {
        T0 + self.monotonic().as_nanos() as i64
    }
}

/// A batch as a file holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    pub offset: u64,
    pub end: u64,
    pub content: BatchContent,
}

pub fn batches_of(bytes: &[u8], n: &SegmentName) -> Vec<Held> {
    let r = scan(bytes, &identity(n), ScanLimit::End).unwrap();
    r.batches
        .iter()
        .map(|b| Held {
            offset: b.offset,
            end: b.end(),
            content: BatchContent::decode(b).unwrap(),
        })
        .collect()
}

/// The facts and entries of `batches` by position, recovery entries left out.
pub fn by_position<'a>(batches: impl IntoIterator<Item = &'a BatchContent>) -> BTreeMap<u64, Item> {
    let mut out = BTreeMap::new();
    for c in batches.into_iter().filter(|c| c.recovery().is_none()) {
        for (k, item) in c.items.iter().enumerate() {
            let at = c.first_sequence + k as u64;
            assert!(out.insert(at, item.clone()).is_none(), "{at} twice");
        }
    }
    out
}

/// A writer, its file system and boot, and every acknowledged item by position.
pub struct Rig {
    pub fs: MemFs,
    pub clock: Arc<ManualClock>,
    pub boot: u8,
    pub cfg: WriterConfig,
    pub w: Option<LogWriter>,
    pub q: IngestQueue,
    pub calls: BTreeMap<u64, Vec<Item>>,
    pub acked: BTreeMap<u64, Item>,
    pub readers: u8,
    pub next: i64,
}

impl Rig {
    pub fn new() -> Self {
        Self::on(MemFs::new())
    }

    pub fn on(fs: MemFs) -> Self {
        let cfg = cfg();
        Self {
            fs,
            clock: Arc::default(),
            boot: 1,
            q: IngestQueue::new(cfg.ingest_queue, u64::MAX),
            cfg,
            w: None,
            calls: BTreeMap::new(),
            acked: BTreeMap::new(),
            readers: 0,
            next: 0,
        }
    }

    /// `None` if the start did not finish: a crash stopped it, or the store is read-only.
    pub fn try_open(&mut self) -> Option<StartReport> {
        self.w = None;
        let new = NewStore {
            store_id: STORE_ID,
            created_at: T0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "kvik test".into(),
        };
        let store = StoreDir::open(Arc::new(self.fs.clone()), &dir(), Some(&new)).ok()?;
        let (now, wall) = (self.clock.monotonic(), self.clock.wall());
        let w = LogWriter::open(store, self.cfg.clone(), Some([self.boot; 16]), now, wall).ok()?;
        if w.fault().is_some() {
            return None;
        }
        let report = w.start_report().clone();
        self.w = Some(w);
        self.q = IngestQueue::new(self.cfg.ingest_queue, u64::MAX);
        self.calls.clear();
        Some(report)
    }

    pub fn open(&mut self) -> StartReport {
        self.try_open().expect("a start with no fault")
    }

    pub fn create_ahead(&mut self) {
        let Some(w) = self.w.as_mut() else { return };
        if let Some(req) = w.segment_request(self.clock.wall()) {
            let r = create_segment(&self.fs, &req, &w.halt());
            w.segment_created(r);
        }
    }

    pub fn seal(&mut self) {
        let now = self.clock.monotonic();
        let Some(w) = self.w.as_mut() else { return };
        for job in w.take_seal_jobs(now) {
            let r = seal_segment_described(&self.fs, &job, &w.halt());
            w.seal_done(job, r, now);
        }
    }

    pub fn step(&mut self) {
        let (now, wall) = (self.clock.monotonic(), self.clock.wall());
        let Some(w) = self.w.as_mut() else { return };
        for (id, r) in w.step(now, wall, &mut self.q).done {
            let Ok(a) = r else { continue };
            for (k, item) in self.calls[&id].iter().enumerate() {
                let at = a.first.sequence + k as u64;
                assert!(
                    self.acked.insert(at, item.clone()).is_none(),
                    "position {at} acknowledged twice"
                );
            }
        }
    }

    /// Submits one call and runs the writer until it is answered or the writer stops; no segment is sealed.
    pub fn write(&mut self, items: Vec<Item>) {
        let call = Call::new(items.clone(), self.cfg.call_limit()).unwrap();
        let id = self.q.push(call).unwrap();
        self.calls.insert(id, items);
        for _ in 0..100 {
            if self.q.is_empty() || self.w.as_ref().is_none_or(|w| w.fault().is_some()) {
                return;
            }
            self.create_ahead();
            self.step();
            self.clock.advance(Duration::from_millis(10));
        }
        panic!("the call was never taken");
    }

    pub fn facts(&mut self, n: usize) -> Vec<Item> {
        (0..n)
            .map(|_| {
                self.next += 1;
                fact(self.next)
            })
            .collect()
    }

    pub fn write_facts(&mut self, n: usize) {
        let items = self.facts(n);
        self.write(items);
    }

    /// The open segment passes `seal_interval`: the next one is taken into use.
    pub fn pass_seal_interval(&mut self) {
        self.create_ahead();
        self.clock.advance(SEAL_INTERVAL);
        self.step();
    }

    pub fn assert_no_fault(&self) {
        assert_eq!(self.w.as_ref().expect("a writer").fault(), None);
    }

    pub fn shutdown(&mut self) {
        self.seal();
        self.assert_no_fault();
        let now = self.clock.monotonic();
        self.w.as_mut().unwrap().shutdown(now).unwrap();
        self.w = None;
    }

    /// The process is killed; what it wrote stays in the page cache.
    pub fn kill(&mut self) {
        self.w = None;
        self.fs.restart();
    }

    pub fn log(&self, name: &str) -> PathBuf {
        dir().join("log").join(name)
    }

    pub fn mark(&self) -> MarkSlot {
        let b = self.fs.read(&self.log("MARK")).unwrap();
        read_mark(&b, &STORE_ID).unwrap().expect("a mark").1
    }

    /// Every segment in `file_id` order.
    pub fn segments(&self) -> Vec<(SegmentName, PathBuf)> {
        let mut v: Vec<_> = self
            .fs
            .paths()
            .into_iter()
            .filter_map(|p| Some((SegmentName::parse(p.file_name()?.to_str()?)?, p.clone())))
            .collect();
        v.sort_by_key(|s| s.0.file_id);
        v
    }

    pub fn segment(&self, file_id: u64) -> (SegmentName, PathBuf) {
        self.segments()
            .into_iter()
            .find(|s| s.0.file_id == file_id)
            .expect("the segment")
    }

    pub fn cut(&self, path: &Path, len: u64) {
        let f = self.fs.open(path, OpenMode::ReadWrite).unwrap();
        f.set_len(len).unwrap();
        f.sync_all().unwrap();
    }

    pub fn open_lengths(&self) -> BTreeMap<PathBuf, u64> {
        self.segments()
            .into_iter()
            .filter(|(n, _)| !n.sealed)
            .map(|(_, p)| (p.clone(), self.fs.read(&p).unwrap().len() as u64))
            .collect()
    }

    /// No `.open` file is longer than `lengths` says.
    pub fn assert_none_grew(&self, lengths: &BTreeMap<PathBuf, u64>) {
        for (p, len) in self.open_lengths() {
            if let Some(&was) = lengths.get(&p) {
                assert!(len <= was, "{p:?} grew from {was} to {len}");
            }
        }
    }

    pub fn positions(&self) -> BTreeMap<u64, Item> {
        let contents: Vec<BatchContent> = self
            .segments()
            .iter()
            .flat_map(|(n, p)| batches_of(&self.fs.read(p).unwrap(), n))
            .map(|b| b.content)
            .collect();
        by_position(&contents)
    }

    /// Every recovery entry, with the segment it is in.
    pub fn recovery_entries(&self) -> Vec<(u64, Recovery)> {
        let mut out = Vec::new();
        for (n, p) in self.segments() {
            let batches = batches_of(&self.fs.read(&p).unwrap(), &n);
            let entries = batches.iter().filter_map(|b| b.content.recovery());
            out.extend(entries.map(|e| (n.file_id, e.clone())));
        }
        out
    }

    pub fn records(&self) -> Vec<LostRange> {
        let b = self.fs.read(&dir().join("MANIFEST")).unwrap();
        let m = read_manifest(&b, &STORE_ID).unwrap();
        m.lost_ranges().cloned().collect()
    }

    pub fn reader(&mut self) -> LogReader {
        LogReader::open(self.reader_cfg()).unwrap()
    }

    pub fn reader_cfg(&mut self) -> ReaderConfig {
        self.readers += 1;
        ReaderConfig::new(
            dir(),
            Arc::new(self.fs.clone()),
            self.clock.clone(),
            Some([self.boot; 16]),
            [self.readers; 16],
        )
    }

    /// What a new reader returns.
    pub fn read_all(&mut self) -> BTreeMap<u64, Item> {
        let mut r = self.reader();
        let mut held = BTreeMap::new();
        refresh(&mut r, &mut held);
        held
    }

    /// Forgets the acknowledged items the cut removed.
    pub fn lose(&mut self, l: &FoundLoss) {
        let (first, last) = (l.first.unwrap(), l.last.unwrap());
        self.acked.retain(|&k, _| k < first || k > last);
    }
}

/// Applies a refresh of `r` to `held`.
pub fn refresh(r: &mut LogReader, held: &mut BTreeMap<u64, Item>) {
    let u = r.refresh().unwrap();
    assert!(!u.discarded);
    for e in &u.events {
        match e {
            ReadEvent::Batch(b) if b.recovery().is_none() => {
                held.extend(by_position([&b.content]));
            }
            ReadEvent::Void { above, .. } => held.retain(|&k, _| k <= above.sequence),
            ReadEvent::Hole { .. } => panic!("a hole no lost range covers: {e:?}"),
            _ => {}
        }
    }
}

/// Three batches in one segment, the process killed: the rig, the segment and its batches.
pub fn three_batches() -> (Rig, SegmentName, PathBuf, Vec<Held>) {
    let mut r = Rig::new();
    r.open();
    for n in [3, 2, 4] {
        r.write_facts(n);
    }
    r.kill();
    let m = r.mark();
    let (n, p) = r.segment(m.file_id);
    let batches = batches_of(&r.fs.read(&p).unwrap(), &n);
    assert_eq!(batches.len(), 3);
    assert_eq!(batches[2].end, m.offset);
    (r, n, p, batches)
}

pub fn certain(l: &FoundLoss) -> bool {
    l.kind == LossKind::DataLost
}

/// The loss from past `kept` (none: from the first position) to the mark.
pub fn expected_loss(kept: Option<&Held>, m: &MarkSlot) -> FoundLoss {
    let first = kept.map_or(1, |b| b.content.last_sequence() + 1);
    FoundLoss {
        kind: LossKind::DataLost,
        cause: LossCause::Corruption,
        identity: first,
        first: Some(first),
        last: Some(m.last_sequence),
        file_id: m.file_id,
        bytes: m.offset - kept.map_or(HEADER, |b| b.end),
        readable_commits: 0,
        recorded: true,
    }
}
