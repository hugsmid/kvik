//! What the examination records lost, over a real manifest (self-repair A2.3; I-9, I-17, I-19, I-20).

use std::collections::HashMap;
use std::sync::Mutex;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::{FileClass, FileDescription, FileRef, kind};
use kvik_files::image::read as read_image;
use kvik_files::quarantine::Quarantine;
use kvik_files::record::Body;
use kvik_log::fs::OpenMode;
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::reseal::{PlanError, plan};
use kvik_log::scan::Tail;
use kvik_log::store::MANIFEST;

use super::loss::{LossOutcome, Recorder};
use super::tests::{Rig, SEG, STORE, T0, run, sha};
use super::*;
use crate::durable::Ordering;
use crate::durable::compact::gap::Gaps;
use crate::durable::manifest::Driver;
use crate::durable::manifest::{self, Slot};
use crate::durable::repair::copy::CopyAnswer;
use crate::durable::repair::copy::CopyOracle;
use crate::durable::repair::driver::RepairDriver;
use crate::durable::repair::segment::slot::Left;
use crate::durable::scrub::SlotSource;
use kvik_log::header::HEADER_LEN;

pub(crate) const ID: SegmentIdentity = SegmentIdentity {
    store_id: STORE,
    file_id: SEG,
    generation: 1,
};

/// The store's segments, with the copy answer a test sets in place of the attached backup's.
pub(crate) struct Judged {
    pub(crate) slot: SlotSegments,
    pub(crate) answer: Arc<Mutex<CopyAnswer>>,
}

struct Says(CopyAnswer);

impl CopyOracle for Says {
    fn answer(&self, _file: FileRef, _now: i64) -> CopyAnswer {
        self.0
    }
}

impl Segments for Judged {
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>> {
        self.slot.segment(file_id)
    }

    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        now: i64,
    ) -> Option<Result<bool, String>> {
        self.slot.quarantine(file_id, hash, now)
    }

    fn record_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        ask_copy: bool,
        now: i64,
    ) -> Option<Result<LossOutcome, String>> {
        let says = Says(*self.answer.lock().unwrap());
        let copy = ask_copy.then_some(&says as &dyn CopyOracle);
        let mut d = self.slot.slot.0.get()?.drive().ok()?;
        Some(
            d.record_segment_loss(l, copy, Default::default(), Recorder::default(), now)
                .map_err(|e| e.to_string()),
        )
    }

    fn findings(&mut self) -> Option<Left> {
        self.slot.findings()
    }

    fn drive(&mut self) -> Option<Driver> {
        self.slot.drive()
    }

    fn may_come(&self, _c: &Catalogue, _file_id: u64, _now: i64) -> bool {
        *self.answer.lock().unwrap() == CopyAnswer::MayCome
    }
}

/// A rig whose segment a real manifest lists.
pub(crate) struct Store {
    pub(crate) r: Rig,
    pub(crate) slot: Arc<Slot>,
    pub(crate) driver: Arc<RepairDriver>,
}

impl Store {
    pub(crate) fn new(name: &str) -> Self {
        Self::of(Rig::new(name))
    }

    pub(crate) fn of(r: Rig) -> Self {
        let f =
            r.fs.open(&r.dir.join(MANIFEST), OpenMode::CreateNew)
                .unwrap();
        f.write_at(&kvik_log::manifest::encode_initial(STORE, T0), 0)
            .unwrap();
        f.sync_all().unwrap();
        r.fs.sync_dir(&r.dir).unwrap();
        let slot = Self::slot_over(&r);
        let driver = Arc::new(RepairDriver::new(Default::default()));
        Self { r, slot, driver }
    }

    fn slot_over(r: &Rig) -> Arc<Slot> {
        let opening = match manifest::open(&r.fs, &r.dir, STORE) {
            Ok(o) => o,
            Err(e) => panic!("{e:?}"),
        };
        opening
            .start(
                Box::new(|| (1, 1_000)),
                Default::default(),
                kvik_log::published::Published::new(),
                Default::default(),
            )
            .slot
            .unwrap()
    }

    /// Lists the segment as the bytes on the device are now.
    pub(crate) fn list(&self) {
        self.list_as(((1, 1), (1, 12)));
    }

