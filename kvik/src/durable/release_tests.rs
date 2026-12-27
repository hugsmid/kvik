use std::path::Path;
use std::time::Duration;

use kvik_log::fs::{Fs, OpenMode};
use kvik_log::lease::{LeaseSlot, LeaseTable};
use sha2::{Digest, Sha256};

use super::*;
use crate::env::{MemFs, Monotonic};

const HOUR: Duration = Duration::from_secs(3600);

fn write(fs: &MemFs, path: &Path, bytes: &[u8]) {
    fs.create_dir_all(path.parent().unwrap()).unwrap();
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

fn sha(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

#[test]
fn the_grace_hour_counts_on_the_monotonic_clock_from_the_start() {
    let s = Started(Monotonic(5));
    assert_eq!(s.elapsed(Monotonic(5 + HOUR.as_nanos() as u64)), HOUR);
    assert_eq!(s.elapsed(Monotonic(6)), Duration::from_nanos(1));
    assert_eq!(s.elapsed(Monotonic(0)), Duration::ZERO);
}

#[test]
fn a_device_read_back_drops_the_cache_once_and_reads_in_pieces() {
    let fs = MemFs::new();
    let p = Path::new("d/data/f");
    let bytes: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
    write(&fs, p, &bytes);
    let mut r = DeviceReadBack::start(&fs, p, sha(&bytes), 42).unwrap();
    assert_eq!(fs.cache_drops(p), 1);
    let mut steps = 0;
    let rb = loop {
        steps += 1;
        if let Some(rb) = r.step(300).unwrap() {
            break rb;
        }
    };
    assert_eq!(steps, 4);
    assert_eq!(
        rb,
        ReadBack {
            started_at: 42,
            cache_dropped: true,
            matched: true
        }
    );
    assert_eq!(fs.cache_drops(p), 1);
}

#[test]
fn a_device_read_back_of_changed_bytes_does_not_match() {
    let fs = MemFs::new();
    let p = Path::new("d/data/f");
    write(&fs, p, b"abc");
    let mut r = DeviceReadBack::start(&fs, p, sha(b"abd"), 0).unwrap();
    assert!(!r.step(1 << 20).unwrap().unwrap().matched);
}

#[test]
fn a_file_system_without_a_cache_drop_gives_evidence_that_licenses_nothing() {
    #[derive(Debug)]
    struct NoDrop(MemFs);
    impl Fs for NoDrop {
        fn open(
            &self,
            path: &Path,
            mode: OpenMode,
        ) -> std::io::Result<Box<dyn kvik_log::fs::FsFile>> {
            let inner = self.0.open(path, mode)?;
            Ok(Box::new(Plain(inner)))
        }
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.0.create_dir_all(path)
        }
        fn read_dir(&self, path: &Path) -> std::io::Result<Vec<kvik_log::fs::DirEntry>> {
            self.0.read_dir(path)
        }
        fn rename(&self, a: &Path, b: &Path) -> std::io::Result<()> {
            self.0.rename(a, b)
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.0.remove_file(path)
        }
        fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
            self.0.sync_dir(path)
        }
        fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
            self.0.space(path)
        }
    }
    #[derive(Debug)]
    struct Plain(Box<dyn kvik_log::fs::FsFile>);
    impl kvik_log::fs::FsFile for Plain {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.0.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
            self.0.write_at(buf, offset)
        }
        fn sync_data(&self) -> std::io::Result<()> {
            self.0.sync_data()
        }
        fn sync_all(&self) -> std::io::Result<()> {
            self.0.sync_all()
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.0.set_len(len)
        }
        fn len(&self) -> std::io::Result<u64> {
            self.0.len()
        }
        fn try_lock_exclusive(&self) -> std::io::Result<bool> {
            self.0.try_lock_exclusive()
        }
    }
    let mem = MemFs::new();
    let p = Path::new("d/data/f");
    write(&mem, p, b"abc");
    let fs = NoDrop(mem.clone());
    let mut r = DeviceReadBack::start(&fs, p, sha(b"abc"), 0).unwrap();
    let rb = r.step(16).unwrap().unwrap();
    assert!(rb.matched && !rb.cache_dropped);
    assert_eq!(mem.cache_drops(p), 0);
}

