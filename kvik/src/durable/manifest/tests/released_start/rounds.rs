//! A store reader's round over a released prefix (reader cuts 3.5, RC-17), each against the executor.

use std::path::Path;
use std::sync::Mutex;

use kvik_log::fs::{DirEntry, FaultOp, Fs, FsFile, MemFs};

use super::executor::{appender, compacted, everything, later, present, releaser, step};
use super::*;
use crate::durable::reader::DurableReader;
use crate::durable::release_executor::Did;
use crate::error::QueryError;
use kvik_files::release::Held;

/// Unlinks each victim in turn, once the log directory's listing that first names it has returned: the unlink
/// falls between a pass's listing and its open.
struct UnlinksAfterListing {
    fs: MemFs,
    log: PathBuf,
    victims: Mutex<Vec<PathBuf>>,
    /// Run before the second victim is unlinked.
    before_second: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

impl std::fmt::Debug for UnlinksAfterListing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnlinksAfterListing")
            .field("log", &self.log)
            .finish_non_exhaustive()
    }
}

impl Fs for UnlinksAfterListing {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        self.fs.open(path, mode)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.fs.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        let out = self.fs.read_dir(path)?;
        if path == self.log {
            let mut v = self.victims.lock().unwrap();
            if let Some(next) = v.first()
                && out.iter().any(|e| next.ends_with(&e.name))
            {
                if v.len() == 1
                    && let Some(mut f) = self.before_second.lock().unwrap().take()
                {
                    f();
                }
                self.fs.remove_file(next)?;
                v.remove(0);
            }
        }
        Ok(out)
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
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        self.fs.space(path)
    }
}

fn segment_path(r: &Rig, d: &FileDescription) -> PathBuf {
    let name = SegmentName {
        generation: d.generation,
        file_id: d.file_id,
        sealed: true,
    };
    r.dir.join(LOG_DIR).join(name.to_string())
}

/// Series directory files under the store, by id, newest last.
fn series_dirs(r: &Rig) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut dirs = vec![r.dir.clone()];
    while let Some(d) = dirs.pop() {
        for e in r.fs.read_dir(&d).unwrap() {
            if e.is_dir {
                dirs.push(d.join(&e.name));
            } else if e.name.ends_with(".sdir") {
                out.push(d.join(&e.name));
            }
        }
    }
    out.sort();
    out
}

pub(super) fn drop_series_dirs(r: &Rig) {
    for p in series_dirs(r) {
        r.fs.remove_file(&p).unwrap();
    }
}

fn write_junk_lease(r: &Rig) -> PathBuf {
    let p = r
        .dir
        .join(kvik_log::store::LEASES_DIR)
        .join(kvik_log::lease::lease_name(&[0x17; 16]));
    let f = r.fs.open(&p, OpenMode::CreateNew).unwrap();
    f.write_at(b"not a lease", 0).unwrap();
    f.sync_all().unwrap();
    p
}

/// Steps the executor until it rests, with nothing held back.
fn release_all(r: &Rig) -> Vec<Did> {
    let (mut a, mut rel, at) = (appender(r), releaser(), later(r));
    let mut out = Vec::new();
    for _ in 0..10_000 {
        match step(&mut rel, &mut a, r, &at, &BTreeSet::new()).unwrap() {
            Did::Read => {}
            d @ (Did::Nothing | Did::Held(_)) => {
                out.push(d);
                return out;
            }
            d => out.push(d),
        }
    }
    panic!("no end: {out:?}")
}

/// Records the lowest compacted segment alone as released, with the unlink held by an unreadable lease.
fn record_lowest(r: &Rig) -> PathBuf {
    let lease = write_junk_lease(r);
    let mut a = appender(r);
    let mut c = a.catalogue().files();
    let lowest = c.find(|f| f.description.kind == kind::LOG_SEGMENT);
    let body = Residence {
        segments: vec![lowest.unwrap().description.clone()],
        residence: RELEASED_NO_COPY,
    }
    .to_body();
    drop(c);
    a.append(body, 20).unwrap();
    drop(a);
    assert_eq!(release_all(r), [Did::Held(Held::Order)]);
    lease
}

fn reader_on(r: &Rig, fs: Arc<dyn Fs>) -> Result<DurableReader, String> {
    let mut env = r.config.env.clone();
    env.fs = fs;
    let hour = Duration::from_secs(3_600);
    DurableReader::open(&r.dir, &env, hour, hour).map_err(|e| format!("{e:?}"))
}

fn hooked(r: &Rig, victims: Vec<PathBuf>) -> Arc<UnlinksAfterListing> {
    Arc::new(UnlinksAfterListing {
        fs: r.fs.clone(),
        log: r.dir.join(LOG_DIR),
        victims: Mutex::new(victims),
        before_second: Mutex::new(None),
    })
}

#[test]
fn an_unseeded_first_pass_after_a_release_knows_every_series_and_starts_after_the_prefix() {
    let (r, id, descs, before) = compacted("rc17-unseeded");
    release_all(&r);
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    drop_series_dirs(&r);
    let reader = reader_on(&r, Arc::new(r.fs.clone())).unwrap();
    reader.refresh().unwrap();
    assert!(!reader.seeded());
    reader.find_losses().unwrap();
    assert_eq!(everything(&r, id), before);
}