    pub(crate) fn list_as(&self, range: ((u32, u64), (u32, u64))) {
        let d = FileDescription {
            kind: kind::LOG_SEGMENT,
            class: FileClass::None,
            generation: 1,
            file_id: SEG,
            range: Some(range),
            hash: sha(&self.r.bytes()),
            inputs: Vec::new(),
        };
        self.append(Body::Sealed(vec![d]));
    }

    pub(crate) fn append(&self, body: Body) {
        self.slot.drive().unwrap().append(body, T0).unwrap();
    }

    /// A loss an earlier start recorded.
    pub(crate) fn recorded(
        &self,
        (first, last): (u64, u64),
        file_id: u64,
        (offset, length): (u64, u64),
    ) {
        self.append(Body::LostRange(LostRange {
            identity: (1, first),
            first: (1, first),
            last: (1, last),
            file_id,
            offset,
            length,
            cause: LossCause::TruncatedTail,
            boot_id: [1; 16],
            id_floor: 0,
            time_before: None,
            time_after: None,
            extends: false,
            stamp: None,
            positions: None,
        }));
    }

    pub(crate) fn segments(&self, attached: bool) -> SlotSegments {
        let slot = SlotSource::default();
        let _ = slot.0.set(self.slot.clone());
        let gauge: Arc<crate::durable::backup::Gauge> = Arc::default();
        gauge.attached.store(attached, Ordering::SeqCst);
        SlotSegments {
            slot,
            attached: gauge,
            latch: self.r.latch.clone(),
            by: Recorder::default(),
            driver: self.driver.clone(),
        }
    }

    /// A new process's driver.
    pub(crate) fn forget_driver(&mut self) {
        self.driver = Arc::new(RepairDriver::new(Default::default()));
    }

    /// The next process over the same files.
    pub(crate) fn restarted(self) -> Self {
        let Self { r, slot, .. } = self;
        drop(slot);
        let r = r.next_process();
        let slot = Self::slot_over(&r);
        let driver = Arc::new(RepairDriver::new(Default::default()));
        Self { r, slot, driver }
    }

    /// The next process, once the start's own rules for the side names have run.
    pub(crate) fn reopen(self) -> Self {
        let s = self.restarted();
        let mut d = s.slot.drive().unwrap();
        crate::durable::repair_copy::roll_forward(&mut d, &s.r.fs, &s.r.dir, &s.r.latch, T0)
            .unwrap();
        drop(d);
        s
    }

    /// An examination that rebuilds, every interval length as `intervals` has it.
    pub(crate) fn rebuilding(
        &self,
        attached: bool,
        intervals: HashMap<u32, kvik_log::entries::IntervalLength>,
        report: Option<crate::durable::compact::job::Reports>,
    ) -> Examine {
        let mut e = self.examine(attached);
        e.rebuild_with(rebuild::Parts {
            intervals: Box::new(move |_| Some(intervals.clone())),
            job: None,
            report,
            reread: Box::new(|_| {}),
        });
        e
    }

    pub(crate) fn examine(&self, attached: bool) -> Examine {
        self.r.examine_over(Box::new(self.segments(attached)))
    }

    pub(crate) fn held_by_check(&self) {
        self.r
            .list(self.catalogue().file(FILE).unwrap().description.hash);
        self.r.by_check();
    }

    /// One examination of the damaged segment with no backup, found by the check.
    pub(crate) fn examined(&self) -> Examine {
        self.held_by_check();
        let mut e = self.examine(false);
        run(&mut e);
        e
    }

    pub(crate) fn catalogue(&self) -> Catalogue {
        Catalogue::replay(self.image().records.iter().map(|p| &p.record)).unwrap()
    }

    pub(crate) fn image(&self) -> kvik_files::image::Image {
        read_image(&self.r.fs.read(&self.r.dir.join(MANIFEST)).unwrap(), &STORE).unwrap()
    }

    /// Every `0x23`, in order.
    pub(crate) fn losses(&self) -> Vec<LostRange> {
        let of = |b: &Body| match b {
            Body::LostRange(l) => Some(l.clone()),
            _ => None,
        };
        self.image()
            .records
            .iter()
            .filter_map(|p| of(&p.record.body))
            .collect()
    }

