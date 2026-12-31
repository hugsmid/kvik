use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::parts_and_lookup::{fact, names, reader, store};
use crate::block::encode_block;
use crate::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use crate::manifest::{
    LossCause, LostRange, RECORD_LOST_RANGE, RECORD_RESIDENCE, RECORD_SEALED, encode_record,
    read_manifest,
};
use crate::name::SegmentName;
use crate::reader::{LogReader, ReadEvent, ReaderConfig, ReaderError, Wanted, Within};
use crate::writer::{Position, SystemClock};

mod gone;
mod gone_lookups;
mod holes;
mod released;
mod segment_search;
mod voided_tail;
pub(super) mod withdrawn;

const STORE: [u8; 16] = [1; 16];

fn manifest_path() -> PathBuf {
    Path::new("s").join(crate::store::MANIFEST)
}

fn segment_path(n: SegmentName) -> PathBuf {
    Path::new("s")
        .join(crate::store::LOG_DIR)
        .join(n.to_string())
}

fn manifest(fs: &MemFs) -> Vec<u8> {
    let f = fs.open(&manifest_path(), OpenMode::Read).unwrap();
    let mut b = vec![0u8; f.len().unwrap() as usize];
    f.read_at(&mut b, 0).unwrap();
    b
}

/// Appends a record of `record_type` with field list `fields`, one epoch above the last.
pub(super) fn append(fs: &MemFs, record_type: u8, fields: &[(u16, Vec<u8>)]) {
    let bytes = manifest(fs);
    let epoch = read_manifest(&bytes, &STORE).unwrap().last_epoch() + 1;
    let mut body = Vec::new();
    body.extend_from_slice(&epoch.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0i64.to_le_bytes());
    for (id, v) in fields {
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(v.len() as u16).to_le_bytes());
        body.extend_from_slice(v);
    }
    let mut block = Vec::new();
    encode_block(record_type, 0, &body, &mut block).unwrap();
    let f = fs.open(&manifest_path(), OpenMode::ReadWrite).unwrap();
    f.write_at(&block, bytes.len() as u64).unwrap();
    f.sync_all().unwrap();
}

/// A log segment's A.14 file description.
pub(super) fn description(n: SegmentName) -> Vec<u8> {
    let mut b = vec![0u8; 80];
    b[0] = 1;
    b[2] = 1;
    b[4..8].copy_from_slice(&n.generation.to_le_bytes());
    b[8..16].copy_from_slice(&n.file_id.to_le_bytes());
    b[16..20].copy_from_slice(&n.generation.to_le_bytes());
    b[28..32].copy_from_slice(&n.generation.to_le_bytes());
    b
}

/// `record_released` with each segment's description carrying its last sequence, so the record bounds the prefix.
pub(super) fn record_released_through(fs: &MemFs, segs: &[(SegmentName, u64)]) {
    let mut fields: Vec<_> = segs
        .iter()
        .map(|&(n, last)| {
            let mut d = description(n);
            d[32..40].copy_from_slice(&last.to_le_bytes());
            (1, d)
        })
        .collect();
    fields.push((2, vec![1]));
    append(fs, RECORD_RESIDENCE, &fields);
}

/// [`record_released`] of a description that carries no range.
pub(super) fn record_released_unranged(fs: &MemFs, n: SegmentName) {
    let mut d = description(n);
    d[2] = 0;
    append(fs, RECORD_RESIDENCE, &[(1, d), (2, vec![1])]);
}

pub(super) fn list_sealed(fs: &MemFs, segs: &[SegmentName]) {
    let fields: Vec<_> = segs.iter().map(|&n| (1, description(n))).collect();
    append(fs, RECORD_SEALED, &fields);
}

pub(super) fn record_released(fs: &MemFs, segs: &[SegmentName]) {
    let mut fields: Vec<_> = segs.iter().map(|&n| (1, description(n))).collect();
    fields.push((2, vec![1]));
    append(fs, RECORD_RESIDENCE, &fields);
}

pub(super) fn record_lost(fs: &MemFs, file_id: u64, first: u64, last: u64) {
    record_lost_in(fs, 0, file_id, (first, last));
}

