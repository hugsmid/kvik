//! A reader started at a position of an earlier generation (`LogReader::start_from`), and a bounded read's way from one
//! generation into the next (Q-13341).

use std::path::Path;
use std::sync::{Arc, Mutex};

use kvik_log::block::encode_block;
use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode, Space};
use kvik_log::manifest::{RECORD_SEALED, read_manifest};
use kvik_log::name::SegmentName;
use kvik_log::reader::{LogReader, ReadBatch, ReadEvent, ReaderConfig, ReaderError};
use kvik_log::setaside::SetAside;
use kvik_log::writer::{Position, SystemClock};

use super::rig::*;

/// Names every file opened, around a [`MemFs`].
#[derive(Debug, Default)]
struct Opens {
    inner: MemFs,
    names: Mutex<Vec<String>>,
}

impl Fs for Opens {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.names.lock().unwrap().push(name);
        self.inner.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> std::io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> std::io::Result<Space> {
        self.inner.space(path)
    }
}

fn reader(fs: Arc<dyn Fs>, set_aside: &SetAside, id: u8) -> LogReader {
    let clock = Arc::new(SystemClock::default());
    let mut cfg = ReaderConfig::new(dir(), fs, clock, Some([1; 16]), [id; 16]);
    cfg.set_aside = set_aside.clone();
    LogReader::open(cfg).unwrap()
}

fn batches(events: Vec<ReadEvent>) -> Vec<ReadBatch> {
    events
        .into_iter()
        .map(|e| match e {
            ReadEvent::Batch(b) => b,
            e => panic!("{e:?}"),
        })
        .collect()
}

/// What `r` still returns, read in parts of `part` items.
fn rest(mut r: LogReader, part: usize) -> Vec<ReadBatch> {
    let mut out = Vec::new();
    loop {
        let (u, more) = r.refresh_some(part).unwrap();
        out.extend(batches(u.events));
        if !more {
            return out;
        }
    }
}

/// `segments` sealed segments of six batches of two facts each.
fn fill(r: &mut Rig, segments: i64) {
    for k in 0..segments {
        for j in 0..6 {
            r.submit(vec![fact(5, 100 * k + j), fact(5, 100 * k + j + 50)]);
            r.drain();
        }
        r.timed_seal();
    }
}

/// A store restored from five segments of generation 0 up to `aside` positions before their end, with three segments of
/// generation 1 and a batch in the open one.
fn restored_log(aside: u64) -> (Rig, SetAside) {
    let mut source = Rig::on(MemFs::new(), cfg(), None);
    source.open();
    source.submit(vec![interval_series(5)]);
    source.drain();
    fill(&mut source, 5);
    let files = sealed_files(&source);
    assert_eq!(files.len(), 5);
    let end = source.acked.last().unwrap().sequence + 1 - aside;
    let start = generation_start(end);
    let set_aside = start.set_aside.clone();
    let mut r = restored_from(&files, start, cfg());
    r.open();
    fill(&mut r, 3);
    r.submit(vec![fact(5, 9_000)]);
    r.drain();
    assert_eq!(segments(&r, 0).len(), 5);
    assert_eq!(segments(&r, 1).len(), 3);
    (r, set_aside)
}

fn segments(r: &Rig, generation: u32) -> Vec<SegmentName> {
    r.segments()
        .into_iter()
        .map(|s| s.0)
        .filter(|n| n.sealed && n.generation == generation)
        .collect()
}

fn remove(r: &Rig, n: SegmentName) {
    r.fs.remove_file(&log_path(&n.to_string())).unwrap();
}

/// Overwrites the header of `n`.
fn spoil_header(r: &Rig, n: SegmentName) {
    r.fs.poke(&log_path(&n.to_string()), 0, &[0xff; 64]);
}