    pub(crate) fn quarantines(&self) -> usize {
        self.image()
            .records
            .iter()
            .filter(|p| Quarantine::from_body(&p.record.body).is_some())
            .count()
    }

    /// Cuts the file at `len`.
    pub(crate) fn cut(&self, len: u64) {
        let f = self.r.fs.open(&self.r.path(), OpenMode::ReadWrite).unwrap();
        f.set_len(len).unwrap();
        f.sync_all().unwrap();
    }

    pub(crate) fn damage(&self, batch: usize) {
        self.r
            .fs
            .poke(&self.r.path(), self.r.offsets[batch] as usize, &[0; 16]);
    }
}

pub(crate) const FILE: kvik_files::desc::FileRef = kvik_files::desc::FileRef {
    kind: kind::LOG_SEGMENT,
    file_id: SEG,
};

fn extent(l: &LostRange) -> (u64, u64) {
    (l.first.1, l.last.1)
}

#[test]
fn a_damaged_middle_batch_is_one_record_with_its_bytes_and_neighbouring_times() {
    let s = Store::new("loss-middle");
    s.list();
    s.damage(1);
    s.examined();
    let got = s.losses();
    assert_eq!(got.len(), 1);
    let (a, z) = (s.r.offsets[1], s.r.offsets[2]);
    assert_eq!((got[0].identity, extent(&got[0])), ((1, 5), (5, 8)));
    assert_eq!(
        (got[0].file_id, got[0].offset, got[0].length),
        (SEG, a, z - a)
    );
    assert_eq!(
        (got[0].time_before, got[0].time_after),
        (Some(T0), Some(T0 + 2))
    );
    assert!(!got[0].extends);
    assert_eq!(s.quarantines(), 1);
}

#[test]
fn a_damaged_last_batch_beside_an_unreadable_trailer_is_recorded_to_the_descriptions_last_position()
{
    let s = Store::new("loss-tail");
    s.list();
    s.damage(2);
    s.r.damage_seal();
    let bytes = s.r.bytes();
    let scanned = scan(&bytes, &ID, ScanLimit::End).unwrap();
    assert!(scanned.regions.is_empty(), "the scan names no region");
    assert!(matches!(scanned.tail, Some(Tail::Torn { .. })));
    let e = s.examined();
    assert_eq!(e.examined(SEG).map(Examined::row), Some(3));
    let got = s.losses();
    assert_eq!(got.len(), 1);
    assert_eq!(extent(&got[0]), (9, 12));
    let end = got[0].offset + got[0].length;
    assert_eq!((got[0].offset, end), (s.r.offsets[2], bytes.len() as u64));
}

#[test]
fn a_damaged_last_batch_ends_at_the_seal_blocks_while_the_trailer_reads() {
    let s = Store::new("loss-tail-sealed");
    s.list();
    s.damage(2);
    s.examined();
    let got = s.losses();
    assert_eq!(got.len(), 1);
    assert_eq!(extent(&got[0]), (9, 12));
    assert_eq!(got[0].offset + got[0].length, s.r.seal);
}

#[test]
fn a_segment_cut_where_a_batch_ends_loses_the_positions_after_it() {
    for batch in 0..3 {
        let s = Store::new(&format!("loss-cut-{batch}"));
        s.list();
        let at = s.r.offsets[batch];
        s.cut(at);
        let e = s.examined();
        assert_eq!(e.examined(SEG).map(Examined::row), Some(3), "cut {batch}");
        let got = s.losses();
        assert_eq!(got.len(), 1, "cut {batch}");
        assert_eq!(extent(&got[0]), (batch as u64 * 4 + 1, 12));
        assert_eq!((got[0].file_id, got[0].offset, got[0].length), (SEG, at, 0));
        assert_eq!(s.quarantines(), 1);
        run(&mut s.examine(false));
        assert_eq!(s.losses().len(), 1, "recorded once");
    }
}

#[test]
fn a_segment_cut_where_its_seal_blocks_begin_loses_no_position() {
    let s = Store::new("loss-cut-seal");
    s.list();
    s.cut(s.r.seal);
    let e = s.examined();
    assert_eq!(e.examined(SEG).map(Examined::row), Some(2));
    assert!(s.losses().is_empty());
    assert_eq!(s.quarantines(), 1);
}

