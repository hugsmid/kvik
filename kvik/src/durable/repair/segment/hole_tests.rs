//! The examination of holes over a real manifest and log, stepped by hand; and in an open store.

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use kvik_files::desc::{FileClass, FileDescription, kind};
use kvik_files::image::read as read_image;
use kvik_files::record::Body;
use kvik_log::batch::SegmentIdentity;
use kvik_log::fs::{FaultOp, OpenMode};
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::LostRange;
use kvik_log::name::SegmentName;
use kvik_log::reader::Wanted;
use kvik_log::scan::{ScanLimit, scan};
use kvik_log::store::{LOG_DIR, MANIFEST};
use kvik_log::writer::Position as LogPos;

use super::super::Parts;
use super::super::loss::Recorder;
use super::*;
use crate::durable::manifest::{self, Slot};
use crate::durable::read::chunk_rig::ChunkRig;
use crate::durable::repair::driver::RepairDriver;
use crate::durable::scan::scan_below;
use crate::durable::scrub::SlotSource;
use crate::durable::start::{log_reader, read_origin};
use crate::env::{Env, ManualClock, MemFs};

#[path = "hole/consumer_property.rs"]
mod consumer_property;
#[path = "hole/consumers.rs"]
mod consumers;
#[path = "hole/listing.rs"]
pub(super) mod listing;
#[path = "hole/looks.rs"]
mod looks;
#[path = "hole/scan.rs"]
mod scan_below_seed;
#[path = "hole/store.rs"]
mod store;

/// What the records say of the segments below the harm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Kept {
    /// No segment is listed: neither the chunk job nor compaction runs.
    Unlisted,
    Listed,
    /// The first three are compacted; the later ones listed.
    Compacted,
    /// The lowest are listed, as many as [`Base::list`] is then told: those above wait for the chunk job.
    Part,
}

/// A closed store of seven sealed segments, one batch of two readings each but the first.
#[derive(Clone)]
pub(super) struct Base {
    pub(super) fs: MemFs,
    pub(super) clock: ManualClock,
    env: Env,
    dir: PathBuf,
    config: crate::StoreConfig,
    store_id: [u8; 16],
    series: Vec<u32>,
    /// Each sealed segment with its positions, but the mark's.
    pub(super) segments: Vec<(u64, (u64, u64))>,
    /// The mark's segment.
    mark: u64,
}

pub(super) fn base(name: &str, kept: Kept) -> Base {
    base_with(name, kept, |_| {})
}

/// As [`base`], `set_up` run before the first reading.
fn base_with(name: &str, kept: Kept, set_up: impl FnOnce(&ChunkRig)) -> Base {
    let mut rig = ChunkRig::with_config(&format!("hole-{name}-{kept:?}"), 2, |c| {
        c.tree.enabled = false;
    });
    set_up(&rig);
    for k in 0..7 {
        rig.seal_then(&[(0, k * 10, k as f64), (1, k * 10 + 1, 0.5)]);
        if k == 2 && kept == Kept::Compacted {
            assert!(rig.compact() > 0);
        }
    }
    rig.w.shutdown().unwrap();
    let mut b = Base {
        fs: rig.fs.snapshot(),
        clock: rig.clock.clone(),
        env: rig.config.env.clone(),
        dir: rig.dir.clone(),
        config: rig.config.clone(),
        store_id: rig.w.store_id,
        series: rig.ids.iter().map(|s| s.0).collect(),
        segments: Vec::new(),
        mark: 0,
    };
    b.env.fs = Arc::new(b.fs.clone());
    b.segments = b.sealed();
    b.mark = b.segments.pop().unwrap().0;
    assert!(b.segments.len() >= 5, "{:?}", b.segments);
    if matches!(kept, Kept::Listed | Kept::Compacted) {
        b.list(b.segments.len());
    }
    b
}

impl Base {
    /// The same store on files of its own.
    pub(super) fn fork(&self) -> Base {
        let mut b = self.clone();
        b.fs = self.fs.snapshot();
        b.clock = ManualClock::new(crate::env::Clock::wall(&self.clock));
        b.env.fs = Arc::new(b.fs.clone());
        b.env.clock = Arc::new(b.clock.clone());
        b
    }

