use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use super::parts_and_lookup::{reader, store};
use crate::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use crate::mark::{
    MARK_LEN, MarkSlot, ResetStamp, SLOT_LEN, SLOT_OFFSETS, encode_mark_file, read_mark,
};
use crate::reader::{LogReader, ReaderConfig};
use crate::store::MARK;
use crate::writer::SystemClock;

/// Serves the mark's older slot (counter and last position one lower) on the mark reads numbered in `stale`,
/// as a reader meeting an update in progress does (spec §3 Durable mark; Q-4601).
#[derive(Debug)]
struct OlderSlot {
    inner: Arc<MemFs>,
    reads: Arc<AtomicU32>,
    stale: Vec<u32>,
}

#[derive(Debug)]
struct MarkFile {
    inner: Box<dyn FsFile>,
    reads: Arc<AtomicU32>,
    stale: Vec<u32>,
}

impl FsFile for MarkFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let n = self.inner.read_at(buf, offset)?;
        let k = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if offset == 0 && n >= MARK_LEN && self.stale.contains(&k) {
            let (slot, mut m) = read_mark(&buf[..n], &[1; 16]).unwrap().unwrap();
            m.counter -= 1;
            m.last_sequence -= 1;
            buf[SLOT_OFFSETS[slot]..SLOT_OFFSETS[slot] + SLOT_LEN].fill(0);
            let other = SLOT_OFFSETS[1 - slot];
            buf[other..other + SLOT_LEN].copy_from_slice(&m.encode());
        }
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
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.inner.try_lock_exclusive()
    }
}

impl Fs for OlderSlot {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let f = self.inner.open(path, mode)?;
        if path.ends_with(MARK) {
            return Ok(Box::new(MarkFile {
                inner: f,
                reads: self.reads.clone(),
                stale: self.stale.clone(),
            }));
        }
        Ok(f)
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

fn reader_over(fs: &Arc<MemFs>, stale: Vec<u32>) -> (LogReader, Arc<AtomicU32>) {
    let reads = Arc::new(AtomicU32::new(0));
    let hooked = Arc::new(OlderSlot {
        inner: fs.clone(),
        reads: reads.clone(),
        stale,
    });
    let cfg = ReaderConfig::new(
        "s",
        hooked,
        Arc::new(SystemClock::default()),
        Some([2; 16]),
        [60; 16],
    );
    (LogReader::open(cfg).unwrap(), reads)
}

/// The number of mark reads an open and one refresh make, with no slot served stale.
fn reads_to_first_refresh(fs: &Arc<MemFs>) -> u32 {
    let (mut r, reads) = reader_over(fs, Vec::new());
    r.refresh().unwrap();
    reads.load(Ordering::SeqCst)
}

#[test]
fn an_older_mark_slot_read_after_a_pass_is_not_a_reset() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let whole = reader(&fs, 59).refresh().unwrap().events.len();
    let last = reads_to_first_refresh(&fs);
    let (mut r, _) = reader_over(&fs, vec![last]);
    let u = r.refresh().unwrap();
    assert!(!u.discarded);
    assert_eq!(u.events.len(), whole);
}

#[test]
fn a_mark_that_stays_older_for_every_retry_still_discards_the_pass() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let last = reads_to_first_refresh(&fs);
    let (mut r, _) = reader_over(
        &fs,
        (last..last + crate::reader::MARK_RETRIES + 1).collect(),
    );
    assert!(r.refresh().unwrap().discarded);
}

#[test]
fn an_older_mark_slot_seen_for_every_retry_but_the_last_is_not_a_reset() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let last = reads_to_first_refresh(&fs);
    let (mut r, _) = reader_over(&fs, (last..last + crate::reader::MARK_RETRIES).collect());
    assert!(!r.refresh().unwrap().discarded);
}

#[test]
fn a_lookups_mark_read_that_meets_the_older_slot_is_not_below_the_refresh() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let last = reads_to_first_refresh(&fs);
    let (mut r, reads) = reader_over(&fs, vec![last + 1]);
    let u = r.refresh().unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), last);
    let wanted = [crate::reader::Wanted {
        series_id: 1,
        from: i64::MIN,
        to: i64::MAX,
    }];
    let l = r.lookup(&wanted, &|_, _, _| false).unwrap();
    assert!(l.durable >= u.state.durable);
}

