//! A read that failed on a segment's cached page, found clean on the device: each finder of the process forgets the
//! loss (Q-10420, Q-11805).

use std::io;
use std::path::Path;
use std::sync::Mutex;

use kvik_log::fs::{DirEntry, FileIdentity, Fs, FsFile, OpenMode, Space};

use super::*;
use crate::health::{LossKind, LossReport};

/// The pages a test spoiled in the cache, by file, until the file's cached pages are dropped. A file has one name here,
/// its sealed one: a handle opened before the seal reads the same pages.
type Spoiled = Arc<Mutex<BTreeMap<PathBuf, (u64, Vec<u8>)>>>;

/// The rig's files behind a page cache that can hold wrong bytes; the device never does.
#[derive(Debug)]
struct Cached {
    device: MemFs,
    spoiled: Spoiled,
}

#[derive(Debug)]
struct CachedFile {
    device: Box<dyn FsFile>,
    path: PathBuf,
    spoiled: Spoiled,
}

impl FsFile for CachedFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let n = self.device.read_at(buf, offset)?;
        if let Some((at, bytes)) = lock(&self.spoiled).get(&self.path) {
            for (i, b) in buf[..n].iter_mut().enumerate() {
                let byte = (offset + i as u64).checked_sub(*at);
                if let Some(s) = byte.and_then(|k| bytes.get(k as usize)) {
                    *b = *s;
                }
            }
        }
        Ok(n)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.device.write_at(buf, offset)
    }
    fn drop_cache(&self) -> io::Result<bool> {
        lock(&self.spoiled).remove(&self.path);
        self.device.drop_cache()
    }
    fn sync_data(&self) -> io::Result<()> {
        self.device.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.device.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.device.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.device.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.device.try_lock_exclusive()
    }
    fn identity(&self) -> io::Result<Option<FileIdentity>> {
        self.device.identity()
    }
    fn linked(&self) -> io::Result<bool> {
        self.device.linked()
    }
}

impl Fs for Cached {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        Ok(Box::new(CachedFile {
            device: self.device.open(path, mode)?,
            path: path.with_extension("kvl"),
            spoiled: self.spoiled.clone(),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.device.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.device.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.device.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.device.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.device.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<Space> {
        self.device.space(path)
    }
    fn device(&self, path: &Path) -> io::Result<Option<u64>> {
        self.device.device(path)
    }
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.device.hard_link(from, to)
    }
}

/// The reader whose finder meets the spoiled page first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Site {
    /// The process's latest values (`reader.rs`).
    Latest,
    /// Its fact index (`index.rs`).
    Index,
    /// The loss watch (`loss/watch.rs`).
    Watch,
}

fn data_lost(l: Vec<LossReport>) -> Vec<LossReport> {
    l.into_iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .collect()
}

/// What the site's own finder reports, after a refresh.
fn reported(w: &Writer, site: Site) -> Vec<LossReport> {
    let r = || w.reader().unwrap();
    data_lost(match site {
        Site::Latest => r().losses().unwrap(),
        Site::Index => {
            r().with(|_, _| Ok(())).unwrap();
            r().losses().unwrap()
        }
        Site::Watch => w.losses(),
    })
}

/// A store whose watch and reader have not read all its listed segments, a segment one has not and the offset of a
/// batch of it that is new to the site.
fn unread(r: &Rig, fs: Arc<dyn Fs>, site: Site) -> (Arc<Writer>, SeriesId, FileDescription, u64) {
    let w = r
        .try_open_on(fs, Job::ListAlone, Default::default())
        .unwrap();
    let id = define(&w);
    let mut seen = 0;
    if site == Site::Latest {
        // Seeded before the segment seals, the latest values read on in its bytes and not from a series directory.
        assert!(data_lost(w.reader().unwrap().losses().unwrap()).is_empty());
        seen = w.log().as_ref().unwrap().stats().durable.sequence;
        emit(&w, id, -2);
        emit(&w, id, -1);
    }
    if site == Site::Index {
        // The latest values read the segments before the page is spoiled; the fact index is built after it.
        emit(&w, id, 0);
    }
    r.seal(&w, id, 1);
    r.until("listed", || r.listed(&w.store_id) >= r.segments().len());
    if site == Site::Index {
        assert!(data_lost(w.reader().unwrap().losses().unwrap()).is_empty());
    }
    // Not by its place in the first segment: on a slow machine that one seals before the emits above.
    let c = r.catalogue(&w.store_id);
    let segments = c.live().filter(|e| e.description.kind == kind::LOG_SEGMENT);
    let (d, at) = segments
        .flat_map(|e| {
            let d = &e.description;
            let batches = super::loss::batches(r, w.store_id, d).into_iter();
            batches.map(move |(at, first, _)| (first, d.clone(), at))
        })
        .filter(|(first, _, _)| *first > seen)
        .min_by_key(|(first, _, _)| *first)
        .map(|(_, d, at)| (d, at))
        .expect("a listed batch the site has not read");
    // Else its read could meet the spoiled page first, and the examination would drop it before the site's read.
    r.until("the deliverer caught up", || w.held(|_| ()).is_some());
    (w, id, d, at)
}

#[test]
fn a_withdrawn_segment_loss_leaves_losses_and_health_clean() {
    for site in [Site::Latest, Site::Index, Site::Watch] {
        let r = rig(&format!("withdrawn-{site:?}"));
        let spoiled = Spoiled::default();
        let fs = Arc::new(Cached {
            device: r.fs.clone(),
            spoiled: spoiled.clone(),
        });
        let (w, id, d, batch) = unread(&r, fs, site);
        lock(&spoiled).insert(segment_path(&r, &d), (batch, vec![0; 64]));
        let found = reported(&w, site);
        assert_eq!(found.len(), 1, "{site:?}: {found:#?}");
        assert_eq!(found[0].file_id, Some(d.file_id));
        let mut t = 2;
        r.until("withdrawn", || {
            // A round is run only for something new to read.
            emit(&w, id, t);
            t += 1;
            reported(&w, site).is_empty()
        });
        assert!(data_lost(w.losses()).is_empty(), "{site:?}");
        assert!(
            matches!(w.health(), Health::Ok),
            "{site:?}: {:?}",
            w.health()
        );
        assert!(quarantines(&r, &w.store_id, &d).is_empty());
        w.shutdown().unwrap();
    }
}