    pub(super) fn path(&self, file_id: u64) -> PathBuf {
        crate::durable::release_executor::segment_path(&self.dir, 0, file_id)
    }

    fn id(&self, file_id: u64) -> SegmentIdentity {
        SegmentIdentity {
            store_id: self.store_id,
            file_id,
            generation: 0,
        }
    }

    fn sealed(&self) -> Vec<(u64, (u64, u64))> {
        let names = self.fs.paths().into_iter().filter_map(|p| {
            let n = SegmentName::parse(p.file_name()?.to_str()?)?;
            n.sealed.then_some(n.file_id)
        });
        names
            .map(|f| {
                let bytes = self.fs.read(&self.path(f)).unwrap();
                let s = scan(&bytes, &self.id(f), ScanLimit::End).unwrap();
                let t = s.seal.unwrap().trailer;
                (f, (t.first_sequence, t.last_sequence))
            })
            .collect()
    }

    /// Lists the lowest `n` sealed segments that no record lists, never the mark's.
    pub(super) fn list(&self, n: usize) {
        let slot = self.slot();
        let mut d = slot.wait().unwrap();
        for &(f, (first, last)) in self.segments.iter().take(n) {
            let file =
                kvik_log::writer::describe_sealed(&self.fs, &self.dir.join(LOG_DIR), &self.id(f));
            let desc = FileDescription {
                kind: kind::LOG_SEGMENT,
                class: FileClass::None,
                generation: 0,
                file_id: f,
                range: Some(((0, first), (0, last))),
                hash: file.unwrap().sha256,
                inputs: Vec::new(),
            };
            let c = d.appender().catalogue();
            if c.file(desc.file_ref()).is_none() {
                d.append(Body::Sealed(vec![desc]), 10).unwrap();
            }
        }
    }

    /// Records positions of segment `file_id` lost.
    fn lose(&self, file_id: u64, (first, last): (u64, u64)) {
        let lost = LostRange {
            identity: (0, first),
            first: (0, first),
            last: (0, last),
            file_id,
            offset: 0,
            length: 0,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            positions: None,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
        };
        let slot = self.slot();
        let mut d = slot.wait().unwrap();
        d.append(Body::LostRange(lost), 10).unwrap();
    }

    fn slot(&self) -> Arc<Slot> {
        let opening = match manifest::open(&self.fs, &self.dir, self.store_id) {
            Ok(o) => o,
            Err(e) => panic!("{e:?}"),
        };
        opening
            .start(
                Box::new(|| (0, u64::MAX)),
                Default::default(),
                kvik_log::published::Published::new(),
                Default::default(),
                Default::default(),
            )
            .slot
            .unwrap()
    }

    pub(super) fn bytes(&self, file_id: u64) -> Option<Vec<u8>> {
        self.fs.read(&self.path(file_id))
    }

    pub(super) fn zero(&self, file_id: u64) {
        let len = self.fs.read(&self.path(file_id)).unwrap().len();
        let body = vec![0; len.saturating_sub(HEADER_LEN)];
        self.fs.poke(&self.path(file_id), HEADER_LEN, &body);
    }

    pub(super) fn cut(&self, file_id: u64, len: u64) {
        let f = self.fs.open(&self.path(file_id), OpenMode::ReadWrite);
        let f = f.unwrap();
        f.set_len(len).unwrap();
        f.sync_all().unwrap();
    }

    pub(super) fn remove(&self, file_id: u64) -> Vec<u8> {
        let bytes = self.fs.read(&self.path(file_id)).unwrap();
        self.fs.remove_file(&self.path(file_id)).unwrap();
        self.fs.sync_dir(&self.dir.join(LOG_DIR)).unwrap();
        bytes
    }

    fn put(&self, file_id: u64, bytes: &[u8]) {
        let f = self.fs.open(&self.path(file_id), OpenMode::CreateNew);
        let f = f.unwrap();
        f.write_at(bytes, 0).unwrap();
        f.sync_all().unwrap();
        self.fs.sync_dir(&self.dir.join(LOG_DIR)).unwrap();
    }

