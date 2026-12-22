//! [`StdFs`]: the operating system's file system (`docs/format.md` A.13).

use std::io;
use std::path::Path;

use super::{DirEntry, FileIdentity, Fs, FsFile, OpenMode, Space, same_file};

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
}
