//! The file-system seam (`docs/api.md` Environment seams, `docs/format.md` A.13): every byte the engine persists
//! passes one of these calls, so the test implementation can fail any write or sync, run out of space, and drop
//! unsynced writes at a simulated power loss.
//!
//! | Implementation | Use |
//! |---|---|
//! | [`StdFs`] | the operating system's file system through `std::fs` |
//! | [`MemFs`] | in memory, for tests: injected faults, an operation log and a durable image per file |

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

#[cfg(test)]
mod link_tests;
mod mem;
#[cfg(test)]
mod rename_tests;

pub use mem::{FaultOp, MemFs, MemOp, SyncHook};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How [`Fs::open`] opens a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenMode {
    /// Read an existing file.
    Read,
    /// Read and write an existing file.
    ReadWrite,
    /// Create a new file for reading and writing; fails if it exists.
    CreateNew,
}

/// An entry of a directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct DirEntry {
    /// File name.
    pub name: String,
    /// Length in bytes.
    pub len: u64,
    /// Whether the entry is a directory.
    pub is_dir: bool,
}

impl DirEntry {
    /// A file's entry, for implementations of [`Fs::read_dir`].
    pub fn new(name: impl Into<String>, len: u64) -> Self {
        DirEntry {
            name: name.into(),
            len,
            is_dir: false,
        }
    }

    /// A directory's entry.
    pub fn directory(name: impl Into<String>) -> Self {
        DirEntry {
            is_dir: true,
            ..DirEntry::new(name, 0)
        }
    }
}

/// The file-system operations the durable engine uses (spec §3, §7).
///
/// Removal exists for retired files after their grace period (spec §7),
/// never for facts.
pub trait Fs: Send + Sync + fmt::Debug {
    /// Opens a file.
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>>;
    /// Creates a directory and its parents.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    /// The entries of a directory, files and sub-directories, sorted by name; a sub-directory's length is 0.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>>;
    /// The length in bytes of the file at `path`, as [`Fs::read_dir`] gives it. By default the file is opened for it.
    fn file_len(&self, path: &Path) -> io::Result<u64> {
        self.open(path, OpenMode::Read)?.len()
    }
    /// Renames a file, replacing `to` if it exists.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Renames a file where nothing has the name `to`; otherwise [`io::ErrorKind::AlreadyExists`], and both files
    /// stay. By default `to` is looked for first, so a file that arrives between the look and the rename is replaced
    /// (Q-13839).
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        match self.open(to, OpenMode::Read) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.rename(from, to),
            _ => Err(io::ErrorKind::AlreadyExists.into()),
        }
    }
    /// Removes a file.
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// Makes the directory's entries durable.
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
    /// Free and total bytes of the file system holding `path`; an error is free space unknown, where neither mark
    /// applies (spec §3 Disk space, Q-115 (e)).
    fn space(&self, path: &Path) -> io::Result<Space>;
    /// An identity of the device holding `path`, equal for paths on one file system; `None` where the platform cannot
    /// say (design retention-local-cold §3).
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        let _ = path;
        Ok(None)
    }
    /// Gives the file at `from` a second name `to` (restore-83 2.4 S4). A `to` already present succeeds only when
    /// both report the same [`FileIdentity`]; otherwise [`io::ErrorKind::AlreadyExists`]. Unsupported by default.
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        let _ = (from, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this file system makes no second names",
        ))
    }
}

/// The `n`th name beside the sealed segment `segment` for a file found under that name when the segment was sealed
/// (`format.md` A.12).
pub fn aside_name(segment: &str, n: u32) -> String {
    format!("{segment}{ASIDE}{n}")
}

const ASIDE: &str = ".aside-";

/// Whether `name` is an [`aside_name`]. Nothing deletes such a file.
pub fn is_aside_name(name: &str) -> bool {
    name.rsplit_once(ASIDE).is_some_and(|(segment, n)| {
        !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && crate::name::SegmentName::parse(segment).is_some_and(|s| s.sealed)
    })
}

