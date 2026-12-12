//! The compactor's one lease table at the release unlink (reader cuts RC8a, Q-7095, Amendment 4 G1).

use std::path::Path;

use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs};

use super::executor::{appender, compacted, later, present, releaser, step_on};
use super::*;
use crate::durable::release_executor::Did;
use kvik_files::release::Held;

/// Removes `victim` after each listing of `leases/` returns, before its files are read.
#[derive(Debug)]
struct RemovesDuringListing<'a> {
    fs: &'a MemFs,
    victim: std::path::PathBuf,
}

impl Fs for RemovesDuringListing<'_> {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.fs.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.fs.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let out = self.fs.read_dir(path)?;
        if path.ends_with(kvik_log::store::LEASES_DIR) {
            let _ = self.fs.remove_file(&self.victim);
        }
        Ok(out)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.fs.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.fs.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.fs.sync_dir(path)
    }
    fn free_space(&self, path: &Path) -> io::Result<u64> {
        self.fs.free_space(path)
    }
    fn total_space(&self, path: &Path) -> io::Result<u64> {
        self.fs.total_space(path)
    }
}

fn write_lease(fs: &MemFs, path: &Path) {
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(b"not a lease", 0).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn a_lease_file_removed_during_the_listing_unlinks_nothing() {
    let (r, _, descs, _) = compacted("lease-removed-mid-listing");
    let leases = r.dir.join(kvik_log::store::LEASES_DIR);
    write_lease(&r.fs, &leases.join(kvik_log::lease::lease_name(&[7; 16])));
    let victim = leases.join(kvik_log::lease::lease_name(&[9; 16]));
    write_lease(&r.fs, &victim);
    let fs = RemovesDuringListing {
        fs: &r.fs,
        victim: victim.clone(),
    };
    let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
    let mut last = None;
    for _ in 0..10_000 {
        match step_on(&mut rel, &mut a, &r, &fs, &at, &BTreeSet::new()).unwrap() {
            Did::Read | Did::Recorded(_) => {}
            d => {
                last = Some(d);
                break;
            }
        }
        if !matches!(r.fs.read_dir(&leases), Ok(e) if e.iter().any(|e| victim.ends_with(&e.name))) {
            write_lease(&r.fs, &victim);
        }
    }
    assert_eq!(last, Some(Did::Held(Held::Order)));
    assert!(present(&r, &descs[0]) && present(&r, &descs[1]));
    assert_eq!(rel.stats().awaiting_why.as_deref(), Some("Leases"));
}
