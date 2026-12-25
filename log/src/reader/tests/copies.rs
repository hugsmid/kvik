//! Identical copies of sealed segments left in the log directory, as a refresh meets them (`format.md` A.12, Q-12820).

use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use sha2::{Digest, Sha256};

use super::continuity::{append, description};
use super::lookup_properties::World;
use super::named::{NONE, all_of, copy, misnamed, series_in, world};
use super::segments_fill::{hiding, stem};
use super::*;
use crate::fs::{DirEntry, Fs, Space};
use crate::manifest::{RECORD_RESIDENCE, RECORD_SEALED};
use crate::name::SegmentName;
use crate::reader::continuity::Judged;
use crate::store::{MARK, StoreDir};
use crate::writer::{Log, LogWriter, SystemClock, WriterConfig};

/// The highest file id in the log directory.
fn top(w: &World) -> u64 {
    w.fs.read_dir(&Path::new("s").join(LOG_DIR))
        .unwrap()
        .iter()
        .filter_map(|e| SegmentName::parse(&e.name))
        .map(|n| n.file_id)
        .max()
        .unwrap()
}

fn stop(w: &mut World) {
    std::mem::replace(&mut w.log, World::new().log)
        .shutdown()
        .unwrap();
}

/// Starts the writer again: it issues file ids above every name in the directory.
fn restart(w: &mut World) {
    stop(w);
    let store = StoreDir::open(w.fs.clone(), Path::new("s"), None).unwrap();
    let cfg = WriterConfig {
        segment_size: 16 << 10,
        max_batch_bytes: 4 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    };
    let writer = LogWriter::open(store, cfg, Some([2; 16]), Duration::ZERO, 0).unwrap();
    w.log = Log::start(writer, Arc::new(SystemClock::default())).unwrap();
}

/// Commits calls until the mark's segment is above `file_id`.
fn write_past(w: &mut World, file_id: u64) {
    while w.log.stats().open_file_id.is_none_or(|id| id <= file_id) {
        w.call(4);
    }
}

/// `n` copies of sealed segment `original` at the next free ids, which a start of the writer then passes; their names.
fn left_behind(w: &mut World, original: SegmentName, n: u64) -> Vec<SegmentName> {
    let from = top(w) + 1;
    let copies: Vec<_> = (from..from + n)
        .map(|file_id| SegmentName {
            file_id,
            ..original
        })
        .collect();
    for c in &copies {
        copy(w, original, *c);
    }
    restart(w);
    copies
}

/// Records `segs` listed and released, each described by its hash and range, and unlinks them.
fn release(w: &World, segs: &[SegmentName]) {
    let mut fields: Vec<_> = segs
        .iter()
        .map(|&n| {
            let mut d = description(n);
            let (first, last) = w.sequences(n);
            d[20..28].copy_from_slice(&first.to_le_bytes());
            d[32..40].copy_from_slice(&last.to_le_bytes());
            d[40..72].copy_from_slice(&Sha256::digest(w.fs.read(&w.path(n)).unwrap()));
            (1, d)
        })
        .collect();
    append(&w.fs, RECORD_SEALED, &fields);
    fields.push((2, vec![1]));
    append(&w.fs, RECORD_RESIDENCE, &fields);
    for &n in segs {
        w.fs.remove_file(&w.path(n)).unwrap();
    }
}

