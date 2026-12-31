use std::sync::Mutex;

use kvik_files::catalogue::Catalogue;
use kvik_files::desc::kind;
use kvik_log::body::IndexRecord;
use kvik_log::content::{BatchContent, Item as LogItem};
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::OpenMode;
use kvik_log::reader::ReadEvent;
use kvik_log::scan::LossCause as ScanCause;
use kvik_log::segment::SegmentImage;
use kvik_log::writer::Position as LogPos;
use sha2::{Digest, Sha256};

use super::*;
use crate::durable::loss::Finder;
use crate::durable::manifest::Driver;
use crate::durable::repair::segment::slot::Left;
use crate::durable::scrub::{Item, Key};
use crate::env::{ManualClock, MemFs};
use crate::time::Timestamp;

pub(crate) const STORE: [u8; 16] = [9; 16];
pub(crate) const T0: i64 = 1_767_614_400_000_000_000;
pub(crate) const SEG: u64 = 5;

/// The catalogue as a test sets it.
#[derive(Clone, Default)]
pub(crate) struct Fake(pub(crate) Arc<Mutex<FakeCat>>);

#[derive(Default)]
pub(crate) struct FakeCat {
    listed: BTreeMap<u64, Listed>,
    quarantined: Vec<u64>,
    /// Appended `0x26` records, by segment.
    records: Vec<u64>,
    busy: bool,
    fail: bool,
    /// The uncleared findings it answers with.
    pub(crate) findings: BTreeSet<u64>,
    /// What each file was asked to record lost.
    pub(crate) lost: Vec<(u64, Vec<LostSpan>)>,
    /// What it is answered, in order; then recorded.
    pub(crate) answers: std::collections::VecDeque<Option<Result<LossOutcome, String>>>,
}

impl Segments for Fake {
    fn segment(&mut self, file_id: u64) -> Option<Option<Listed>> {
        let c = self.0.lock().unwrap();
        (!c.busy).then(|| c.listed.get(&file_id).copied())
    }

    fn quarantine(
        &mut self,
        file_id: u64,
        hash: [u8; 32],
        _now: i64,
    ) -> Option<Result<bool, String>> {
        let mut c = self.0.lock().unwrap();
        if c.busy {
            return None;
        }
        if c.fail {
            return Some(Err("injected".into()));
        }
        let listed = c.listed.get(&file_id).is_some_and(|l| l.hash == hash);
        if !listed || c.quarantined.contains(&file_id) {
            return Some(Ok(false));
        }
        c.quarantined.push(file_id);
        c.records.push(file_id);
        Some(Ok(true))
    }

    fn record_loss(
        &mut self,
        l: &SegmentLoss<'_>,
        _ask_copy: bool,
        _now: i64,
    ) -> Option<Result<LossOutcome, String>> {
        let mut c = self.0.lock().unwrap();
        c.lost.push((l.file_id, l.spans.to_vec()));
        c.answers
            .pop_front()
            .unwrap_or(Some(Ok(LossOutcome::Recorded(l.spans.len()))))
    }

    fn findings(&mut self) -> Option<Left> {
        let c = self.0.lock().unwrap();
        (!c.busy).then(|| Left {
            findings: c.findings.clone(),
            ..Left::default()
        })
    }

    fn drive(&mut self) -> Option<Driver> {
        None
    }

    fn may_come(&self, _c: &Catalogue, _file_id: u64, _now: i64) -> bool {
        true
    }
}

pub(crate) struct Rig {
    pub(crate) fs: MemFs,
    pub(crate) clock: ManualClock,
    pub(crate) dir: PathBuf,
    pub(crate) cat: Fake,
    pub(crate) latch: Arc<Latch>,
    pub(crate) check: Arc<Handle>,
    /// The sealed segment's batch offsets and where its seal blocks begin.
    pub(crate) offsets: Vec<u64>,
    pub(crate) seal: u64,
}

fn fact(series_id: u32, t: i64) -> LogItem {
    LogItem::Fact(FactRow {
        series_id,
        t,
        quality: Quality::Good,
        flags: FactFlags::default(),
        value: Value::F64((t as f64).to_bits()),
        changed_at: None,
    })
}

