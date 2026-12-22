//! The store directory (`format.md` A.12): the store descriptor, the lock, the layout, and creating or opening a
//! store through the file-system seam.
//!
//! The log inside is opened, and recovered if it needs to be, by [`crate::writer::LogWriter::open`].

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::block::{encode_block, read_block};
use crate::error::{Element, FormatError};
use crate::fs::{Fs, FsFile, OpenMode};
use crate::header::{FileHeader, HEADER_LEN, kind};

/// The store descriptor's name.
pub const STORE: &str = "STORE";
/// The lock file's name.
pub const LOCK: &str = "LOCK";
/// The manifest's name.
pub const MANIFEST: &str = "MANIFEST";
/// The log directory's name.
pub const LOG_DIR: &str = "log";
/// The mark's name inside the log directory.
pub const MARK: &str = "MARK";
const STORE_TMP: &str = "STORE.tmp";
const MANIFEST_NEW: &str = "MANIFEST.new";
/// The lease directory's name (A.15).
pub const LEASES_DIR: &str = "leases";
const DIRS: [&str; 3] = [LOG_DIR, "cursors", LEASES_DIR];

/// Creates and syncs the store's directories (A.12), as a creation does; a restore calls it before `STORE` (Q-11530).
pub fn create_dirs(fs: &dyn Fs, dir: &Path) -> io::Result<()> {
    for d in DIRS {
        fs.create_dir_all(&dir.join(d))?;
    }
    for d in DIRS {
        fs.sync_dir(&dir.join(d))?;
    }
    fs.sync_dir(dir)
}

/// Why a store directory cannot be opened or created.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StoreError {
    /// The directory holds other files and no store descriptor; it is never created over.
    #[error("the directory is not a store")]
    NotAStore,
    /// The store descriptor is invalid.
    #[error("the store descriptor is invalid: {0}")]
    Corrupt(&'static str),
    /// Another writer holds the lock.
    #[error("another writer holds the store's lock")]
    Locked,
    /// A version refusal in one file of the store (`format.md` A, common rules).
    #[error("{}: {error}", file.display())]
    Unsupported {
        /// The file, relative to the store directory.
        file: std::path::PathBuf,
        /// The refusal.
        error: FormatError,
    },
    /// A manifest record is corrupt: fetching it again or rebuilding the manifest is roadmap 6.3 (Q-116 (a)).
    #[error("a manifest record is corrupt")]
    ManifestCorrupt,
    /// A file operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The directory holds a mark or segment of another generation than the start was given (`spec.md` §8
    /// Generations; Q-261).
    #[error("the directory holds generation {found}; the start was given generation {start}")]
    Generation {
        /// The generation found.
        found: u32,
        /// The generation the start was given.
        start: u32,
    },
    /// An unlisted sealed segment's header disagrees with its file name and it is no identical copy of another
    /// (`format.md` A.12).
    #[error("sealed segment {file}: {detail}")]
    SegmentMisnamed {
        /// The file name.
        file: String,
        /// What disagrees.
        detail: String,
    },
}

impl StoreError {
    pub(crate) fn unsupported(file: impl AsRef<std::path::Path>, error: FormatError) -> Self {
        Self::Unsupported {
            file: file.as_ref().to_path_buf(),
            error,
        }
    }

    /// [`Self::unsupported`] for a file found under `dir`: named relative to `dir`, as the variant promises.
    pub(crate) fn unsupported_at(dir: &Path, file: &Path, error: FormatError) -> Self {
        Self::unsupported(file.strip_prefix(dir).unwrap_or(file), error)
    }

    pub(crate) fn refused(dir: &Path, r: crate::Refusal) -> Self {
        Self::unsupported_at(dir, &r.file, r.error)
    }
}

/// What a new store is created with (A.12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewStore {
    /// The store's id: 16 random bytes.
    pub store_id: [u8; 16],
    /// Creation time, nanoseconds since the Unix epoch.
    pub created_at: i64,
    /// The site zone at creation (IANA name, at most 63 bytes).
    pub site_zone: String,
    /// The tzdata version at creation (ASCII, at most 15 bytes).
    pub tzdata: String,
    /// The creating software's version (an ignorable field).
    pub software: String,
}

/// The store descriptor (`STORE`, kind 7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreDescriptor {
    /// The store's id.
    pub store_id: [u8; 16],
    /// Creation time.
    pub created_at: i64,
    /// Field 1: the site zone at creation.
    pub site_zone: String,
    /// Field 2: the tzdata version at creation.
    pub tzdata: String,
    /// Field `0x8001`: the creating software's version, if present.
    pub software: Option<String>,
}