/// The batches of `u`, the only events a store with nothing lost or voided gives.
fn batches(u: Update) -> Vec<(u64, u64)> {
    assert!(!u.discarded);
    u.events
        .into_iter()
        .map(|e| match e {
            ReadEvent::Batch(b) => (b.first.sequence, b.last.sequence),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// Whether `spans` run from `first` to `last` with none missing or repeated.
fn unbroken(spans: &[(u64, u64)], first: u64, last: u64) {
    let mut next = first;
    for &(a, z) in spans {
        assert_eq!(a, next, "{spans:?}");
        next = z + 1;
    }
    assert_eq!(next, last + 1);
}

/// Reads to the mark `items` at a time.
fn in_parts(r: &mut LogReader, items: usize) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    loop {
        let (u, more) = r.refresh_some(items).unwrap();
        out.extend(batches(u));
        if !more {
            return out;
        }
    }
}

#[test]
fn a_refresh_passes_over_copies_below_the_mark() {
    for n in [1, 3] {
        let mut w = world(3);
        let original = w.sealed()[0];
        let mut resumed = w.reader();
        let mut spans = batches(resumed.refresh().unwrap());
        let copies = left_behind(&mut w, original, n);
        let last = copies.last().unwrap().file_id;
        // The first segment written after them: a copy lies directly below the mark.
        write_past(&mut w, last);
        unbroken(&batches(w.reader().refresh().unwrap()), 1, w.durable());
        spans.extend(batches(resumed.refresh().unwrap()));
        unbroken(&spans, 1, w.durable());
        write_past(&mut w, last + 2);
        unbroken(&batches(w.reader().refresh().unwrap()), 1, w.durable());
        unbroken(&in_parts(&mut w.reader(), 1), 1, w.durable());
        spans.extend(in_parts(&mut resumed, 1));
        unbroken(&spans, 1, w.durable());
        assert!(copies.iter().all(|c| w.fs.read(&w.path(*c)).is_some()));
    }
}

#[test]
fn a_refresh_passes_over_a_copy_after_its_original_is_released() {
    let mut w = world(3);
    let all = w.sealed();
    let wanted = [all_of(series_in(&w, all[1]))];
    let (first, _) = w.sequences(all[1]);
    let mut met_before = w.reader();
    let copies = left_behind(&mut w, all[0], 2);
    write_past(&mut w, copies[1].file_id + 1);
    let mut spans = batches(met_before.refresh().unwrap());
    release(&w, &all[..1]);
    unbroken(&batches(w.reader().refresh().unwrap()), first, w.durable());
    write_past(&mut w, copies[1].file_id + 3);
    unbroken(&in_parts(&mut w.reader(), 1), first, w.durable());
    spans.extend(batches(met_before.refresh().unwrap()));
    unbroken(&spans, 1, w.durable());
    for r in [&mut met_before, &mut w.reader()] {
        let got = r.lookup(&wanted, &NONE).unwrap();
        assert_eq!((got.complete, got.facts.len()), (vec![true], 4));
    }
}

#[test]
fn a_changed_copy_fails_the_refresh_that_meets_it() {
    for released in [false, true] {
        let mut w = world(3);
        let all = w.sealed();
        let copies = left_behind(&mut w, all[0], 1);
        write_past(&mut w, copies[0].file_id + 1);
        if released {
            release(&w, &all[..1]);
        }
        let len = w.fs.read(&w.path(copies[0])).unwrap().len();
        w.fs.open(&w.path(copies[0]), OpenMode::ReadWrite)
            .unwrap()
            .write_at(&[0], len as u64)
            .unwrap();
        misnamed(w.reader().refresh(), &copies);
    }
}

#[test]
fn a_copy_under_the_marks_name_still_fails_the_refresh() {
    let mut w = world(4);
    stop(&mut w);
    let mark = w.reader().read_mark().unwrap();
    for sealed in [false, true] {
        let _ = w.fs.remove_file(&w.path(SegmentName {
            generation: mark.generation,
            file_id: mark.file_id,
            sealed,
        }));
    }
    let original = w.sealed()[0];
    copy(
        &w,
        original,
        SegmentName {
            file_id: mark.file_id,
            ..original
        },
    );
    assert!(w.reader().refresh().is_err());
}

/// A file system whose listings run backwards, so that of two names with one file id the later generation's leads.
#[derive(Debug)]
struct Backwards(Arc<MemFs>);

impl Fs for Backwards {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.0.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut v = self.0.read_dir(path)?;
        v.sort_by(|a, b| b.name.cmp(&a.name));
        Ok(v)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.0.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.0.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.0.space(path)
    }
}

#[test]
fn a_copy_with_the_file_id_of_another_generations_segment_hides_it_from_no_read() {
    let mut w = world(4);
    let all = w.sealed();
    let wanted: Vec<_> = all[..3].iter().map(|n| all_of(series_in(&w, *n))).collect();
    let want = w.reader().lookup(&wanted, &NONE).unwrap();
    assert_eq!(want.complete, [true; 3]);
    // Of the segment it hides, and of another.
    for original in [all[1], all[0]] {
        let hiding = SegmentName {
            generation: 1,
            ..all[1]
        };
        copy(&w, original, hiding);
        let fs = Arc::new(Backwards(w.fs.clone()));
        unbroken(
            &batches(w.reader_on(fs.clone()).refresh().unwrap()),
            1,
            w.durable(),
        );
        let mut r = w.reader_on(fs);
        for _ in 0..2 {
            assert_eq!(r.lookup(&wanted, &NONE).unwrap(), want);
        }
        w.fs.remove_file(&w.path(hiding)).unwrap();
    }
}

/// Found by `kvik/tests/stray_copies_property.rs`.
#[test]
fn a_copy_with_a_released_segments_id_in_another_generation_makes_no_lookup_incomplete() {
    let mut w = world(5);
    let all = w.sealed();
    let wanted: Vec<_> = all[2..].iter().map(|n| all_of(series_in(&w, *n))).collect();
    let bytes = w.fs.read(&w.path(all[0])).unwrap();
    release(&w, &all[..1]);
    let want = w.reader().lookup(&wanted, &NONE).unwrap();
    assert!(want.complete.iter().all(|c| *c));
    let hiding = SegmentName {
        generation: 1,
        ..all[0]
    };
    let f = w.fs.open(&w.path(hiding), OpenMode::CreateNew).unwrap();
    f.write_at(&bytes, 0).unwrap();
    let mut r = w.reader();
    for _ in 0..2 {
        assert_eq!(r.lookup(&wanted, &NONE).unwrap(), want);
    }
}

#[test]
fn a_copy_under_a_released_name_is_no_segment_present() {
    let mut w = world(5);
    let all = w.sealed();
    let (first, _) = w.sequences(all[2]);
    let (inside, _) = w.sequences(all[1]);
    let mut behind = w.reader();
    assert!(behind.refresh_some(1).unwrap().1);
    let mut in_the_second = w.reader();
    let at = |sequence| Position {
        generation: 0,
        sequence,
    };
    in_the_second
        .refresh_upto(usize::MAX, at(inside + 3))
        .unwrap();
    assert_eq!(in_the_second.view.file_id, all[1].file_id);
    release(&w, &all[..2]);
    copy(&w, all[3], all[0]);
    copy(&w, all[2], all[1]);
    unbroken(&batches(w.reader().refresh().unwrap()), first, w.durable());
    for r in [&mut behind, &mut in_the_second] {
        let got = r.refresh();
        assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    }
    let wanted = [WantedAt {
        series_id: 1,
        t: 0,
        position: at(inside),
    }];
    let got = w.reader().lookup_at(&wanted, &NONE);
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
}

/// Q-13690.
#[test]
fn a_released_segment_back_under_its_own_name_is_followed_by_released_not_a_silent_gap() {
    let mut w = world(5);
    let all = w.sealed();
    let bytes = w.fs.read(&w.path(all[0])).unwrap();
    release(&w, &all[..3]);
    let f = w.fs.open(&w.path(all[0]), OpenMode::CreateNew).unwrap();
    f.write_at(&bytes, 0).unwrap();
    let got = w.reader().refresh();
    assert!(matches!(got, Err(ReaderError::Released { .. })), "{got:?}");
    let (first, _) = w.sequences(all[3]);
    let mut r = w.reader();
    let after = Position {
        generation: 0,
        sequence: first - 1,
    };
    assert!(r.start_after(after).unwrap());
    unbroken(&batches(r.refresh().unwrap()), first, w.durable());
}

/// Q-13693.
#[test]
fn file_ids_skipped_for_a_copy_make_no_hole_once_the_segments_below_them_are_released() {
    let mut w = world(3);
    let original = w.sealed()[0];
    let copied = SegmentName {
        file_id: top(&w) + 5,
        ..original
    };
    copy(&w, original, copied);
    restart(&mut w);
    write_past(&mut w, copied.file_id + 1);
    while w.sealed().last() == Some(&copied) {
        std::thread::yield_now();
    }
    let all = w.sealed();
    let at = all.iter().position(|n| *n == copied).unwrap();
    release(&w, &all[..at]);
    let (first, _) = w.sequences(all[at + 1]);
    unbroken(&batches(w.reader().refresh().unwrap()), first, w.durable());
}

/// Q-13693: positions no released segment held are a hole whatever ids were skipped.
#[test]
fn a_segment_gone_without_a_record_above_a_released_prefix_is_still_a_hole() {
    let mut w = world(4);
    let all = w.sealed();
    release(&w, &all[..2]);
    let gone = w.sequences(all[2]);
    w.fs.remove_file(&w.path(all[2])).unwrap();
    let events = w.reader().refresh().unwrap().events;
    assert!(
        events.iter().any(|e| matches!(
            e,
            ReadEvent::Hole { last, .. } if last.sequence == gone.1
        )),
        "{events:?}"
    );
}

#[test]
fn a_refresh_of_a_store_with_no_copy_opens_each_sealed_segment_once_and_reads_no_header_again() {
    let mut w = world(4);
    stop(&mut w);
    let sealed = w.sealed().len() as u64;
    let (h, mut r) = hiding(&w.fs, Vec::new(), ".kvl");
    r.refresh().unwrap();
    assert_eq!(h.opens.load(Ordering::SeqCst), sealed);
    let read = r.verified.header_reads.load(Ordering::Relaxed);
    assert!(read <= sealed + 1, "{read}");
    assert!(
        w.fs.read(&PathBuf::from("s").join(LOG_DIR).join(MARK))
            .is_some()
    );
}

/// Q-13693: with a released segment still present below the gap, its positions are not a released prefix.
#[test]
fn a_gap_below_a_released_segment_that_is_present_is_a_hole() {
    let mut w = world(5);
    let all = w.sealed();
    let last = w.sequences(all[2]).1;
    let kept = w.fs.read(&w.path(all[2])).unwrap();
    release(&w, &all[..3]);
    let judged = |w: &mut World| w.reader().judge(None, all[3], 1, last).unwrap();
    assert!(matches!(judged(&mut w), Judged::Released { .. }), "control");
    let f = w.fs.open(&w.path(all[2]), OpenMode::CreateNew).unwrap();
    f.write_at(&kept, 0).unwrap();
    let got = judged(&mut w);
    assert!(matches!(got, Judged::Hole { .. }), "{got:?}");
}

/// The listing lacks the segment, as one that raced its return would.
#[test]
fn a_segment_recorded_released_and_still_there_is_read_where_a_listing_names_only_its_copy() {
    let mut w = world(5);
    let all = w.sealed();
    let wanted: Vec<_> = all[..2].iter().map(|n| all_of(series_in(&w, *n))).collect();
    let kept: Vec<_> = all[..2]
        .iter()
        .map(|n| w.fs.read(&w.path(*n)).unwrap())
        .collect();
    release(&w, &all[..2]);
    for (n, bytes) in all.iter().zip(&kept) {
        let f = w.fs.open(&w.path(*n), OpenMode::CreateNew).unwrap();
        f.write_at(bytes, 0).unwrap();
    }
    let mut r = w.reader();
    r.refresh().unwrap();
    let want = r.lookup(&wanted, &NONE).unwrap();
    assert!(!want.facts.is_empty());
    let beside = SegmentName {
        generation: 1,
        ..all[1]
    };
    copy(&w, all[1], beside);
    let (_, mut r) = hiding(&w.fs, vec![stem(all[1])], "");
    r.refresh().unwrap();
    assert!(r.manifest.released.is_some(), "control: the record is held");
    for _ in 0..2 {
        assert_eq!(r.lookup(&wanted, &NONE).unwrap(), want);
    }
}
