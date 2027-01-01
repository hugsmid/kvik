//! [`StdFs`]: the operating system's file system (`docs/format.md` A.13).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(unix)]
use rustix::fs::OFlags;

use super::{DirEntry, Fs, FsFile, OpenMode, Space, same_file};

/// The operating system's file system through `std::fs`.
///
/// [`Fs::space`] uses `statvfs` on Unix and returns [`io::ErrorKind::Unsupported`] on Windows, a development
/// platform (`spec.md` §3 Sync primitive) for which no safe source is verified yet. On Windows, which has no
/// directory handle, a created or renamed file is flushed itself and [`Fs::sync_dir`] does nothing more
/// (`format.md` A.13).
///
/// [`Fs::open`] opens regular files only: anything else, and on Unix a link, is [`io::ErrorKind::InvalidInput`].
/// On Unix new files are 0600 and new directories 0700, whatever the umask allows; [`SharedFs`] leaves them to it, and
/// [`Fs::of_store`] follows a store that has wider modes.
#[derive(Clone, Copy, Debug, Default)]
pub struct StdFs;

/// [`StdFs`] with the modes of new files and directories left to the process's umask, for a store read under another
/// account (`format.md` A.13).
#[derive(Clone, Copy, Debug, Default)]
pub struct SharedFs;

/// [`StdFs`] for a store whose descriptor others may read or write: a new file takes the descriptor's mode, and a new
/// directory that mode with search wherever it reads (A.13).
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
struct StoreFs {
    file: u32,
}

/// The modes of new files and directories on Unix (A.13); nothing changes the mode of one that exists.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Created {
    /// 0600 and 0700.
    Private,
    /// This mode, whatever the umask.
    #[cfg(unix)]
    Mode(u32),
    /// As the process's umask leaves them.
    Umask,
}

#[cfg(unix)]
fn flags(o: &mut OpenOptions, f: OFlags) {
    std::os::unix::fs::OpenOptionsExt::custom_flags(o, f.bits() as i32);
}

/// The regular file at `path`; on Unix a link is not followed and a special file is not waited for (A.13).
fn open_regular(path: &Path, mode: OpenMode, created: Created) -> io::Result<File> {
    let mut o = OpenOptions::new();
    match mode {
        OpenMode::Read => o.read(true),
        OpenMode::ReadWrite => o.read(true).write(true),
        OpenMode::CreateNew => o.read(true).write(true).create_new(true),
    };
    #[cfg(unix)]
    {
        flags(&mut o, OFlags::NOFOLLOW | OFlags::NONBLOCK);
        match created {
            Created::Private => _ = std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600),
            Created::Mode(m) => _ = std::os::unix::fs::OpenOptionsExt::mode(&mut o, m),
            Created::Umask => {}
        }
    }
    #[cfg(not(unix))]
    let _ = created;
    // Named here: an open reports its error on the store's directory.
    let not_regular = || {
        let name = path.file_name().unwrap_or(path.as_os_str()).display();
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name}: not a regular file"),
        )
    };
    match o.open(path) {
        Ok(f) if f.metadata()?.is_file() => {
            #[cfg(unix)]
            if let (OpenMode::CreateNew, Created::Mode(m)) = (mode, created) {
                // A file system without modes refuses this, and has no mode to give.
                let _ = f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(m));
            }
            Ok(f)
        }
        Ok(_) => Err(not_regular()),
        // Callers create on `NotFound` and pass over `AlreadyExists`: neither may change.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::AlreadyExists
            ) =>
        {
            Err(e)
        }
        // The errno of a refused link differs between systems.
        Err(e) => {
            let meta = if cfg!(unix) {
                std::fs::symlink_metadata(path)
            } else {
                std::fs::metadata(path)
            };
            Err(match meta {
                Ok(m) if !m.is_file() => not_regular(),
                _ => e,
            })
        }
    }
}