fn push_field(out: &mut Vec<u8>, id: u16, value: &[u8]) {
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
    out.resize(out.len().div_ceil(4) * 4, 0);
}

impl StoreDescriptor {
    /// The file's bytes: header, then one block of type `0x01` holding the field list.
    pub fn encode(&self) -> Result<Vec<u8>, StoreError> {
        if self.site_zone.is_empty() || self.site_zone.len() > 63 {
            return Err(StoreError::Corrupt("site zone of 1 to 63 bytes"));
        }
        if self.tzdata.is_empty() || self.tzdata.len() > 15 || !self.tzdata.is_ascii() {
            return Err(StoreError::Corrupt("tzdata version of 1 to 15 ASCII bytes"));
        }
        let mut body = Vec::new();
        push_field(&mut body, 1, self.site_zone.as_bytes());
        push_field(&mut body, 2, self.tzdata.as_bytes());
        if let Some(s) = &self.software {
            push_field(&mut body, 0x8001, &s.as_bytes()[..s.len().min(255)]);
        }
        let mut out = FileHeader::new(kind::STORE, 0, 0, self.created_at, self.store_id)
            .encode()
            .to_vec();
        encode_block(0x01, 0, &body, &mut out).map_err(|_| StoreError::Corrupt("body"))?;
        Ok(out)
    }

    /// Decodes a store descriptor.
    pub fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        let h = FileHeader::decode(bytes).ok_or(StoreError::Corrupt("header"))?;
        if h.format_major > crate::FORMAT_MAJOR {
            return Err(StoreError::unsupported(
                STORE,
                FormatError::Unsupported {
                    offset: 0,
                    element: Element::FormatMajor(h.format_major),
                },
            ));
        }
        if h.kind != kind::STORE {
            return Err(StoreError::Corrupt("kind"));
        }
        let b = read_block(bytes, HEADER_LEN as u64, bytes.len() as u64)
            .map_err(|_| StoreError::Corrupt("block"))?;
        if b.header.block_type != 0x01 {
            return Err(foreign_block(&b));
        }
        // A.12: one descriptor block; later unknown skippable blocks are skipped (A.2), anything else is not.
        let mut next = b.next_offset();
        while (next as usize) < bytes.len() {
            match read_block(bytes, next, bytes.len() as u64) {
                Ok(extra) if extra.header.block_type != 0x01 && extra.header.skippable() => {
                    next = extra.next_offset();
                }
                Ok(extra) if extra.header.block_type != 0x01 => return Err(foreign_block(&extra)),
                _ => return Err(StoreError::Corrupt("one block")),
            }
        }
        let (mut zone, mut tz, mut software) = (None, None, None);
        let mut at = 0usize;
        let mut last_id = None;
        let body = b.body;
        while at < body.len() {
            let f = body.get(at..at + 4).ok_or(StoreError::Corrupt("field"))?;
            let id = u16::from_le_bytes([f[0], f[1]]);
            let len = usize::from(u16::from_le_bytes([f[2], f[3]]));
            let v = body
                .get(at + 4..at + 4 + len)
                .ok_or(StoreError::Corrupt("field"))?;
            // A.6: ascending ids, each once.
            if last_id.is_some_and(|last| id <= last) {
                return Err(StoreError::Corrupt("field order"));
            }
            last_id = Some(id);
            let text =
                || String::from_utf8(v.to_vec()).map_err(|_| StoreError::Corrupt("field text"));
            match id {
                1 if len <= 63 => zone = Some(text()?),
                1 => return Err(StoreError::Corrupt("site zone of at most 63 bytes")),
                2 if len <= 15 && v.is_ascii() => tz = Some(text()?),
                2 => {
                    return Err(StoreError::Corrupt(
                        "tzdata version of at most 15 ASCII bytes",
                    ));
                }
                0x8001 => software = Some(text()?),
                x if x < 0x8000 => {
                    return Err(StoreError::unsupported(
                        STORE,
                        FormatError::Unsupported {
                            offset: HEADER_LEN as u64,
                            element: Element::Field {
                                entry_type: 0,
                                field: x,
                            },
                        },
                    ));
                }
                _ => {}
            }
            at = (at + 4 + len).div_ceil(4) * 4;
        }
        Ok(Self {
            store_id: h.store_id,
            created_at: h.created_at,
            site_zone: zone.ok_or(StoreError::Corrupt("no site zone"))?,
            tzdata: tz.ok_or(StoreError::Corrupt("no tzdata version"))?,
            software,
        })
    }
}