    /// Opens the store's repair on these files, as a start of the process does.
    pub(super) fn start(&self, attached: bool) -> Direct {
        let latch: Arc<Latch> = Arc::default();
        let gauge: Arc<crate::durable::backup::Gauge> = Arc::default();
        gauge
            .attached
            .store(attached, std::sync::atomic::Ordering::SeqCst);
        let slot = SlotSource::default();
        let _ = slot.0.set(self.slot());
        let segments = SlotSegments {
            slot: slot.clone(),
            attached: gauge.clone(),
            latch: latch.clone(),
            by: Recorder::default(),
            driver: Arc::new(RepairDriver::new(gauge)),
        };
        let way = Arc::new(Mutex::new(Some(BTreeSet::from([self.mark]))));
        let log = LogCell::default();
        let told = way.clone();
        let _ = log.set(Box::new(move || told.lock().unwrap().clone().map(Arc::new)));
        let parts = Parts {
            fs: Arc::new(self.fs.clone()),
            dir: self.dir.clone(),
            store_id: self.store_id,
            clock: Arc::new(self.clock.clone()),
            segments: Box::new(segments.clone()),
            latch: latch.clone(),
            check: None,
        };
        let blocks: Arc<Blocks> = Arc::default();
        let records = SlotRecords {
            segments,
            log,
            blocks: blocks.clone(),
        };
        Direct {
            b: self.clone(),
            slot,
            latch,
            blocks,
            way,
            e: Examination::new(parts, records),
        }
    }

    fn sealed_names(&self) -> Vec<u64> {
        let of = |p: PathBuf| Some(SegmentName::parse(p.file_name()?.to_str()?)?.file_id);
        self.fs.paths().into_iter().filter_map(of).collect()
    }

    /// Every `0x23`, in order.
    pub(super) fn records(&self) -> Vec<LostRange> {
        let image = read_image(
            &self.fs.read(&self.dir.join(MANIFEST)).unwrap(),
            &self.store_id,
        );
        let of = |b: &Body| match b {
            Body::LostRange(l) => Some(l.clone()),
            _ => None,
        };
        let image = image.unwrap();
        let bodies = image.records.iter().map(|p| &p.record.body);
        bodies.filter_map(of).collect()
    }

    fn quarantines(&self) -> usize {
        let image = read_image(
            &self.fs.read(&self.dir.join(MANIFEST)).unwrap(),
            &self.store_id,
        );
        let image = image.unwrap();
        let bodies = image.records.iter().map(|p| &p.record.body);
        bodies
            .filter(|b| kvik_files::quarantine::Quarantine::from_body(b).is_some())
            .count()
    }

    /// The positions recorded lost.
    pub(super) fn lost(&self) -> Vec<(u64, u64)> {
        self.records()
            .iter()
            .map(|l| (l.first.1, l.last.1))
            .collect()
    }

    /// The positions that verified batches hold.
    pub(super) fn held(&self) -> Ranges {
        let mut out = Vec::new();
        for f in self.sealed_names() {
            let Some(bytes) = self.fs.read(&self.path(f)) else {
                continue;
            };
            let id = self.id(f);
            let s = scan(&bytes, &id, ScanLimit::End).unwrap();
            let of = s.batches.iter().map(|b| &b.commit);
            out.extend(of.map(|c| (c.first_sequence, c.last_sequence)));
        }
        out
    }
}

/// A started store's examination and what its readers note.
pub(super) struct Direct {
    pub(super) b: Base,
    slot: SlotSource,
    pub(super) latch: Arc<Latch>,
    pub(super) blocks: Arc<Blocks>,
    way: Arc<Mutex<Option<BTreeSet<u64>>>>,
    pub(super) e: Examination,
}

