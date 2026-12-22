//! The open-time check of unlisted sealed segments' headers against their names (format.md A.12): a misnamed segment
//! refuses the open, and an identical copy of another sealed segment under a further name is set aside.

use std::io;
use std::path::{Path, PathBuf};

use crate::directory::catalogue::read_exact_at;
use crate::fs::{Fs, FsFile, OpenMode, read_file};
use crate::header::{FileHeader, HEADER_LEN};
use crate::manifest::MAX_MANIFEST_FILE;
use crate::mark::{MarkSlot, read_mark};
use crate::name::SegmentName;
use crate::reader::MAX_PROBES;
use crate::store::StoreError;

/// What the check found for the sealed segments of a store.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SealedCheck {
    /// (generation, file id) of identical copies of another sealed segment, to be left out of the log.
    pub duplicates: Vec<(u32, u64)>,
}

impl SealedCheck {
    /// Whether the segment named `n` stays in the log: it is no duplicate set aside.
    pub fn keeps(&self, n: &SegmentName) -> bool {
        !self.duplicates.contains(&(n.generation, n.file_id))
    }
}

/// What a sealed segment's header says of its name (A.12).
#[derive(Debug)]
pub(crate) enum Named {
    /// The header agrees with the name, in a version and of a kind this program reads.
    Own,
    /// Left to the segment's own checks: its header does not decode, or a manifest record lists it.
    Unreadable,
    /// An identical copy of the segment its header names.
    Copy,
    /// A version refusal, or a header that names another segment or store.
    Refused(StoreError),
}

fn agrees(store_id: &[u8; 16], n: &SegmentName, h: &FileHeader) -> bool {
    h.store_id == *store_id && h.file_id == n.file_id && h.generation == n.generation
}

/// The segment `h` names, sealed.
pub(crate) fn named_by(h: &FileHeader) -> SegmentName {
    SegmentName {
        generation: h.generation,
        file_id: h.file_id,
        sealed: true,
    }
}

/// Whether `h` agrees with `name` in a version and of a kind this program reads.
pub(crate) fn is_own(store_id: &[u8; 16], name: &SegmentName, h: &FileHeader) -> bool {
    agrees(store_id, name, h)
        && h.format_major <= crate::FORMAT_MAJOR
        && h.kind == crate::header::kind::LOG_SEGMENT
}

/// Judges the sealed segment `name` at `path` by its `header`. `listed`, whether a manifest record lists a segment, is
/// asked only about one whose header disagrees.
pub(crate) fn judge(
    fs: &dyn Fs,
    store_id: &[u8; 16],
    name: &SegmentName,
    path: &Path,
    header: Option<&FileHeader>,
    listed: &dyn Fn(&SegmentName) -> bool,
) -> Named {
    let Some(h) = header else {
        return Named::Unreadable;
    };
    if is_own(store_id, name, h) {
        return Named::Own;
    }
    if listed(name) {
        return Named::Unreadable;
    }
    if let Err(e) = refuse_version(path, h) {
        return Named::Refused(e);
    }
    let original = named_by(h);
    let original_path = path.with_file_name(original.to_string());
    if h.store_id == *store_id
        && header_of(fs, &original_path).is_some_and(|oh| agrees(store_id, &original, &oh))
        && identical(fs, path, &original_path)
    {
        return Named::Copy;
    }
    let detail = if h.store_id != *store_id {
        "the header names another store".to_owned()
    } else if h.file_id != name.file_id {
        format!(
            "file_id is {} in the header, {} in the name",
            h.file_id, name.file_id
        )
    } else {
        format!(
            "generation is {} in the header, {} in the name",
            h.generation, name.generation
        )
    };
    Named::Refused(StoreError::SegmentMisnamed {
        file: path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        detail,
    })
}