pub(super) fn record_lost_in(fs: &MemFs, g: u32, file_id: u64, (first, last): (u64, u64)) {
    let bytes = manifest(fs);
    let epoch = read_manifest(&bytes, &STORE).unwrap().last_epoch() + 1;
    let l = LostRange {
        identity: (g, first),
        first: (g, first),
        last: (g, last),
        file_id,
        offset: 64,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [1; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    };
    let block = encode_record(RECORD_LOST_RANGE, epoch, 0, 0, Some(&l));
    let f = fs.open(&manifest_path(), OpenMode::ReadWrite).unwrap();
    f.write_at(&block, bytes.len() as u64).unwrap();
    f.sync_all().unwrap();
}

/// Each segment's first and last sequence by file id.
type Spans = BTreeMap<u64, (u64, u64)>;

/// [`Spans`] from one plain refresh.
fn spans(fs: &Arc<MemFs>) -> Spans {
    let mut out: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
    for e in reader(fs, 90).refresh().unwrap().events {
        if let ReadEvent::Batch(b) = e {
            let s = out
                .entry(b.file_id)
                .or_insert((b.first.sequence, b.last.sequence));
            s.1 = b.last.sequence;
        }
    }
    out
}

fn holes(events: &[ReadEvent]) -> Vec<(u64, u64, u64)> {
    events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Hole {
                file_id,
                first,
                last,
            } => Some((*file_id, first.sequence, last.sequence)),
            _ => None,
        })
        .collect()
}

fn facts(events: &[ReadEvent]) -> usize {
    events
        .iter()
        .map(|e| match e {
            ReadEvent::Batch(b) => b.content.items.len(),
            _ => 0,
        })
        .sum()
}

fn wanted() -> Vec<Wanted> {
    (0..20)
        .map(|series_id| Wanted {
            series_id,
            from: i64::MIN,
            to: i64::MAX,
        })
        .collect()
}

fn complete(r: &mut LogReader) -> bool {
    let lost = |_, _, _| false;
    let got = r
        .lookup_within(&wanted(), &lost, Within::default())
        .unwrap();
    got.complete.iter().all(|&c| c)
}

/// A sealed store of at least five segments with the writer stopped, its segments and spans.
fn stopped() -> (Arc<MemFs>, Vec<SegmentName>, Spans) {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let all: Vec<_> = names(&fs).into_iter().filter(|n| n.sealed).collect();
    assert!(all.len() >= 5, "{all:?}");
    let spans = spans(&fs);
    (fs, all, spans)
}

#[test]
fn a_hole_before_the_next_segments_base_is_probed_then_reported_never_silent() {
    let (fs, all, spans) = stopped();
    let whole = facts(&reader(&fs, 41).refresh().unwrap().events);
    let gone = all[2];
    let (first, last) = spans[&gone.file_id];
    fs.remove_file(&segment_path(gone)).unwrap();
    let mut r = reader(&fs, 42);
    let u = r.refresh().unwrap();
    assert_eq!(holes(&u.events), [(all[3].file_id, first, last)]);
    assert!(
        facts(&u.events) < whole && facts(&u.events) > 0,
        "it reads on"
    );
    assert!(holes(&r.refresh().unwrap().events).is_empty(), "once");
}

#[test]
fn a_caught_up_pass_reports_a_hole_where_a_segment_it_never_read_is_gone() {
    let (fs, log) = store(60);
    let mut r = reader(&fs, 43);
    assert!(holes(&r.refresh().unwrap().events).is_empty());
    let before: Vec<_> = names(&fs).iter().map(|n| n.file_id).collect();
    for k in 60..300 {
        let items = (0..20).map(|i| fact(i, k, k as u64)).collect();
        log.submit(items).unwrap().wait().unwrap();
    }
    log.shutdown().unwrap();
    let spans = spans(&fs);
    let new: Vec<_> = names(&fs)
        .into_iter()
        .filter(|n| n.sealed && !before.contains(&n.file_id))
        .collect();
    assert!(new.len() >= 3, "{new:?}");
    let gone = new[1];
    fs.remove_file(&segment_path(gone)).unwrap();
    let (first, last) = spans[&gone.file_id];
    let u = r.refresh().unwrap();
    assert_eq!(holes(&u.events), [(new[2].file_id, first, last)]);
}