/// Records `n` as sealed in the manifest, the last sequence of its description left 0.
fn list_sealed(r: &Rig, n: SegmentName) {
    let path = dir().join("MANIFEST");
    let bytes = r.fs.read(&path).unwrap();
    let epoch = read_manifest(&bytes, &STORE_ID).unwrap().last_epoch() + 1;
    let mut description = [0u8; 80];
    description[0] = 1;
    description[2] = 1;
    for at in [4, 16, 28] {
        description[at..at + 4].copy_from_slice(&n.generation.to_le_bytes());
    }
    description[8..16].copy_from_slice(&n.file_id.to_le_bytes());
    let mut body = epoch.to_le_bytes().to_vec();
    body.extend_from_slice(&[0; 16]);
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&80u16.to_le_bytes());
    body.extend_from_slice(&description);
    let mut block = Vec::new();
    encode_block(RECORD_SEALED, 0, &body, &mut block).unwrap();
    let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
    f.write_at(&block, bytes.len() as u64).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn a_reader_started_in_an_older_generation_returns_what_a_whole_read_does_above_it() {
    for aside in [0, 3] {
        let (r, set_aside) = restored_log(aside);
        let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
        let whole = rest(reader(fs.clone(), &set_aside, 1), usize::MAX);
        let generations: Vec<u32> = whole.iter().map(|b| b.first.generation).collect();
        assert!(generations.contains(&0) && generations.contains(&1));
        for after in whole.iter().map(|b| b.last) {
            for part in [1, usize::MAX] {
                let mut s = reader(fs.clone(), &set_aside, 2);
                assert!(s.start_from(after).unwrap(), "{after:?}");
                let want: Vec<ReadBatch> =
                    whole.iter().filter(|b| b.last > after).cloned().collect();
                assert!(rest(s, part) == want, "after {after:?} in parts of {part}");
            }
        }
    }
}

#[test]
fn a_start_from_a_position_inside_a_batch_returns_that_batch() {
    let (r, set_aside) = restored_log(0);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let whole = rest(reader(fs.clone(), &set_aside, 1), usize::MAX);
    for b in whole.iter().filter(|b| b.last > b.first) {
        let mut s = reader(fs.clone(), &set_aside, 2);
        assert!(s.start_from(b.first).unwrap());
        assert_eq!(rest(s, 1).first(), Some(b));
    }
}

#[test]
fn a_start_from_a_position_below_every_kept_segment_of_its_generation_changes_nothing() {
    let (r, set_aside) = restored_log(0);
    let old = segments(&r, 0);
    remove(&r, old[0]);
    remove(&r, old[1]);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let whole = reader(fs.clone(), &set_aside, 1).refresh().unwrap().events;
    let low = whole.iter().find_map(|e| match e {
        ReadEvent::Batch(b) => Some(b.first),
        _ => None,
    });
    let low = low.unwrap();
    assert_eq!(low.generation, 0);
    let before = |n| Position {
        sequence: low.sequence - n,
        ..low
    };
    let mut s = reader(fs.clone(), &set_aside, 2);
    for after in [Position::default(), before(5), before(2)] {
        assert!(!s.start_from(after).unwrap(), "{after:?}");
    }
    let later = Position {
        generation: 2,
        sequence: 1,
    };
    assert!(!s.start_from(later).unwrap());
    assert!(s.refresh().unwrap().events == whole);
    assert!(!s.start_from(before(1)).unwrap(), "after a refresh");
    let mut s = reader(fs, &set_aside, 3);
    assert!(s.start_from(before(1)).unwrap());
}

#[test]
fn a_start_from_opens_no_segment_of_a_later_generation() {
    let (r, set_aside) = restored_log(0);
    let old = segments(&r, 0);
    let opens = Arc::new(Opens {
        inner: r.fs.clone(),
        ..Opens::default()
    });
    let whole = rest(reader(opens.clone(), &set_aside, 1), usize::MAX);
    for b in whole.iter().filter(|b| b.first.generation == 0) {
        let mut s = reader(opens.clone(), &set_aside, 2);
        opens.names.lock().unwrap().clear();
        assert!(s.start_from(b.last).unwrap());
        let opened: Vec<SegmentName> = opens
            .names
            .lock()
            .unwrap()
            .iter()
            .filter_map(|n| SegmentName::parse(n))
            .collect();
        assert!(opened.iter().all(|n| n.generation == 0), "{opened:?}");
        // Each header is asked for under both names, the open one first.
        assert!(opened.len() <= 2 * (old.len().ilog2() as usize + 1));
    }
}