/// Checks the header of each sealed segment for which `unlisted` holds against its name. A header that cannot be read
/// or does not decode is left to the segment's own checks (`segment_unreadable`, `segment_damaged`). A header naming
/// another sealed segment whose header agrees with its own name makes the file a duplicate of it when the bytes are
/// equal; any other disagreement refuses with [`StoreError::SegmentMisnamed`].
pub fn check_sealed(
    fs: &dyn Fs,
    store_id: [u8; 16],
    sealed: &[(SegmentName, PathBuf)],
    unlisted: impl Fn(&SegmentName) -> bool,
) -> Result<SealedCheck, StoreError> {
    let mut out = SealedCheck::default();
    for (name, path) in sealed.iter().filter(|(n, _)| unlisted(n)) {
        let header = header_of(fs, path);
        match judge(fs, &store_id, name, path, header.as_ref(), &|_| false) {
            Named::Own | Named::Unreadable => {}
            Named::Copy => out.duplicates.push((name.generation, name.file_id)),
            Named::Refused(e) => return Err(e),
        }
    }
    Ok(out)
}

/// A newer `format_major` or a kind other than a log segment is a version refusal, judged before the name (A.3).
fn refuse_version(path: &Path, h: &FileHeader) -> Result<(), StoreError> {
    let error = if h.format_major > crate::FORMAT_MAJOR {
        crate::FormatError::Unsupported {
            offset: 0,
            element: crate::Element::FormatMajor(h.format_major),
        }
    } else if h.kind != crate::header::kind::LOG_SEGMENT {
        crate::FormatError::WrongKind {
            found: h.kind,
            expected: crate::header::kind::LOG_SEGMENT,
        }
    } else {
        return Ok(());
    };
    let file = path
        .file_name()
        .map_or_else(PathBuf::new, |n| Path::new(crate::store::LOG_DIR).join(n));
    Err(StoreError::unsupported(file, error))
}

fn header_of(fs: &dyn Fs, path: &Path) -> Option<FileHeader> {
    header_in(&*fs.open(path, OpenMode::Read).ok()?)
}

fn header_in(f: &dyn FsFile) -> Option<FileHeader> {
    let mut b = [0u8; HEADER_LEN];
    read_exact_at(f, &mut b, 0)?;
    FileHeader::decode(&b)
}

