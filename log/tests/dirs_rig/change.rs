//! A sealed segment changed under its name, or taken away, over a recorded loss (`kvik_log::reseal`), and what the
//! derived files are held against after it.

use std::collections::{BTreeSet, HashMap};

use kvik_log::fs::OpenMode;
use kvik_log::header::HEADER_LEN;
use kvik_log::manifest::{LossCause, LostRange, RECORD_LOST_RANGE};
use kvik_log::reseal::plan;

use super::*;

/// Which batches a sealed segment loses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Head,
    Middle,
    Tail,
    /// All of them: the file is renamed aside.
    Gone,
}

pub const SHAPES: [Shape; 4] = [Shape::Head, Shape::Middle, Shape::Tail, Shape::Gone];

/// Records the positions `first..=last` of segment `file_id`, at `offset` for `length` bytes, as lost.
pub fn record_loss(fs: &MemFs, file_id: u64, (first, last): (u64, u64), offset: u64, length: u64) {
    let path = dir().join("MANIFEST");
    let bytes = fs.read(&path).unwrap();
    let epoch = read_manifest(&bytes, &STORE_ID).unwrap().last_epoch() + 1;
    let l = LostRange {
        positions: None,
        identity: (0, first),
        first: (0, first),
        last: (0, last),
        file_id,
        offset,
        length,
        cause: LossCause::Corruption,
        boot_id: [1; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    };
    let f = fs.open(&path, OpenMode::ReadWrite).unwrap();
    let block = encode_record(RECORD_LOST_RANGE, epoch, 0, 0, Some(&l));
    f.write_at(&block, bytes.len() as u64).unwrap();
    f.sync_all().unwrap();
}

/// Records the loss of `shape` in sealed segment `file_id`, then puts its plan, or nothing, in its place.
pub fn change(fs: &MemFs, file_id: u64, shape: Shape) {
    let path = sealed_path(file_id);
    let id = SegmentIdentity {
        store_id: STORE_ID,
        file_id,
        generation: 0,
    };
    let mut bytes = fs.read(&path).unwrap();
    let found: Vec<_> = scan(&bytes, &id, ScanLimit::End)
        .unwrap()
        .batches
        .iter()
        .map(|b| {
            let c = &b.commit;
            (b.offset, b.end(), c.first_sequence, c.last_sequence)
        })
        .collect();
    assert!(found.len() >= 3, "segment {file_id}");
    let lost = match shape {
        Shape::Head => &found[..1],
        Shape::Middle => &found[found.len() / 2..][..1],
        Shape::Tail => &found[found.len() - 1..],
        Shape::Gone => &found[..],
    };
    let (a, z) = (lost[0], lost[lost.len() - 1]);
    record_loss(fs, file_id, (a.2, z.3), a.0, z.1 - a.0);
    if shape == Shape::Gone {
        let aside = PathBuf::from(format!("{}.damaged-5", path.display()));
        fs.rename(&path, &aside).unwrap();
    } else {
        assert!(a.0 >= HEADER_LEN as u64);
        for b in &mut bytes[a.0 as usize..z.1 as usize] {
            *b ^= 0x5a;
        }
        let new = plan(&bytes, &id, &HashMap::new()).unwrap().bytes(&bytes);
        let side = path.with_extension("copy.tmp");
        let f = fs.open(&side, OpenMode::CreateNew).unwrap();
        f.write_at(&new, 0).unwrap();
        f.sync_all().unwrap();
        fs.rename(&side, &path).unwrap();
    }
    fs.sync_dir(&dir().join("log")).unwrap();
}

/// The log directory a new start of `r`'s store writes over a copy of it, with the derived files there are or without
/// any.
pub fn new_start(r: &Rig, with_derived: bool) -> (Root, Vec<Group>) {
    let fs = r.fs.snapshot();
    if !with_derived {
        for p in r.derived() {
            fs.remove_file(&p).unwrap();
        }
    }
    let w = r.w.as_ref().unwrap();
    let mut d = Directories::new(
        Arc::new(fs.clone()),
        &dir(),
        STORE_ID,
        w.directory_start(),
        DirectoryOptions::default(),
    );
    while !d.started() {
        d.run(w.stats().mark_synced, Duration::ZERO, T0);
    }
    let found = logdir::load(&fs, &dir(), &STORE_ID, &r.catalogue())
        .unwrap()
        .unwrap();
    assert!(stale_groups(&fs).is_empty());
    (found.root.clone(), group_of(&found))
}

/// Group files that hold a record of a sealed segment there is which does not describe it.
pub fn stale_groups(fs: &MemFs) -> BTreeSet<PathBuf> {
    let cat = writer_catalogue(fs, &dir(), &STORE_ID, 0).unwrap();
    directory::list(fs, &dir())
        .unwrap()
        .into_iter()
        .filter(|(f, _, _)| matches!(f, Family::Group(_)))
        .filter(|(_, _, p)| {
            // A power loss may leave one that does not decode.
            let Ok((_, (g, _))) = Group::decode(&fs.read(p).unwrap(), &STORE_ID) else {
                return false;
            };
            g.segments.iter().any(|s| {
                cat.segments.get(&s.file_id).is_some_and(|l| {
                    (l.last_sequence, l.seal) != (s.last_sequence, Some((s.len, s.file_crc32c)))
                })
            })
        })
        .map(|(_, _, p)| p)
        .collect()
}