/// A block other than the descriptor's: a version refusal if a reader may not skip it, else damage (A.2, A.12).
fn foreign_block(b: &crate::block::RawBlock<'_>) -> StoreError {
    if b.header.skippable() {
        return StoreError::Corrupt("block type");
    }
    StoreError::unsupported(
        STORE,
        FormatError::Unsupported {
            offset: b.offset,
            element: Element::BlockType(b.header.block_type),
        },
    )
}

/// An open store directory whose lock this handle holds.
#[derive(Debug)]
pub struct StoreDir {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    descriptor: StoreDescriptor,
    _lock: Box<dyn FsFile>,
}

fn names(fs: &dyn Fs, dir: &Path) -> io::Result<Vec<String>> {
    match fs.read_dir(dir) {
        Ok(v) => Ok(v.into_iter().map(|e| e.name).collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub(crate) fn read_all(fs: &dyn Fs, path: &Path) -> io::Result<Vec<u8>> {
    let f = fs.open(path, OpenMode::Read)?;
    let len = usize::try_from(f.len()?).map_err(io::Error::other)?;
    let mut buf = vec![0u8; len];
    let mut at = 0;
    while at < len {
        let n = f.read_at(&mut buf[at..], at as u64)?;
        if n == 0 {
            buf.truncate(at);
            break;
        }
        at += n;
    }
    Ok(buf)
}

/// Makes a store directory's entry in its parent durable, after the directory is created by any path (`format.md`
/// A.12, Q-871); a directory of one component has `.` as its parent. The error names the parent.
pub fn sync_parent(fs: &dyn Fs, dir: &Path) -> io::Result<()> {
    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs.sync_dir(parent).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "syncing {}, the parent of the store directory: {e}",
                parent.display()
            ),
        )
    })
}

/// Takes the store directory's lock (A.12) for a caller that holds it before the directory is a store, as a restore
/// does; held while the handle lives. Another holder: [`StoreError::Locked`].
pub fn lock_dir(fs: &dyn Fs, dir: &Path) -> Result<Box<dyn FsFile>, StoreError> {
    take_lock(fs, dir)
}

fn take_lock(fs: &dyn Fs, dir: &Path) -> Result<Box<dyn FsFile>, StoreError> {
    let path = dir.join(LOCK);
    let f = match fs.open(&path, OpenMode::ReadWrite) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs.open(&path, OpenMode::CreateNew)?,
        Err(e) => return Err(e.into()),
    };
    let mut tries = 0;
    while !f.try_lock_exclusive()? {
        tries += 1;
        if tries > LOCK_RETRIES {
            return Err(StoreError::Locked);
        }
        std::thread::sleep(LOCK_RETRY);
    }
    Ok(f)
}

/// How often and after what wait a refused lock is tried again: a [`writer_holds`] in between lets go at once, and
/// must not turn a writer away (Q-13674).
const LOCK_RETRIES: u32 = 10;
const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(2);