/// A name put beside a file `N`: `N.copy.tmp` or `N.damaged-<epoch>` by the repair from a copy (restore-83 A.4 S7),
/// or an [`aside_name`]. Every lister of a store's files skips it.
pub fn is_side_name(name: &str) -> bool {
    let kept = name.rsplit_once(".damaged-").is_some_and(|(n, e)| {
        !n.is_empty() && !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit())
    });
    kept || is_aside_name(name)
        || name
            .strip_suffix(".copy.tmp")
            .is_some_and(|n| !n.is_empty())
}

/// Whether two names hold one file: both identities known and equal (restore-83 A.4, Q-8210).
pub fn same_file(fs: &dyn Fs, a: &Path, b: &Path) -> io::Result<bool> {
    let a = fs.open(a, OpenMode::Read)?.identity()?;
    let b = fs.open(b, OpenMode::Read)?.identity()?;
    Ok(a.is_some() && a == b)
}

/// Free and total bytes of a file system (spec §3 Disk space).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Space {
    /// Bytes free to this process.
    pub free: u64,
    /// Bytes in the file system; 0 is unknown, and the low mark's fraction then does not apply.
    pub total: u64,
}

impl Space {
    /// `total`, or `None` where it is unknown.
    pub fn known_total(&self) -> Option<u64> {
        (self.total > 0).then_some(self.total)
    }
}

/// The low mark in free bytes: `percent` of `total` or `bytes`, whichever is larger; with `total` unknown, `bytes`
/// (spec §3 Disk space).
pub fn low_mark(total: Option<u64>, percent: u8, bytes: u64) -> u64 {
    // A total of 0 is unknown and gives no share.
    let share = total.map_or(0, |t| {
        u64::try_from(u128::from(t) * u128::from(percent) / 100).unwrap_or(u64::MAX)
    });
    share.max(bytes)
}

/// Lists `dir` with the second look of RC-16: `NotFound` is followed by one more listing, and `None` (an absent
/// directory) only if that also answers `NotFound`.
pub fn read_dir_or_absent(fs: &dyn Fs, dir: &Path) -> io::Result<Option<Vec<DirEntry>>> {
    match fs.read_dir(dir) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => match fs.read_dir(dir) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// An open file.
pub trait FsFile: Send + Sync + fmt::Debug {
    /// Reads at `offset`; returns the number of bytes read.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
    /// Writes all of `buf` at `offset`.
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    /// Asks the system to drop the file's cached pages, so the next read comes from the device (Q-3589); `true`
    /// only if the advisory call was made. A file system with no such call says `false`, which licenses no removal.
    fn drop_cache(&self) -> io::Result<bool> {
        Ok(false)
    }
    /// Makes the file's data durable.
    fn sync_data(&self) -> io::Result<()>;
    /// Makes the file's data and metadata durable.
    fn sync_all(&self) -> io::Result<()>;
    /// Sets the length (segments are preallocated, spec §3 Segments).
    fn set_len(&self, len: u64) -> io::Result<()>;
    /// Current length in bytes.
    fn len(&self) -> io::Result<u64>;
    /// Whether the file is empty.
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
    /// Takes an exclusive advisory lock without waiting; `false` if another
    /// handle holds it (spec §3 Single writer). Released when the file is
    /// dropped.
    fn try_lock_exclusive(&self) -> io::Result<bool>;
    /// The file's identity where the platform gives one; `None` otherwise. A file renamed over another has a new
    /// identity at that path.
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        Ok(None)
    }
    /// Whether the file still has a name; `true` where the platform cannot tell.
    fn linked(&self) -> io::Result<bool> {
        Ok(true)
    }
}

/// A file's identity: on Unix, its device and inode numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    /// The device.
    pub device: u64,
    /// The file on that device.
    pub inode: u64,
}