/// Three batches of facts, sealed with their index; the batch offsets and where the seal blocks begin.
fn sealed(file_id: u64) -> (Vec<u8>, Vec<u64>, u64) {
    let id = SegmentIdentity {
        store_id: STORE,
        file_id,
        generation: 1,
    };
    let mut img = SegmentImage::create_ahead(id, T0, 1 << 16).unwrap();
    img.take_into_use(1).unwrap();
    let mut offsets = Vec::new();
    for b in 0..3u64 {
        let content = BatchContent {
            first_sequence: 1 + b * 4,
            received_at: T0,
            items: (0..4).map(|i| fact(1, T0 + (b * 4 + i) as i64)).collect(),
        };
        offsets.push(
            img.append(&content.builder().unwrap(), T0 + b as i64)
                .unwrap(),
        );
    }
    let end = img
        .write_seal_blocks(vec![IndexRecord {
            series_id: 1,
            fact_count: 12,
            min_t: T0,
            max_t: T0 + 11,
        }])
        .unwrap();
    img.set_len(end);
    let bytes = img.into_bytes();
    let seal = scan(&bytes, &id, ScanLimit::End)
        .unwrap()
        .seal
        .unwrap()
        .start;
    (bytes, offsets, seal)
}

pub(crate) fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

impl Rig {
    pub(crate) fn new(name: &str) -> Self {
        Self::of(name, sealed(SEG))
    }

    /// Over a segment file, its batch offsets and where its seal blocks begin.
    pub(crate) fn of(name: &str, (bytes, offsets, seal): (Vec<u8>, Vec<u64>, u64)) -> Self {
        let r = Self {
            fs: MemFs::new(),
            clock: ManualClock::new(Timestamp(T0)),
            dir: PathBuf::from(format!("examine-unit/{name}")),
            cat: Fake::default(),
            latch: Arc::new(Latch::default()),
            check: Arc::new(Handle::default()),
            offsets,
            seal,
        };
        let p = r.path();
        r.fs.create_dir_all(p.parent().unwrap()).unwrap();
        let f = r.fs.open(&p, OpenMode::CreateNew).unwrap();
        f.write_at(&bytes, 0).unwrap();
        f.sync_all().unwrap();
        r.list(sha(&bytes));
        r
    }

    /// The same files under a process that has found nothing yet.
    pub(crate) fn next_process(self) -> Self {
        Self {
            latch: Arc::new(Latch::default()),
            check: Arc::new(Handle::default()),
            ..self
        }
    }

    pub(crate) fn path(&self) -> PathBuf {
        crate::durable::release_executor::segment_path(&self.dir, 1, SEG)
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.fs.read(&self.path()).unwrap()
    }

    pub(crate) fn list(&self, hash: [u8; 32]) {
        self.cat.0.lock().unwrap().listed.insert(
            SEG,
            Listed {
                generation: 1,
                range: Some(((1, 1), (1, 12))),
                hash,
            },
        );
    }

    pub(crate) fn hash(&self) -> [u8; 32] {
        self.cat.0.lock().unwrap().listed[&SEG].hash
    }

    /// Zero-fills the middle batch's first bytes.
    pub(crate) fn damage_batch(&self) {
        self.fs
            .poke(&self.path(), self.offsets[1] as usize, &[0; 16]);
    }

    /// Damages the last byte of the seal blocks, where no batch is.
    pub(crate) fn damage_seal(&self) {
        let bytes = self.bytes();
        let at = bytes.len() - 1;
        self.fs.poke(&self.path(), at, &[bytes[at] ^ 0xff]);
    }

    pub(crate) fn restore(&self, bytes: &[u8]) {
        self.fs.poke(&self.path(), 0, bytes);
    }

    /// Puts the segment in the check's set, as two mismatching reads do.
    pub(crate) fn by_check(&self) {
        self.check.hold_damaged(Item {
            key: Key {
                kind: kind::LOG_SEGMENT,
                generation: 1,
                file_id: SEG,
            },
            hash: self.hash(),
        });
    }

    /// A reader's find of the middle batch's region.
    pub(crate) fn by_reader(&self) {
        let region = InvalidRegion {
            start: self.offsets[1],
            end: self.offsets[2],
            last_sequence_before: Some(4),
            first_sequence_after: Some(9),
            cause: ScanCause::Corruption,
        };
        let found = Finder::default().apply(
            &[ReadEvent::Corruption {
                file_id: SEG,
                generation: 1,
                earlier: false,
                region,
                through: None,
            }],
            LogPos {
                generation: 1,
                sequence: 12,
            },
        );
        self.latch.note(&found);
    }