#[test]
fn no_lost_position_lies_below_the_described_range() {
    let s = Store::new("loss-below");
    s.damage(1);
    let bytes = s.r.bytes();
    let report = scan(&bytes, &ID, ScanLimit::End).unwrap();
    let got = spans(&report, bytes.len() as u64, ((1, 7), (1, 12)));
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].first, got[0].last), (7, 8));
}

#[test]
fn positions_missing_with_no_bytes_before_a_batch_or_the_seal_blocks_are_not_lost() {
    let s = Store::new("loss-gap");
    let of = |range| {
        let bytes = s.r.bytes();
        let report = scan(&bytes, &ID, ScanLimit::End).unwrap();
        spans(&report, bytes.len() as u64, range).len()
    };
    assert_eq!(of(((1, 1), (1, 13))), 0, "before the seal blocks");
    s.cut(s.r.seal);
    assert_eq!(of(((1, 0), (1, 12))), 0, "before a batch");
    assert_eq!(of(((1, 1), (1, 13))), 1, "a cut");
}

#[test]
fn damage_that_grew_ends_as_one_record_holding_the_whole_region() {
    let s = Store::new("loss-grew");
    s.list();
    s.damage(1);
    s.examined();
    s.damage(2);
    let mut e = s.examine(false);
    run(&mut e);
    let got = s.losses();
    assert_eq!(got.len(), 2);
    let last = &got[1];
    assert_eq!((last.identity, extent(last)), ((1, 5), (5, 12)));
    assert!(last.extends);
    assert_eq!((last.offset, last.length), {
        (s.r.offsets[1], s.r.seal - s.r.offsets[1])
    });
    assert_eq!(s.catalogue().losses().count(), 1, "one loss");
}

#[test]
fn a_position_recorded_without_the_segments_bytes_is_recorded_again_with_them() {
    for (file_id, bytes) in [(SEG, (0, 0)), (3, (64, 4096))] {
        let s = Store::new(&format!("loss-no-bytes-{file_id}"));
        s.list();
        s.recorded((5, 8), file_id, bytes);
        s.damage(1);
        s.examined();
        let got = s.losses();
        assert_eq!(got.len(), 2, "file {file_id}");
        assert_eq!((got[1].identity, extent(&got[1])), ((1, 5), (5, 8)));
        assert!(got[1].extends && got[1].length > 0);
        assert_eq!(got[1].file_id, SEG);
    }
}

#[test]
fn a_region_a_start_sealed_over_records_nothing_new() {
    let s = Store::new("loss-4a");
    s.damage(1);
    let old = s.r.bytes();
    let p = plan(&old, &ID, &HashMap::new()).unwrap();
    s.r.restore(&p.bytes(&old));
    s.list();
    let (a, z) = (s.r.offsets[1], s.r.offsets[2]);
    s.recorded((5, 8), SEG, (a, z - a));
    let e = s.examined();
    assert_eq!(e.examined(SEG).map(Examined::row), Some(4));
    assert_eq!(s.losses().len(), 1);
    assert_eq!(s.quarantines(), 0);
}

#[test]
fn a_segment_sealed_with_a_bad_batch_is_recorded_without_a_quarantine() {
    for attached in [false, true] {
        let s = Store::new(&format!("loss-4b-{attached}"));
        s.damage(1);
        s.list();
        s.held_by_check();
        run(&mut s.examine(attached));
        assert_eq!(s.losses().len(), 1, "attached {attached}");
        assert_eq!(s.quarantines(), 0);
    }
}

#[test]
fn a_region_seen_only_through_the_cache_records_nothing() {
    for sealed_bad in [false, true] {
        let s = Store::new(&format!("loss-cache-{sealed_bad}"));
        s.r.fs.without_cache_drop(true);
        if !sealed_bad {
            s.list();
        }
        s.damage(1);
        if sealed_bad {
            s.list();
        }
        let e = s.examined();
        assert!(!e.examined(SEG).unwrap().lost.is_empty());
        assert!(s.losses().is_empty(), "sealed bad {sealed_bad}");
        assert_eq!(s.quarantines(), usize::from(!sealed_bad), "Q-10378");
    }
}