impl Direct {
    /// Reads the whole log as a start does: with a seed, by the scan below it.
    pub(super) fn read(&self, seeded: bool) {
        if seeded {
            let through = LogPos {
                generation: 0,
                sequence: self.b.segments.last().unwrap().1.1,
            };
            let stop = AtomicBool::new(false);
            scan_below(&self.b.dir, &self.b.env, through, &self.latch, &stop).unwrap();
        } else {
            let first = log_reader(&self.b.dir, &self.b.env).unwrap();
            read_origin(first, &self.b.dir, &self.b.env, usize::MAX, &self.latch).unwrap();
        }
    }

    /// Reads every fact by a lookup that notes the hole it meets; whether it was complete.
    fn lookup(&self) -> bool {
        let mut r = log_reader(&self.b.dir, &self.b.env).unwrap();
        let of = |&series_id: &u32| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        };
        let wanted: Vec<_> = self.b.series.iter().map(of).collect();
        let recorded = r.lost_ranges().to_vec();
        let lost = |f, a, z| crate::durable::loss::recorded_holds(&recorded, f, a, z);
        let l = r.lookup(&wanted, &lost).unwrap();
        if let Some(h) = l.hole {
            self.latch.note_hole(h.into());
        }
        l.complete.iter().all(|c| *c)
    }

    /// Steps until nothing is left to do at this instant.
    pub(super) fn run(&mut self) {
        for _ in 0..10_000 {
            // Idle once is a turn put off; twice is no work.
            if self.e.next() == Next::Idle && self.e.next() == Next::Idle {
                return;
            }
            self.e.step();
        }
        panic!("no end");
    }

    pub(super) fn wait(&mut self, secs: u64) {
        self.b.clock.advance(Duration::from_secs(secs));
        self.run();
    }

    fn quarantines(&self) -> usize {
        self.b.quarantines()
    }

    /// No position is lost, by the records and by what the process shows.
    fn assert_no_loss(&self) {
        assert_eq!(self.b.lost(), []);
        assert_eq!(self.latch.found(), []);
    }
}

const EACH: [Kept; 2] = [Kept::Unlisted, Kept::Listed];

#[test]
fn a_hole_is_recorded_after_two_looks_ten_seconds_apart() {
    for kept in EACH {
        let b = base("two-looks", kept);
        let (f, lost) = b.segments[2];
        b.zero(f);
        for seeded in [true, false] {
            let mut d = b.fork().start(false);
            d.read(seeded);
            d.run();
            d.assert_no_loss();
            assert_eq!(d.latch.unreadable_holes(), [f].into());
            d.wait(9);
            d.assert_no_loss();
            d.wait(1);
            assert_eq!(d.b.lost(), [lost], "{kept:?} seeded {seeded}");
            let r = &d.b.records()[0];
            let len = d.b.fs.read(&d.b.path(f)).unwrap().len() as u64;
            assert_eq!(
                (r.file_id, r.offset, r.length),
                (f, HEADER_LEN as u64, len - HEADER_LEN as u64)
            );
            d.wait(600);
            d.wait(600);
            assert!(d.latch.holes().is_empty());
            assert!(d.latch.unreadable_holes().is_empty());
            assert_eq!(d.b.lost().len(), 1, "recorded once");
            assert!(d.lookup());
        }
    }
}

#[test]
fn a_gone_unlisted_segment_is_recorded_lost_after_two_looks() {
    let b = base("gone-unlisted", Kept::Unlisted);
    let (f, lost) = b.segments[2];
    b.remove(f);
    let mut d = b.start(false);
    d.read(false);
    d.run();
    d.assert_no_loss();
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
    let r = &d.b.records()[0];
    assert_eq!((r.file_id, r.offset, r.length), (f, 0, 0));
    assert_eq!(r.cause, kvik_log::manifest::LossCause::Corruption);
    assert!(r.time_before.is_some() && r.time_after.is_some());
    assert_eq!(d.quarantines(), 0);
    // A loss with no bytes counts as recorded.
    assert_eq!(d.latch.found().len(), 1);
    assert_eq!(d.latch.found_unrecorded(&d.b.records()), []);
}

