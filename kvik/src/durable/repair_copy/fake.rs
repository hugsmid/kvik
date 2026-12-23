//! A [`DeepSource`] for tests, which answers as it is told.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_backup::DriverFuture;
use kvik_backup::fetch::FetchState;
use kvik_backup::repair::{DeepSource, Fetched, Looked};
use kvik_files::restore::RestoredFile;
use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode, Space};

use crate::durable::lock;

/// What the fake bucket answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Copy,
    /// The copy, cut short: it passes the fake's own check and fails the device read-back (S3).
    Torn,
    Unreachable,
    /// The object is there, and its download gets no answer.
    Mute,
    Retry,
    Lost,
}

/// A [`DeepSource`] holding one file's plaintext; three bad downloads are a loss (Q-82).
#[derive(Debug)]
pub(crate) struct Fake {
    plain: Vec<u8>,
    answer: Mutex<Answer>,
    bad: AtomicU32,
    pub(crate) fetches: AtomicU32,
    pub(crate) lookups: AtomicU32,
}

impl Fake {
    pub(crate) fn new(plain: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            plain,
            answer: Mutex::new(Answer::Copy),
            bad: AtomicU32::new(0),
            fetches: AtomicU32::new(0),
            lookups: AtomicU32::new(0),
        })
    }

    pub(crate) fn set(&self, a: Answer) {
        *lock(&self.answer) = a;
    }
}

impl DeepSource for Fake {
    fn look_up<'a>(
        &'a self,
        _file: &'a RestoredFile,
        _state: &'a mut FetchState,
        _now: Duration,
    ) -> DriverFuture<'a, Looked> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let a = *lock(&self.answer);
        Box::pin(async move {
            match a {
                Answer::Copy | Answer::Torn | Answer::Mute => Looked::Present,
                Answer::Unreachable => Looked::Unreachable {
                    reason: "no answer".into(),
                },
                Answer::Retry => Looked::Retry {
                    after: Duration::ZERO,
                    reason: "absent".into(),
                },
                Answer::Lost => Looked::Lost,
            }
        })
    }

    fn fetch<'a>(
        &'a self,
        _file: &'a RestoredFile,
        _state: &'a mut FetchState,
        _now: Duration,
    ) -> DriverFuture<'a, Fetched> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let a = *lock(&self.answer);
        Box::pin(async move {
            match a {
                Answer::Copy => Fetched::Plain(self.plain.clone()),
                Answer::Torn => Fetched::Plain(self.plain[..self.plain.len() / 2].to_vec()),
                Answer::Unreachable | Answer::Mute => Fetched::Unreachable {
                    reason: "no answer".into(),
                },
                Answer::Retry => Fetched::Retry {
                    after: Duration::ZERO,
                    reason: "absent".into(),
                },
                Answer::Lost => Fetched::Lost,
            }
        })
    }

    fn bad_download(&self, _state: &mut FetchState, _now: Duration, reason: String) -> Fetched {
        if self.bad.fetch_add(1, Ordering::SeqCst) + 1 >= 3 {
            Fetched::Lost
        } else {
            Fetched::Retry {
                after: Duration::ZERO,
                reason,
            }
        }
    }
}

/// A file system that runs a hook once as a file is opened for reading: the caller holds the file as it was before.
#[derive(Clone, Default)]
pub(crate) struct Between {
    pub(crate) fs: MemFs,
    hook: Arc<Mutex<Option<Hook>>>,
}

/// The path that sets it off, how many opens of it pass first, and what runs.
type Hook = (PathBuf, usize, Box<dyn FnOnce() + Send>);

impl Between {
    pub(crate) fn new(fs: MemFs) -> Self {
        Self {
            fs,
            hook: Default::default(),
        }
    }

    pub(crate) fn at_open(&self, path: PathBuf, skip: usize, f: impl FnOnce() + Send + 'static) {
        *lock(&self.hook) = Some((path, skip, Box::new(f)));
    }

    pub(crate) fn ran(&self) -> bool {
        lock(&self.hook).is_none()
    }
}

impl std::fmt::Debug for Between {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Between")
    }
}

impl Fs for Between {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let file = self.fs.open(path, mode);
        let run = {
            let mut h = lock(&self.hook);
            match &mut *h {
                Some((p, 0, _)) if p == path => h.take(),
                Some((p, n, _)) if p == path => {
                    *n -= 1;
                    None
                }
                _ => None,
            }
        };
        if let Some((_, _, f)) = run {
            f();
        }
        file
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
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.fs.hard_link(from, to)
    }
}
