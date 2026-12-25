//! Copies of sealed segments beside a release (`format.md` A.12; Q-4162): no listing takes one for a segment, and
//! none is unlinked.

use std::path::Path;

use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs};

use super::executor::{appender, compacted, drive, later, present, releaser, step, step_on};
use super::*;
use crate::durable::manifest::listing::{Sealed, Strays, sealed_by_catalogue, sealed_in_log};
use crate::durable::open::released_prefix;
use crate::durable::release_executor::{Did, segment_path};

fn put(fs: &MemFs, path: &Path, bytes: &[u8]) {
    let _ = fs.remove_file(path);
    let f = fs.open(path, OpenMode::CreateNew).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

fn bytes(r: &Rig, d: &FileDescription) -> Vec<u8> {
    r.fs.read(&segment_path(&r.dir, d.generation, d.file_id))
        .unwrap()
}

fn store_id(r: &Rig) -> [u8; 16] {
    kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id
}

fn key(d: &FileDescription) -> (u32, u64) {
    (d.generation, d.file_id)
}

/// Puts `bytes` under `at` at each listing of `leases/`, the last look before an unlink.
#[derive(Debug)]
struct PutsDuringListing<'a> {
    fs: &'a MemFs,
    at: std::path::PathBuf,
    bytes: Vec<u8>,
}

impl Fs for PutsDuringListing<'_> {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.fs.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.fs.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        if path.ends_with(kvik_log::store::LEASES_DIR) {
            put(self.fs, &self.at, &self.bytes);
        }
        self.fs.read_dir(path)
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
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        self.fs.space(path)
    }
}

#[test]
fn a_copy_put_under_a_segments_name_after_its_check_is_not_unlinked() {
    let (r, _, descs, _) = compacted("stray-at-unlink");
    let fs = PutsDuringListing {
        fs: &r.fs,
        at: segment_path(&r.dir, descs[0].generation, descs[0].file_id),
        bytes: bytes(&r, &descs[2]),
    };
    let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
    let mut refused = None;
    for _ in 0..10_000 {
        match step_on(&mut rel, &mut a, &r, &fs, &at, &BTreeSet::new()) {
            Ok(Did::Read | Did::Recorded(_)) => {}
            other => {
                refused = Some(other);
                break;
            }
        }
    }
    let e = refused.unwrap().unwrap_err();
    assert!(e.to_string().contains("holds another segment"), "{e}");
    assert_eq!(r.fs.read(&fs.at).unwrap(), fs.bytes);
    assert_eq!(rel.stats().released_segments, 0);
}

#[test]
fn a_copy_below_the_lowest_segment_holds_no_release_and_stays() {
    let (r, _, descs, _) = compacted("stray-below");
    let g = descs[0].generation;
    let (low, copy) = (segment_path(&r.dir, g, 0), bytes(&r, &descs[0]));
    put(&r.fs, &low, &copy);
    let did = drive(&mut releaser(), &mut appender(&r), &r, &later(&r));
    let unlinked: Vec<_> = did
        .iter()
        .filter(|d| matches!(d, Did::Unlinked(_)))
        .collect();
    assert_eq!(
        unlinked,
        [
            &Did::Unlinked(key(&descs[0])),
            &Did::Unlinked(key(&descs[1]))
        ]
    );
    assert_eq!(r.fs.read(&low).unwrap(), copy);
}

#[test]
fn a_copy_of_a_released_segment_is_set_aside_by_the_lister_with_and_without_the_memo() {
    let (r, _, descs, _) = compacted("stray-listed");
    let g = descs[0].generation;
    let copy = bytes(&r, &descs[0]);
    put(&r.fs, &segment_path(&r.dir, g, 900), &copy);
    let look = || sealed_in_log(&r.fs, &r.dir, store_id(&r)).unwrap();
    let sealed = |kept: &[FileDescription], strays: &[(u32, u64)]| Sealed {
        kept: kept.iter().map(key).collect(),
        strays: Strays {
            named: strays.iter().copied().collect(),
            aside: BTreeSet::new(),
        },
    };
    assert_eq!(look(), sealed(&descs, &[(g, 900)]));
    drive(&mut releaser(), &mut appender(&r), &r, &later(&r));
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    assert_eq!(look(), sealed(&descs[2..], &[(g, 900)]));
    // Another set of unlisted names: judged afresh, by the recorded hash alone.
    put(&r.fs, &segment_path(&r.dir, g, 901), &copy);
    put(&r.fs, &segment_path(&r.dir, g, descs[1].file_id), &copy);
    let strays = [(g, descs[1].file_id), (g, 900), (g, 901)];
    assert_eq!(look(), sealed(&descs[2..], &strays));
}

#[test]
fn the_catalogues_listing_leaves_out_copies_beside_a_misnamed_file_which_stays_a_segment() {
    let (r, _, descs, _) = compacted("stray-by-catalogue");
    let g = descs[0].generation;
    let copy = bytes(&r, &descs[0]);
    let mut changed = copy.clone();
    *changed.last_mut().unwrap() ^= 1;
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    let look = || {
        let entries = r.fs.read_dir(&r.dir.join(LOG_DIR)).unwrap();
        sealed_by_catalogue(&r.fs, &r.dir, store_id(&r), a.catalogue(), entries)
    };
    put(&r.fs, &segment_path(&r.dir, g, 900), &copy);
    assert_eq!(look(), BTreeSet::from([key(&descs[2])]));
    put(&r.fs, &segment_path(&r.dir, g, 901), &changed);
    assert_eq!(look(), BTreeSet::from([key(&descs[2]), (g, 901)]));
    put(&r.fs, &segment_path(&r.dir, g, descs[1].file_id), &changed);
    assert_eq!(
        look(),
        BTreeSet::from([key(&descs[2]), (g, 901)]),
        "what lies under a released name is not the segment released"
    );
}

#[test]
fn a_released_prefix_is_seen_past_a_copy_under_the_released_name() {
    let (r, _, descs, _) = compacted("stray-hides-prefix");
    let first = segment_path(&r.dir, descs[0].generation, descs[0].file_id);
    let (original, copy) = (bytes(&r, &descs[0]), bytes(&r, &descs[1]));
    let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
    while present(&r, &descs[0]) {
        step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap();
    }
    assert!(present(&r, &descs[1]));
    let seen = || released_prefix(&r.fs, &r.dir, &store_id(&r));
    assert!(seen());
    put(&r.fs, &first, &copy);
    assert!(seen());
    put(&r.fs, &first, &original);
    assert!(!seen(), "control: the segment itself is back");
}

#[test]
fn a_live_listed_name_counts_as_a_segment_when_the_manifest_on_disk_no_longer_says_so() {
    let (r, _, descs, _) = compacted("stray-listed-name");
    let g = descs[0].generation;
    let (id, copy) = (store_id(&r), bytes(&r, &descs[0]));
    let a = appender(&r);
    let mut changed = copy.clone();
    *changed.last_mut().unwrap() ^= 1;
    put(&r.fs, &segment_path(&r.dir, g, 901), &changed);
    put(&r.fs, &segment_path(&r.dir, g, descs[2].file_id), &copy);
    r.fs.remove_file(&r.dir.join(kvik_log::store::MANIFEST))
        .unwrap();
    let entries = r.fs.read_dir(&r.dir.join(LOG_DIR)).unwrap();
    let mut want: BTreeSet<_> = descs.iter().map(key).collect();
    want.insert((g, 901));
    assert_eq!(
        sealed_by_catalogue(&r.fs, &r.dir, id, a.catalogue(), entries),
        want
    );
}
