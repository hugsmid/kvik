//! The open-time check of unlisted sealed segments' headers against their names (format.md A.12): a misnamed segment
//! refuses the open, and an identical copy of another sealed segment, present or released, is set aside.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use crate::directory::catalogue::read_exact_at;
use crate::fs::{Fs, FsFile, OpenMode};
use crate::header::{FileHeader, HEADER_LEN};
use crate::mark::{MarkSlot, read_mark};
use crate::name::SegmentName;
use crate::reader::MAX_PROBES;
use crate::store::StoreError;

/// What the check found for the sealed segments of a store.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SealedCheck {
    /// (generation, file id) of files to be left out of the log: identical copies of another sealed segment, and what
    /// lies beside the unsealed segment of its name or, for a writer's start, is not the released one of its name.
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
    /// Not the segment, whose unsealed file stands beside it: no part of the log, whatever it holds. With the error
    /// that names it.
    Beside(StoreError),
    /// A version refusal, or a header that names another segment or store.
    Refused(StoreError),
}

fn agrees(store_id: &[u8; 16], n: &SegmentName, h: &FileHeader) -> bool {
    h.store_id == *store_id && h.file_id == n.file_id && h.generation == n.generation
}

/// Whether the header at `path` agrees with `name` now.
pub fn holds_own(fs: &dyn Fs, store_id: &[u8; 16], name: &SegmentName, path: &Path) -> bool {
    header_of(fs, path).is_some_and(|h| is_own(store_id, name, &h))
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

/// Judges the sealed segment `name` at `path` by its `header`. `manifest` is asked only about one whose header
/// disagrees. A seal moves such a file aside before it takes the name (A.4), so beside the segment's `.open` it is not
/// that segment.
pub(crate) fn judge(
    fs: &dyn Fs,
    store_id: &[u8; 16],
    name: &SegmentName,
    path: &Path,
    header: Option<&FileHeader>,
    manifest: &OnDisk<'_>,
) -> Named {
    let misnamed = |detail| StoreError::SegmentMisnamed {
        file: path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
        detail,
    };
    if header.is_some_and(|h| is_own(store_id, name, h)) {
        return Named::Own;
    }
    let (listed, released) = manifest.ask(|m| (m.lists(name), m.released(name)));
    if listed && !released {
        return Named::Unreadable;
    }
    let Some(h) = header else {
        let e = misnamed("no valid header, and the unsealed segment is there".to_owned());
        return beside(fs, store_id, name, path, e).unwrap_or(Named::Unreadable);
    };
    // A released segment's name refuses nothing: what lies there may still be a copy.
    let refused = |e| {
        if released {
            Named::Unreadable
        } else {
            Named::Refused(e)
        }
    };
    let own_name = agrees(store_id, name, h);
    if let Err(e) = refuse_version(path, h) {
        return match own_name {
            true => refused(e),
            false => beside(fs, store_id, name, path, e).unwrap_or_else(refused),
        };
    }
    if h.store_id == *store_id && is_copy(fs, path, h, manifest) {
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
    beside(fs, store_id, name, path, misnamed(detail)).unwrap_or_else(refused)
}

/// What a file under the sealed name `name` that is not that segment is when the segment is, or a moment ago was,
/// unsealed: [`Named::Beside`] with its `.open` there; left to its own checks when a seal has just taken the name.
/// `Err(e)` otherwise.
fn beside(
    fs: &dyn Fs,
    store_id: &[u8; 16],
    name: &SegmentName,
    path: &Path,
    e: StoreError,
) -> Result<Named, StoreError> {
    let unsealed = SegmentName {
        sealed: false,
        ..*name
    };
    if fs
        .open(&path.with_file_name(unsealed.to_string()), OpenMode::Read)
        .is_ok()
    {
        return Ok(Named::Beside(e));
    }
    if holds_own(fs, store_id, name, path) {
        return Ok(Named::Unreadable);
    }
    Err(e)
}

/// Whether the file at `path` is an identical copy of the segment its header `h` names (A.12): the bytes are those of
/// that segment, present under its own name, or hash to what a manifest record gives for it while it is present or
/// recorded released. Of one that is neither, the file may hold the only copy (Q-13688).
fn is_copy(fs: &dyn Fs, path: &Path, h: &FileHeader, manifest: &OnDisk<'_>) -> bool {
    let original = named_by(h);
    let original_path = path.with_file_name(original.to_string());
    if header_of(fs, &original_path).is_some_and(|oh| agrees(&h.store_id, &original, &oh))
        && identical(fs, path, &original_path)
    {
        return true;
    }
    let present = fs.open(&original_path, OpenMode::Read).is_ok()
        && !names_another(fs, &original_path, &original);
    let mut hash = None;
    // A release is recorded before the unlink: a manifest read before the original was found absent may lack it.
    for again in [false, true] {
        if again {
            manifest.read_again();
        }
        let recorded = manifest.ask(|m| {
            if present || m.released(&original) {
                m.hashes_of(&original)
            } else {
                BTreeSet::new()
            }
        });
        if recorded.is_empty() {
            continue;
        }
        let Some(hash) = *hash.get_or_insert_with(|| sha256_of(fs, path).ok()) else {
            return false;
        };
        if recorded.contains(&hash) {
            return true;
        }
    }
    false
}

/// Checks the header of each sealed segment for which `unlisted` holds against its name; a caller includes the names
/// recorded released, under which a copy may lie. A header that cannot be read or does not decode is left to the
/// segment's own checks (`segment_unreadable`, `segment_damaged`). An identical copy of the segment its header names,
/// present or recorded released, is a duplicate, and so is a file beside the unsealed segment of its name; any other
/// disagreement refuses with [`StoreError::SegmentMisnamed`], but under a released name.
pub fn check_sealed(
    fs: &dyn Fs,
    store_id: [u8; 16],
    sealed: &[(SegmentName, PathBuf)],
    unlisted: impl Fn(&SegmentName) -> bool,
) -> Result<SealedCheck, StoreError> {
    check(fs, store_id, sealed, unlisted, false)
}

/// [`check_sealed`]; with `strict`, a file beside its name's `.open` is refused too.
fn check(
    fs: &dyn Fs,
    store_id: [u8; 16],
    sealed: &[(SegmentName, PathBuf)],
    unlisted: impl Fn(&SegmentName) -> bool,
    strict: bool,
) -> Result<SealedCheck, StoreError> {
    let mut out = SealedCheck::default();
    let Some(log_dir) = sealed.first().and_then(|(_, p)| p.parent()) else {
        return Ok(out);
    };
    let manifest = OnDisk::beside(fs, log_dir, &store_id);
    for (name, path) in sealed.iter().filter(|(n, _)| unlisted(n)) {
        let header = header_of(fs, path);
        match judge(fs, &store_id, name, path, header.as_ref(), &manifest) {
            Named::Own | Named::Unreadable => {}
            Named::Beside(e) if strict => return Err(e),
            Named::Copy | Named::Beside(_) => {
                out.duplicates.push((name.generation, name.file_id));
            }
            Named::Refused(e) => return Err(e),
        }
    }
    Ok(out)
}

/// Whether the header of the file at `path` decodes and names another segment than `name`.
pub fn names_another(fs: &dyn Fs, path: &Path, name: &SegmentName) -> bool {
    header_of(fs, path)
        .is_some_and(|h| (h.generation, h.file_id) != (name.generation, name.file_id))
}

/// Whether the file at `path`, under the name `name` of a segment a manifest record releases, is that segment (A.12,
/// Q-13690): the SHA-256 of its bytes, all of them read, is one a record gives for it, or `known`. An error where that
/// cannot be told.
pub fn is_released_segment(
    fs: &dyn Fs,
    store_id: &[u8; 16],
    name: &SegmentName,
    path: &Path,
    known: Option<[u8; 32]>,
) -> io::Result<bool> {
    let Some(hash) = hash_unless_another(fs, store_id, name, path)? else {
        return Ok(false);
    };
    if known == Some(hash) {
        return Ok(true);
    }
    let log_dir = path.parent().unwrap_or(Path::new(""));
    let recorded = OnDisk::beside(fs, log_dir, store_id).ask(|m| m.hashes_of(name));
    if recorded.is_empty() {
        return Err(io::Error::other(format!(
            "no record gives a hash of {name}"
        )));
    }
    Ok(recorded.contains(&hash))
}

/// The SHA-256 of the file at `path`; `None` where its header decodes and is not `name`'s.
pub fn hash_unless_another(
    fs: &dyn Fs,
    store_id: &[u8; 16],
    name: &SegmentName,
    path: &Path,
) -> io::Result<Option<[u8; 32]>> {
    if header_of(fs, path).is_some_and(|h| !is_own(store_id, name, &h)) {
        return Ok(None);
    }
    sha256_of(fs, path).map(Some)
}

/// Why a file under a sealed name is no part of the log (A.12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stray {
    /// An identical copy of the segment its header names.
    Copy,
    /// Whatever it holds, the segment of its name is still unsealed beside it.
    Beside,
}

/// Why the file under the sealed name `n` in `log_dir` is left out of the log of store `store_id`, as [`check_sealed`]
/// finds it; `None` when it is not.
pub fn stray_of(
    fs: &dyn Fs,
    log_dir: &Path,
    store_id: &[u8; 16],
    n: &SegmentName,
) -> Option<Stray> {
    let path = log_dir.join(n.to_string());
    let header = header_of(fs, &path);
    let manifest = OnDisk::beside(fs, log_dir, store_id);
    match judge(fs, store_id, n, &path, header.as_ref(), &manifest) {
        Named::Copy => Some(Stray::Copy),
        Named::Beside(_) => Some(Stray::Beside),
        Named::Own | Named::Unreadable | Named::Refused(_) => None,
    }
}

/// [`stray_of`] for a file whose header decodes, by the store that header names.
pub(crate) fn is_stray(fs: &dyn Fs, log_dir: &Path, n: &SegmentName) -> bool {
    header_of(fs, &log_dir.join(n.to_string()))
        .is_some_and(|h| stray_of(fs, log_dir, &h.store_id, n).is_some())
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

/// The SHA-256 of the file at `path`, read a part at a time.
fn sha256_of(fs: &dyn Fs, path: &Path) -> io::Result<[u8; 32]> {
    use sha2::Digest;
    let f = fs.open(path, OpenMode::Read)?;
    let mut sha = sha2::Sha256::new();
    let mut part = vec![0u8; HASH_PART];
    let mut at = 0u64;
    loop {
        let n = f.read_at(&mut part, at)?;
        if n == 0 {
            return Ok(sha.finalize().into());
        }
        sha.update(&part[..n]);
        at += n as u64;
    }
}

const HASH_PART: usize = 64 << 10;

/// What a manifest says of the log's segments, each by `(generation, file_id)`.
#[derive(Debug, Default)]
pub(crate) struct Recorded {
    listed: BTreeSet<(u32, u64)>,
    released: BTreeSet<(u32, u64)>,
    hashes: BTreeMap<(u32, u64), BTreeSet<[u8; 32]>>,
}

impl Recorded {
    fn lists(&self, n: &SegmentName) -> bool {
        self.listed.contains(&(n.generation, n.file_id))
    }

    fn released(&self, n: &SegmentName) -> bool {
        self.released.contains(&(n.generation, n.file_id))
    }

    fn hashes_of(&self, n: &SegmentName) -> BTreeSet<[u8; 32]> {
        self.hashes
            .get(&(n.generation, n.file_id))
            .cloned()
            .unwrap_or_default()
    }
}

/// The manifest beside a log directory, read at the first question; it says nothing if it cannot be read.
pub(crate) struct OnDisk<'a> {
    fs: &'a dyn Fs,
    path: PathBuf,
    store_id: &'a [u8; 16],
    read: RefCell<Option<Recorded>>,
}

impl<'a> OnDisk<'a> {
    pub(crate) fn beside(fs: &'a dyn Fs, log_dir: &Path, store_id: &'a [u8; 16]) -> Self {
        Self {
            fs,
            path: log_dir.with_file_name(crate::store::MANIFEST),
            store_id,
            read: RefCell::new(None),
        }
    }

    fn ask<T>(&self, question: impl FnOnce(&Recorded) -> T) -> T {
        question(self.read.borrow_mut().get_or_insert_with(|| self.take()))
    }

    fn read_again(&self) {
        *self.read.borrow_mut() = Some(self.take());
    }

    fn take(&self) -> Recorded {
        let Ok(b) = crate::manifest::read_path(self.fs, &self.path) else {
            return Recorded::default();
        };
        crate::manifest::read_manifest(&b, self.store_id)
            .map(|m| Recorded {
                listed: crate::manifest::listed_segments(&b, &m),
                released: crate::manifest::released_segments(&b, &m),
                hashes: crate::manifest::segment_hashes(&b, &m),
            })
            .unwrap_or_default()
    }
}

/// [`check_sealed`] for the store in `dir`, over every sealed segment not listed, or released, setting no duplicate
/// aside and passing no file over for the `.open` beside it: a restore drill's check. A reader's open runs [`check_near`].
pub fn check_store(fs: &dyn Fs, dir: &Path) -> Result<(), StoreError> {
    let store_id = crate::store::read_descriptor(fs, dir)?.store_id;
    let log_dir = dir.join(crate::store::LOG_DIR);
    let manifest = OnDisk::beside(fs, &log_dir, &store_id);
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
    let unlisted = |n: &SegmentName| manifest.ask(|m| !m.lists(n) || m.released(n));
    check(fs, store_id, &sealed, unlisted, true)?;
    Ok(())
}

/// The file ids [`check_near`] looks at from the mark's down (Q-12700, Q-12819).
pub const NEAR: u64 = 64;

/// The absent ids in a row that end [`check_near`]'s look above the mark.
const ABSENT_ABOVE: u32 = 4;

/// The check of a reader's open (`format.md` A.12): [`check_sealed`]'s rules, by name and with no listing, for the
/// sealed segments of the [`NEAR`] file ids up to the mark's and those just above it. The others are checked at
/// first use, as are those left once it has looked for 65,536 names (Q-13159). Without a readable mark it
/// checks nothing: the open then fails by itself.
pub fn check_near(fs: &dyn Fs, dir: &Path) -> Result<(), StoreError> {
    let store_id = crate::store::read_descriptor(fs, dir)?.store_id;
    let log_dir = dir.join(crate::store::LOG_DIR);
    let Some(mark) = readable_mark(fs, &log_dir, &store_id) else {
        return Ok(());
    };
    let manifest = OnDisk::beside(fs, &log_dir, &store_id);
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
        match judge(fs, &store_id, &name, &path, header.as_ref(), &manifest) {
            Named::Refused(e) => Err(e),
            Named::Own | Named::Unreadable | Named::Copy | Named::Beside(_) => Ok(true),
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
pub(crate) fn readable_mark(fs: &dyn Fs, log_dir: &Path, store_id: &[u8; 16]) -> Option<MarkSlot> {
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
mod tests;