#[test]
fn a_directory_seed_below_the_released_prefix_falls_back_to_the_compacted_files_entries() {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("rc17-dir-below", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let mut early = Vec::new();
    for k in 0..3 {
        emit(&w, id, 10 * k as i64, &format!("SEG-{k}"));
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k as i64 + 1, &format!("NEXT-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
        if k == 0 {
            until("a series directory", || {
                r.clock.advance(Duration::from_millis(100));
                !series_dirs(&r).is_empty()
            });
            early = series_dirs(&r)
                .into_iter()
                .map(|p| {
                    let b = read_all(&r.fs, &p);
                    (p, b)
                })
                .collect();
        }
    }
    let descs: Vec<_> = sealed_names(&r)
        .iter()
        .map(|n| describe(&r, w.store_id, n))
        .collect();
    compact_and_release(&r, &w, 2, false);
    w.shutdown().unwrap();
    drop(w);
    let before = everything(&r, id);
    release_all(&r);
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    // Only the directory written after the first seal: its `through` lies inside the released prefix.
    drop_series_dirs(&r);
    for (p, b) in &early {
        let f = r.fs.open(p, OpenMode::CreateNew).unwrap();
        f.write_at(b, 0).unwrap();
        f.sync_all().unwrap();
    }
    let reader = reader_on(&r, Arc::new(r.fs.clone())).unwrap();
    reader.refresh().unwrap();
    assert!(!reader.seeded(), "{early:?} {:?}", reader.seeded_through());
    reader.find_losses().unwrap();
    assert_eq!(everything(&r, id), before);
}

fn read_all(fs: &MemFs, p: &Path) -> Vec<u8> {
    let f = fs.open(p, OpenMode::Read).unwrap();
    let mut b = vec![0; f.len().unwrap() as usize];
    f.read_at(&mut b, 0).unwrap();
    b
}

#[test]
fn a_segment_released_during_a_first_pass_seeds_again_and_reads_what_a_fresh_reader_reads() {
    let (r, id, descs, before) = compacted("rc17-during-pass");
    drop_series_dirs(&r);
    let lease = record_lowest(&r);
    r.fs.remove_file(&lease).unwrap();
    let fs = hooked(&r, vec![segment_path(&r, &descs[0])]);
    let reader = reader_on(&r, fs.clone()).unwrap();
    reader.refresh().unwrap();
    assert!(
        fs.victims.lock().unwrap().is_empty(),
        "the hook never fired"
    );
    assert!(!present(&r, &descs[0]));
    reader.find_losses().unwrap();
    assert_eq!(everything(&r, id), before);
}

#[test]
fn a_second_release_in_one_round_is_cut_expired() {
    let (r, _, descs, _) = compacted("rc17-twice");
    drop_series_dirs(&r);
    record_lowest(&r);
    let fs = hooked(
        &r,
        vec![segment_path(&r, &descs[0]), segment_path(&r, &descs[1])],
    );
    // The reseeded pass's listing: the executor finds the lowest gone and records the next.
    let r2 = Rig {
        fs: r.fs.clone(),
        clock: r.clock.clone(),
        dir: r.dir.clone(),
        config: r.config.clone(),
    };
    *fs.before_second.lock().unwrap() = Some(Box::new(move || {
        let did = release_all(&r2);
        assert!(did.iter().any(|d| matches!(d, Did::Recorded(_))), "{did:?}");
    }));
    let got = reader_on(&r, fs.clone())
        .and_then(|rd| rd.refresh().map(|_| ()).map_err(|e| format!("{e:?}")));
    assert!(
        fs.victims.lock().unwrap().is_empty(),
        "the hook never fired"
    );
    assert_eq!(got, Err(format!("{:?}", QueryError::CutExpired)));
}

fn second_release_round(name: &str) -> (Rig, Arc<UnlinksAfterListing>, DurableReader) {
    let (r, _, descs, _) = compacted(name);
    drop_series_dirs(&r);
    record_lowest(&r);
    let fs = hooked(
        &r,
        vec![segment_path(&r, &descs[0]), segment_path(&r, &descs[1])],
    );
    let r2 = Rig {
        fs: r.fs.clone(),
        clock: r.clock.clone(),
        dir: r.dir.clone(),
        config: r.config.clone(),
    };
    *fs.before_second.lock().unwrap() = Some(Box::new(move || {
        release_all(&r2);
    }));
    let reader = reader_on(&r, fs.clone()).unwrap();
    (r, fs, reader)
}

#[test]
fn the_cut_expired_after_a_second_release_is_not_retried_as_a_first_round() {
    let (_r, _fs, reader) = second_release_round("rc17-twice-final");
    assert!(reader.refresh().is_err());
    // RC-17 reseeds once; RC-11's settle loop must not add a third seed over it.
    assert_eq!(reader.seeds.load(std::sync::atomic::Ordering::Relaxed), 2);
}

#[test]
fn a_round_ended_by_the_second_release_latches_nothing() {
    let (_r, _fs, reader) = second_release_round("rc17-twice-unlatched");
    assert!(reader.refresh().is_err());
    assert_eq!(reader.latest_debug(), "None");
}

#[test]
fn an_unsettled_read_in_the_reseed_is_still_retried_by_the_first_round() {
    let (r, id, descs, before) = compacted("rc17-reseed-unsettled");
    drop_series_dirs(&r);
    let lease = record_lowest(&r);
    r.fs.remove_file(&lease).unwrap();
    let fs = hooked(&r, vec![segment_path(&r, &descs[0])]);
    let mem = r.fs.clone();
    *fs.before_second.lock().unwrap() = Some(Box::new(move || {
        mem.fail_nth(FaultOp::ReadDir, "registry", 0, std::io::ErrorKind::Other);
    }));
    let reader = reader_on(&r, fs.clone()).unwrap();
    reader.refresh().unwrap();
    assert!(reader.seeds.load(std::sync::atomic::Ordering::Relaxed) >= 3);
    assert_eq!(everything(&r, id), before);
}