#[test]
fn a_refreshs_first_mark_read_that_meets_the_older_slot_does_not_move_durable_back() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let last = reads_to_first_refresh(&fs);
    let (mut r, reads) = reader_over(&fs, vec![last + 1]);
    let u = r.refresh().unwrap();
    assert_eq!(reads.load(Ordering::SeqCst), last);
    let v = r.refresh().unwrap();
    assert!(v.state.durable >= u.state.durable);
}

#[test]
fn a_mark_that_stays_lower_at_a_refreshs_first_read_is_accepted_after_every_retry() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let last = reads_to_first_refresh(&fs);
    let (mut r, reads) = reader_over(
        &fs,
        (last + 1..last + 2 + crate::reader::MARK_RETRIES).collect(),
    );
    let u = r.refresh().unwrap();
    let v = r.refresh().unwrap();
    assert!(v.state.durable < u.state.durable);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        last + 1 + crate::reader::MARK_RETRIES
    );
}

#[test]
fn two_lookups_storing_out_of_order_do_not_lower_the_highest_mark_returned() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let r = reader(&fs, 59);
    let base = r.read_mark().unwrap();
    let at = |c: u64| MarkSlot { counter: c, ..base };
    let (hi, lo) = (base.counter + 2, base.counter + 1);
    let (read_tx, read_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        let r = &r;
        let slow = s.spawn(move || {
            r.not_older(|| {
                read_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                Ok(at(lo))
            })
        });
        read_rx.recv().unwrap();
        assert_eq!(r.not_older(|| Ok(at(hi))).unwrap().counter, hi);
        go_tx.send(()).unwrap();
        slow.join().unwrap().unwrap();
    });
    let served = AtomicU32::new(0);
    let next = r
        .not_older(|| {
            Ok(at(if served.fetch_add(1, Ordering::SeqCst) == 0 {
                lo
            } else {
                hi
            }))
        })
        .unwrap();
    assert_eq!(next.counter, hi);
}

#[test]
fn a_lookup_whose_retries_run_out_does_not_lower_a_mark_another_lookup_raised_meanwhile() {
    let (fs, log) = store(300);
    log.shutdown().unwrap();
    let r = reader(&fs, 59);
    let base = r.read_mark().unwrap();
    let at = |c: u64| MarkSlot { counter: c, ..base };
    let (lo, hi) = (base.counter - 1, base.counter + 1);
    let (read_tx, read_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        let r = &r;
        let slow = s.spawn(move || {
            let first = AtomicU32::new(0);
            r.not_older(|| {
                if first.fetch_add(1, Ordering::SeqCst) == 0 {
                    read_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                }
                Ok(at(lo))
            })
        });
        read_rx.recv().unwrap();
        assert_eq!(r.not_older(|| Ok(at(hi))).unwrap().counter, hi);
        go_tx.send(()).unwrap();
        assert_eq!(slow.join().unwrap().unwrap().counter, lo);
    });
    let served = AtomicU32::new(0);
    let next = r
        .not_older(|| {
            Ok(at(if served.fetch_add(1, Ordering::SeqCst) == 0 {
                lo
            } else {
                hi
            }))
        })
        .unwrap();
    assert_eq!(next.counter, hi);
}

#[test]
fn a_mark_at_the_counter_last_read_under_another_reset_stamp_has_moved() {
    let (fs, log) = store(2);
    log.shutdown().unwrap();
    let mut r = reader(&fs, 1);
    r.refresh().unwrap();
    assert!(!r.mark_moved().unwrap());
    let path = Path::new("s").join(crate::store::LOG_DIR).join(MARK);
    let (_, m) = read_mark(&fs.read(&path).unwrap(), &[1; 16])
        .unwrap()
        .unwrap();
    let reset = MarkSlot {
        stamp: ResetStamp::new_at(m.last_sequence),
        ..m
    };
    fs.poke(&path, 0, &encode_mark_file([Some(reset), None]));
    assert!(r.mark_moved().unwrap());
    assert_eq!(r.refresh().unwrap().state.stamp, reset.stamp);
    assert!(!r.mark_moved().unwrap());
}
