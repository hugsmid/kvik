//! RC-4 and RC-9: a view's catalogue comes from the manifest its cut names, and a compacted file absent under it is
//! judged against that manifest (design reader-cuts 3.1, 3.4).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_chunk::file::Level;
use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use kvik_log::reader::Wanted;
use kvik_log::store::MANIFEST;

use super::super::chunk_rig::ChunkRig;
use crate::durable::read::chunks::{Chunks, ChunksError};
use crate::durable::reader::DurableReader;
use crate::error::QueryError;

const H: i64 = 3_600_000_000_000;

/// Run at each open of the manifest for reading with how many came before; returns the bytes to put in its place.
type Swap = Box<dyn FnMut(u32) -> Option<Vec<u8>> + Send>;

struct HookFs {
    inner: MemFs,
    hook: Mutex<(u32, Option<Swap>)>,
}

impl std::fmt::Debug for HookFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HookFs")
    }
}

fn put(fs: &MemFs, path: &Path, bytes: &[u8]) {
    let f = fs.open(path, OpenMode::ReadWrite).unwrap();
    f.set_len(0).unwrap();
    f.write_at(bytes, 0).unwrap();
    f.sync_all().unwrap();
}

impl Fs for HookFs {
    fn open(&self, path: &Path, mode: OpenMode) -> std::io::Result<Box<dyn FsFile>> {
        if mode == OpenMode::Read && path.ends_with(MANIFEST) {
            let mut h = self.hook.lock().unwrap();
            let n = h.0;
            h.0 += 1;
            if let Some(bytes) = h.1.as_mut().and_then(|f| f(n)) {
                put(&self.inner, path, &bytes);
            }
        }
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
    fn space(&self, path: &Path) -> std::io::Result<kvik_log::fs::Space> {
        self.inner.space(path)
    }
}

fn hooked_reader(rig: &ChunkRig) -> (DurableReader, Arc<HookFs>) {
    hooked_reader_on(rig, rig.fs.clone())
}

fn hooked_reader_on(rig: &ChunkRig, inner: MemFs) -> (DurableReader, Arc<HookFs>) {
    let fs = Arc::new(HookFs {
        inner,
        hook: Mutex::new((0, None)),
    });
    let mut env = rig.config.env.clone();
    env.fs = fs.clone();
    let hour = Duration::from_secs(3_600);
    (DurableReader::open(&rig.dir, &env, hour, hour).unwrap(), fs)
}

fn arm(fs: &HookFs, swap: Swap) {
    *fs.hook.lock().unwrap() = (0, Some(swap));
}

/// Two published runs; the manifest's bytes after the first, which the second's do not extend back to.
fn two_runs(name: &str) -> (ChunkRig, Vec<u8>) {
    let mut rig = ChunkRig::new(name, 2);
    rig.emit(&[(0, 0, 1.0), (1, 0, 2.0)]);
    rig.seal_then(&[(0, H, 3.0)]);
    assert!(rig.compact() > 0);
    let first = rig.fs.read(&rig.dir.join(MANIFEST)).unwrap();
    rig.seal_then(&[(1, 2 * H, 4.0)]);
    assert!(rig.compact() > 0);
    (rig, first)
}

fn whole(rig: &ChunkRig, id: usize) -> [Wanted; 1] {
    [Wanted {
        series_id: rig.ids[id].0,
        from: i64::MIN,
        to: i64::MAX,
    }]
}

#[test]
fn a_manifest_shortened_under_a_witness_is_unsettled_and_one_that_extends_it_is_read() {
    let (rig, first) = two_runs("witness-unit");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let w = v.chunks().witness().expect("read at a cut").clone();
    let fs = &rig.fs;
    let at = |e| Chunks::at_cut(fs, &rig.dir, &rig.w.store_id, e, &w);
    assert_eq!(at(v.cut().epoch).as_ref(), Ok(&**v.chunks()));
    rig.emit(&[(0, 3 * H, 5.0)]);
    put(fs, &rig.dir.join(MANIFEST), &first);
    assert_eq!(at(v.cut().epoch), Err(ChunksError::Unsettled));
    fs.remove_file(&rig.dir.join(MANIFEST)).unwrap();
    assert_eq!(at(v.cut().epoch), Err(ChunksError::Unsettled));
}

#[test]
fn a_manifest_replaced_between_the_cut_and_the_catalogue_read_yields_no_view() {
    let (rig, first) = two_runs("witness-replaced");
    let second = rig.fs.read(&rig.dir.join(MANIFEST)).unwrap();
    let (r, fs) = hooked_reader(&rig);
    let held = r.snapshot().unwrap();
    put(&rig.fs, &rig.dir.join(MANIFEST), &first);
    rig.emit(&[(0, 3 * H, 5.0)]);
    r.snapshot().unwrap();
    rig.emit(&[(1, 3 * H, 6.0)]);
    // The log reader takes the longer manifest at each open, the catalogue read meets the shorter.
    let (a, b) = (first.clone(), second.clone());
    arm(
        &fs,
        Box::new(move |n| Some(if n % 2 == 0 { b.clone() } else { a.clone() })),
    );
    let before = r.cuts_held();
    let got = r.snapshot().map(|v| v.cut().epoch);
    assert_eq!(
        got.err().map(|e| e.to_string()),
        Some(QueryError::CutExpired.to_string())
    );
    assert!(
        r.cuts_held() <= before,
        "each unsettled try releases its cut"
    );
    // Shortened once, before the catalogue read of the first try: the round takes the manifest again.
    put(&rig.fs, &rig.dir.join(MANIFEST), &second);
    rig.emit(&[(0, 4 * H, 7.0)]);
    let a = first.clone();
    arm(&fs, Box::new(move |n| (n == 1).then(|| a.clone())));
    let v = r.snapshot().unwrap();
    let w = v.chunks().witness().unwrap();
    let cat = Chunks::at_cut(&rig.fs, &rig.dir, &rig.w.store_id, v.cut().epoch, w).unwrap();
    assert_eq!(&cat, &**v.chunks());
    assert!(
        v.cut().epoch < held.cut().epoch,
        "the view is the shorter manifest's"
    );
}

#[test]
fn a_compacted_file_absent_under_a_moved_manifest_ends_the_cut_and_marks_nothing() {
    let (mut rig, _) = two_runs("absent-moved");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let held: Vec<_> = v
        .chunks()
        .files()
        .iter()
        .map(|f| (f.generation, f.file_id))
        .collect();
    assert!(rig.merge(Level::Hour) > 0);
    for key in &held {
        rig.fs.remove_file(&rig.files()[key]).unwrap();
    }
    let got = r.lookup(&v, &whole(&rig, 0));
    assert!(matches!(got, Err(QueryError::CutExpired)), "{got:?}");
    assert!(r.damage_reasons().is_empty());
    assert!(r.lookup(&r.snapshot().unwrap(), &whole(&rig, 0)).is_ok());
}

#[test]
fn a_compacted_file_absent_under_an_unmoved_manifest_is_corrupt_and_marked() {
    let (rig, _) = two_runs("absent-unmoved");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    for f in v.chunks().files() {
        rig.fs
            .remove_file(&rig.files()[&(f.generation, f.file_id)])
            .unwrap();
    }
    let got = r.lookup(&v, &whole(&rig, 0));
    assert!(matches!(got, Err(QueryError::Corrupt { .. })), "{got:?}");
    assert!(!r.damage_reasons().is_empty());
}

#[test]
fn a_compacted_file_absent_after_a_renewal_took_the_retiring_record_ends_the_cut_and_marks_nothing()
{
    let (mut rig, _) = two_runs("absent-renewed");
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    let held: Vec<_> = v
        .chunks()
        .files()
        .iter()
        .map(|f| (f.generation, f.file_id))
        .collect();
    assert!(rig.merge(Level::Hour) > 0);
    for key in &held {
        rig.fs.remove_file(&rig.files()[key]).unwrap();
    }
    // Past half the lease refresh and inside the cut's age: the lookup renews, taking the retiring record first.
    rig.clock.advance(Duration::from_secs(31 * 60));
    let got = r.lookup(&v, &whole(&rig, 0));
    assert!(matches!(got, Err(QueryError::CutExpired)), "{got:?}");
    assert!(r.damage_reasons().is_empty());
}

#[test]
fn a_failed_manifest_check_for_an_absent_file_is_an_io_error_and_never_ends_the_cut() {
    let (rig, _) = two_runs("absent-check-fails");
    let files = rig.files();
    let r = rig.reader();
    let v = r.snapshot().unwrap();
    for f in v.chunks().files() {
        rig.fs
            .remove_file(&files[&(f.generation, f.file_id)])
            .unwrap();
    }
    // The writer's threads read the manifest on `rig.fs` and would take a counted fault; this copy is the reader's alone.
    let fs = rig.fs.snapshot();
    let mut env = rig.config.env.clone();
    env.fs = Arc::new(fs.clone());
    let hour = Duration::from_secs(3_600);
    let mut check = 0;
    for skip in 0..6 {
        let r = DurableReader::open(&rig.dir, &env, hour, hour).unwrap();
        let v = r.snapshot().unwrap();
        fs.fail_nth(
            kvik_log::fs::FaultOp::Read,
            MANIFEST,
            skip,
            std::io::ErrorKind::Other,
        );
        let got = r.lookup(&v, &whole(&rig, 0));
        fs.restart();
        assert!(
            !matches!(got, Err(QueryError::CutExpired)),
            "skip {skip}: {got:?}"
        );
        if let Err(QueryError::Io { path, .. }) = &got {
            assert!(r.damage_reasons().is_empty(), "skip {skip}");
            check += usize::from(!path.ends_with(MANIFEST));
        }
    }
    assert!(check > 0, "a skip fails the absence check itself");
}

#[test]
fn a_compacted_file_absent_under_a_manifest_with_a_torn_tail_is_corrupt_and_marked() {
    for (name, tail) in [("torn-garbage", [0xABu8; 37]), ("torn-zeros", [0u8; 37])] {
        let (rig, _) = two_runs(name);
        let m = rig.dir.join(MANIFEST);
        let mut bytes = rig.fs.read(&m).unwrap();
        bytes.extend_from_slice(&tail);
        put(&rig.fs, &m, &bytes);
        let r = rig.reader();
        let v = r.snapshot().unwrap();
        for f in v.chunks().files() {
            rig.fs
                .remove_file(&rig.files()[&(f.generation, f.file_id)])
                .unwrap();
        }
        let got = r.lookup(&r.snapshot().unwrap(), &whole(&rig, 0));
        assert!(
            matches!(got, Err(QueryError::Corrupt { .. })),
            "{name}: {got:?}"
        );
        assert!(!r.damage_reasons().is_empty(), "{name}");
    }
}

/// Voids the series directories, so a seed reads from the kept log's start.
fn void(rig: &ChunkRig) {
    // The marker left standing, as after a failed void: a directory the writer writes later is voided as well.
    let derived = rig.dir.join("derived");
    rig.fs.create_dir_all(&derived).unwrap();
    let marker = derived.join(kvik_log::directory::SERIES_VOID);
    rig.fs.open(&marker, OpenMode::CreateNew).unwrap();
}

/// Writes the mark again with its last durable sequence at `last`.
fn lower_mark(fs: &MemFs, dir: &Path, last: u64) {
    let path = dir.join("log/MARK");
    let b = fs.read(&path).unwrap();
    let mut id = [0u8; 16];
    id.copy_from_slice(&b[16..32]);
    let (_, mark) = kvik_log::mark::read_mark(&b, &id).unwrap().unwrap();
    let next = kvik_log::mark::MarkSlot {
        counter: mark.counter + 1,
        last_sequence: last,
        ..mark
    };
    fs.poke(
        &path,
        0,
        &kvik_log::mark::encode_mark_file([Some(next), None]),
    );
}

#[test]
fn a_seed_from_the_log_start_holds_no_compacted_entry_above_the_mark() {
    let (rig, _) = two_runs("seed-bound");
    void(&rig);
    let r = rig.reader();
    r.refresh().unwrap();
    let top = r.held_entries().iter().max().unwrap().sequence;
    lower_mark(&rig.fs, &rig.dir, top - 1);
    let r = rig.reader();
    r.refresh().unwrap();
    assert!(!r.seeded(), "from the kept log's start");
    let held = r.held_entries();
    assert!(held.iter().all(|p| p.sequence < top), "{held:?}");
}

#[test]
fn a_manifest_replaced_between_the_seeds_reread_and_its_entries_read_seeds_again() {
    let (rig, first) = two_runs("seed-witness");
    let second = rig.fs.read(&rig.dir.join(MANIFEST)).unwrap();
    void(&rig);
    // A file the rig's writer changes during a seed calls for one more seed; this copy is the reader's alone.
    let (r, fs) = hooked_reader_on(&rig, rig.fs.snapshot());
    // Open 0 is the seed's reread; open 1 is its entries read, which gets the shorter manifest, and later opens the longer.
    arm(
        &fs,
        Box::new(move |n| match n {
            0 => None,
            1 => Some(first.clone()),
            _ => Some(second.clone()),
        }),
    );
    r.refresh().unwrap();
    assert!(!r.seeded(), "from the kept log's start");
    assert_eq!(r.seeds.load(std::sync::atomic::Ordering::Relaxed), 2);
}