#[test]
fn two_gone_neighbours_are_one_loss_or_one_for_each_that_is_described() {
    for kept in EACH {
        let b = base("two-gone", kept);
        let ((f, x), (g, y)) = (b.segments[2], b.segments[3]);
        b.remove(f);
        b.remove(g);
        let mut d = b.start(false);
        d.read(false);
        d.run();
        d.wait(10);
        let want = match kept {
            Kept::Unlisted => vec![(f, (x.0, y.1))],
            _ => vec![(f, x), (g, y)],
        };
        let of = |l: &LostRange| (l.file_id, (l.first.1, l.last.1));
        assert_eq!(d.b.records().iter().map(of).collect::<Vec<_>>(), want);
    }
}

#[test]
fn a_gone_listed_segment_waits_while_a_copy_may_come() {
    let b = base("gone-listed", Kept::Listed);
    let (f, _) = b.segments[2];
    b.remove(f);
    let mut d = b.start(true);
    d.read(true);
    d.run();
    assert_eq!(d.quarantines(), 0, "one look says nothing");
    assert_eq!(d.latch.unreadable_holes(), [f].into());
    d.wait(10);
    assert_eq!(d.quarantines(), 1);
    assert!(d.latch.unreadable_holes().is_empty(), "the finding speaks");
    for _ in 0..5 {
        d.wait(600);
    }
    d.assert_no_loss();
    assert_eq!(d.quarantines(), 1);
}

#[test]
fn a_file_that_returns_while_a_copy_may_come_was_never_shown_lost() {
    let b = base("returns", Kept::Listed);
    let (f, _) = b.segments[2];
    let bytes = b.remove(f);
    let mut d = b.start(true);
    d.read(true);
    d.run();
    d.wait(10);
    d.assert_no_loss();
    d.b.put(f, &bytes);
    d.wait(600);
    d.wait(600);
    d.assert_no_loss();
    assert!(d.latch.holes().is_empty());
    assert!(d.lookup());
}

#[test]
fn a_finding_on_a_gone_file_reaches_its_record_after_a_restart() {
    let b = base("finding", Kept::Listed);
    let (f, lost) = b.segments[2];
    b.remove(f);
    let mut d = b.start(true);
    d.read(true);
    d.run();
    d.wait(10);
    assert_eq!((d.quarantines(), d.b.lost()), (1, vec![]));
    let b = d.b.fork();
    // No reader meets the hole, and no copy may come.
    let mut d = b.start(false);
    d.run();
    d.assert_no_loss();
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
    assert_eq!(d.quarantines(), 1);
}

#[test]
fn a_hole_served_by_compacted_files_is_never_a_loss() {
    let b = base("served", Kept::Compacted);
    for harm in [Base::zero, |b: &Base, f| drop(b.remove(f))] {
        let b = b.fork();
        let (f, (first, last)) = b.segments[1];
        harm(&b, f);
        let mut d = b.start(false);
        d.latch.note_hole(Hole {
            generation: 0,
            first,
            last,
            next: f + 1,
        });
        d.run();
        d.wait(10);
        d.wait(600);
        d.assert_no_loss();
        assert!(d.latch.holes().is_empty() && d.latch.unreadable_holes().is_empty());
    }
}

#[test]
fn an_io_error_never_makes_a_loss() {
    for kept in EACH {
        let b = base("io-error", kept);
        let (f, lost) = b.segments[2];
        b.zero(f);
        let mut d = b.start(false);
        d.read(false);
        let name = d.b.path(f);
        let name = name.file_name().unwrap().to_str().unwrap();
        d.b.fs.fail_opens(Some(name));
        for _ in 0..8 {
            d.run();
            d.wait(600);
        }
        d.assert_no_loss();
        assert_eq!(d.latch.unreadable_holes(), [f].into());
        d.b.fs.fail_opens(None);
        d.b.fs.fail_reads(Some(name));
        for _ in 0..8 {
            d.wait(600);
        }
        d.assert_no_loss();
        d.b.fs.fail_reads(None);
        d.wait(600);
        d.assert_no_loss();
        d.wait(10);
        assert_eq!(d.b.lost(), [lost], "{kept:?}: two looks after the errors");
    }
}