#[test]
fn nothing_is_recorded_while_the_bucket_is_unreachable() {
    let s = Store::new("loss-unreachable");
    s.list();
    s.damage(1);
    s.held_by_check();
    let answer = Arc::new(Mutex::new(CopyAnswer::MayCome));
    let mut e = s.r.examine_over(Box::new(Judged {
        slot: s.segments(true),
        answer: answer.clone(),
    }));
    for _ in 0..6 {
        run(&mut e);
        s.r.clock.advance(DESCRIBE_RETRY_MAX);
    }
    assert_eq!(s.quarantines(), 1);
    assert!(s.losses().is_empty());
    *answer.lock().unwrap() = CopyAnswer::NoCopy;
    run(&mut e);
    assert_eq!(s.losses().len(), 1, "judged lost");
    s.r.clock.advance(DESCRIBE_RETRY_MAX);
    assert_eq!(run(&mut e), 0, "asked no more");
}

#[test]
fn no_copy_is_never_assumed_from_a_missing_copy_record() {
    let s = Store::new("loss-no-copy-record");
    s.list();
    s.damage(1);
    assert!(s.catalogue().file(FILE).unwrap().deep.is_none());
    s.held_by_check();
    let mut e = s.examine(true);
    for _ in 0..6 {
        run(&mut e);
        s.r.clock.advance(DESCRIBE_RETRY_MAX);
    }
    assert_eq!(s.quarantines(), 1);
    assert!(s.losses().is_empty());
}

#[test]
fn a_finding_left_by_an_earlier_run_is_read_once_and_its_loss_recorded() {
    let s = Store::new("loss-resume");
    s.list();
    s.damage(1);
    s.held_by_check();
    run(&mut s.examine(true));
    assert!(s.losses().is_empty());
    let drops = s.r.drops();
    let mut e = s.examine(false);
    run(&mut e);
    assert_eq!(s.losses().len(), 1);
    assert_eq!(s.r.drops(), drops + 2, "the two-read rule");
    s.r.clock.advance(Duration::from_secs(86_400));
    assert_eq!(run(&mut e), 0);
}

#[test]
fn a_finding_whose_file_reads_clean_records_nothing_and_stands() {
    let s = Store::new("loss-resume-clean");
    s.list();
    let whole = s.r.bytes();
    s.damage(1);
    s.held_by_check();
    run(&mut s.examine(true));
    s.r.restore(&whole);
    let transient = s.r.transient();
    let mut e = s.examine(false);
    run(&mut e);
    assert_eq!(e.examined(SEG).map(Examined::row), Some(1));
    assert!(s.losses().is_empty());
    assert!(s.catalogue().damaged_on_hot(FILE), "not cleared");
    assert_eq!(s.r.transient(), transient);
}

#[test]
fn a_record_not_taken_is_asked_for_again_after_the_back_off() {
    let r = Rig::new("loss-retry");
    r.damage_batch();
    r.by_check();
    let again = [
        Some(Ok(LossOutcome::Covered)),
        Some(Err("injected".into())),
        Some(Ok(LossOutcome::MayCome)),
    ];
    r.cat.0.lock().unwrap().answers.extend(again);
    let asked = || r.cat.0.lock().unwrap().lost.len();
    let mut e = r.examine();
    run(&mut e);
    let mut wait = DESCRIBE_RETRY_INTERVAL;
    for n in 1..=3 {
        assert_eq!((asked(), run(&mut e)), (n, 0));
        r.clock.advance(wait - Duration::from_nanos(1));
        assert_eq!(run(&mut e), 0, "not before the wait");
        r.clock.advance(Duration::from_nanos(1));
        run(&mut e);
        wait *= 2;
    }
    assert_eq!(asked(), 4);
    r.clock.advance(DESCRIBE_RETRY_MAX);
    assert_eq!((run(&mut e), asked()), (0, 4), "recorded");
}

#[test]
fn a_slot_driven_at_the_record_rests_the_turn_and_a_conflict_examines_the_file_afresh() {
    let r = Rig::new("loss-conflict");
    r.damage_batch();
    r.by_reader();
    let answers = [None, Some(Ok(LossOutcome::Conflict))];
    r.cat.0.lock().unwrap().answers.extend(answers);
    let mut e = r.examine();
    while r.cat.0.lock().unwrap().lost.is_empty() {
        e.step();
    }
    assert_eq!(e.next(), Next::Idle, "busy");
    run(&mut e);
    assert!(e.examined(SEG).is_none());
    let drops = r.drops();
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert_eq!(r.drops(), drops + 2, "read again");
    assert_eq!(r.cat.0.lock().unwrap().lost.len(), 3);
}