/// The operating system's file system through `std::fs`.
///
/// [`Fs::space`] uses `statvfs` on Unix and returns [`io::ErrorKind::Unsupported`] on Windows, a development
/// platform (`spec.md` §3 Sync primitive) for which no safe source is verified yet. On Windows, which has no
/// directory handle, a created or renamed file is flushed itself and [`Fs::sync_dir`] does nothing more
/// (`format.md` A.13).
#[derive(Clone, Copy, Debug, Default)]
pub struct StdFs;

#[derive(Debug)]
struct StdFile(std::fs::File);

impl Fs for StdFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let mut o = std::fs::OpenOptions::new();
        match mode {
            OpenMode::Read => o.read(true),
            OpenMode::ReadWrite => o.read(true).write(true),
            OpenMode::CreateNew => o.read(true).write(true).create_new(true),
        };
        let f = o.open(path)?;
        if cfg!(windows) && mode == OpenMode::CreateNew {
            f.sync_all()?;
        }
        Ok(Box::new(StdFile(f)))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(path)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            // RC-16: an entry gone when examined is listed by name, length 0, for the caller to open by name.
            let (len, is_dir) = match e.metadata() {
                Ok(meta) => (if meta.is_file() { meta.len() } else { 0 }, meta.is_dir()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => (0, false),
                Err(err) => return Err(err),
            };
            out.push(DirEntry { name, len, is_dir });
        }
        out.sort();
        Ok(out)
    }
    fn file_len(&self, path: &Path) -> io::Result<u64> {
        Ok(std::fs::metadata(path)?.len())
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)?;
        if cfg!(windows) {
            std::fs::OpenOptions::new()
                .write(true)
                .open(to)?
                .sync_all()?;
        }
        Ok(())
    }
    fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        {
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            use rustix::io::Errno;
            match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
                // The file system or the kernel cannot do it.
                Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {}
                r => return Ok(r?),
            }
        }
        rename_after_look(self, from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        match std::fs::hard_link(from, to) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if same_file(self, from, to)? {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            r => r,
        }
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        // Windows cannot open a directory as a file: the created or renamed
        // file was flushed itself (A.13).
        if cfg!(windows) {
            return Ok(());
        }
        std::fs::File::open(path)?.sync_all()
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        #[cfg(unix)]
        return statvfs_space(path);
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "free space is not available on this platform",
            ))
        }
    }
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        #[cfg(unix)]
        return Ok(Some(std::os::unix::fs::MetadataExt::dev(
            &std::fs::metadata(path)?,
        )));
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(None)
        }
    }
}

impl FsFile for StdFile {
    #[cfg(unix)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(&self.0, buf, offset)
    }
    #[cfg(windows)]
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(&self.0, buf, offset)
    }
    #[cfg(unix)]
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(&self.0, buf, offset)
    }
    #[cfg(windows)]
    fn write_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
        while !buf.is_empty() {
            let n = std::os::windows::fs::FileExt::seek_write(&self.0, buf, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            buf = &buf[n..];
            offset += n as u64;
        }
        Ok(())
    }
    fn sync_data(&self) -> io::Result<()> {
        self.0.sync_data()
    }
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    fn drop_cache(&self) -> io::Result<bool> {
        rustix::fs::fadvise(&self.0, 0, None, rustix::fs::Advice::DontNeed)?;
        Ok(true)
    }
    fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }
    #[cfg(unix)]
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        use std::os::unix::fs::MetadataExt;
        let m = self.0.metadata()?;
        Ok(Some(FileIdentity {
            device: m.dev(),
            inode: m.ino(),
        }))
    }
    #[cfg(unix)]
    fn linked(&self) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        Ok(self.0.metadata()?.nlink() > 0)
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        match self.0.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

/// [`Fs::rename_new`] where the platform has no such rename; a file put at `to` between the two calls is replaced
/// (Q-13839). A link that leads nowhere has the name too.
fn rename_after_look(fs: &StdFs, from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs.rename(from, to),
        Err(e) => Err(e),
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
    }
}