#[test]
fn a_look_that_may_be_the_page_caches_makes_no_loss() {
    let b = base("cache", Kept::Unlisted);
    b.zero(b.segments[2].0);
    let mut d = b.start(false);
    d.read(false);
    d.b.fs.without_cache_drop(true);
    for _ in 0..4 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
}

#[test]
fn a_segment_that_comes_back_before_the_second_look_is_withdrawn() {
    for kept in EACH {
        let b = base("comes-back", kept);
        let (f, _) = b.segments[2];
        let bytes = b.remove(f);
        let mut d = b.start(false);
        d.read(false);
        d.run();
        d.b.put(f, &bytes);
        d.wait(10);
        d.wait(600);
        d.assert_no_loss();
        assert_eq!(d.quarantines(), 0);
        assert!(d.latch.holes().is_empty() && d.latch.unreadable_holes().is_empty());
    }
}

#[test]
fn two_looks_that_differ_record_nothing() {
    for kept in EACH {
        let b = base("differ", kept);
        let (f, lost) = b.segments[2];
        let bytes = b.remove(f);
        let mut d = b.start(false);
        d.read(false);
        d.run();
        // Back, but without a body.
        d.b.put(f, &bytes[..HEADER_LEN]);
        d.wait(10);
        d.assert_no_loss();
        d.wait(9);
        d.assert_no_loss();
        d.wait(1);
        assert_eq!(d.b.lost(), [lost], "the later look counts as the first");
    }
}

#[test]
fn an_empty_log_directory_makes_no_loss() {
    for kept in EACH {
        let b = base("empty-dir", kept);
        let mut d = b.start(false);
        let (f, (first, last)) = b.segments[2];
        d.latch.note_hole(Hole {
            generation: 0,
            first,
            last,
            next: f + 1,
        });
        let log = d.b.dir.join(LOG_DIR);
        for p in b.fs.paths().into_iter().filter(|p| p.starts_with(&log)) {
            d.b.fs.remove_file(&p).unwrap();
        }
        for _ in 0..5 {
            d.run();
            d.wait(600);
        }
        d.assert_no_loss();
        assert_eq!(d.latch.unreadable_holes(), [f].into());
    }
}

#[test]
fn a_segment_waiting_for_its_seal_is_never_examined() {
    let b = base("on-way", Kept::Unlisted);
    let (f, lost) = b.segments[2];
    b.zero(f);
    let mut d = b.start(false);
    d.read(false);
    d.way.lock().unwrap().as_mut().unwrap().insert(f);
    for _ in 0..5 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
    d.way.lock().unwrap().as_mut().unwrap().remove(&f);
    d.wait(600);
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
}

#[test]
fn the_active_segment_is_never_examined() {
    let b = base("active", Kept::Unlisted);
    let mut d = b.start(false);
    d.b.fs.poke(&b.path(b.mark), HEADER_LEN + 8, &[0xa5; 8]);
    d.read(false);
    assert_eq!(d.latch.found().len(), 1, "a reader finds the damage");
    for _ in 0..4 {
        d.run();
        d.wait(600);
    }
    assert_eq!(d.b.lost(), []);
}

#[test]
fn a_store_that_cannot_write_examines_nothing() {
    let b = base("read-only", Kept::Listed);
    b.zero(b.segments[2].0);
    let mut d = b.start(false);
    d.read(false);
    *d.way.lock().unwrap() = None;
    for _ in 0..4 {
        d.run();
        d.wait(600);
    }
    d.assert_no_loss();
    assert_eq!(d.quarantines(), 0);
}