fn open_file(path: &Path, mode: OpenMode, created: Created) -> io::Result<Box<dyn FsFile>> {
    let f = open_regular(path, mode, created)?;
    if cfg!(windows) && mode == OpenMode::CreateNew {
        f.sync_all()?;
    }
    Ok(Box::new(StdFile(f, AtomicBool::new(false))))
}

#[derive(Debug)]
struct StdFile(File, AtomicBool);

/// Closing alone leaves the lock held while a process being started still has a copy of the descriptor.
impl Drop for StdFile {
    fn drop(&mut self) {
        if *self.1.get_mut() {
            let _ = self.0.unlock();
        }
    }
}

impl Fs for StdFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        open_file(path, mode, Created::Private)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(path)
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
    fn read_names(&self, path: &Path) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(path)? {
            out.push(e?.file_name().to_string_lossy().into_owned());
        }
        out.sort();
        Ok(out)
    }
    fn file_len(&self, path: &Path) -> io::Result<u64> {
        // As `read_dir`: a link is not followed.
        let meta = std::fs::symlink_metadata(path)?;
        Ok(if meta.is_file() { meta.len() } else { 0 })
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)?;
        if cfg!(windows) {
            OpenOptions::new().write(true).open(to)?.sync_all()?;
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
        rename_after_look(from, to)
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
        let mut o = OpenOptions::new();
        o.read(true);
        #[cfg(unix)]
        flags(&mut o, OFlags::DIRECTORY | OFlags::NONBLOCK);
        o.open(path)?.sync_all()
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
    #[cfg(unix)]
    fn of_store(&self, store_dir: &Path) -> Option<std::sync::Arc<dyn Fs>> {
        let meta = std::fs::symlink_metadata(store_dir.join(crate::store::STORE)).ok()?;
        let mode = std::os::unix::fs::MetadataExt::mode(&meta) & 0o666;
        let wider = meta.is_file() && mode & 0o066 != 0;
        wider.then(|| std::sync::Arc::new(StoreFs { file: mode | 0o600 }) as _)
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

/// [`Fs::rename_new`] where the platform has no such rename; a file put at `to` between the two calls is replaced
/// (Q-13839). A link that leads nowhere has the name too.
pub(super) fn rename_after_look(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => StdFs.rename(from, to),
        Err(e) => Err(e),
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
    }
}

/// The methods that create nothing.
macro_rules! as_std_fs {
    () => {
        fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
            StdFs.read_dir(path)
        }
        fn read_names(&self, path: &Path) -> io::Result<Vec<String>> {
            StdFs.read_names(path)
        }
        fn file_len(&self, path: &Path) -> io::Result<u64> {
            StdFs.file_len(path)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            StdFs.rename(from, to)
        }
        fn rename_new(&self, from: &Path, to: &Path) -> io::Result<()> {
            StdFs.rename_new(from, to)
        }
        fn remove_file(&self, path: &Path) -> io::Result<()> {
            StdFs.remove_file(path)
        }
        fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
            StdFs.hard_link(from, to)
        }
        fn sync_dir(&self, path: &Path) -> io::Result<()> {
            StdFs.sync_dir(path)
        }
        fn space(&self, path: &Path) -> io::Result<Space> {
            StdFs.space(path)
        }
        fn device(&self, path: &Path) -> io::Result<Option<u64>> {
            StdFs.device(path)
        }
    };
}

impl Fs for SharedFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        open_file(path, mode, Created::Umask)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }
    as_std_fs!();
}

#[cfg(unix)]
impl Fs for StoreFs {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        open_file(path, mode, Created::Mode(self.file))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if path.as_os_str().is_empty() || path.is_dir() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            self.create_dir_all(parent)?;
        }
        let mode = self.file | (self.file & 0o444) >> 2;
        match std::fs::DirBuilder::new().mode(mode).create(path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
            Err(e) => Err(e),
            Ok(()) => {
                let _ = std::fs::set_permissions(path, PermissionsExt::from_mode(mode));
                Ok(())
            }
        }
    }
    as_std_fs!();
}

