//! What the store's manifest port reads for new records, and when it reads the manifest whole (Q-10345, Q-12793).

use kvik_backup::port::{ManifestPort, PortError};
use kvik_files::image;
use kvik_files::record::{Body, Record};
use kvik_log::store::MANIFEST;

use super::*;
use crate::durable::backup::port::StorePort;
use crate::durable::compact::job::counting::{Bytes, Counting};

/// An open store's port over a file system that counts what it reads.
struct Reading {
    r: Rig,
    s: Store,
    port: StorePort,
    bytes: Arc<Bytes>,
}

impl Reading {
    fn new() -> Self {
        let r = Rig::new();
        let s = open_with(&r, |c| {
            c.compaction(CompactionConfig::default().enabled(false))
        });
        let m = w(&s).manifest.as_ref().unwrap();
        let bytes = Arc::new(Bytes::default());
        let fs = Counting {
            inner: Arc::new(r.fs.clone()),
            bytes: bytes.clone(),
        };
        let port = StorePort::new(m.slot.clone().unwrap(), w(&s), m.rebuilds.clone())
            .reading(Arc::new(fs));
        Self { r, s, port, bytes }
    }

    fn append(&mut self) -> u64 {
        self.port.append(Body::Empty).unwrap()
    }

    /// The epochs after `after`, and the manifest bytes read for them.
    fn after(&self, after: u64) -> (Vec<u64>, u64) {
        let read = || self.bytes.read.load(Ordering::SeqCst);
        let before = read();
        let v = self.port.records_after(after).unwrap();
        (v.iter().map(|r| r.epoch).collect(), read() - before)
    }

    fn path(&self) -> std::path::PathBuf {
        w(&self.s).dir.join(MANIFEST)
    }

    fn manifest(&self) -> Vec<u8> {
        self.r.fs.read(&self.path()).unwrap()
    }

    fn write(&self, offset: usize, bytes: &[u8]) {
        let f = self.r.fs.open(&self.path(), OpenMode::ReadWrite).unwrap();
        f.write_at(bytes, offset as u64).unwrap();
        f.sync_all().unwrap();
    }
}

fn read_after_one_append(records: usize) -> u64 {
    let mut p = Reading::new();
    let mut last = 0;
    for _ in 0..records {
        last = p.append();
    }
    let whole = p.manifest().len() as u64;
    let (all, read) = p.after(0);
    assert_eq!((all.last(), read), (Some(&last), whole));
    assert_eq!(p.after(last).0, []);
    let next = p.append();
    let (new, read) = p.after(last);
    assert_eq!(new, [next]);
    // From the record after that one on, again.
    let third = p.append();
    assert_eq!(p.after(next), (vec![third], read));
    read
}

#[test]
fn the_store_port_reads_only_the_bytes_added_since_the_last_record_it_returned() {
    let few = read_after_one_append(1_000);
    assert_eq!(few, read_after_one_append(10_000));
    // The held record, read again to know its place, and the one added.
    let empty = Record::new(1, 0, 1, Body::Empty).encode().unwrap().len() as u64;
    assert_eq!(few, 2 * empty);
}

/// A manifest rebuilt in place: its records lie elsewhere, and what is at the held offset is a later one.
#[test]
fn the_store_port_falls_back_to_the_whole_manifest_when_the_held_offset_does_not_match() {
    let mut p = Reading::new();
    for _ in 0..4 {
        p.append();
    }
    let last = p.port.last_epoch();
    p.after(0);
    let bytes = p.manifest();
    let id = w(&p.s).store_id;
    let first = image::read(&bytes, &id).unwrap().records[0].clone();
    let next = p.append();
    let moved = p.manifest()[first.end as usize..].to_vec();
    p.write(first.offset as usize, &moved);
    let f = p.r.fs.open(&p.path(), OpenMode::ReadWrite).unwrap();
    f.set_len(first.offset + moved.len() as u64).unwrap();
    let (new, read) = p.after(last);
    assert_eq!(new, [next]);
    assert!(read > p.manifest().len() as u64, "{read}");
    // Held again from there.
    assert!(p.after(next).1 < read / 2);
}

#[test]
fn a_corrupt_record_after_the_held_offset_is_still_an_error() {
    let mut p = Reading::new();
    let last = p.append();
    p.after(0);
    let at = p.manifest().len();
    p.append();
    p.append();
    p.write(at + 20, &[0xff; 4]);
    let e = p.port.records_after(last).unwrap_err();
    assert!(
        matches!(&e, PortError::Io(e) if e.kind() == std::io::ErrorKind::InvalidData),
        "{e:?}"
    );
}

#[test]
fn a_torn_tail_after_the_held_offset_is_dropped_as_by_a_whole_read() {
    let mut p = Reading::new();
    let last = p.append();
    p.after(0);
    let next = p.append();
    let bytes = p.manifest();
    let torn = Record::new(next + 1, 0, 1, Body::Empty).encode().unwrap();
    p.write(bytes.len(), &torn[..torn.len() - 8]);
    assert_eq!(p.after(last).0, [next]);
    assert_eq!(p.after(next).0, []);
}

/// A record whose sync failed stays in the file above the last synced epoch: the driver never asks after it.
#[test]
fn a_record_above_the_last_synced_epoch_does_not_move_the_held_offset() {
    let mut p = Reading::new();
    let last = p.append();
    let bytes = p.manifest();
    let above = Record::new(last + 1, 0, 1, Body::Empty).encode().unwrap();
    p.write(bytes.len(), &above);
    p.after(0);
    let (seen, read) = p.after(last);
    assert_eq!(seen, [last + 1]);
    assert!(read < bytes.len() as u64, "{read} of {}", bytes.len());
}

/// The upload driver takes the records up to the epoch it saw before the read, and asks after that one next.
#[test]
fn a_record_appended_while_the_port_waits_for_the_slot_does_not_move_the_held_offset() {
    let mut p = Reading::new();
    for _ in 0..100 {
        p.append();
    }
    let mut last = p.port.last_epoch();
    p.after(0);
    let whole = p.manifest().len() as u64;
    let slot = w(&p.s).manifest.as_ref().unwrap().slot.clone().unwrap();
    // The read may start only after the slot is given back, and then sees the append: tried again.
    for _ in 0..100 {
        let after = last;
        last = p.append();
        let mut d = slot.wait().unwrap();
        let next = d.append(Body::Empty, 1).unwrap();
        let port = &mut p.port;
        let seen = std::thread::scope(|s| {
            let read = s.spawn(move || port.records_after(after).unwrap());
            std::thread::sleep(Duration::from_millis(10));
            drop(d);
            read.join().unwrap()
        });
        assert_eq!(
            seen.iter().map(|r| r.epoch).collect::<Vec<_>>(),
            [last, next]
        );
        let (seen, read) = p.after(last);
        assert_eq!(seen, [next]);
        if read < whole / 10 {
            return;
        }
        last = next;
    }
    panic!("the whole manifest is read each time");
}

#[test]
fn the_snapshot_of_a_closed_store_is_the_last_one_seen() {
    let mut p = Reading::new();
    let seen = p.port.snapshot();
    assert!(seen.last_epoch() > 0);
    p.append();
    let Reading { s, port, .. } = p;
    block_on(s.shutdown()).unwrap();
    assert_eq!(*port.snapshot(), *seen);
}