/// Whether `e` is a sharing error: another handle keeps the file from being renamed or resized (`format.md` A.13).
/// On Windows these are the system errors 5 (access denied), 32 (sharing violation), 33 (lock violation) and 1224
/// (user-mapped section); on any platform, [`io::ErrorKind::ResourceBusy`].
pub fn is_sharing_error(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::ResourceBusy
        || (cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33 | 1224)))
}

#[cfg(unix)]
fn statvfs_space(path: &Path) -> io::Result<Space> {
    let s = rustix::fs::statvfs(path).map_err(io::Error::from)?;
    Ok(Space {
        free: s.f_bavail.saturating_mul(s.f_frsize),
        total: s.f_blocks.saturating_mul(s.f_frsize),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use std::path::PathBuf;

    #[test]
    fn low_mark_is_the_larger_of_the_share_and_the_bytes_and_bytes_alone_when_the_total_is_unknown()
    {
        assert_eq!(super::low_mark(Some(1_000), 10, 50), 100);
        assert_eq!(super::low_mark(Some(1_000), 1, 50), 50);
        assert_eq!(super::low_mark(None, 10, 50), 50);
        assert_eq!(super::low_mark(Some(0), 10, 50), 50);
        assert_eq!(super::low_mark(Some(u64::MAX), 100, 0), u64::MAX);
    }

    fn listed(fs: &MemFs, dir: &Path) -> io::Result<Option<Vec<String>>> {
        read_dir_or_absent(fs, dir).map(|o| o.map(|v| v.into_iter().map(|e| e.name).collect()))
    }

    fn one_file(dir: &str) -> (MemFs, PathBuf) {
        let fs = MemFs::new();
        let dir = PathBuf::from(dir);
        fs.open(&dir.join("a"), OpenMode::CreateNew).unwrap();
        (fs, dir)
    }

    #[test]
    fn a_listing_that_fails_once_with_not_found_is_listed_again() {
        let (fs, dir) = one_file("/second-look");
        fs.fail_nth(FaultOp::ReadDir, "second-look", 0, io::ErrorKind::NotFound);
        assert_eq!(listed(&fs, &dir).unwrap(), Some(vec!["a".to_owned()]));
    }

    #[test]
    fn two_listings_that_fail_with_not_found_are_an_absent_directory() {
        let (fs, dir) = one_file("/absent");
        for _ in 0..2 {
            fs.fail_nth(FaultOp::ReadDir, "absent", 0, io::ErrorKind::NotFound);
        }
        assert_eq!(listed(&fs, &dir).unwrap(), None);
    }

    #[test]
    fn a_listing_that_fails_otherwise_is_an_error_first_or_second() {
        let (fs, dir) = one_file("/other");
        fs.fail_nth(
            FaultOp::ReadDir,
            "other",
            0,
            io::ErrorKind::PermissionDenied,
        );
        assert_eq!(
            listed(&fs, &dir).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs.fail_nth(FaultOp::ReadDir, "other", 0, io::ErrorKind::NotFound);
        fs.fail_nth(
            FaultOp::ReadDir,
            "other",
            0,
            io::ErrorKind::PermissionDenied,
        );
        assert_eq!(
            listed(&fs, &dir).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn a_quiet_listing_lists_once() {
        let (fs, dir) = one_file("/quiet");
        fs.fail_nth(
            FaultOp::ReadDir,
            "quiet",
            1,
            io::ErrorKind::PermissionDenied,
        );
        assert!(listed(&fs, &dir).unwrap().is_some());
        assert!(
            fs.read_dir(&dir).is_err(),
            "the armed fault is the next listing's"
        );
    }

    /// Design RC 3.4 (S6): a listing above one system call can miss a file renamed during it. Run by hand; prints
    /// the listings that lacked both names of some file and the mean listing time.
    #[cfg(unix)]
    #[test]
    #[ignore = "measurement"]
    fn a_large_listing_racing_renames_counts_listings_with_neither_name() {
        const N: usize = 4_000;
        let dir = std::env::temp_dir().join(format!("kvik-large-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        StdFs.create_dir_all(&dir).unwrap();
        for i in 0..N {
            StdFs
                .open(&dir.join(format!("{i:08}.open")), OpenMode::CreateNew)
                .unwrap();
        }
        let renamer = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                for i in 0..N {
                    let stem = dir.join(format!("{i:08}"));
                    StdFs
                        .rename(&stem.with_extension("open"), &stem.with_extension("kvl"))
                        .unwrap();
                }
            })
        };
        let (mut listings, mut missing, mut spent) = (0u32, 0u32, std::time::Duration::ZERO);
        while !renamer.is_finished() {
            let t = std::time::Instant::now();
            let v = StdFs.read_dir(&dir).unwrap();
            spent += t.elapsed();
            listings += 1;
            let stems: std::collections::BTreeSet<&str> =
                v.iter().filter_map(|e| e.name.split('.').next()).collect();
            if stems.len() < N {
                missing += 1;
            }
        }
        renamer.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        eprintln!(
            "MEASURE entries={N} listings={listings} with_neither_name={missing} mean_listing_us={}",
            spent.as_micros() / u128::from(listings.max(1))
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_store_file_system_lists_files_and_directories_with_their_lengths() {
        let dir = std::env::temp_dir().join(format!("kvik-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        StdFs.create_dir_all(&dir.join("d")).unwrap();
        StdFs
            .open(&dir.join("f"), OpenMode::CreateNew)
            .unwrap()
            .write_at(b"xyz", 0)
            .unwrap();
        let v = StdFs.read_dir(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            v.iter()
                .map(|e| (e.name.as_str(), e.len, e.is_dir))
                .collect::<Vec<_>>(),
            [("d", 0, true), ("f", 3, false)]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_store_file_system_drops_a_files_cached_pages_on_linux() {
        let dir = std::env::temp_dir().join(format!("kvik-drop-cache-{}", std::process::id()));
        StdFs.create_dir_all(&dir).unwrap();
        let p = dir.join("f");
        let _ = StdFs.remove_file(&p);
        let f = StdFs.open(&p, OpenMode::CreateNew).unwrap();
        f.write_at(&[7; 4096], 0).unwrap();
        f.sync_all().unwrap();
        assert!(f.drop_cache().unwrap());
        StdFs.remove_file(&p).unwrap();
    }

    /// A file growing on one thread while another lists its directory, removes and renames files: the two lock
    /// orders (a file's lock while growing it, the state's lock while reading each file's length) must not deadlock.
    #[test]
    fn growth_and_listing_on_two_threads_do_not_deadlock() {
        let fs = MemFs::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let a = fs.clone();
        let grow = std::thread::spawn(move || {
            let f = a.open(Path::new("d/grow"), OpenMode::CreateNew).unwrap();
            for i in 0..20_000u64 {
                f.write_at(&[1], i).unwrap();
                f.set_len(i + 1).unwrap();
            }
        });
        let b = fs.clone();
        let list = std::thread::spawn(move || {
            for i in 0..20_000u64 {
                b.read_dir(Path::new("d")).unwrap();
                if i % 64 == 0 {
                    let p = Path::new("d/other");
                    let _ = b.open(p, OpenMode::CreateNew);
                    b.rename(p, Path::new("d/moved")).unwrap();
                    b.remove_file(Path::new("d/moved")).unwrap();
                }
            }
        });
        std::thread::spawn(move || {
            grow.join().unwrap();
            list.join().unwrap();
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(60))
            .expect("growing a file while listing its directory deadlocked");
    }

    fn exercise(fs: &dyn Fs, dir: &Path) {
        let p = dir.join("segment");
        let f = fs.open(&p, OpenMode::CreateNew).unwrap();
        assert!(fs.open(&p, OpenMode::CreateNew).is_err());
        f.set_len(64).unwrap();
        assert_eq!(f.len().unwrap(), 64);
        f.write_at(b"kvik", 8).unwrap();
        f.sync_data().unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(f.read_at(&mut buf, 8).unwrap(), 4);
        assert_eq!(&buf, b"kvik");
        assert!(f.try_lock_exclusive().unwrap());
        drop(f);
        let q = dir.join("sealed");
        fs.rename(&p, &q).unwrap();
        fs.sync_dir(dir).unwrap();
        let entries = fs.read_dir(dir).unwrap();
        assert_eq!(entries, vec![DirEntry::new("sealed", 64)]);
        assert_eq!(fs.file_len(&q).unwrap(), 64);
        assert_eq!(fs.file_len(&p).unwrap_err().kind(), io::ErrorKind::NotFound);
        let g = fs.open(&q, OpenMode::Read).unwrap();
        assert_eq!(g.len().unwrap(), 64);
        drop(g);
        fs.remove_file(&q).unwrap();
        assert!(fs.read_dir(dir).unwrap().is_empty());
    }

    #[test]
    fn mem_fs_behaves_like_a_file_system() {
        exercise(&MemFs::new(), Path::new("store"));
    }

    #[test]
    fn std_fs_behaves_like_a_file_system() {
        let dir = std::env::temp_dir().join(format!("kvik-env-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        exercise(&StdFs, &dir);
        if cfg!(unix) {
            let Space { free, total } = StdFs.space(&dir).unwrap();
            assert!(free > 0 && total >= free && total > 0);
        }
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn directories_are_listed() {
        let fs = MemFs::new();
        drop(fs.open(Path::new("d/sub/f"), OpenMode::CreateNew).unwrap());
        drop(fs.open(Path::new("d/g"), OpenMode::CreateNew).unwrap());
        assert_eq!(
            fs.read_dir(Path::new("d")).unwrap(),
            vec![DirEntry::new("g", 0), DirEntry::directory("sub")]
        );
        let dir = std::env::temp_dir().join(format!("kvik-dirs-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        assert_eq!(
            StdFs.read_dir(&dir).unwrap(),
            vec![DirEntry::directory("sub")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mem_fs_injects_faults() {
        let fs = MemFs::new();
        let f = fs.open(Path::new("a"), OpenMode::CreateNew).unwrap();
        fs.fail_syncs(true);
        assert!(f.sync_data().is_err());
        fs.fail_syncs(false);
        f.sync_data().unwrap();
        fs.set_free_space(3);
        let e = f.write_at(b"four", 0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        let g = fs.open(Path::new("a"), OpenMode::ReadWrite).unwrap();
        assert!(f.try_lock_exclusive().unwrap());
        assert!(!g.try_lock_exclusive().unwrap());
        drop(f);
        assert!(g.try_lock_exclusive().unwrap());
    }

    #[test]
    fn mem_fs_keeps_a_durable_image_and_plans_faults() {
        let fs = MemFs::new();
        let p = Path::new("d/f");
        let f = fs.open(p, OpenMode::CreateNew).unwrap();
        f.write_at(b"ab", 0).unwrap();
        f.sync_data().unwrap();
        f.write_at(b"cd", 2).unwrap();
        assert_eq!(fs.read(p).unwrap(), b"abcd");
        assert_eq!(fs.read_durable(p).unwrap(), b"ab");
        fs.fail_nth(FaultOp::Sync, "d/f", 1, io::ErrorKind::Other);
        f.sync_data().unwrap();
        f.write_at(b"e", 4).unwrap();
        assert!(f.sync_data().is_err());
        assert_eq!(fs.read_durable(p).unwrap(), b"abcd");
        f.sync_data().unwrap();
        drop(f);
        let ops = fs.ops();
        assert_eq!(
            ops.iter()
                .filter(|o| o.op == FaultOp::Sync && !o.ok)
                .count(),
            1
        );
        // The byte whose write-back failed is not made durable by the later sync (Linux), until written again.
        assert_eq!(fs.read_durable(p).unwrap(), b"abcd\0");
        let g = fs.open(p, OpenMode::ReadWrite).unwrap();
        g.write_at(b"e", 4).unwrap();
        g.sync_data().unwrap();
        assert_eq!(fs.read_durable(p).unwrap(), b"abcde");
        g.write_at(b"zz", 0).unwrap();
        drop(g);
        fs.sync_dir(p.parent().unwrap()).unwrap();
        fs.power_loss();
        assert_eq!(fs.read(p).unwrap(), b"abcde");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
            lock(&s2).push(p.to_path_buf())
        })));
        fs.open(p, OpenMode::Read).unwrap().sync_all().unwrap();
        assert_eq!(*lock(&seen), vec![p.to_path_buf()]);
    }

    #[test]
    fn power_loss_undoes_every_name_change_not_made_durable_by_a_directory_sync() {
        let fs = MemFs::new();
        let (kept, lost) = (Path::new("d/kept"), Path::new("d/lost"));
        for p in [kept, lost] {
            let f = fs.open(p, OpenMode::CreateNew).unwrap();
            f.write_at(b"x", 0).unwrap();
            f.sync_all().unwrap();
        }
        fs.sync_dir(Path::new("d")).unwrap();
        fs.rename(kept, Path::new("d/renamed")).unwrap();
        fs.open(Path::new("d/new"), OpenMode::CreateNew).unwrap();
        fs.remove_file(lost).unwrap();
        fs.power_loss();
        assert!(fs.read(kept).is_some() && fs.read(lost).is_some());
        assert!(fs.read(Path::new("d/renamed")).is_none() && fs.read(Path::new("d/new")).is_none());
    }

    #[test]
    fn mem_fs_crashes() {
        let fs = MemFs::new();
        let p = Path::new("d/f");
        let f = fs.open(p, OpenMode::CreateNew).unwrap();
        f.write_at(&[1; 16], 0).unwrap();
        f.sync_all().unwrap();
        fs.sync_dir(Path::new("d")).unwrap();
        fs.crash_after(1);
        f.write_at(&[2; 16], 0).unwrap();
        assert!(f.write_at(&[3; 16], 0).is_err());
        assert!(fs.crashed());
        assert_eq!(fs.read(p).unwrap(), vec![2; 16]);
        fs.restart();
        f.write_at(&[4; 16], 0).unwrap();
        drop(f);
        // A partial power loss keeps some unsynced writes, perhaps cut short at an 8-byte boundary.
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..64 {
            let fs2 = MemFs::new();
            let q = Path::new("d/g");
            let g = fs2.open(q, OpenMode::CreateNew).unwrap();
            g.write_at(&[1; 16], 0).unwrap();
            g.sync_all().unwrap();
            g.write_at(&[2; 16], 0).unwrap();
            drop(g);
            fs2.power_loss_partial(seed);
            // The creation was never made durable by a directory sync: it may be undone.
            seen.insert(fs2.read(q));
        }
        assert!(seen.contains(&None));
        assert!(seen.contains(&Some(vec![1; 16])));
        assert!(seen.contains(&Some(vec![2; 16])));
        assert!(seen.contains(&Some([vec![2; 8], vec![1; 8]].concat())));
    }

    #[test]
    fn an_undone_rename_over_a_file_puts_the_replaced_file_back() {
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..64 {
            let fs = MemFs::new();
            let (old, new) = (Path::new("d/m"), Path::new("d/m.new"));
            for (p, b) in [(old, 1u8), (new, 2u8)] {
                let f = fs.open(p, OpenMode::CreateNew).unwrap();
                f.write_at(&[b; 8], 0).unwrap();
                f.sync_all().unwrap();
            }
            fs.sync_dir(Path::new("d")).unwrap();
            fs.rename(new, old).unwrap();
            fs.power_loss_partial(seed);
            // Either the rename stands, or both files are as they were: never the new name alone.
            let state = (fs.read(old), fs.read(new));
            assert!(
                state == (Some(vec![2; 8]), None) || state == (Some(vec![1; 8]), Some(vec![2; 8])),
                "{state:?}"
            );
            seen.insert(state);
        }
        assert_eq!(seen.len(), 2);
    }
}