#[test]
fn a_start_from_a_position_in_a_segment_with_a_damaged_header_starts_below_it_and_misses_nothing() {
    let (r, set_aside) = restored_log(0);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let whole = rest(reader(fs.clone(), &set_aside, 1), usize::MAX);
    let old = segments(&r, 0);
    let first = whole.iter().find(|b| b.file_id == old[2].file_id).unwrap();
    spoil_header(&r, old[2]);
    let mut s = reader(fs.clone(), &set_aside, 2);
    assert!(s.start_from(first.last).unwrap());
    let want: Vec<ReadBatch> = whole
        .iter()
        .filter(|b| b.last > first.last)
        .cloned()
        .collect();
    assert!(rest(s, usize::MAX) == want);
    // With no readable header below it there is no segment to start in.
    spoil_header(&r, old[0]);
    spoil_header(&r, old[1]);
    let mut s = reader(fs, &set_aside, 3);
    assert!(!s.start_from(first.last).unwrap());
}

#[test]
fn a_bounded_read_enters_the_released_start_of_the_next_generation_as_one_pass_does() {
    let (r, set_aside) = restored_log(0);
    let first = segments(&r, 1)[0];
    list_sealed(&r, first);
    remove(&r, first);
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let whole = rest(reader(fs.clone(), &set_aside, 1), usize::MAX);
    let new = whole.iter().find(|b| b.first.generation == 1).unwrap();
    assert!(new.first.sequence > 1, "the released start is not read");
    assert!(rest(reader(fs.clone(), &set_aside, 2), 1) == whole);
    let last_old = whole.iter().rfind(|b| b.first.generation == 0).unwrap();
    let mut s = reader(fs, &set_aside, 3);
    assert!(s.start_from(last_old.first).unwrap());
    assert_eq!(rest(s, 1).first(), Some(last_old));
}

#[test]
fn a_reader_caught_up_before_the_next_generation_began_is_told_its_start_was_released() {
    let mut source = Rig::on(MemFs::new(), cfg(), None);
    source.open();
    source.submit(vec![interval_series(5)]);
    source.drain();
    fill(&mut source, 5);
    let files = sealed_files(&source);
    let start = generation_start(source.acked.last().unwrap().sequence);
    let set_aside = start.set_aside.clone();
    let mut r = restored_from(&files, start, cfg());
    r.open();
    let fs: Arc<dyn Fs> = Arc::new(r.fs.clone());
    let mut whole = reader(fs.clone(), &set_aside, 2);
    let old = batches(whole.refresh().unwrap().events);
    let mut parts = reader(fs.clone(), &set_aside, 3);
    while parts.refresh_some(1).unwrap().1 {}
    for s in [&whole, &parts] {
        assert_eq!((s.state().generation, s.state().durable.sequence), (1, 0));
    }
    assert!(old.iter().all(|b| b.first.generation == 0));
    fill(&mut r, 3);
    let mut bounded = reader(fs, &set_aside, 4);
    let upto = old.last().unwrap().last;
    let (u, more) = bounded.refresh_upto(usize::MAX, upto).unwrap();
    assert!(batches(u.events) == old && !more);
    let first = segments(&r, 1)[0];
    list_sealed(&r, first);
    remove(&r, first);
    // Asked again it answers the same: a refresh that fails leaves the next to find it.
    for s in [&mut whole, &mut parts, &mut bounded] {
        for part in [usize::MAX, 1] {
            match s.refresh_some(part) {
                Err(ReaderError::SegmentMissing { file_id }) => assert_eq!(file_id, first.file_id),
                got => panic!("{got:?}"),
            }
        }
        // Started again it is a new reader, which reads on from the first kept segment.
        s.restart();
        let all = batches(s.refresh().unwrap().events);
        assert!(all[..old.len()] == old);
        let new = all[old.len()].first;
        assert!(new.generation == 1 && new.sequence > 1);
    }
}