    pub(crate) fn examine(&self) -> Examine {
        self.examine_over(Box::new(self.cat.clone()))
    }

    pub(crate) fn examine_over(&self, segments: Box<dyn Segments>) -> Examine {
        Examine::new(Parts {
            fs: Arc::new(self.fs.clone()),
            dir: self.dir.clone(),
            store_id: STORE,
            clock: Arc::new(self.clock.clone()),
            segments,
            latch: self.latch.clone(),
            check: Some(self.check.clone()),
            rebuild: None,
        })
    }

    pub(crate) fn drops(&self) -> u64 {
        self.fs.cache_drops(&self.path())
    }

    pub(crate) fn records(&self) -> Vec<u64> {
        self.cat.0.lock().unwrap().records.clone()
    }

    pub(crate) fn transient(&self) -> u64 {
        self.check.stats(Timestamp(T0)).transient
    }
}

/// Steps until idle; the steps taken.
pub(crate) fn run(e: &mut Examine) -> usize {
    let mut n = 0;
    while e.next() != Next::Idle {
        e.step();
        n += 1;
        assert!(n < 1_000, "the examination does not settle");
    }
    n
}

#[test]
fn the_test_segment_scans_whole_and_its_damage_scans_where_put() {
    let r = Rig::new("premise");
    let id = SegmentIdentity {
        store_id: STORE,
        file_id: SEG,
        generation: 1,
    };
    assert!(
        scan(&r.bytes(), &id, ScanLimit::End)
            .unwrap()
            .regions
            .is_empty()
    );
    r.damage_seal();
    assert!(
        scan(&r.bytes(), &id, ScanLimit::End)
            .unwrap()
            .regions
            .is_empty()
    );
    let r = Rig::new("premise-batch");
    r.damage_batch();
    let regions = scan(&r.bytes(), &id, ScanLimit::End).unwrap().regions;
    assert_eq!(regions.len(), 1);
    assert!(regions[0].start >= r.offsets[1] && regions[0].end <= r.seal);
}

#[test]
fn row_1_a_whole_segment_records_nothing_withdraws_the_span_and_counts_transient() {
    for dropped in [true, false] {
        let r = Rig::new(&format!("row1-{dropped}"));
        r.fs.without_cache_drop(!dropped);
        r.by_check();
        r.by_reader();
        assert_eq!(r.latch.found().len(), 1);
        let mut e = r.examine();
        run(&mut e);
        assert_eq!(e.examined(SEG).map(Examined::row), Some(1));
        assert!(r.records().is_empty(), "nothing written");
        assert!(r.latch.found().is_empty(), "the reader's loss is withdrawn");
        assert!(r.latch.found_segments().is_empty(), "and its span");
        assert!(!r.check.holds_damaged(SEG), "it leaves the check's set");
        assert!(r.check.reasons().is_empty(), "health names nothing");
        assert_eq!(r.transient(), 1);
    }
}

#[test]
fn a_segment_that_reads_back_clean_records_nothing() {
    let r = Rig::new("clean-reader");
    r.by_reader();
    let mut e = r.examine();
    run(&mut e);
    assert_eq!(r.drops(), 1, "one device read decides a clean file");
    assert!(r.records().is_empty());
    assert!(r.cat.0.lock().unwrap().lost.is_empty(), "no 0x23");
    assert!(r.latch.found().is_empty());
    assert_eq!(r.transient(), 1);
}

#[test]
fn row_2_damage_where_no_batch_is_quarantines_with_no_region() {
    for dropped in [true, false] {
        let r = Rig::new(&format!("row2-{dropped}"));
        r.fs.without_cache_drop(!dropped);
        r.damage_seal();
        r.by_check();
        let mut e = r.examine();
        run(&mut e);
        let ex = e.examined(SEG).unwrap();
        assert_eq!(ex.row(), 2);
        assert_eq!(ex.cache_dropped, dropped);
        assert_eq!(r.records(), vec![SEG], "one 0x26");
        assert!(!r.check.holds_damaged(SEG));
        assert_eq!(r.transient(), 0);
    }
}