#[test]
fn a_live_lease_on_an_epoch_older_than_the_residence_record_holds_the_unlink() {
    let fs = MemFs::new();
    let dir = Path::new("d/leases");
    fs.create_dir_all(dir).unwrap();
    let store = [3u8; 16];
    let mut t = LeaseTable::new([0; 16]);
    t.scan(&fs, dir, &store, Duration::ZERO).unwrap();
    assert!(leases_clear(&t, Duration::ZERO, 9));
    let lease = LeaseSlot {
        epoch: 8,
        refresh_counter: 1,
        boot_id: [0; 16],
        created_at: 0,
        highest_read: 8,
    };
    write(
        &fs,
        &dir.join(kvik_log::lease::lease_name(&[1; 16])),
        &lease.encode_file(store, 0),
    );
    t.scan(&fs, dir, &store, Duration::from_secs(1)).unwrap();
    assert!(!leases_clear(&t, Duration::from_secs(1), 9));
    assert!(leases_clear(&t, Duration::from_secs(1), 8));
}

/// A file that returns at most three bytes a read.
struct Short(Box<dyn kvik_log::fs::FsFile>);

impl std::fmt::Debug for Short {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Short")
    }
}

impl kvik_log::fs::FsFile for Short {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        let n = buf.len().min(3);
        self.0.read_at(&mut buf[..n], offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync_data(&self) -> std::io::Result<()> {
        self.0.sync_data()
    }
    fn sync_all(&self) -> std::io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> std::io::Result<u64> {
        self.0.len()
    }
    fn try_lock_exclusive(&self) -> std::io::Result<bool> {
        self.0.try_lock_exclusive()
    }
}

#[test]
fn a_device_read_back_of_a_file_giving_short_reads_hashes_every_byte() {
    let fs = MemFs::new();
    let p = Path::new("d/data/short");
    let bytes: Vec<u8> = (0..100u32).map(|i| (i * 7) as u8).collect();
    write(&fs, p, &bytes);
    let mut r = DeviceReadBack::start(&fs, p, sha(&bytes), 1).unwrap();
    r.file = Box::new(Short(fs.open(p, OpenMode::Read).unwrap()));
    let rb = loop {
        if let Some(rb) = r.step(50).unwrap() {
            break rb;
        }
    };
    assert!(rb.matched);
}

#[test]
fn a_device_read_back_step_with_a_zero_budget_still_makes_progress() {
    let fs = MemFs::new();
    let p = Path::new("d/data/zero");
    write(&fs, p, b"abc");
    let mut r = DeviceReadBack::start(&fs, p, sha(b"abc"), 1).unwrap();
    assert_eq!(r.step(0).unwrap(), None);
    assert_eq!(r.step(0).unwrap(), None);
    assert!(r.step(0).unwrap().is_some_and(|b| b.matched));
}

#[test]
fn release_does_not_count_a_kept_damaged_file_as_a_sealed_segment() {
    let fs = MemFs::new();
    let dir = Path::new("store");
    let log = dir.join(kvik_log::store::LOG_DIR);
    let seg = kvik_log::name::SegmentName {
        generation: 1,
        file_id: 4,
        sealed: true,
    }
    .to_string();
    write(&fs, &log.join(&seg), b"seg");
    fs.hard_link(&log.join(&seg), &log.join(format!("{seg}.damaged-9")))
        .unwrap();
    write(&fs, &log.join(format!("{seg}.copy.tmp")), b"copy");
    let damaged_only = kvik_log::name::SegmentName {
        generation: 1,
        file_id: 5,
        sealed: true,
    };
    write(&fs, &log.join(format!("{damaged_only}.damaged-2")), b"old");
    let got = super::super::release_executor::local_sealed(
        &fs,
        dir,
        [1; 16],
        &kvik_files::catalogue::Catalogue::new(),
        1,
    )
    .unwrap();
    assert_eq!(got.into_iter().collect::<Vec<_>>(), [4]);
}