#[test]
fn a_hole_a_recorded_loss_covers_is_not_reported() {
    let (fs, all, spans) = stopped();
    let gone = all[2];
    let (first, last) = spans[&gone.file_id];
    fs.remove_file(&segment_path(gone)).unwrap();
    record_lost(&fs, gone.file_id, first, last - 1);
    assert_eq!(holes(&reader(&fs, 44).refresh().unwrap().events).len(), 1);
    record_lost(&fs, gone.file_id, last, last);
    let mut r = reader(&fs, 45);
    assert!(holes(&r.refresh().unwrap().events).is_empty());
    assert!(complete(&mut r));
}

#[test]
fn a_range_read_over_an_unexplained_hole_is_incomplete() {
    let (fs, all, _) = stopped();
    assert!(complete(&mut reader(&fs, 46)));
    fs.remove_file(&segment_path(all[2])).unwrap();
    let mut r = reader(&fs, 47);
    for _ in 0..2 {
        assert!(!complete(&mut r));
    }
}

/// A listing of `log/` that lacks the names in `hidden` on its first read only.
#[derive(Debug)]
struct Once {
    inner: Arc<MemFs>,
    hidden: Mutex<Vec<String>>,
    listed: AtomicBool,
}

impl Fs for Once {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut v = self.inner.read_dir(path)?;
        if path.ends_with(crate::store::LOG_DIR) && !self.listed.swap(true, Ordering::SeqCst) {
            let hidden = self.hidden.lock().unwrap();
            v.retain(|e| !hidden.iter().any(|h| e.name.contains(h.as_str())));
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
    fn space(&self, path: &Path) -> io::Result<crate::fs::Space> {
        self.inner.space(path)
    }
}

#[test]
fn a_first_pass_whose_listing_lacks_the_lowest_segments_reads_them() {
    let (fs, all, _) = stopped();
    let whole = facts(&reader(&fs, 48).refresh().unwrap().events);
    let stem = |n: SegmentName| format!("{:08x}-{:016x}.", n.generation, n.file_id);
    let once = Arc::new(Once {
        inner: fs.clone(),
        hidden: Mutex::new(vec![stem(all[0]), stem(all[1])]),
        listed: AtomicBool::new(false),
    });
    let mut r = LogReader::open(ReaderConfig::new(
        "s",
        once,
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [49; 16],
    ))
    .unwrap();
    let u = r.refresh().unwrap();
    assert!(holes(&u.events).is_empty());
    assert_eq!(facts(&u.events), whole);
}

#[test]
fn a_listed_segment_absent_between_two_present_ones_is_segment_missing() {
    let (fs, all, _) = stopped();
    list_sealed(&fs, &all);
    fs.remove_file(&segment_path(all[2])).unwrap();
    let mut r = reader(&fs, 50);
    assert!(
        matches!(r.refresh(), Err(ReaderError::SegmentMissing { file_id }) if file_id == all[2].file_id),
        "the pass"
    );
    assert!(!complete(&mut reader(&fs, 51)), "the range read");
}

/// Q-11662: a missing segment's positions all served by the caller leave a range read complete; one short is not.
#[test]
fn a_hole_the_caller_serves_through_its_end_leaves_range_reads_complete() {
    for listed in [false, true] {
        let (fs, all, spans) = stopped();
        if listed {
            list_sealed(&fs, &all);
        }
        fs.remove_file(&segment_path(all[2])).unwrap();
        let last = spans[&all[2].file_id].1;
        let mut r = reader(&fs, 50);
        r.serve_through(&[(0, last - 1)].into());
        assert!(!complete(&mut r), "{listed}");
        r.serve_through(&[(0, last)].into());
        assert!(complete(&mut r), "{listed}");
        r.serve_through(&[(1, last)].into());
        assert!(!complete(&mut r), "{listed}");
    }
}

/// Q-7092: a listed prefix that is gone is released by its record, and a hole without one.
#[test]
fn the_lowest_listed_segment_gone_is_a_hole() {
    for with_record in [false, true] {
        let (fs, all, spans) = stopped();
        list_sealed(&fs, &all);
        if with_record {
            record_released(&fs, &all[..2]);
        }
        let kept: usize = facts(&reader(&fs, 52).refresh().unwrap().events);
        for &n in &all[..2] {
            fs.remove_file(&segment_path(n)).unwrap();
        }
        let mut r = reader(&fs, 53);
        let u = r.refresh().unwrap();
        let lost = spans[&all[1].file_id].1;
        let hole = [(all[2].file_id, 1, lost)];
        assert_eq!(holes(&u.events), &hole[usize::from(with_record)..]);
        let first = u.events.iter().find_map(|e| match e {
            ReadEvent::Batch(b) => Some(b.first),
            _ => None,
        });
        assert_eq!(
            first,
            Some(Position {
                generation: 0,
                sequence: spans[&all[2].file_id].0
            })
        );
        assert!(facts(&u.events) < kept);
        assert_eq!(complete(&mut r), with_record);
        // Positions the caller serves need no record.
        r.serve_through(&[(0, lost)].into());
        assert!(complete(&mut r), "{with_record}");
    }
}

#[test]
fn an_unlisted_lowest_segment_that_is_gone_is_a_hole() {
    let (fs, all, spans) = stopped();
    fs.remove_file(&segment_path(all[0])).unwrap();
    let mut r = reader(&fs, 54);
    let (_, last) = spans[&all[0].file_id];
    assert_eq!(
        holes(&r.refresh().unwrap().events),
        [(all[1].file_id, 1, last)]
    );
}

#[test]
fn one_header_read_for_each_segment_first_met_and_none_after() {
    let (fs, log) = store(150);
    let mut r = reader(&fs, 55);
    let count = |r: &LogReader| r.verified.header_reads.load(Ordering::Relaxed);
    r.refresh().unwrap();
    let met = names(&fs).iter().filter(|n| n.sealed).count() as u64 + 1;
    assert_eq!(count(&r), met);
    r.refresh().unwrap();
    assert!(complete(&mut r));
    assert_eq!(count(&r), met, "none after");
    let sealed = |fs: &MemFs| names(fs).iter().filter(|n| n.sealed).count() as u64;
    let before = sealed(&fs);
    for k in 150..300 {
        let items = (0..20).map(|i| fact(i, k, k as u64)).collect();
        log.submit(items).unwrap().wait().unwrap();
    }
    let added = sealed(&fs) - before;
    assert!(added >= 2);
    r.refresh().unwrap();
    assert_eq!(count(&r), met + added);
    log.shutdown().unwrap();
}

#[derive(Debug)]
struct Counting {
    inner: Arc<MemFs>,
    manifest_opens: std::sync::atomic::AtomicU64,
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        if path.ends_with(crate::store::MANIFEST) {
            self.manifest_opens.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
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

#[test]
fn set_aside_batches_of_a_restored_generation_raise_no_hole() {
    use crate::setaside::{RestoredEnd, SetAside};
    let (fs, all, spans) = stopped();
    let mid = spans[&all[1].file_id].0 + 1;
    let mut cfg = ReaderConfig::new(
        "s",
        fs.clone(),
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [60; 16],
    );
    cfg.set_aside = SetAside::new(vec![RestoredEnd {
        generation: 1,
        end: (0, mid),
    }]);
    let mut r = LogReader::open(cfg).unwrap();
    let u = r.refresh().unwrap();
    assert!(holes(&u.events).is_empty(), "{:?}", holes(&u.events));
}

fn started_after_two_with_three_gone(listed: bool) -> Result<crate::reader::Update, ReaderError> {
    let (fs, all, spans) = stopped();
    if listed {
        list_sealed(&fs, &all);
    }
    let after = Position {
        generation: 0,
        sequence: spans[&all[1].file_id].1,
    };
    let mut r = reader(&fs, 61);
    assert!(r.start_after(after).unwrap());
    fs.remove_file(&segment_path(all[2])).unwrap();
    r.refresh()
}

#[test]
fn a_listed_segment_absent_between_two_present_ones_is_segment_missing_for_a_reader_started_after_a_position()
 {
    let got = started_after_two_with_three_gone(true);
    assert!(
        matches!(got, Err(ReaderError::SegmentMissing { .. })),
        "{got:?}"
    );
}

#[test]
fn an_unlisted_segment_absent_between_two_present_ones_is_a_hole_for_a_reader_started_after_a_position()
 {
    let u = started_after_two_with_three_gone(false).unwrap();
    assert_eq!(holes(&u.events).len(), 1);
}

#[test]
fn a_reader_started_inside_a_recorded_prefix_released_before_its_first_pass_is_released() {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let (first, last) = spans[&all[1].file_id];
    assert!(
        last > first,
        "the second segment holds positions above the seed"
    );
    let after = Position {
        generation: 0,
        sequence: first,
    };
    let mut r = reader(&fs, 63);
    assert!(r.start_after(after).unwrap());
    record_released(&fs, &all[..2]);
    fs.remove_file(&segment_path(all[0])).unwrap();
    fs.remove_file(&segment_path(all[1])).unwrap();
    let got = r.refresh();
    assert!(
        matches!(got, Err(ReaderError::Released { .. })),
        "seed after {first}, prefix ends {last}: {:?}",
        got.map(|u| holes(&u.events))
    );
}

#[test]
fn a_reader_started_inside_a_segment_removed_without_a_record_finds_it_missing() {
    let (fs, all, spans) = stopped();
    list_sealed(&fs, &all);
    let after = Position {
        generation: 0,
        sequence: spans[&all[1].file_id].0,
    };
    let mut r = reader(&fs, 64);
    assert!(r.start_after(after).unwrap());
    fs.remove_file(&segment_path(all[0])).unwrap();
    fs.remove_file(&segment_path(all[1])).unwrap();
    let got = r.refresh();
    assert!(
        matches!(got, Err(ReaderError::SegmentMissing { file_id }) if file_id == all[1].file_id),
        "{:?}",
        got.map(|u| holes(&u.events))
    );
}

#[test]
fn released_met_by_a_pass_ends_the_cuts_below_its_record() {
    let (fs, all, _) = stopped();
    list_sealed(&fs, &all);
    let mut r = reader(&fs, 92);
    let (_, more) = r.refresh_some(1).unwrap();
    assert!(more);
    let cut = r.hold();
    r.check_cut(cut.id).unwrap();
    record_released(&fs, &all[..2]);
    fs.remove_file(&segment_path(all[0])).unwrap();
    fs.remove_file(&segment_path(all[1])).unwrap();
    let got = r.refresh();
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let ended = r.check_cut(cut.id);
    assert!(matches!(ended, Err(ReaderError::CutEnded(_))), "{ended:?}");
}

#[test]
fn a_range_read_over_a_recorded_loss_reads_the_manifest_once_and_not_after() {
    let (fs, all, spans) = stopped();
    let gone = all[2];
    let (first, last) = spans[&gone.file_id];
    fs.remove_file(&segment_path(gone)).unwrap();
    record_lost(&fs, gone.file_id, first, last);
    let counting = Arc::new(Counting {
        inner: fs.clone(),
        manifest_opens: std::sync::atomic::AtomicU64::new(0),
    });
    let mut r = LogReader::open(ReaderConfig::new(
        "s",
        counting.clone(),
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [62; 16],
    ))
    .unwrap();
    r.refresh().unwrap();
    assert!(complete(&mut r));
    for _ in 0..3 {
        let before = counting.manifest_opens.load(Ordering::SeqCst);
        assert!(complete(&mut r));
        assert_eq!(counting.manifest_opens.load(Ordering::SeqCst), before);
    }
}

#[test]
fn a_restored_generations_lowest_segment_gone_is_a_hole_from_its_first_position() {
    use crate::setaside::{RestoredEnd, SetAside};
    let (fs, all, spans) = stopped();
    for &n in &all {
        let moved = SegmentName { generation: 1, ..n };
        fs.rename(&segment_path(n), &segment_path(moved)).unwrap();
        let f = fs.open(&segment_path(moved), OpenMode::ReadWrite).unwrap();
        let mut head = [0u8; crate::header::HEADER_LEN];
        f.read_at(&mut head, 0).unwrap();
        let mut h = crate::header::FileHeader::decode(&head).unwrap();
        h.generation = 1;
        f.write_at(&h.encode(), 0).unwrap();
    }
    fs.remove_file(&segment_path(SegmentName {
        generation: 1,
        ..all[0]
    }))
    .unwrap();
    let mut cfg = ReaderConfig::new(
        "s",
        fs.clone(),
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [64; 16],
    );
    cfg.set_aside = SetAside::new(vec![RestoredEnd {
        generation: 1,
        end: (0, u64::MAX),
    }]);
    let mut r = LogReader::open(cfg).unwrap();
    let (_, last) = spans[&all[0].file_id];
    // Only the first: the batches here keep generation 0, so nothing is taken in generation 1.
    assert_eq!(
        holes(&r.refresh().unwrap().events).first(),
        Some(&(all[1].file_id, 1, last))
    );
}

fn started_after_two_with_one_released_and_three_gone(
    record: bool,
) -> Result<crate::reader::Update, ReaderError> {
    let (fs, all, spans) = stopped();
    if !record {
        list_sealed(&fs, &all[..1]);
    }
    let after = Position {
        generation: 0,
        sequence: spans[&all[1].file_id].1,
    };
    let mut r = reader(&fs, 71);
    assert!(r.start_after(after).unwrap());
    fs.remove_file(&segment_path(all[0])).unwrap();
    if record {
        record_released(&fs, &all[..1]);
    }
    fs.remove_file(&segment_path(all[2])).unwrap();
    r.refresh()
}

#[test]
fn an_unnamed_loss_above_a_released_prefix_is_one_hole_for_a_reader_started_after_a_position() {
    for record in [true, false] {
        let u = started_after_two_with_one_released_and_three_gone(record).unwrap();
        assert_eq!(
            holes(&u.events).len(),
            1,
            "record {record}: {:?}",
            holes(&u.events)
        );
    }
}

/// Each sealed segment above the first by its first position, in a store whose first segment fails reads or opens.
fn above_an_unreadable_first(fail: fn(&MemFs, Option<&str>)) -> (Arc<MemFs>, Vec<Position>) {
    let (fs, all, spans) = stopped();
    let at = all[1..]
        .iter()
        .map(|n| Position {
            generation: 0,
            sequence: spans[&n.file_id].0,
        })
        .collect();
    fail(&fs, Some(&all[0].to_string()));
    (fs, at)
}

// Q-9880: the search for the segment holding a position needs no segment below its candidate.
#[test]
fn a_seed_above_an_unreadable_first_segment_starts_without_reading_it() {
    for fail in [MemFs::fail_reads, MemFs::fail_opens] {
        let (fs, at) = above_an_unreadable_first(fail);
        for after in at {
            let mut r = reader(&fs, 65);
            let got = r.start_after(after);
            assert!(matches!(got, Ok(true)), "seed {after:?}: {got:?}");
        }
    }
}

#[test]
fn a_lookup_at_positions_above_an_unreadable_first_segment_is_complete() {
    for fail in [MemFs::fail_reads, MemFs::fail_opens] {
        let (fs, at) = above_an_unreadable_first(fail);
        let wanted: Vec<_> = at
            .iter()
            .map(|&position| crate::reader::WantedAt {
                series_id: 0,
                t: 0,
                position,
            })
            .collect();
        let got = reader(&fs, 66).lookup_at(&wanted, &|_, _, _| false);
        assert!(
            got.as_ref().is_ok_and(|l| l.complete.iter().all(|&c| c)),
            "{:?}",
            got.map(|l| l.complete)
        );
    }
}

#[test]
fn an_unreadable_segment_fails_a_seed_inside_it_and_no_seed_above_it() {
    let (fs, all, spans) = stopped();
    let first = |n: &SegmentName| Position {
        generation: 0,
        sequence: spans[&n.file_id].0,
    };
    for (i, gone) in all.iter().enumerate() {
        fs.fail_reads(Some(&gone.to_string()));
        let inside = reader(&fs, 67).start_after(first(gone));
        assert!(inside.is_err(), "seed inside {gone}: {inside:?}");
        for n in &all[i + 1..] {
            let mut r = reader(&fs, 67);
            let got = r.start_after(first(n));
            assert!(
                matches!(got, Ok(true)),
                "{gone} unreadable, seed in {n}: {got:?}"
            );
            assert_eq!(r.view.file_id, n.file_id, "{gone} unreadable, seed in {n}");
        }
    }
    fs.fail_reads(None);
}

#[test]
fn the_segment_search_never_probes_the_first_segment_for_a_position_above_it() {
    let (fs, all, spans) = stopped();
    let last = names(&fs).last().unwrap().file_id;
    let r = reader(&fs, 68);
    for n in &all[1..] {
        let mut probed = crate::reader::lookup_at::Probed::default();
        let got = r.segment_holding(spans[&n.file_id].0, 0, last, &mut probed);
        assert_eq!(got.unwrap(), Some(n.file_id));
        assert!(
            !probed.bases.contains_key(&1),
            "seed in {n} probed {:?}",
            probed.bases.keys()
        );
    }
}
