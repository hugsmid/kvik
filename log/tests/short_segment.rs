//! A start over an open segment that is shorter than the offset of the durable mark (`spec.md` §3 Recovery rule 2,
//! `format.md` A.4, Q-13588, Q-13589), on the in-memory file system.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_log::batch::SegmentIdentity;
use kvik_log::content::{BatchContent, Item};
use kvik_log::entries::{Entry, MarkState, Recovery};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::{LossCause, LostRange, read_manifest};
use kvik_log::mark::{MarkSlot, ResetStamp, encode_mark_file, read_mark};
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig, Wanted};
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{
    Call, CallSource as _, Clock, FoundLoss, IngestQueue, LogWriter, LossKind, StartReport,
    StartRule, WriterConfig, create_segment, seal_segment_described,
};
use proptest::prelude::*;

const STORE_ID: [u8; 16] = [7; 16];
const T0: i64 = 1_767_225_600_000_000_000;
const HEADER: u64 = HEADER_LEN as u64;
/// A commit block, its header included (`format.md` A.7).
const COMMIT_BLOCK: u64 = 64;
const SEAL_INTERVAL: Duration = Duration::from_secs(300);

fn dir() -> PathBuf {
    PathBuf::from("store")
}

fn cfg() -> WriterConfig {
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

fn fact(t: i64) -> Item {
    Item::Fact(FactRow {
        series_id: 1 + (t % 3) as u32,
        t: T0 + t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64(t as u64),
        changed_at: None,
    })
}

fn alias(id: u32) -> Item {
    Item::from(Entry::Alias {
        id,
        name: format!("a{id}"),
    })
}

fn identity(n: &SegmentName) -> SegmentIdentity {
    SegmentIdentity {
        store_id: STORE_ID,
        file_id: n.file_id,
        generation: n.generation,
    }
}

#[derive(Debug, Default)]
struct ManualClock(Mutex<Duration>);

impl ManualClock {
    fn advance(&self, d: Duration) {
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
struct Held {
    offset: u64,
    end: u64,
    content: BatchContent,
}

fn batches_of(bytes: &[u8], n: &SegmentName) -> Vec<Held> {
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
fn by_position<'a>(batches: impl IntoIterator<Item = &'a BatchContent>) -> BTreeMap<u64, Item> {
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
struct Rig {
    fs: MemFs,
    clock: Arc<ManualClock>,
    boot: u8,
    cfg: WriterConfig,
    w: Option<LogWriter>,
    q: IngestQueue,
    calls: BTreeMap<u64, Vec<Item>>,
    acked: BTreeMap<u64, Item>,
    readers: u8,
    next: i64,
}

impl Rig {
    fn new() -> Self {
        Self::on(MemFs::new())
    }

    fn on(fs: MemFs) -> Self {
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
    fn try_open(&mut self) -> Option<StartReport> {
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

    fn open(&mut self) -> StartReport {
        self.try_open().expect("a start with no fault")
    }

    fn create_ahead(&mut self) {
        let Some(w) = self.w.as_mut() else { return };
        if let Some(req) = w.segment_request(self.clock.wall()) {
            let r = create_segment(&self.fs, &req, &w.halt());
            w.segment_created(r);
        }
    }

    fn seal(&mut self) {
        let now = self.clock.monotonic();
        let Some(w) = self.w.as_mut() else { return };
        for job in w.take_seal_jobs(now) {
            let r = seal_segment_described(&self.fs, &job, &w.halt());
            w.seal_done(job, r, now);
        }
    }

    fn step(&mut self) {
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
    fn write(&mut self, items: Vec<Item>) {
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

    fn facts(&mut self, n: usize) -> Vec<Item> {
        (0..n)
            .map(|_| {
                self.next += 1;
                fact(self.next)
            })
            .collect()
    }

    fn write_facts(&mut self, n: usize) {
        let items = self.facts(n);
        self.write(items);
    }

    /// The open segment passes `seal_interval`: the next one is taken into use.
    fn pass_seal_interval(&mut self) {
        self.create_ahead();
        self.clock.advance(SEAL_INTERVAL);
        self.step();
    }

    fn assert_no_fault(&self) {
        assert_eq!(self.w.as_ref().expect("a writer").fault(), None);
    }

    fn shutdown(&mut self) {
        self.seal();
        self.assert_no_fault();
        let now = self.clock.monotonic();
        self.w.as_mut().unwrap().shutdown(now).unwrap();
        self.w = None;
    }

    /// The process is killed; what it wrote stays in the page cache.
    fn kill(&mut self) {
        self.w = None;
        self.fs.restart();
    }

    fn log(&self, name: &str) -> PathBuf {
        dir().join("log").join(name)
    }

    fn mark(&self) -> MarkSlot {
        let b = self.fs.read(&self.log("MARK")).unwrap();
        read_mark(&b, &STORE_ID).unwrap().expect("a mark").1
    }

    /// Every segment in `file_id` order.
    fn segments(&self) -> Vec<(SegmentName, PathBuf)> {
        let mut v: Vec<_> = self
            .fs
            .paths()
            .into_iter()
            .filter_map(|p| Some((SegmentName::parse(p.file_name()?.to_str()?)?, p.clone())))
            .collect();
        v.sort_by_key(|s| s.0.file_id);
        v
    }

    fn segment(&self, file_id: u64) -> (SegmentName, PathBuf) {
        self.segments()
            .into_iter()
            .find(|s| s.0.file_id == file_id)
            .expect("the segment")
    }

    fn cut(&self, path: &Path, len: u64) {
        let f = self.fs.open(path, OpenMode::ReadWrite).unwrap();
        f.set_len(len).unwrap();
        f.sync_all().unwrap();
    }

    fn open_lengths(&self) -> BTreeMap<PathBuf, u64> {
        self.segments()
            .into_iter()
            .filter(|(n, _)| !n.sealed)
            .map(|(_, p)| (p.clone(), self.fs.read(&p).unwrap().len() as u64))
            .collect()
    }

    /// No `.open` file is longer than `lengths` says.
    fn assert_none_grew(&self, lengths: &BTreeMap<PathBuf, u64>) {
        for (p, len) in self.open_lengths() {
            if let Some(&was) = lengths.get(&p) {
                assert!(len <= was, "{p:?} grew from {was} to {len}");
            }
        }
    }

    fn positions(&self) -> BTreeMap<u64, Item> {
        let contents: Vec<BatchContent> = self
            .segments()
            .iter()
            .flat_map(|(n, p)| batches_of(&self.fs.read(p).unwrap(), n))
            .map(|b| b.content)
            .collect();
        by_position(&contents)
    }

    fn records(&self) -> Vec<LostRange> {
        let b = self.fs.read(&dir().join("MANIFEST")).unwrap();
        let m = read_manifest(&b, &STORE_ID).unwrap();
        m.lost_ranges().cloned().collect()
    }

    fn reader(&mut self) -> LogReader {
        self.readers += 1;
        LogReader::open(ReaderConfig::new(
            dir(),
            Arc::new(self.fs.clone()),
            self.clock.clone(),
            Some([self.boot; 16]),
            [self.readers; 16],
        ))
        .unwrap()
    }

    /// What a new reader returns.
    fn read_all(&mut self) -> BTreeMap<u64, Item> {
        let mut r = self.reader();
        let mut held = BTreeMap::new();
        refresh(&mut r, &mut held);
        held
    }

    /// Forgets the acknowledged items the cut removed.
    fn lose(&mut self, l: &FoundLoss) {
        let (first, last) = (l.first.unwrap(), l.last.unwrap());
        self.acked.retain(|&k, _| k < first || k > last);
    }
}

/// Applies a refresh of `r` to `held`.
fn refresh(r: &mut LogReader, held: &mut BTreeMap<u64, Item>) {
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
fn three_batches() -> (Rig, SegmentName, PathBuf, Vec<Held>) {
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

fn certain(l: &FoundLoss) -> bool {
    l.kind == LossKind::DataLost
}

/// The loss from past `kept` (none: from the first position) to the mark.
fn expected_loss(kept: Option<&Held>, m: &MarkSlot) -> FoundLoss {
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

#[test]
fn a_commit_after_a_same_boot_start_over_a_segment_shorter_than_the_mark_goes_to_the_next_segment()
{
    let (mut r, n, p, b) = three_batches();
    let m = r.mark();
    let cut = b[2].offset + 8;
    r.cut(&p, cut);
    let report = r.open();
    assert_eq!(report.rule, StartRule::SameBoot);
    assert_eq!(report.losses, [expected_loss(Some(&b[1]), &m)]);
    r.lose(&report.losses[0]);

    r.write_facts(2);
    r.assert_no_fault();
    assert_eq!(r.acked.keys().last(), Some(&(m.last_sequence + 2)));
    assert_eq!(r.mark().file_id, n.file_id + 1);
    assert_eq!(r.fs.read(&p).unwrap().len() as u64, cut);
    assert_eq!(r.positions(), r.acked);

    r.seal();
    r.assert_no_fault();
    let (sealed, sp) = r.segment(n.file_id);
    assert!(sealed.sealed);
    let bytes = r.fs.read(&sp).unwrap();
    let scanned = scan(&bytes, &identity(&sealed), ScanLimit::End).unwrap();
    let seal = scanned.seal.as_ref().expect("a seal");
    assert_eq!(seal.start, b[1].end);
    assert!(seal.file_crc_matches(&bytes));
    r.shutdown();
    r.open();
    assert_eq!(r.positions(), r.acked);
    assert_eq!(r.records().len(), 1);
}

#[test]
fn a_short_segment_is_sealed_after_its_last_kept_batch_by_the_seal_interval_without_a_commit() {
    let (mut r, n, p, b) = three_batches();
    r.cut(&p, b[1].end);
    let report = r.open();
    r.lose(&report.losses[0]);
    r.pass_seal_interval();
    r.seal();
    r.assert_no_fault();
    let (sealed, sp) = r.segment(n.file_id);
    assert!(sealed.sealed);
    let bytes = r.fs.read(&sp).unwrap();
    let scanned = scan(&bytes, &identity(&sealed), ScanLimit::End).unwrap();
    let seal = scanned.seal.as_ref().expect("a seal");
    assert_eq!((seal.start, seal.trailer.batch_count), (b[1].end, 2));
    assert!(seal.file_crc_matches(&bytes));
    r.write_facts(1);
    r.shutdown();
    let again = r.open();
    assert_eq!(r.positions(), r.acked);
    assert!(again.losses.iter().all(|l| l.recorded));
    assert_eq!(r.records().len(), 1);
}

#[test]
fn a_short_segment_with_no_whole_batch_left_takes_no_batch_and_is_not_sealed() {
    for inside in [0, 40] {
        let (mut r, n, p, b) = three_batches();
        let m = r.mark();
        r.cut(&p, HEADER + inside);
        assert!(HEADER + inside < b[0].end);
        let report = r.open();
        assert_eq!(report.losses, [expected_loss(None, &m)]);
        r.lose(&report.losses[0]);
        r.pass_seal_interval();
        r.write_facts(2);
        r.pass_seal_interval();
        r.seal();
        r.assert_no_fault();
        assert!(!r.segment(n.file_id).0.sealed);
        assert_eq!(r.fs.read(&p).unwrap().len() as u64, HEADER + inside);
        r.shutdown();
        r.open();
        assert_eq!(r.positions(), r.acked);
        assert_eq!(r.acked.keys().next(), Some(&(m.last_sequence + 1)));
        assert_eq!(r.records().len(), 1);
    }
}

#[test]
fn a_segment_cut_inside_its_header_or_to_nothing_is_reported_lost_up_to_the_mark() {
    // The last: the file is gone.
    let cuts = [Some(0), Some(1), Some(63), None];
    for (cut, boot) in cuts.into_iter().flat_map(|c| [(c, 1), (c, 2)]) {
        let (mut r, n, p, _) = three_batches();
        let m = r.mark();
        r.boot = boot;
        match cut {
            Some(len) => r.cut(&p, len),
            None => r.fs.remove_file(&p).unwrap(),
        }
        let report = r.open();
        assert_eq!(report.losses, [expected_loss(None, &m)]);
        assert_eq!(report.deleted.len(), usize::from(cut.is_some()));
        r.lose(&report.losses[0]);
        // The start moved the mark to a segment that is there (Q-13592).
        assert!(report.entry.is_some());
        assert!(r.mark().file_id > n.file_id);
        assert_eq!(r.read_all(), BTreeMap::new());
        assert_eq!(r.open().entry, None);
        r.write_facts(2);
        r.shutdown();
        r.open();
        assert!(r.acked.keys().all(|&k| k > m.last_sequence));
        assert_eq!(r.positions(), r.acked);
        assert_eq!(r.records().len(), 1);
    }
}

#[test]
fn a_start_over_a_short_segment_repeated_before_any_commit_records_the_loss_once() {
    let (mut r, _, p, b) = three_batches();
    let m = r.mark();
    r.cut(&p, b[1].end + 16);
    let first = r.open();
    for _ in 0..3 {
        r.kill();
        assert_eq!(r.open().losses, first.losses);
        assert_eq!(r.mark().last_sequence, m.last_sequence);
        assert_eq!(r.records().len(), 1);
    }
    r.lose(&first.losses[0]);
    r.write_facts(1);
    r.shutdown();
    r.open();
    assert_eq!(r.positions(), r.acked);
    assert_eq!(r.records().len(), 1);
}

/// Every fact at the positions of `items` a lookup of `r` finds, and whether it answered for the whole range.
fn look_up(r: &mut LogReader) -> (BTreeMap<u64, Item>, bool) {
    let wanted: Vec<Wanted> = (1..=3)
        .map(|series_id| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        })
        .collect();
    let l = r.lookup(&wanted, &|_, _, _| true).unwrap();
    let facts = l
        .facts
        .into_iter()
        .map(|f| (f.position.sequence, Item::Fact(f.row)))
        .collect();
    (facts, l.complete.iter().all(|&c| c))
}

#[test]
fn a_reader_over_a_short_segment_returns_the_kept_batches_and_then_the_new_ones() {
    let (_, _, _, b) = three_batches();
    for cut in [HEADER, b[0].end, b[1].end, b[2].offset + 24, b[2].end - 8] {
        // The segment read again before it is sealed, or only after.
        for unsealed in [true, false] {
            let (mut r, _, p, _) = three_batches();
            r.cut(&p, cut);
            let report = r.open();
            r.lose(&report.losses[0]);
            let mut reader = r.reader();
            let mut held = BTreeMap::new();
            refresh(&mut reader, &mut held);
            assert_eq!(held, r.acked);
            assert_eq!(look_up(&mut reader), (r.acked.clone(), true));
            r.write_facts(2);
            if unsealed {
                refresh(&mut reader, &mut held);
                assert_eq!(held, r.acked);
                assert_eq!(look_up(&mut reader), (r.acked.clone(), true));
            }
            r.seal();
            r.write_facts(1);
            refresh(&mut reader, &mut held);
            assert_eq!(held, r.acked);
            assert_eq!(look_up(&mut reader), (r.acked.clone(), true));
            assert_eq!(r.read_all(), r.acked);
        }
    }
}

#[test]
fn a_start_over_a_short_segment_cut_at_every_operation_ends_as_an_uncut_one() {
    for emptied in [false, true] {
        let (base, n, p, b) = three_batches();
        let kept = (!emptied).then_some(&b[1]);
        base.cut(&p, if emptied { 0 } else { b[2].offset + 8 });
        cut_at_every_operation(&base, n.file_id, &expected_loss(kept, &base.mark()));
    }
}

fn cut_at_every_operation(base: &Rig, file_id: u64, loss: &FoundLoss) {
    // One start, a commit, the seal and a second commit, stopped after `ops` operations.
    let run = |ops: usize| {
        let mut r = Rig::on(base.fs.snapshot());
        r.acked = base.acked.clone();
        r.lose(loss);
        r.next = 100;
        r.fs.crash_after(ops);
        if r.try_open().is_some() {
            r.write_facts(2);
            r.seal();
            if !r.fs.crashed() {
                r.write_facts(1);
            }
        }
        let crashed = r.fs.crashed();
        r.kill();
        let report = r.open();
        assert!(report.losses.iter().all(|l| l.recorded), "after {ops}");
        r.write_facts(1);
        r.seal();
        r.assert_no_fault();
        r.kill();
        r.open();
        let found = r.positions();
        for (k, item) in &r.acked {
            assert_eq!(found.get(k), Some(item), "position {k} after {ops}");
        }
        assert!(
            found
                .keys()
                .all(|k| !(loss.first.unwrap()..=loss.last.unwrap()).contains(k))
        );
        let records: Vec<_> = r.records().iter().map(|l| (l.first.1, l.last.1)).collect();
        assert_eq!(
            records,
            [(loss.first.unwrap(), loss.last.unwrap())],
            "after {ops}"
        );
        let left = r.segments().into_iter().find(|s| s.0.file_id == file_id);
        assert_eq!(
            left.map(|s| s.0.sealed),
            (loss.first != Some(1)).then_some(true),
            "after {ops}"
        );
        crashed
    };
    let mut ops = 0;
    while run(ops) {
        ops += 1;
    }
    assert!(ops > 20, "{ops} operations");
}

/// Replaces the mark file with one slot: the current mark, changed by `f`.
fn craft_mark(r: &Rig, f: impl FnOnce(&mut MarkSlot)) {
    let mut m = r.mark();
    m.counter += 1;
    f(&mut m);
    let file = r.fs.open(&r.log("MARK"), OpenMode::ReadWrite).unwrap();
    file.write_at(&encode_mark_file([Some(m), None]), 0)
        .unwrap();
}

#[test]
fn a_mark_offset_near_the_largest_value_does_not_overflow_a_start() {
    for (boot, above) in [(1, 0), (1, 3), (2, 0), (2, 3)] {
        let (mut r, _, _, b) = three_batches();
        craft_mark(&r, |m| {
            m.offset = u64::MAX - 7;
            m.last_sequence += above;
        });
        let m = r.mark();
        r.boot = boot;
        let report = r.open();
        let expected: Vec<_> = (above > 0)
            .then(|| expected_loss(Some(&b[2]), &m))
            .into_iter()
            .collect();
        assert_eq!(report.losses, expected);
        r.write_facts(2);
        r.seal();
        r.shutdown();
        r.open();
        assert!(r.acked.keys().any(|&k| k > m.last_sequence));
        assert_eq!(r.positions(), r.acked);
    }
}

#[test]
fn a_recovery_entry_with_the_largest_tail_length_does_not_overflow_a_start() {
    for boot in [1, 2] {
        let (mut r, n, p, _) = three_batches();
        let m = r.mark();
        let entry = BatchContent {
            first_sequence: m.last_sequence + 1,
            received_at: r.clock.wall(),
            items: vec![Item::from(Entry::Recovery(Recovery {
                after: m.last_sequence,
                stamp: Some(ResetStamp::new_at(m.last_sequence + 1)),
                boot_id: [boot; 16],
                tail_bytes: u64::MAX,
                readable_commits: 0,
                mark_state: MarkState::Readable,
                id_floor: 0,
                consumers: Vec::new(),
            }))],
        };
        let bytes = entry
            .encode(&identity(&n), m.offset, r.clock.wall())
            .unwrap();
        r.fs.poke(&p, m.offset as usize, &bytes);
        r.boot = boot;
        let report = r.open();
        assert!(report.entry.expect("an entry").adopted);
        r.write_facts(1);
        r.shutdown();
        r.open();
        assert_eq!(r.positions(), r.acked);
    }
}

#[test]
fn a_mark_segment_cut_to_nothing_beside_an_earlier_one_awaiting_its_seal_keeps_both_sides() {
    // The earlier segment's seal not begun, or stopped at any of its operations.
    for seal_ops in [None, Some(0), Some(1), Some(2), Some(3)] {
        let mut r = Rig::new();
        r.open();
        r.write_facts(3);
        r.write_facts(2);
        r.pass_seal_interval();
        let earlier = r.mark().file_id;
        r.write_facts(4);
        if let Some(n) = seal_ops {
            r.fs.crash_after(n);
            r.seal();
        }
        r.kill();
        let m = r.mark();
        assert_eq!(m.file_id, earlier + 1);
        assert!(!r.segment(earlier).0.sealed);
        r.cut(&r.segment(m.file_id).1, 0);

        let report = r.open();
        assert_eq!(report.losses.len(), 1, "{seal_ops:?}");
        let l = report.losses[0].clone();
        assert_eq!((l.first, l.last, l.recorded), (Some(6), Some(9), true));
        r.lose(&l);
        let mut reader = r.reader();
        let mut held = BTreeMap::new();
        refresh(&mut reader, &mut held);
        assert_eq!(held, r.acked, "{seal_ops:?}");
        r.write_facts(1);
        r.assert_no_fault();
        refresh(&mut reader, &mut held);
        assert_eq!(held, r.acked, "{seal_ops:?}");
        for boot in [1, 2] {
            r.boot = boot;
            r.kill();
            let again = r.open();
            // A batch written over old seal bytes leaves some past the mark, reported as a torn tail (Q-13590).
            assert!(
                again
                    .losses
                    .iter()
                    .all(|x| !certain(x) || x.first == l.first)
            );
            assert_eq!(r.positions(), r.acked, "{seal_ops:?}");
            assert_eq!(r.read_all(), r.acked, "{seal_ops:?}");
            assert_eq!(r.records().len(), 1, "{seal_ops:?}");
            r.write_facts(1);
        }
        r.shutdown();
        assert_eq!(r.positions(), r.acked, "{seal_ops:?}");
    }
}

/// What a generated batch holds.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Facts,
    Entries,
    Mixed,
}

/// Bytes past the mark that no call was answered for.
#[derive(Clone, Copy, Debug)]
enum Beyond {
    Nothing,
    Torn,
    Whole,
}

/// A place in the segment's image; `batch` and `at` are scaled to what the image holds.
#[derive(Clone, Copy, Debug)]
enum Place {
    Any,
    Header,
    BatchStart,
    CommitStart,
    InData,
    InCommit,
    Mark,
    JustPastMark,
}

/// `at` of 65,536 parts of `lo..=hi`.
fn within(lo: u64, hi: u64, at: u16) -> u64 {
    lo + (hi - lo + 1) * u64::from(at) / (1 << 16)
}

fn cut_length(place: Place, batch: u8, at: u16, batches: &[Held], mark: u64) -> u64 {
    let b = &batches[usize::from(batch) % batches.len()];
    let commit = b.end - COMMIT_BLOCK;
    match place {
        Place::Any => within(0, mark + 256, at),
        Place::Header => within(0, HEADER, at),
        Place::BatchStart => b.offset,
        Place::CommitStart => commit,
        Place::InData => within(b.offset + 1, commit - 1, at),
        Place::InCommit => within(commit + 1, b.end - 1, at),
        Place::Mark => mark,
        Place::JustPastMark => within(mark + 1, mark + 256, at),
    }
}

fn place() -> impl Strategy<Value = Place> {
    prop_oneof![
        3 => Just(Place::Any),
        1 => Just(Place::Header),
        2 => Just(Place::BatchStart),
        2 => Just(Place::CommitStart),
        3 => Just(Place::InData),
        3 => Just(Place::InCommit),
        1 => Just(Place::Mark),
        2 => Just(Place::JustPastMark),
    ]
}

fn batch() -> impl Strategy<Value = (Kind, usize)> {
    let kind = prop_oneof![Just(Kind::Facts), Just(Kind::Entries), Just(Kind::Mixed)];
    (kind, 1usize..=12)
}

fn items(r: &mut Rig, (kind, n): (Kind, usize)) -> Vec<Item> {
    let mut v = r.facts(n);
    for (k, item) in v.iter_mut().enumerate() {
        if matches!(kind, Kind::Entries) || matches!(kind, Kind::Mixed) && k % 3 == 1 {
            *item = alias((r.next as usize * 16 + k) as u32);
        }
    }
    v
}

proptest! {
    #[test]
    fn every_length_of_the_open_segment_opens_reports_the_loss_exactly_and_takes_readings(
        before in proptest::option::of(batch()),
        batches in proptest::collection::vec(batch(), 1..=4),
        after in proptest::collection::vec(batch(), 1..=3),
        beyond in prop_oneof![Just(Beyond::Nothing), Just(Beyond::Torn), Just(Beyond::Whole)],
        place in place(),
        which in any::<u8>(),
        at in any::<u16>(),
        new_boot in any::<bool>(),
        seal_early in any::<bool>(),
    ) {
        let mut r = Rig::new();
        r.open();
        if let Some(b) = before {
            let v = items(&mut r, b);
            r.write(v);
            r.pass_seal_interval();
            r.seal();
        }
        for b in batches {
            let v = items(&mut r, b);
            r.write(v);
        }
        r.assert_no_fault();
        // Readers that outlive the writer: one that read before the cut, one that starts after it.
        let mut readers = Vec::new();
        if !new_boot {
            let mut reader = r.reader();
            let mut held = BTreeMap::new();
            refresh(&mut reader, &mut held);
            prop_assert_eq!(&held, &r.acked);
            readers.push((reader, held));
        }
        r.kill();
        let m = r.mark();
        let (n, p) = r.segment(m.file_id);
        let written = batches_of(&r.fs.read(&p).unwrap(), &n);
        prop_assert_eq!(written.last().unwrap().end, m.offset);
        let unanswered = BatchContent {
            first_sequence: m.last_sequence + 1,
            received_at: r.clock.wall(),
            items: r.facts(2),
        };
        let bytes = unanswered.encode(&identity(&n), m.offset, r.clock.wall()).unwrap();
        match beyond {
            Beyond::Nothing => {}
            Beyond::Torn => r.fs.poke(&p, m.offset as usize, &bytes[..bytes.len() - 32]),
            Beyond::Whole => r.fs.poke(&p, m.offset as usize, &bytes),
        }
        let cut = cut_length(place, which, at, &written, m.offset);
        let image = r.fs.read(&p).unwrap();
        r.cut(&p, cut);
        if cut < HEADER {
            // The segment is deleted: a reader that read a batch of it reports it missing (Q-951).
            readers.clear();
        }

        let kept = written.iter().rfind(|b| b.end <= cut);
        let mut expected: Vec<FoundLoss> = Vec::new();
        if cut < m.offset {
            let mut l = expected_loss(kept, &m);
            if kept.is_none() {
                let first = written[0].content.first_sequence;
                (l.identity, l.first) = (first, Some(first));
            }
            r.lose(&l);
            expected.push(l);
        }
        // A new boot keeps a whole batch past the mark (rule 3); the same boot truncates it (rule 1).
        let whole = matches!(beyond, Beyond::Whole) && cut >= m.offset + bytes.len() as u64;
        if whole && new_boot {
            r.acked.extend(by_position([&unanswered]));
        }

        let lengths = r.open_lengths();
        r.boot += u8::from(new_boot);
        let report = r.open();
        let losses: Vec<_> = report.losses.iter().filter(|l| certain(l)).cloned().collect();
        prop_assert_eq!(&losses, &expected);
        let ranges: Vec<_> = r.records().iter().map(|l| (l.file_id, l.first.1, l.last.1, l.length, l.cause)).collect();
        let named: Vec<_> = expected.iter()
            .map(|l| (l.file_id, l.first.unwrap(), l.last.unwrap(), l.bytes, l.cause))
            .collect();
        prop_assert_eq!(&ranges, &named);
        prop_assert_eq!(&r.positions(), &r.acked);

        if !new_boot {
            // A reader takes what the file ends before as zeros, so until then it returns a batch that lost only
            // zero bytes, such as a commit block's flags (Q-13591).
            let mut seen = r.acked.clone();
            if let Some(b) = written.iter().find(|b| b.end > cut)
                && image[cut as usize..b.end as usize].iter().all(|&x| x == 0)
            {
                seen.extend(by_position([&b.content]));
            }
            let mut reader = r.reader();
            let mut held = BTreeMap::new();
            refresh(&mut reader, &mut held);
            prop_assert_eq!(&held, &seen);
            readers.push((reader, held));
        }

        for b in after {
            let v = items(&mut r, b);
            let n = v.len();
            let had = r.acked.len();
            r.write(v);
            r.assert_no_fault();
            prop_assert_eq!(r.acked.len(), had + n);
            prop_assert!(*r.acked.keys().last().unwrap() >= m.last_sequence + n as u64);
            r.assert_none_grew(&lengths);
            if seal_early {
                r.seal();
            }
            for (reader, held) in &mut readers {
                refresh(reader, held);
                prop_assert_eq!(&*held, &r.acked);
            }
        }
        prop_assert_eq!(&r.positions(), &r.acked);
        prop_assert_eq!(&r.read_all(), &r.acked);
        r.shutdown();
        for (reader, held) in &mut readers {
            refresh(reader, held);
            prop_assert_eq!(&*held, &r.acked);
        }
        for boot in [r.boot, r.boot + 1] {
            r.boot = boot;
            let again = r.open();
            prop_assert!(again.losses.iter().filter(|l| certain(l)).all(|l| l.recorded));
            prop_assert_eq!(r.records().len(), expected.len());
            prop_assert_eq!(&r.positions(), &r.acked);
            r.shutdown();
        }
        prop_assert_eq!(&r.read_all(), &r.acked);
    }
}