/// Whether both files read whole and hold the same bytes; a failed read is not identical.
fn identical(fs: &dyn Fs, a: &Path, b: &Path) -> bool {
    let len = |p: &Path| fs.open(p, OpenMode::Read).and_then(|f| f.len()).ok();
    match (len(a), len(b)) {
        (Some(x), Some(y)) if x == y => {}
        _ => return false,
    }
    let read = |p: &Path| crate::fs::read_file(fs, p, crate::reader::MAX_SEGMENT_FILE);
    match (read(a), read(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// The `(generation, file_id)` of the segments the manifest on disk lists; none if it cannot be read.
pub(crate) fn listed_on_disk(
    fs: &dyn Fs,
    dir: &Path,
    store_id: &[u8; 16],
) -> std::collections::BTreeSet<(u32, u64)> {
    read_file(fs, &dir.join(crate::store::MANIFEST), MAX_MANIFEST_FILE)
        .ok()
        .and_then(|b| {
            crate::manifest::read_manifest(&b, store_id)
                .map(|m| {
                    crate::manifest::listed_segments(&b, &m)
                        .into_iter()
                        .collect()
                })
                .ok()
        })
        .unwrap_or_default()
}

/// [`check_sealed`] for the store in `dir`, over every sealed segment no manifest record lists, setting no duplicate
/// aside: a restore drill's check. A reader's open runs [`check_near`].
pub fn check_store(fs: &dyn Fs, dir: &Path) -> Result<(), StoreError> {
    let store_id = crate::store::read_descriptor(fs, dir)?.store_id;
    let listed = listed_on_disk(fs, dir, &store_id);
    let log_dir = dir.join(crate::store::LOG_DIR);
    let mut sealed: Vec<(SegmentName, PathBuf)> = crate::fs::read_dir_or_absent(fs, &log_dir)?
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            SegmentName::parse(&e.name)
                .filter(|n| n.sealed)
                .map(|n| (n, log_dir.join(&e.name)))
        })
        .collect();
    sealed.sort();
    check_sealed(fs, store_id, &sealed, |n| {
        !listed.contains(&(n.generation, n.file_id))
    })?;
    Ok(())
}

/// The file ids [`check_near`] looks at from the mark's down (Q-12700, Q-12819).
pub const NEAR: u64 = 64;

/// The absent ids in a row that end [`check_near`]'s look above the mark.
const ABSENT_ABOVE: u32 = 4;

/// The check of a reader's open (`format.md` A.12): [`check_sealed`]'s rules, by name and with no listing, for the
/// sealed segments of the [`NEAR`] file ids up to the mark's and those just above it. The others are checked at
/// first use, as are those left once it has looked for [`MAX_PROBES`] names (Q-13159). Without a readable mark it
/// checks nothing: the open then fails by itself.
pub fn check_near(fs: &dyn Fs, dir: &Path) -> Result<(), StoreError> {
    let store_id = crate::store::read_descriptor(fs, dir)?.store_id;
    let log_dir = dir.join(crate::store::LOG_DIR);
    let Some(mark) = readable_mark(fs, &log_dir, &store_id) else {
        return Ok(());
    };
    let manifest = std::cell::OnceCell::new();
    let listed = |n: &SegmentName| {
        manifest
            .get_or_init(|| listed_on_disk(fs, dir, &store_id))
            .contains(&(n.generation, n.file_id))
    };
    // Whether the file is there.
    let check = |generation: u32, file_id: u64| -> Result<bool, StoreError> {
        let name = SegmentName {
            generation,
            file_id,
            sealed: true,
        };
        let path = log_dir.join(name.to_string());
        let header = match fs.open(&path, OpenMode::Read) {
            Ok(f) => header_in(&*f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => None,
        };
        match judge(fs, &store_id, &name, &path, header.as_ref(), &listed) {
            Named::Refused(e) => Err(e),
            Named::Own | Named::Unreadable | Named::Copy => Ok(true),
        }
    };
    let mut generation = mark.generation;
    let lowest = mark.file_id.saturating_sub(NEAR - 1).max(1);
    let mut looked = 0;
    for file_id in (lowest..=mark.file_id).rev() {
        // File ids rise with the generation: below a segment of one, none of a later one lies.
        for g in (0..=generation).rev() {
            if looked == MAX_PROBES {
                return Ok(());
            }
            looked += 1;
            if check(g, file_id)? {
                generation = g;
                break;
            }
        }
    }
    let mut absent = 0;
    let mut above = mark.file_id;
    while absent < ABSENT_ABOVE
        && let Some(file_id) = above.checked_add(1)
    {
        absent = if check(mark.generation, file_id)? {
            0
        } else {
            absent + 1
        };
        above = file_id;
    }
    Ok(())
}

/// The mark, read again while it is torn, as a reader does (`format.md` A.10).
fn readable_mark(fs: &dyn Fs, log_dir: &Path, store_id: &[u8; 16]) -> Option<MarkSlot> {
    let path = log_dir.join(crate::store::MARK);
    for _ in 0..=crate::reader::MARK_RETRIES {
        let bytes = crate::mark::read_file(fs, &path).unwrap_or_default();
        if let Some((_, m)) = read_mark(&bytes, store_id).ok()? {
            return Some(m);
        }
        std::thread::yield_now();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemFs;
    use crate::header::kind;

    const STORE: [u8; 16] = [7; 16];

    #[test]
    fn a_store_whose_log_cannot_be_listed_fails_the_check() {
        let fs = std::sync::Arc::new(MemFs::new());
        let new = crate::store::NewStore {
            store_id: STORE,
            created_at: 0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "test".into(),
        };
        crate::store::StoreDir::open(fs.clone(), Path::new("s"), Some(&new)).unwrap();
        check_store(&*fs, Path::new("s")).unwrap();
        fs.fail_nth(
            crate::fs::FaultOp::ReadDir,
            "s/log",
            0,
            std::io::ErrorKind::PermissionDenied,
        );
        assert!(check_store(&*fs, Path::new("s")).is_err());
    }

    fn segment(
        fs: &MemFs,
        generation: u32,
        file_id: u64,
        header: (u32, u64),
    ) -> (SegmentName, PathBuf) {
        let mut h = FileHeader::new(kind::LOG_SEGMENT, header.0, header.1, 0, STORE);
        h.base_sequence = 1;
        let mut b = h.encode().to_vec();
        b.extend_from_slice(&[0xAB; 100]);
        let name = format!("{generation:08x}-{file_id:016x}.kvl");
        let path = PathBuf::from("log").join(&name);
        let f = fs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_at(&b, 0).unwrap();
        (SegmentName::parse(&name).unwrap(), path)
    }

    #[test]
    fn a_copy_in_another_generation_is_set_aside_by_generation_and_file_id() {
        let fs = MemFs::new();
        fs.create_dir_all(Path::new("log")).unwrap();
        let original = segment(&fs, 1, 5, (1, 5));
        let copy_bytes = fs.read(&original.1).unwrap();
        let name = "00000002-0000000000000005.kvl";
        let path = PathBuf::from("log").join(name);
        let f = fs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_at(&copy_bytes, 0).unwrap();
        let copy = (SegmentName::parse(name).unwrap(), path);
        let sealed = vec![copy.clone(), original.clone()];
        let c = check_sealed(&fs, STORE, &sealed, |_| true).unwrap();
        assert_eq!(c.duplicates, vec![(2, 5)]);
        assert!(!c.keeps(&copy.0));
        assert!(c.keeps(&original.0));
    }

    #[test]
    fn a_header_that_cannot_be_read_is_left_to_the_segments_own_checks() {
        let fs = MemFs::new();
        fs.create_dir_all(Path::new("log")).unwrap();
        let a = segment(&fs, 1, 2, (1, 3));
        fs.fail_reads(Some("0000000000000002"));
        assert_eq!(
            check_sealed(&fs, STORE, &[a], |_| true).unwrap(),
            SealedCheck::default()
        );
    }

    /// A store in the working directory of a new file system, its mark naming segment `file_id` of generation 1.
    fn marked(file_id: u64) -> MemFs {
        let fs = MemFs::new();
        let new = crate::store::NewStore {
            store_id: STORE,
            created_at: 0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "test".into(),
        };
        crate::store::StoreDir::open(std::sync::Arc::new(fs.clone()), DIR.as_ref(), Some(&new))
            .unwrap();
        let mark = MarkSlot {
            generation: 1,
            store_id: STORE,
            boot_id: [1; 16],
            counter: 1,
            file_id,
            offset: 0,
            last_sequence: 1,
            max_series_id: 0,
            stamp: Default::default(),
        };
        let f = fs.open(&mark_path(), OpenMode::CreateNew).unwrap();
        f.write_at(&crate::mark::encode_mark_file([Some(mark), None]), 0)
            .unwrap();
        fs
    }

    const DIR: &str = "";

    fn mark_path() -> PathBuf {
        Path::new(crate::store::LOG_DIR).join(crate::store::MARK)
    }

    fn refused(fs: &dyn Fs) -> bool {
        match check_near(fs, DIR.as_ref()) {
            Ok(()) => false,
            Err(StoreError::SegmentMisnamed { .. }) => true,
            Err(e) => panic!("{e:?}"),
        }
    }

    #[test]
    fn a_mark_of_a_far_generation_ends_the_check_at_the_names_a_pass_looks_for() {
        for (above, met) in [(MAX_PROBES - 1, true), (MAX_PROBES, false)] {
            let fs = marked(10);
            segment(&fs, 1, 10, (1, 99));
            let mark = MarkSlot {
                generation: 1 + u32::try_from(above).unwrap(),
                ..read_mark(&fs.read(&mark_path()).unwrap(), &STORE)
                    .unwrap()
                    .unwrap()
                    .1
            };
            fs.poke(
                &mark_path(),
                0,
                &crate::mark::encode_mark_file([Some(mark), None]),
            );
            assert_eq!(refused(&fs), met, "{above}");
        }
    }

    #[test]
    fn a_file_at_the_fourth_id_above_the_mark_is_met_and_one_after_four_absent_ids_is_not() {
        for (file_id, met) in [(14, true), (15, false)] {
            let fs = marked(10);
            segment(&fs, 1, file_id, (1, 99));
            assert_eq!(refused(&fs), met, "{file_id}");
        }
        // A file that is there starts the count of absent ids again.
        let fs = marked(10);
        segment(&fs, 1, 13, (1, 13));
        segment(&fs, 1, 17, (1, 99));
        assert!(refused(&fs));
    }

    #[test]
    fn the_window_below_the_mark_is_of_ids_so_a_hole_does_not_lengthen_it() {
        for (file_id, met) in [(137, true), (136, false)] {
            let fs = marked(200);
            segment(&fs, 1, 200, (1, 200));
            segment(&fs, 0, file_id, (0, 99));
            assert_eq!(refused(&fs), met, "{file_id}");
        }
    }

    #[test]
    fn a_copy_and_a_file_that_does_not_open_are_there_for_the_count_above_the_mark() {
        let fs = marked(10);
        segment(&fs, 1, 9, (1, 9));
        segment(&fs, 1, 13, (1, 9));
        segment(&fs, 1, 17, (1, 99));
        assert!(refused(&fs), "a copy");

        let fs = marked(10);
        segment(&fs, 1, 13, (1, 13));
        segment(&fs, 1, 17, (1, 99));
        fs.fail_opens(Some("000000000000000d"));
        assert!(refused(&fs), "a file that does not open");
    }

    #[test]
    fn the_window_is_looked_at_from_the_marks_generation_and_id_down() {
        // Both generations hold a file at one id.
        let fs = marked(10);
        segment(&fs, 0, 9, (0, 9));
        segment(&fs, 1, 9, (1, 99));
        assert!(refused(&fs), "the later generation first");

        let fs = marked(10);
        segment(&fs, 0, 8, (0, 8));
        segment(&fs, 1, 9, (1, 99));
        assert!(refused(&fs), "the higher id first");
    }

    #[test]
    fn no_later_generation_is_looked_for_below_a_segment_of_an_earlier_one() {
        let fs = marked(10);
        segment(&fs, 0, 9, (0, 9));
        segment(&fs, 1, 8, (1, 99));
        assert!(!refused(&fs));
    }

    #[test]
    fn a_store_with_no_readable_mark_passes_and_is_left_to_the_open() {
        let fs = marked(10);
        segment(&fs, 1, 9, (1, 99));
        assert!(refused(&fs));
        fs.poke(&mark_path(), 0, &[0; crate::mark::MARK_LEN]);
        assert!(!refused(&fs));
        fs.remove_file(&mark_path()).unwrap();
        assert!(!refused(&fs));
    }

    /// Serves a torn mark at the first open of it.
    #[derive(Debug)]
    struct TornOnce {
        inner: MemFs,
        whole: Vec<u8>,
        torn: std::sync::atomic::AtomicBool,
    }

    impl Fs for TornOnce {
        fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
            if path == mark_path() {
                let torn = self.torn.swap(false, std::sync::atomic::Ordering::SeqCst);
                self.inner.poke(path, 0, &self.whole);
                if torn {
                    self.inner.poke(path, 0, &[0xFF; 64]);
                }
            }
            self.inner.open(path, mode)
        }
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            self.inner.create_dir_all(path)
        }
        fn read_dir(&self, path: &Path) -> io::Result<Vec<crate::fs::DirEntry>> {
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

    #[test]
    fn a_mark_torn_on_the_first_read_is_read_again() {
        let inner = marked(10);
        segment(&inner, 1, 9, (1, 99));
        let whole = inner.read(&mark_path()).unwrap();
        let fs = TornOnce {
            inner,
            whole,
            torn: true.into(),
        };
        assert!(refused(&fs));
        assert!(!fs.torn.into_inner());
    }
}
