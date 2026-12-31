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

/// `b` with a byte in its middle changed.
fn changed(mut b: Vec<u8>) -> Vec<u8> {
    let middle = b.len() / 2;
    b[middle] ^= 1;
    b
}

fn aside(r: &Rig, d: &FileDescription) -> Option<Vec<u8>> {
    let path = segment_path(&r.dir, d.generation, d.file_id);
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    r.fs.read(&path.with_file_name(kvik_log::fs::aside_name(&name, 0)))
}

#[test]
fn a_file_put_under_a_segments_name_after_its_check_is_not_unlinked() {
    for own_header in [false, true] {
        let (r, _, descs, _) = compacted(&format!("stray-at-unlink-{own_header}"));
        let fs = PutsDuringListing {
            fs: &r.fs,
            at: segment_path(&r.dir, descs[0].generation, descs[0].file_id),
            bytes: match own_header {
                true => changed(bytes(&r, &descs[0])),
                false => bytes(&r, &descs[2]),
            },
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
        assert!(e.to_string().contains("not the segment released"), "{e}");
        assert_eq!(rel.stats().awaiting_why.as_deref(), Some("Stray"));
        assert_eq!(r.fs.read(&fs.at).unwrap(), fs.bytes);
        assert_eq!(rel.stats().released_segments, 0);
        // The next steps know it: one a reader takes for the segment goes aside, and the next segment is released.
        let did = drive(&mut rel, &mut a, &r, &at);
        assert_eq!(did.contains(&Did::KeptAside), own_header, "{did:?}");
        assert!(did.contains(&Did::Unlinked(key(&descs[1]))), "{did:?}");
        assert!(!did.contains(&Did::Unlinked(key(&descs[0]))), "{did:?}");
        let lies = match own_header {
            true => aside(&r, &descs[0]),
            false => r.fs.read(&fs.at),
        };
        assert_eq!(lies.as_ref(), Some(&fs.bytes));
    }
}

/// Releases the first segment of `r` and puts a changed one under its name; its bytes.
fn first_changed(r: &Rig, d: &FileDescription) -> Vec<u8> {
    let bytes = changed(bytes(r, d));
    let (mut a, mut rel, at) = (appender(r), releaser(), later(r));
    while present(r, d) {
        step(&mut rel, &mut a, r, &at, &BTreeSet::new()).unwrap();
    }
    put(
        &r.fs,
        &segment_path(&r.dir, d.generation, d.file_id),
        &bytes,
    );
    bytes
}

#[test]
fn a_file_taken_for_a_released_segment_that_cannot_be_moved_holds_the_next_release_and_stays() {
    let (r, _, descs, _) = compacted("stray-cannot-move");
    let bytes = first_changed(&r, &descs[0]);
    let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
    r.fs.fail_nth(
        FaultOp::Rename,
        ".aside-",
        0,
        io::ErrorKind::PermissionDenied,
    );
    let e = step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(rel.stats().awaiting_why.as_deref(), Some("Stray"));
    assert!(!rel.stats().step_errors.eq(&0) && present(&r, &descs[1]));
    let first = segment_path(&r.dir, descs[0].generation, descs[0].file_id);
    assert_eq!(r.fs.read(&first).as_ref(), Some(&bytes));
    let did = drive(&mut rel, &mut a, &r, &at);
    assert_eq!(did.first(), Some(&Did::KeptAside));
    assert_eq!(aside(&r, &descs[0]), Some(bytes));
    assert!(!present(&r, &descs[1]));
}

#[test]
fn a_failed_directory_sync_after_a_move_aside_latches_the_executor() {
    let (r, _, descs, _) = compacted("stray-move-sync");
    let bytes = first_changed(&r, &descs[0]);
    let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
    let log = r.dir.join(LOG_DIR).to_string_lossy().into_owned();
    r.fs.fail_nth(FaultOp::SyncDir, &log, 0, io::ErrorKind::Other);
    step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap_err();
    assert_eq!(rel.stats().awaiting_why.as_deref(), Some("Fault"));
    let next = step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap();
    assert_eq!(next, Did::Faulted);
    assert_eq!(aside(&r, &descs[0]), Some(bytes));
    assert!(present(&r, &descs[1]));
}

/// Q-13690: a file under a released name is read once for its length, but never unlinked unread.
#[test]
fn a_changed_file_under_a_released_name_is_named_by_both_listings() {
    let (r, _, descs, _) = compacted("stray-own-name");
    let original = bytes(&r, &descs[0]);
    let changed = first_changed(&r, &descs[0]);
    let a = appender(&r);
    let first = segment_path(&r.dir, descs[0].generation, descs[0].file_id);
    let look = || {
        let entries = r.fs.read_dir(&r.dir.join(LOG_DIR)).unwrap();
        let sealed = sealed_in_log(&r.fs, &r.dir, store_id(&r)).unwrap();
        let by_catalogue = sealed_by_catalogue(&r.fs, &r.dir, store_id(&r), a.catalogue(), entries);
        assert_eq!(sealed.kept, by_catalogue);
        sealed
    };
    for file in [changed, vec![0xEE; 900]] {
        put(&r.fs, &first, &file);
        let sealed = look();
        assert_eq!(sealed.strays.named, BTreeSet::from([key(&descs[0])]));
        assert_eq!(sealed.kept, descs[1..].iter().map(key).collect());
        r.fs.remove_file(&first).unwrap();
        assert_eq!(look().strays, Strays::default());
    }
    put(&r.fs, &first, &original);
    let sealed = look();
    assert_eq!(sealed.strays, Strays::default());
    assert_eq!(sealed.kept, descs.iter().map(key).collect());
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
    put(&r.fs, &first, &changed(original.clone()));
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

/// The outcomes of a release over files changed since they were sealed, `budget` bytes hashed a step.
fn released_changed(name: &str, budget: Option<u64>) -> (Rig, Vec<FileDescription>, Vec<Did>) {
    let (r, _, descs, _) = compacted(name);
    for d in &descs[..2] {
        let b = changed(bytes(&r, d));
        put(&r.fs, &segment_path(&r.dir, d.generation, d.file_id), &b);
    }
    let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
    rel.rel.hash_budget = budget.unwrap_or(rel.rel.hash_budget);
    let mut did = Vec::new();
    while present(&r, &descs[1]) {
        did.push(step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap());
        assert!(did.len() < 10_000);
    }
    (r, descs, did)
}

#[test]
fn each_changed_segment_one_record_releases_is_unlinked_and_none_is_kept_aside() {
    let (r, descs, did) = released_changed("release-changed", None);
    let of = |d: &Did| matches!(d, Did::Recorded(_));
    assert_eq!(did.iter().filter(|d| of(d)).count(), 1, "{did:?}");
    for d in &descs[..2] {
        assert!(did.contains(&Did::Unlinked(key(d))), "{did:?}");
        assert!(aside(&r, d).is_none() && !present(&r, d));
    }
}

#[test]
fn the_files_one_record_names_are_hashed_in_steps_before_it() {
    let (_, descs, whole) = released_changed("release-hashed", None);
    let (_, _, parts) = released_changed("release-hashed-parts", Some(1));
    let reads = |did: &[Did]| did.iter().filter(|d| **d == Did::Read).count();
    let (more, named) = (reads(&parts) - reads(&whole), descs.len());
    assert!((1..named).contains(&more), "{more} of {named}");
    let acts = |did: Vec<Did>| {
        did.into_iter()
            .filter(|d| *d != Did::Read)
            .collect::<Vec<_>>()
    };
    assert_eq!(acts(parts), acts(whole));
}

#[test]
fn a_release_record_ends_below_a_file_that_cannot_be_read() {
    let (r, _, descs, _) = compacted("release-unreadable");
    let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
    let path = segment_path(&r.dir, descs[1].generation, descs[1].file_id);
    r.fs.fail_opens(path.to_str());
    while present(&r, &descs[0]) {
        step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap();
    }
    assert_eq!(a.catalogue().released().len(), 1);
    assert!(present(&r, &descs[1]));
    r.fs.fail_opens(None);
    let did = drive(&mut rel, &mut a, &r, &at);
    assert!(did.contains(&Did::Unlinked(key(&descs[1]))), "{did:?}");
}

/// Nothing is recorded, and the next step reads it again.
#[test]
fn a_release_whose_first_file_does_not_read_to_its_end_fails_as_the_read_did() {
    let begun = |steps: usize| {
        let (r, _, descs, _) = compacted("release-first-unreadable");
        let (mut a, mut rel, at) = (appender(&r), releaser(), later(&r));
        for _ in 0..steps {
            let did = step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap();
            assert_eq!(did, Did::Read);
        }
        (r, descs, a, rel, at)
    };
    let (r, _, mut a, mut rel, at) = begun(0);
    let mut before = 0;
    while step(&mut rel, &mut a, &r, &at, &BTreeSet::new()).unwrap() == Did::Read {
        before += 1;
    }
    let mut failed = 0;
    // The hash is read in the step that records the release, after its check read the ends of the file.
    for skip in 0..16 {
        let (r, descs, mut a, mut rel, at) = begun(before);
        let path = segment_path(&r.dir, descs[0].generation, descs[0].file_id);
        let name = path.file_name().unwrap().to_str().unwrap();
        let kind = io::ErrorKind::TimedOut;
        r.fs.fail_nth(FaultOp::Read, name, skip, kind);
        // A read of the second check ends the record before its first segment: another error, retried too.
        if let Err(e) = step(&mut rel, &mut a, &r, &at, &BTreeSet::new())
            && e.kind() == kind
        {
            let why = rel.stats().awaiting_why.clone();
            assert_eq!(why, Some(format!("hash: {e}")), "read {skip}");
            failed += 1;
        }
        while present(&r, &descs[0]) {
            let _ = step(&mut rel, &mut a, &r, &at, &BTreeSet::new());
        }
    }
    assert!(failed > 0);
}