/// A loss of a compacted file covers no hole above a present segment.
#[test]
fn a_hole_under_an_abandoned_file_loss_is_still_examined() {
    let b = base("abandoned", Kept::Compacted);
    let (f, lost) = b.segments[1];
    b.zero(f);
    let slot = b.slot();
    let mut dr = slot.wait().unwrap();
    let c = dr.appender().catalogue();
    let of = |e: &&kvik_files::catalogue::FileEntry| e.description.kind == kind::COMPACTED;
    let files: Vec<_> = c.live().filter(of).map(|e| e.description.clone()).collect();
    for d in &files {
        let (first, last) = d.range.unwrap();
        let loss = LostRange {
            identity: first,
            first,
            last,
            file_id: d.file_id,
            offset: 0,
            length: 1,
            cause: kvik_log::manifest::LossCause::Corruption,
            boot_id: [0; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: Some(1),
        };
        dr.append(Body::LostRange(loss), 11).unwrap();
    }
    drop(dr);
    let before = b.lost().len();
    let mut d = b.start(false);
    for f in &files {
        d.latch
            .mark_damaged((f.generation, f.file_id), "gone".into());
    }
    d.latch.note_hole(Hole {
        generation: 0,
        first: lost.0,
        last: lost.1,
        next: f + 1,
    });
    d.run();
    d.wait(10);
    for _ in 0..4 {
        d.wait(600);
    }
    let new = &d.b.records()[before..];
    assert_eq!(new.len(), 1);
    assert_eq!((new[0].file_id, new[0].positions), (f, None));
}

#[test]
fn a_damaged_unlisted_segment_with_no_hole_is_recorded_too() {
    let b = base("middle", Kept::Unlisted);
    let (f, _) = b.segments[0];
    let bytes = b.fs.read(&b.path(f)).unwrap();
    let id = b.id(f);
    let s = scan(&bytes, &id, ScanLimit::End).unwrap();
    assert!(s.batches.len() > 1, "the definitions and the readings");
    let c = &s.batches[0].commit;
    let lost = (c.first_sequence, c.last_sequence);
    let at = s.batches[0].offset as usize;
    b.fs.poke(&b.path(f), at + 8, &[0xa5; 8]);
    let mut d = b.start(false);
    d.read(false);
    assert!(d.latch.holes().is_empty());
    d.run();
    assert_eq!(d.b.lost(), []);
    d.wait(10);
    assert_eq!(d.b.lost(), [lost]);
    assert_eq!(d.b.records()[0].offset, at as u64);
    d.b.clock.advance(Duration::from_secs(600));
    assert_eq!(d.e.holes.next(), Next::Idle, "not read again");
    d.wait(600);
    assert_eq!(d.b.lost().len(), 1);
    assert!(d.latch.unreadable_holes().is_empty());
}

#[test]
fn the_lowest_segment_gone_or_zeroed_is_recorded_from_the_first_position() {
    for kept in EACH {
        for seeded in [true, false] {
            for gone in [true, false] {
                let b = base("lowest", kept);
                let (f, lost) = b.segments[0];
                if gone {
                    b.remove(f);
                } else {
                    b.zero(f);
                }
                let mut d = b.start(false);
                d.read(seeded);
                d.run();
                d.wait(10);
                assert_eq!(lost.0, 1);
                assert_eq!(d.b.lost(), [lost], "{kept:?} {seeded} {gone}");
            }
        }
    }
}

#[test]
fn a_hole_above_a_loss_of_compacted_files_is_owed_from_the_next_position() {
    let b = base("partly-served", Kept::Compacted);
    let (f, _) = b.segments[1];
    let (g, lost) = b.segments[3];
    b.remove(f);
    b.remove(g);
    let mut d = b.start(false);
    d.latch.note_hole(Hole {
        generation: 0,
        first: b.segments[1].1.0,
        last: lost.1,
        next: g + 1,
    });
    d.run();
    d.wait(10);
    d.wait(600);
    // The segments between are read whole; only what no file holds is lost.
    assert_eq!(d.b.lost(), [lost]);
}

#[test]
fn an_append_that_fails_leaves_the_loss_shown_until_the_file_is_back() {
    let b = base("append-fails", Kept::Unlisted);
    let (f, _) = b.segments[2];
    let bytes = b.remove(f);
    let mut d = b.start(false);
    d.read(false);
    d.run();
    d.b.fs
        .fail_nth(FaultOp::Write, MANIFEST, 0, std::io::ErrorKind::Other);
    d.wait(10);
    assert_eq!(d.b.lost(), []);
    assert_eq!(d.latch.found().len(), 1);
    d.b.put(f, &bytes);
    d.wait(600);
    d.assert_no_loss();
}