impl StdFile {
    fn locked(&self, r: Result<(), std::fs::TryLockError>) -> io::Result<bool> {
        match r {
            Ok(()) => {
                self.1.store(true, Ordering::Relaxed);
                Ok(true)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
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
    fn identity(&self) -> io::Result<Option<super::FileIdentity>> {
        use std::os::unix::fs::MetadataExt;
        let m = self.0.metadata()?;
        Ok(Some(super::FileIdentity {
            device: m.dev(),
            inode: m.ino(),
        }))
    }
    #[cfg(unix)]
    fn linked(&self) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        Ok(self.0.metadata()?.nlink() > 0)
    }
    #[cfg(not(unix))]
    fn linked(&self) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.locked(self.0.try_lock())
    }
    fn try_lock_shared(&self) -> io::Result<bool> {
        self.locked(self.0.try_lock_shared())
    }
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
    use super::super::tests::exercise;
    use super::*;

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
        let names = [&StdFs as &dyn Fs, &SharedFs].map(|fs| fs.read_names(&dir).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(names, [["d", "f"], ["d", "f"]]);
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

    /// As a process started at that moment has, until it runs its program.
    #[test]
    fn a_lock_ends_with_its_file_while_a_copy_of_the_descriptor_is_open() {
        let p = std::env::temp_dir().join(format!("kvik-lock-{}", std::process::id()));
        let open = || StdFile(File::create(&p).unwrap(), AtomicBool::new(false));
        let (f, g) = (open(), open());
        assert!(f.try_lock_exclusive().unwrap());
        let copy = f.0.try_clone().unwrap();
        drop(open());
        assert!(!g.try_lock_exclusive().unwrap());
        drop(f);
        assert!(g.try_lock_exclusive().unwrap());
        drop((g, copy));
        std::fs::remove_file(&p).unwrap();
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

    #[cfg(unix)]
    mod kinds {
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;

        use super::*;

        pub(super) struct Dir(pub(super) PathBuf);

        impl Dir {
            pub(super) fn new(name: &str) -> Dir {
                let d = std::env::temp_dir().join(format!("kvik-{name}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&d);
                std::fs::create_dir_all(&d).unwrap();
                Dir(d)
            }

            fn pipe(&self, name: &str) -> PathBuf {
                let p = self.0.join(name);
                let made = std::process::Command::new("mkfifo").arg(&p).status();
                assert!(made.unwrap().success());
                p
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[track_caller]
        fn refused(p: &Path, r: io::Result<Box<dyn FsFile>>) {
            let e = r.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
            let name = p.file_name().unwrap().display();
            assert_eq!(e.to_string(), format!("{name}: not a regular file"));
        }

        #[test]
        fn a_link_is_not_opened_in_any_mode_and_its_target_keeps_its_bytes() {
            let d = Dir::new("links");
            let (target, link, dangling) =
                (d.0.join("target"), d.0.join("link"), d.0.join("dangling"));
            std::fs::write(&target, [7u8; 1000]).unwrap();
            symlink(&target, &link).unwrap();
            symlink(d.0.join("absent"), &dangling).unwrap();
            for p in [&link, &dangling] {
                refused(p, StdFs.open(p, OpenMode::Read));
                refused(p, StdFs.open(p, OpenMode::ReadWrite));
                let e = StdFs.open(p, OpenMode::CreateNew).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
            }
            assert_eq!(std::fs::read(&target).unwrap(), [7u8; 1000]);
            assert!(!d.0.join("absent").exists());
            let e = StdFs
                .open(&d.0.join("absent"), OpenMode::ReadWrite)
                .unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound);
        }

        #[test]
        fn a_named_pipe_or_a_directory_is_refused_without_waiting() {
            let d = Dir::new("pipes");
            let (pipe, sub) = (d.pipe("pipe"), d.0.join("sub"));
            std::fs::create_dir(&sub).unwrap();
            for p in [pipe, sub] {
                for mode in [OpenMode::Read, OpenMode::ReadWrite] {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let path = p.clone();
                    std::thread::spawn(move || tx.send(StdFs.open(&path, mode)));
                    refused(
                        &p,
                        rx.recv_timeout(std::time::Duration::from_secs(10))
                            .expect("the open waits"),
                    );
                }
            }
        }

        #[test]
        fn a_directory_that_is_a_link_is_listed_and_synced() {
            let d = Dir::new("dirlink");
            let link = d.0.join("link");
            StdFs.create_dir_all(&d.0.join("real")).unwrap();
            symlink(d.0.join("real"), &link).unwrap();
            StdFs.create_dir_all(&link).unwrap();
            StdFs.open(&link.join("f"), OpenMode::CreateNew).unwrap();
            StdFs.sync_dir(&link).unwrap();
            assert_eq!(StdFs.read_dir(&link).unwrap(), [DirEntry::new("f", 0)]);
        }

        #[test]
        fn syncing_a_directory_refuses_a_pipe_without_waiting() {
            let d = Dir::new("pipesync");
            let pipe = d.pipe("pipe");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || tx.send(StdFs.sync_dir(&pipe)));
            rx.recv_timeout(std::time::Duration::from_secs(10))
                .expect("the sync waits")
                .unwrap_err();
        }

        fn mode(p: &Path) -> u32 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).unwrap().permissions().mode() & 0o777
        }

        fn made(fs: &dyn Fs, d: &Dir) -> [u32; 3] {
            let (dir, file) = (d.0.join("a/b"), d.0.join("a/b/f"));
            fs.create_dir_all(&dir).unwrap();
            fs.create_dir_all(&dir).unwrap();
            fs.open(&file, OpenMode::CreateNew).unwrap();
            [mode(&d.0.join("a")), mode(&dir), mode(&file)]
        }

        #[test]
        fn files_are_created_0600_and_directories_0700() {
            assert_eq!(made(&StdFs, &Dir::new("private")), [0o700, 0o700, 0o600]);
        }

        #[test]
        fn shared_files_take_the_modes_the_umask_gives() {
            let d = Dir::new("shared");
            let (dir, file) = (d.0.join("control"), d.0.join("control-file"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(&file, b"").unwrap();
            let control = [mode(&dir), mode(&dir), mode(&file)];
            assert_eq!(made(&SharedFs, &d), control);
        }

        #[test]
        fn a_stores_files_follow_the_mode_of_its_descriptor() {
            use std::os::unix::fs::PermissionsExt;
            for (store, want) in [
                (0o600, None),
                (0o400, None),
                (0o711, None),
                (0o644, Some([0o755, 0o755, 0o644])),
                (0o640, Some([0o750, 0o750, 0o640])),
                (0o666, Some([0o777, 0o777, 0o666])),
                (0o664, Some([0o775, 0o775, 0o664])),
                (0o444, Some([0o755, 0o755, 0o644])),
            ] {
                let d = Dir::new("of-store");
                assert!(StdFs.of_store(&d.0).is_none(), "no store yet");
                let file = d.0.join(crate::store::STORE);
                std::fs::write(&file, b"").unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(store)).unwrap();
                let fs = StdFs.of_store(&d.0);
                let got = fs.as_ref().map(|fs| made(&**fs, &d));
                assert_eq!(got, want, "{store:o}");
                assert_eq!(mode(&file), store);
                assert!(SharedFs.of_store(&d.0).is_none());
            }
        }

        #[test]
        fn opening_a_file_or_making_a_directory_again_keeps_its_mode() {
            use std::os::unix::fs::PermissionsExt;
            let d = Dir::new("kept-modes");
            let (dir, file) = (d.0.join("d"), d.0.join("f"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(&file, b"").unwrap();
            for (p, m) in [(&dir, 0o755), (&file, 0o644)] {
                std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
            }
            StdFs.create_dir_all(&dir).unwrap();
            let f = StdFs.open(&file, OpenMode::ReadWrite).unwrap();
            f.write_at(b"x", 0).unwrap();
            assert_eq!([mode(&dir), mode(&file)], [0o755, 0o644]);
        }
    }
}