#[test]
fn row_3_damaged_batches_quarantine_and_keep_the_regions() {
    for dropped in [true, false] {
        let r = Rig::new(&format!("row3-{dropped}"));
        r.fs.without_cache_drop(!dropped);
        r.damage_batch();
        r.by_reader();
        let mut e = r.examine();
        run(&mut e);
        let ex = e.examined(SEG).unwrap();
        assert_eq!(ex.row(), 3);
        assert_eq!(ex.regions.len(), 1);
        assert_eq!(r.records(), vec![SEG]);
        assert_eq!(
            r.latch.found_segments(),
            vec![SEG],
            "a mismatch withdraws nothing"
        );
        assert_eq!(r.latch.found().len(), 1);
        assert_eq!(r.drops(), u64::from(dropped) * 2, "two reads, each dropped");
    }
}

#[test]
fn row_4_a_bad_batch_under_the_catalogues_hash_writes_no_quarantine() {
    for dropped in [true, false] {
        let r = Rig::new(&format!("row4-{dropped}"));
        r.fs.without_cache_drop(!dropped);
        r.damage_batch();
        r.list(sha(&r.bytes()));
        r.by_check();
        r.by_reader();
        let mut e = r.examine();
        run(&mut e);
        let ex = e.examined(SEG).unwrap();
        assert_eq!(ex.row(), 4);
        assert!(
            r.records().is_empty(),
            "the file is what the catalogue says"
        );
        assert_eq!(r.latch.found_segments(), vec![SEG], "the region stands");
        assert!(!r.check.holds_damaged(SEG));
        assert_eq!(r.transient(), 0);
    }
}

#[test]
fn the_examined_mark_reads_a_segment_once_not_each_turn() {
    let r = Rig::new("mark");
    r.damage_batch();
    r.list(sha(&r.bytes()));
    r.by_reader();
    let mut e = r.examine();
    run(&mut e);
    let drops = r.drops();
    assert!(drops > 0);
    r.clock.advance(Duration::from_secs(86_400));
    r.by_reader();
    assert_eq!(run(&mut e), 0, "no turn reads it again");
    assert_eq!(r.drops(), drops);
}

#[test]
fn a_check_finding_after_the_mark_is_examined_again() {
    let r = Rig::new("mark-check");
    r.by_reader();
    let mut e = r.examine();
    run(&mut e);
    r.damage_seal();
    r.by_check();
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert_eq!(e.examined(SEG).map(Examined::row), Some(2));
    assert_eq!(r.records(), vec![SEG]);
}

#[test]
fn a_reader_span_that_misread_once_is_decided_by_the_second_read() {
    let r = Rig::new("misread");
    let whole = r.bytes();
    r.damage_batch();
    r.by_reader();
    let mut e = r.examine();
    e.step();
    e.step();
    assert!(
        e.reading.is_some(),
        "a region on the first read reads again"
    );
    r.restore(&whole);
    run(&mut e);
    assert_eq!(e.examined(SEG).map(Examined::row), Some(1));
    assert!(r.records().is_empty(), "one bad read quarantines nothing");
    assert!(r.latch.found().is_empty());
}

#[test]
fn a_check_finding_with_the_cache_dropped_is_decided_by_one_read() {
    let r = Rig::new("check-one");
    r.damage_batch();
    r.by_check();
    let mut e = r.examine();
    run(&mut e);
    assert_eq!(r.drops(), 1);
    assert_eq!(r.records(), vec![SEG]);
}

#[test]
fn without_a_drop_one_mismatch_after_a_clean_read_decides_nothing() {
    let r = Rig::new("no-drop-mixed");
    r.fs.without_cache_drop(true);
    let whole = r.bytes();
    r.damage_batch();
    r.list(sha(&r.bytes()));
    let mut e = r.examine();
    // The catalogue's findings are asked for once, before there is anything to read.
    run(&mut e);
    r.by_reader();
    e.step();
    e.step();
    assert!(e.reading.is_some());
    r.restore(&whole);
    e.step();
    assert!(e.examined(SEG).is_none(), "one mismatching read is not two");
    assert!(r.records().is_empty());
    assert_eq!(run(&mut e), 0, "it waits before trying again");
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert_eq!(e.examined(SEG).map(Examined::row), Some(2));
    assert_eq!(r.records(), vec![SEG]);
}