#[test]
fn a_finding_is_read_again_after_the_record_met_a_conflict() {
    let r = Rig::new("loss-conflict-finding");
    r.damage_batch();
    {
        let mut c = r.cat.0.lock().unwrap();
        c.findings.insert(SEG);
        c.answers.push_back(Some(Ok(LossOutcome::Conflict)));
    }
    let mut e = r.examine();
    run(&mut e);
    assert!(e.examined(SEG).is_none());
    let drops = r.drops();
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert_eq!(r.drops(), drops + 2, "read again");
    assert_eq!(r.cat.0.lock().unwrap().lost.len(), 2);
}

/// The middle batch's one data block with no rows, every checksum recomputed: valid blocks of invalid content.
fn empty_the_middle_batch(s: &Store) {
    use kvik_log::crc::crc32c;
    let at = s.r.offsets[1] as usize;
    let mut b = s.r.bytes();
    let len = |b: &[u8], h: usize| u32::from_le_bytes(b[h + 4..h + 8].try_into().unwrap()) as usize;
    let seal = |b: &mut [u8], h: usize| {
        let body = crc32c(&b[h + 16..h + 16 + len(b, h)]);
        b[h + 8..h + 12].copy_from_slice(&body.to_le_bytes());
        let head = crc32c(&b[h..h + 12]);
        b[h + 12..h + 16].copy_from_slice(&head.to_le_bytes());
    };
    b[at + 32..at + 36].fill(0);
    seal(&mut b, at);
    let commit = at + 16 + len(&b, at).next_multiple_of(8);
    assert_eq!(b[commit], 0x0F, "one data block, then the commit");
    let covered = [
        &STORE[..],
        &SEG.to_le_bytes(),
        &(at as u64).to_le_bytes(),
        &b[at..at + 12],
    ]
    .concat();
    b[commit + 16 + 40..commit + 16 + 44].copy_from_slice(&crc32c(&covered).to_le_bytes());
    seal(&mut b, commit);
    s.r.restore(&b);
}

#[test]
fn the_recorded_cause_is_the_scans() {
    let s = Store::new("loss-cause-1");
    s.list();
    s.damage(1);
    s.examined();
    assert_eq!(s.losses()[0].cause, LossCause::Corruption);
    let s = Store::new("loss-cause-4");
    s.list();
    empty_the_middle_batch(&s);
    s.examined();
    let got = s.losses();
    assert_eq!((got.len(), extent(&got[0])), (1, (5, 8)));
    assert_eq!(got[0].cause, LossCause::InvalidContent);
}

/// One damaged stretch: the batch it starts in, where in it, and its length; and whether it zeroes or flips.
fn damage() -> impl proptest::strategy::Strategy<Value = Vec<(usize, usize, usize, bool)>> {
    let one = (0usize..3, 0usize..1 << 16, 1usize..240, proptest::bool::ANY);
    proptest::collection::vec(one, 0..4)
}

/// Where the file is cut, if it is: the start of a batch, or of the seal blocks.
fn cut() -> impl proptest::strategy::Strategy<Value = Option<usize>> {
    proptest::option::of(0usize..4)
}

/// A generated store after the examination: damage in the batches, the trailer and the header, and a cut, over losses
/// an earlier start recorded with or without the segment's bytes.
fn generated(
    spots: &[(usize, usize, usize, bool)],
    (trailer, header, sealed_bad): (bool, bool, bool),
    cut: Option<usize>,
    prior: Option<(u64, u64, bool)>,
) -> Store {
    let s = Store::new("loss-generated");
    let whole = s.r.bytes();
    if !sealed_bad {
        s.list();
    }
    for &(b, at, len, zero) in spots {
        let a = s.r.offsets[b] as usize;
        let z = s.r.offsets.get(b + 1).map_or(s.r.seal, |o| *o) as usize;
        let at = a + at % (z - a);
        let end = (at + len).min(s.r.seal as usize);
        let new: Vec<u8> = whole[at..end]
            .iter()
            .map(|x| if zero { 0 } else { !x })
            .collect();
        s.r.fs.poke(&s.r.path(), at, &new);
    }
    if trailer {
        s.r.damage_seal();
    }
    if header {
        s.r.fs.poke(&s.r.path(), 20, &[!whole[20]]);
    }
    if let Some(b) = cut {
        s.cut(s.r.offsets.get(b).map_or(s.r.seal, |o| *o));
    }
    if sealed_bad {
        s.list();
    }
    if let Some((first, more, named)) = prior {
        let last = (first + more).min(12);
        s.recorded((first, last), if named { SEG } else { 3 }, (0, 0));
    }
    s.examined();
    s
}