/// Whether a writer, or a restore or its drill, holds the lock of the store in `dir`: a shared lock is tried on a
/// handle opened for reading and let go at once, so two callers do not see each other (Q-13674). No `LOCK`: `false`.
pub fn writer_holds(fs: &dyn Fs, dir: &Path) -> io::Result<bool> {
    match fs.open(&dir.join(LOCK), OpenMode::Read) {
        Ok(f) => Ok(!f.try_lock_shared()?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Reads the store descriptor of the store in `dir` without taking the lock, as a reader process does (A.12). No descriptor is [`StoreError::NotAStore`].
pub fn read_descriptor(fs: &dyn Fs, dir: &Path) -> Result<StoreDescriptor, StoreError> {
    match read_all(fs, &dir.join(STORE)) {
        Ok(b) => StoreDescriptor::decode(&b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StoreError::NotAStore),
        Err(e) => Err(e.into()),
    }
}

/// What a fresh listing of a store directory shows.
enum Judged {
    HasStore,
    Unfinished(Vec<String>),
    Other,
}

impl StoreDir {
    /// Opens the store in `dir`, creating it from `new` if the directory does not exist, is empty, or holds only
    /// what a creation that did not finish leaves (A.12). Without `new`, such a directory is [`StoreError::NotAStore`].
    pub fn open(fs: Arc<dyn Fs>, dir: &Path, new: Option<&NewStore>) -> Result<Self, StoreError> {
        let top = names(&*fs, dir)?;
        if top.iter().any(|n| n == STORE) {
            let lock = take_lock(&*fs, dir)?;
            // A creation or a rebuild cut short between its rename and the directory sync may have left `STORE` or
            // `MANIFEST` in the page cache only (`format.md` A.12 Open, Q-871).
            fs.sync_dir(dir)?;
            let descriptor = StoreDescriptor::decode(&read_all(&*fs, &dir.join(STORE))?)?;
            if top.iter().any(|n| n == MANIFEST_NEW) {
                fs.remove_file(&dir.join(MANIFEST_NEW))?;
            }
            return Ok(Self {
                fs,
                dir: dir.to_path_buf(),
                descriptor,
                _lock: lock,
            });
        }
        // No descriptor: only what creation makes may be present, with its directories empty.
        match Self::judge(&*fs, dir)? {
            Judged::HasStore => return Self::open(fs, dir, new),
            Judged::Unfinished(_) => {}
            Judged::Other => return Err(StoreError::NotAStore),
        }
        let Some(new) = new else {
            return Err(StoreError::NotAStore);
        };
        Self::create(fs, dir, new)
    }

    /// Judges `dir` from a fresh listing, looking for `STORE` first: a finished store is never "unfinished", whatever
    /// its directories hold.
    fn judge(fs: &dyn Fs, dir: &Path) -> io::Result<Judged> {
        let top = names(fs, dir)?;
        if top.iter().any(|n| n == STORE) {
            return Ok(Judged::HasStore);
        }
        let only_creation = top.iter().all(|n| {
            [LOCK, MANIFEST, STORE_TMP].contains(&n.as_str()) || DIRS.contains(&n.as_str())
        });
        let mut empty_dirs = true;
        for d in DIRS {
            empty_dirs &= names(fs, &dir.join(d))?.is_empty();
        }
        Ok(if only_creation && empty_dirs {
            Judged::Unfinished(top)
        } else {
            Judged::Other
        })
    }

    fn create(fs: Arc<dyn Fs>, dir: &Path, new: &NewStore) -> Result<Self, StoreError> {
        let descriptor = StoreDescriptor {
            store_id: new.store_id,
            created_at: new.created_at,
            site_zone: new.site_zone.clone(),
            tzdata: new.tzdata.clone(),
            software: Some(new.software.clone()),
        };
        let store_bytes = descriptor.encode()?;
        fs.create_dir_all(dir)?;
        // A stop before this sync leaves no `STORE`, so the next open creates again and syncs it then.
        sync_parent(&*fs, dir)?;
        let lock = take_lock(&*fs, dir)?;
        // Another process may have finished a creation since the listing that led here: judge again under the lock.
        let left = match Self::judge(&*fs, dir)? {
            Judged::Unfinished(left) => left,
            Judged::HasStore => {
                drop(lock);
                return Self::open(fs, dir, Some(new));
            }
            Judged::Other => return Err(StoreError::NotAStore),
        };
        for n in left
            .iter()
            .filter(|n| *n != LOCK && !DIRS.contains(&n.as_str()))
        {
            fs.remove_file(&dir.join(n))?;
        }
        for d in DIRS {
            fs.create_dir_all(&dir.join(d))?;
        }
        let m = fs.open(&dir.join(MANIFEST), OpenMode::CreateNew)?;
        m.write_at(
            &crate::manifest::encode_initial(new.store_id, new.created_at),
            0,
        )?;
        m.sync_all()?;
        drop(m);
        for d in DIRS {
            fs.sync_dir(&dir.join(d))?;
        }
        fs.sync_dir(dir)?;
        let t = fs.open(&dir.join(STORE_TMP), OpenMode::CreateNew)?;
        t.write_at(&store_bytes, 0)?;
        t.sync_all()?;
        drop(t);
        fs.rename(&dir.join(STORE_TMP), &dir.join(STORE))?;
        fs.sync_dir(dir)?;
        Ok(Self {
            fs,
            dir: dir.to_path_buf(),
            descriptor,
            _lock: lock,
        })
    }

    /// The store descriptor.
    pub fn descriptor(&self) -> &StoreDescriptor {
        &self.descriptor
    }

    /// The store directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The log directory.
    pub fn log_dir(&self) -> PathBuf {
        self.dir.join(LOG_DIR)
    }

    /// The file system.
    pub fn fs(&self) -> &Arc<dyn Fs> {
        &self.fs
    }

    /// Reads a whole file through the seam.
    pub fn read_file(&self, path: &Path) -> io::Result<Vec<u8>> {
        read_all(&*self.fs, path)
    }
}