#[test]
fn with_a_drop_one_mismatch_after_a_clean_read_decides_nothing() {
    let r = Rig::new("drop-mixed");
    let whole = r.bytes();
    r.damage_batch();
    r.list(sha(&r.bytes()));
    let mut e = r.examine();
    // The catalogue's findings are asked for once, before there is anything to read.
    run(&mut e);
    r.by_reader();
    e.step();
    e.step();
    assert!(e.reading.is_some());
    r.restore(&whole);
    e.step();
    assert!(e.examined(SEG).is_none(), "one mismatching read is not two");
    assert!(r.records().is_empty());
    assert_eq!(run(&mut e), 0, "it waits before trying again");
}

#[test]
fn after_row_1_a_reader_find_of_real_damage_is_examined_after_the_wait() {
    let r = Rig::new("row1-again");
    r.by_reader();
    let mut e = r.examine();
    run(&mut e);
    assert_eq!(e.examined(SEG).map(Examined::row), Some(1));
    r.damage_batch();
    r.by_reader();
    assert_eq!(run(&mut e), 0, "not before the wait");
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert_eq!(e.examined(SEG).map(Examined::row), Some(3));
    assert_eq!(r.records(), vec![SEG]);
}

#[test]
fn after_row_1_a_find_noted_after_the_withdrawal_is_withdrawn_after_the_wait() {
    let r = Rig::new("row1-late");
    r.by_reader();
    let mut e = r.examine();
    run(&mut e);
    r.by_reader();
    assert_eq!(r.latch.found().len(), 1, "a late find is latched");
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert!(
        r.latch.found().is_empty(),
        "and withdrawn by the second examination"
    );
    assert!(r.records().is_empty());
}

#[test]
fn an_io_error_decides_nothing_and_is_tried_again_after_the_wait() {
    let r = Rig::new("eio");
    r.damage_batch();
    r.by_check();
    r.fs.fail_reads(Some("examine-unit/eio"));
    let mut e = r.examine();
    run(&mut e);
    assert!(e.examined(SEG).is_none());
    assert!(r.records().is_empty());
    assert!(r.check.holds_damaged(SEG), "still the check's");
    r.fs.fail_reads(None);
    assert_eq!(run(&mut e), 0);
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert_eq!(r.records(), vec![SEG]);
}

#[test]
fn a_busy_slot_or_a_failed_append_records_later_and_once() {
    let r = Rig::new("busy");
    r.damage_batch();
    r.by_check();
    r.cat.0.lock().unwrap().busy = true;
    let mut e = r.examine();
    e.step();
    assert_eq!(e.next(), Next::Idle, "a driven slot rests the turn");
    r.cat.0.lock().unwrap().busy = false;
    r.cat.0.lock().unwrap().fail = true;
    run(&mut e);
    assert!(r.records().is_empty());
    assert!(e.examined(SEG).is_none(), "a failed append is no decision");
    r.cat.0.lock().unwrap().fail = false;
    r.clock.advance(DESCRIBE_RETRY_INTERVAL);
    run(&mut e);
    assert_eq!(r.records(), vec![SEG]);
    r.by_check();
    run(&mut e);
    assert_eq!(r.records(), vec![SEG], "a named file gets no second record");
}

#[test]
fn a_slot_driven_when_a_readers_find_is_decided_records_it_once_the_slot_is_free() {
    let r = Rig::new("busy-at-record");
    r.damage_batch();
    r.by_reader();
    let mut e = r.examine();
    e.step();
    r.cat.0.lock().unwrap().busy = true;
    run(&mut e);
    assert!(
        e.examined(SEG).is_some(),
        "decided while the slot is driven"
    );
    assert!(r.records().is_empty());
    r.cat.0.lock().unwrap().busy = false;
    run(&mut e);
    assert_eq!(r.records(), vec![SEG]);
    assert_eq!(r.cat.0.lock().unwrap().lost.len(), 1);
}

#[test]
fn a_segment_no_longer_listed_is_not_read() {
    let r = Rig::new("unlisted");
    r.cat.0.lock().unwrap().listed.clear();
    r.by_reader();
    let mut e = r.examine();
    run(&mut e);
    assert_eq!(r.drops(), 0);
    assert!(e.examined(SEG).is_none());
    assert_eq!(r.latch.found().len(), 1, "the span stands");
}