type Whole = (bool, bool, bool);

fn whole_file() -> impl proptest::strategy::Strategy<Value = Whole> {
    proptest::prelude::any::<Whole>()
}

fn prior() -> impl proptest::strategy::Strategy<Value = Option<(u64, u64, bool)>> {
    proptest::option::of((1u64..=12, 0u64..12, proptest::bool::ANY))
}

proptest::proptest! {
    /// I-20: every described position is in a kept batch or a recorded range naming the segment, and every byte
    /// before the old seal blocks in a kept batch or that range's bytes.
    #[test]
    fn after_the_region_records_every_position_is_held_or_recorded(
        spots in damage(), w in whole_file(), cut in cut(), prior in prior(),
    ) {
        let s = generated(&spots, w, cut, prior);
        let bytes = s.r.bytes();
        let kept = scan(&bytes, &ID, ScanLimit::End).unwrap().batches;
        let c = s.catalogue();
        for p in 1..=12u64 {
            let held = kept.iter().any(|b| {
                (b.commit.first_sequence..=b.commit.last_sequence).contains(&p)
            });
            proptest::prop_assert!(held || names_position(&c, p), "position {}", p);
        }
        let mut at = HEADER_LEN as u64;
        let end = s.r.seal.min(bytes.len() as u64);
        for (a, z) in kept.iter().map(|b| (b.offset, b.end())).chain([(end, end)]) {
            if at < a {
                proptest::prop_assert!(names_bytes(&c, at, a), "bytes {}..{}", at, a);
            }
            at = z;
        }
        if kept.len() == 3 {
            proptest::prop_assert_eq!(s.losses().len(), usize::from(prior.is_some()));
        }
    }

    /// A2.3 item 7: the rebuilt file's regions pass the job's admission, so the rebuild ends.
    #[test]
    fn after_the_region_records_the_plan_is_admitted(
        spots in damage(), w in whole_file(), cut in cut(), prior in prior(),
    ) {
        let s = generated(&spots, w, cut, prior);
        let old = s.r.bytes();
        let kept = scan(&old, &ID, ScanLimit::End).unwrap().batches.len();
        match plan(&old, &ID, &HashMap::new()) {
            Err(PlanError::Header) => proptest::prop_assert!(w.1),
            Err(PlanError::NoBatch) => proptest::prop_assert_eq!(kept, 0),
            Err(e) => proptest::prop_assert!(false, "{}", e),
            Ok(p) => {
                let new = p.bytes(&old);
                let regions = scan(&new, &ID, ScanLimit::End).unwrap().regions;
                let seal = (p.summary.first_sequence, p.summary.last_sequence, p.summary.entry_count);
                let gaps = Gaps::of(&s.catalogue(), 1, SEG);
                proptest::prop_assert!(gaps.admit(SEG, &regions, seal).is_ok(), "{:?}", regions);
            }
        }
    }
}

fn names_position(c: &Catalogue, p: u64) -> bool {
    c.losses()
        .filter(|l| l.log_spans.iter().any(|x| x.0 == SEG))
        .filter_map(|l| l.log.as_ref())
        .any(|l| (l.first.1..=l.last.1).contains(&p))
}

fn names_bytes(c: &Catalogue, start: u64, end: u64) -> bool {
    let mut r = crate::durable::loss::Regions::default();
    for &(f, o, n) in c.losses().flat_map(|l| &l.log_spans) {
        r.insert(f, o, o + n);
    }
    r.covers(SEG, start, end)
}
