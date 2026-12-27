//! The store's lock and the probe of it (`format.md` A.12 Lock, Q-13674).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode, Space, StdFs};
use kvik_log::store::{LOCK, StoreError, lock_dir, writer_holds};

/// Runs `f` on the in-memory file system and on a real directory of its own.
fn on_both(name: &str, f: impl Fn(&dyn Fs, &Path)) {
    f(&MemFs::new(), Path::new("store"));
    let dir = std::env::temp_dir().join(format!("kvik-log-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    f(&StdFs, &dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_shared_probe_sees_a_writer_and_leaves_the_lock_free() {
    on_both("probe", |fs, dir| {
        assert!(!writer_holds(fs, dir).unwrap(), "no LOCK");
        let held = lock_dir(fs, dir).unwrap();
        assert!(writer_holds(fs, dir).unwrap());
        assert!(matches!(lock_dir(fs, dir), Err(StoreError::Locked)));
        drop(held);
        assert!(!writer_holds(fs, dir).unwrap());
        drop(lock_dir(fs, dir).unwrap());
    });
}

#[test]
fn two_probes_at_once_do_not_see_each_other_as_a_writer() {
    on_both("probes", |fs, dir| {
        drop(lock_dir(fs, dir).unwrap());
        let open = |mode| fs.open(&dir.join(LOCK), mode).unwrap();
        let (a, b) = (open(OpenMode::Read), open(OpenMode::Read));
        assert!(a.try_lock_shared().unwrap());
        assert!(b.try_lock_shared().unwrap());
        assert!(!writer_holds(fs, dir).unwrap());
        let writer = open(OpenMode::ReadWrite);
        drop(a);
        assert!(!writer.try_lock_exclusive().unwrap(), "one is left");
        drop(b);
        assert!(writer.try_lock_exclusive().unwrap());
        assert!(!open(OpenMode::Read).try_lock_shared().unwrap());
    });
}

/// A file system on which a probe is under way until a writer is first refused.
#[derive(Debug)]
struct Probed {
    fs: MemFs,
    probe: Arc<Mutex<Option<Box<dyn FsFile>>>>,
}

#[derive(Debug)]
struct ProbedFile {
    file: Box<dyn FsFile>,
    probe: Arc<Mutex<Option<Box<dyn FsFile>>>>,
}

impl Fs for Probed {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(ProbedFile {
            file: self.fs.open(path, mode)?,
            probe: self.probe.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.fs.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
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
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.fs.space(path)
    }
}

impl FsFile for ProbedFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.file.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.file.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.file.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        let taken = self.file.try_lock_exclusive()?;
        if !taken {
            self.probe.lock().unwrap().take();
        }
        Ok(taken)
    }
}

#[test]
fn a_writer_opening_during_a_probe_is_not_refused() {
    let fs = MemFs::new();
    let dir = PathBuf::from("store");
    drop(lock_dir(&fs, &dir).unwrap());
    let probe = fs.open(&dir.join(LOCK), OpenMode::Read).unwrap();
    assert!(probe.try_lock_shared().unwrap());
    let probed = Probed {
        fs,
        probe: Arc::new(Mutex::new(Some(probe))),
    };
    let held = lock_dir(&probed, &dir).expect("the probe is over at the second try");
    assert!(writer_holds(&probed.fs, &dir).unwrap());
    drop(held);
}

#[test]
fn a_file_system_without_shared_locks_leaves_the_probe_without_an_answer() {
    let fs = MemFs::new();
    let dir = Path::new("store");
    drop(lock_dir(&fs, dir).unwrap());
    let probed = Probed {
        fs,
        probe: Arc::default(),
    };
    let e = writer_holds(&probed, dir).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Unsupported);
}