#[test]
fn a_finder_takes_the_latchs_withdrawal_once_and_forgets_only_that_segment() {
    let r = Rig::new("follow");
    let mut finder = Finder::default();
    let region = |file_id| ReadEvent::Corruption {
        file_id,
        generation: 1,
        earlier: false,
        region: InvalidRegion {
            start: 64,
            end: 128,
            last_sequence_before: Some(file_id * 10),
            first_sequence_after: Some(file_id * 10 + 5),
            cause: ScanCause::Corruption,
        },
        through: None,
    };
    let at = LogPos {
        generation: 1,
        sequence: 100,
    };
    let found = finder.apply(&[region(SEG), region(SEG + 1)], at);
    r.latch.note(&found);
    assert_eq!(finder.losses(&[]).len(), 2);
    r.latch.withdraw(SEG);
    assert_eq!(r.latch.found().len(), 1);
    finder.follow(&r.latch);
    let left = finder.losses(&[]);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].file_id, Some(SEG + 1));
    finder.follow(&r.latch);
    assert_eq!(finder.losses(&[]).len(), 1);
}

proptest::proptest! {
    /// A1.3's table over generated damage: the row is the one the bytes' hash and scan give, a `0x26` is written for
    /// rows 2 and 3 only, and only row 1 withdraws the reader's span.
    #[test]
    fn the_decision_is_the_tables_row_for_the_bytes_on_the_device(
        at in 0usize..4096,
        len in 1usize..96,
        sealed_bad in proptest::bool::ANY,
        dropped in proptest::bool::ANY,
        reader in proptest::bool::ANY,
    ) {
        let r = Rig::new("generated");
        r.fs.without_cache_drop(!dropped);
        let whole = r.bytes();
        let at = at % whole.len();
        let len = len.min(whole.len() - at);
        let damaged: Vec<u8> = whole[at..at + len].iter().map(|b| !b).collect();
        r.fs.poke(&r.path(), at, &damaged);
        if sealed_bad {
            r.list(sha(&r.bytes()));
        }
        if reader {
            r.by_reader();
        } else {
            r.by_check();
        }
        let id = SegmentIdentity { store_id: STORE, file_id: SEG, generation: 1 };
        let bytes = r.bytes();
        let s = scan(&bytes, &id, ScanLimit::End);
        // A batch missing from the scan is damage where a batch is, though the scan calls the last one its tail.
        let whole = s.as_ref().map_or(true, |s| s.regions.is_empty() && s.batches.len() == 3);
        let regions = s.map(|s| s.regions).unwrap_or_default();
        let want = match (sha(&bytes) == r.hash(), whole) {
            (true, true) => 1,
            (false, true) => 2,
            (false, false) => 3,
            (true, false) => 4,
        };
        let mut e = r.examine();
        run(&mut e);
        let ex = e.examined(SEG).expect("decided");
        proptest::prop_assert_eq!(ex.row(), want);
        proptest::prop_assert_eq!(&ex.regions, &regions);
        proptest::prop_assert_eq!(r.records().len(), usize::from(want == 2 || want == 3));
        // I-17: a loss only from rows 3 and 4, and never from bytes that may be the page cache's (Q-10378).
        let lost = r.cat.0.lock().unwrap().lost.len();
        proptest::prop_assert_eq!(lost, usize::from(dropped && !ex.lost.is_empty()));
        proptest::prop_assert!(want >= 3 || ex.lost.is_empty());
        proptest::prop_assert_eq!(r.latch.found_segments().is_empty(), !reader || want == 1);
        proptest::prop_assert!(!r.check.holds_damaged(SEG));
    }
}

#[test]
fn without_a_drop_a_check_mismatch_is_read_again_and_the_second_read_decides() {
    let r = Rig::new("no-drop-check");
    r.fs.without_cache_drop(true);
    let whole = r.bytes();
    r.damage_batch();
    r.by_check();
    let mut e = r.examine();
    e.step();
    e.step();
    assert!(
        e.reading.is_some(),
        "a mismatch through the cache reads again"
    );
    r.restore(&whole);
    run(&mut e);
    assert_eq!(e.examined(SEG).map(Examined::row), Some(1));
    assert!(r.records().is_empty());
}
