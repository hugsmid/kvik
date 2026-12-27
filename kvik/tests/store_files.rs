//! What a store opens, creates and refuses on the operating system's file system (`docs/format.md` A.13).
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::durable::{gauge, history, num};
use common::{at, block_on};
use kvik::env::Env;
use kvik::{Fact, OpenError, QueryError, Reader, ReaderConfig, SeriesId, Store, StoreConfig, View};
use kvik_log::mark::{MarkSlot, SlotRead, encode_mark_file, read_slots};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("store-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn store(&self) -> PathBuf {
        self.0.join("store")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(dir: &Path) -> StoreConfig {
    StoreConfig::new(dir, "Etc/UTC").create_if_missing(true)
}

/// [`Store::open`] on a thread of its own, so a wait fails the test.
fn open(c: StoreConfig) -> Result<Store, OpenError> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(block_on(Store::open(c))));
    rx.recv_timeout(Duration::from_secs(60))
        .expect("the open waits")
}

fn shut(s: Store) {
    block_on(s.shutdown()).unwrap();
}

fn emit(s: &Store, secs: i64) -> SeriesId {
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    block_on(s.emit(&[num(id, secs, 1.5)])).unwrap();
    id
}

/// A store holding one reading, shut.
fn filled(dir: &Path) -> SeriesId {
    let s = open(config(dir)).unwrap();
    let id = emit(&s, 1);
    shut(s);
    id
}

fn facts(dir: &Path, id: SeriesId) -> Vec<Fact> {
    history(&Reader::open(ReaderConfig::new(dir)).unwrap(), id)
}

#[track_caller]
fn refused_as_irregular<T>(name: &str, r: Result<T, OpenError>) {
    let e = r.err().expect("the open is refused").to_string();
    assert!(e.ends_with(&format!(": {name}: not a regular file")), "{e}");
}

#[test]
fn opening_a_store_whose_mark_is_a_link_is_refused_and_the_target_is_unchanged() {
    let d = Dir::new("mark-link");
    shut(open(config(&d.store())).unwrap());
    let log = d.store().join("log");
    for e in std::fs::read_dir(&log).unwrap() {
        std::fs::remove_file(e.unwrap().path()).unwrap();
    }
    let target = d.0.join("target");
    std::fs::write(&target, vec![b'V'; 10_000]).unwrap();
    symlink(&target, log.join("MARK")).unwrap();
    refused_as_irregular("MARK", open(config(&d.store())));
    assert_eq!(std::fs::read(&target).unwrap(), vec![b'V'; 10_000]);
}

#[test]
fn opening_a_store_whose_descriptor_is_a_pipe_returns_an_error() {
    let d = Dir::new("pipe");
    shut(open(config(&d.store())).unwrap());
    let descriptor = d.store().join("STORE");
    std::fs::remove_file(&descriptor).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&descriptor)
        .status();
    assert!(made.unwrap().success());
    refused_as_irregular("STORE", open(config(&d.store())));
}

#[test]
fn a_store_directory_that_is_a_link_opens_writes_and_reopens() {
    let d = Dir::new("dir-link");
    std::fs::create_dir(d.0.join("elsewhere")).unwrap();
    symlink(d.0.join("elsewhere"), d.store()).unwrap();
    let id = filled(&d.store());
    let s = open(config(&d.store())).unwrap();
    emit(&s, 2);
    shut(s);
    assert_eq!(facts(&d.store(), id).len(), 2);
}

#[test]
fn a_store_whose_sealed_segment_is_a_link_is_refused_by_the_links_name() {
    let d = Dir::new("segment-link");
    let mut c = config(&d.store());
    c.log.seal_interval = Duration::from_millis(20);
    let s = open(c).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut n = 0;
    let sealed = loop {
        assert!(Instant::now() < deadline, "no segment was sealed");
        n += 1;
        emit(&s, n);
        std::thread::sleep(Duration::from_millis(10));
        let mut log = std::fs::read_dir(d.store().join("log")).unwrap();
        let first = log.find_map(|e| {
            let p = e.unwrap().path();
            p.extension().is_some_and(|x| x == "kvl").then_some(p)
        });
        if let Some(p) = first {
            break p;
        }
    };
    shut(s);
    let _ = std::fs::remove_dir_all(d.store().join("derived"));
    let elsewhere = d.0.join("elsewhere");
    std::fs::rename(&sealed, &elsewhere).unwrap();
    symlink(&elsewhere, &sealed).unwrap();
    let name = sealed.file_name().unwrap().to_str().unwrap();
    refused_as_irregular(name, open(config(&d.store())));
}

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

/// The mode of `dir` and of everything under it, by path.
fn modes(dir: &Path) -> BTreeMap<PathBuf, u32> {
    let mut out = BTreeMap::from([(dir.to_path_buf(), mode(dir))]);
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(modes(&p));
        } else {
            // A file the writer renames or removes meanwhile is not there to judge.
            if let Ok(m) = std::fs::symlink_metadata(&p) {
                out.insert(p, m.permissions().mode() & 0o777);
            }
        }
    }
    out
}

/// The modes of a store made in `env`, with a sealed segment, a reader's lease and the query slots.
fn modes_of_a_new_store(dir: &Path, env: Env) -> BTreeMap<PathBuf, u32> {
    let mut c = config(dir).env(env.clone());
    c.log.seal_interval = Duration::from_millis(20);
    let s = open(c).unwrap();
    let sealed = |d: &Path| {
        std::fs::read_dir(d.join("log"))
            .unwrap()
            .any(|e| e.unwrap().path().extension().is_some_and(|x| x == "kvl"))
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut secs = 0;
    while !sealed(dir) {
        assert!(Instant::now() < deadline, "no segment was sealed");
        secs += 1;
        emit(&s, secs);
        std::thread::sleep(Duration::from_millis(10));
    }
    let r = Reader::open(ReaderConfig::new(dir).env(env)).unwrap();
    let open = modes(dir);
    drop(r);
    shut(s);
    // While the store runs a file can be seen before its mode is set, or be renamed: only what a close takes away is
    // judged as it was then.
    let mut out = modes(dir);
    let gone = |p: &Path| p.extension().is_some_and(|x| x == "lease" || x == "slot");
    out.extend(open.into_iter().filter(|(p, _)| gone(p)));
    for ext in ["kvl", "lease", "slot"] {
        let mut names = out.keys().filter_map(|p| p.extension());
        assert!(names.any(|x| x == ext), "no .{ext} file");
    }
    out
}

#[track_caller]
fn all_are(got: &BTreeMap<PathBuf, u32>, dir: u32, file: u32) {
    for (p, m) in got {
        let want = if p.is_dir() { dir } else { file };
        assert_eq!(*m, want, "{} is {m:o}", p.display());
    }
}

#[test]
fn every_file_and_directory_of_a_new_store_is_private() {
    let d = Dir::new("private");
    all_are(
        &modes_of_a_new_store(&d.store(), Env::system()),
        0o700,
        0o600,
    );
}

#[test]
fn a_store_opened_with_shared_files_is_readable_as_the_umask_allows() {
    let d = Dir::new("shared");
    let (dir, file) = (d.0.join("control"), d.0.join("control-file"));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(&file, b"").unwrap();
    let got = modes_of_a_new_store(&d.store(), Env::system().shared_files());
    all_are(&got, mode(&dir), mode(&file));
}

fn set_mode(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

/// A store made before new files were private, by the modes of its files (Q-13157).
#[test]
fn new_files_of_an_existing_store_follow_the_mode_of_its_descriptor() {
    for (dir, file) in [(0o755, 0o644), (0o770, 0o660), (0o700, 0o600)] {
        let d = Dir::new(&format!("follows-{file:o}"));
        filled(&d.store());
        for p in modes(&d.store()).into_keys() {
            set_mode(&p, if p.is_dir() { dir } else { file });
        }
        for made in ["derived", "tree"] {
            let _ = std::fs::remove_dir_all(d.store().join(made));
        }
        all_are(&modes_of_a_new_store(&d.store(), Env::system()), dir, file);
    }
}

#[test]
fn shared_files_set_on_a_private_store_reach_the_files_made_from_then_on() {
    let d = Dir::new("shared-later");
    let control = d.0.join("control-file");
    std::fs::write(&control, b"").unwrap();
    filled(&d.store());
    // A seal renames a segment's file, which keeps its mode.
    let old: Vec<_> = modes(&d.store())
        .into_keys()
        .flat_map(|p| [p.with_extension("kvl"), p])
        .collect();
    let now = modes_of_a_new_store(&d.store(), Env::system().shared_files());
    let new: Vec<_> = now
        .iter()
        .filter(|(p, _)| p.is_file() && !old.contains(p))
        .collect();
    assert!(!new.is_empty());
    assert!(new.iter().all(|(_, m)| **m == mode(&control)), "{new:?}");
    assert_eq!(mode(&d.store().join("STORE")), 0o600);
}

#[test]
fn a_store_with_wider_modes_opens_unchanged_and_keeps_them() {
    let d = Dir::new("wider");
    let id = filled(&d.store());
    let before = facts(&d.store(), id);
    for p in modes(&d.store()).into_keys() {
        let m = if p.is_dir() { 0o755 } else { 0o644 };
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(m)).unwrap();
    }
    let widened = modes(&d.store());
    let kept = |now: BTreeMap<PathBuf, u32>| {
        for (p, m) in now {
            assert!(widened.get(&p).is_none_or(|w| *w == m), "{}", p.display());
        }
    };
    let s = open(config(&d.store())).unwrap();
    assert_eq!(facts(&d.store(), id), before);
    emit(&s, 2);
    kept(modes(&d.store()));
    shut(s);
    shut(open(config(&d.store())).unwrap());
    let after = facts(&d.store(), id);
    assert_eq!((&after[..1], after.len()), (&before[..], 2));
    assert_eq!(mode(&d.store().join("STORE")), 0o644);
    assert_eq!(mode(&d.store()), 0o755);
}

/// Every file of a shut store by its path in it, the lock and the slots left out.
fn kinds_of_files(store: &Path) -> Vec<PathBuf> {
    let files = modes(store).into_keys().filter(|p| p.is_file());
    files
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0))
        .map(|p| p.strip_prefix(store).unwrap().to_path_buf())
        .collect()
}

fn copied(store: &Path, copy: &Path) {
    for f in modes(store).into_keys() {
        let to = copy.join(f.strip_prefix(store).unwrap());
        if f.is_dir() {
            std::fs::create_dir_all(to).unwrap();
        } else {
            std::fs::copy(&f, to).unwrap();
        }
    }
}

#[test]
fn a_sparse_descriptor_mark_or_manifest_is_an_error_not_an_abort() {
    let d = Dir::new("sparse");
    let s = open(config(&d.store())).unwrap();
    let id = emit(&s, 1);
    // Derived files are written behind the start, and a stop does not wait for the first.
    let end = Instant::now() + Duration::from_secs(60);
    while !kinds_of_files(&d.store())
        .iter()
        .any(|f| f.starts_with("derived"))
    {
        assert!(Instant::now() < end, "no derived file");
        std::thread::sleep(Duration::from_millis(5));
    }
    shut(s);
    let kept = d.0.join("kept");
    std::fs::rename(d.store(), &kept).unwrap();
    let files = kinds_of_files(&kept);
    for name in ["STORE", "MANIFEST", "log", "registry", "derived"] {
        assert!(files.iter().any(|f| f.starts_with(name)), "no {name}");
    }
    for name in files {
        let copy = d.store();
        copied(&kept, &copy);
        let long = std::fs::OpenOptions::new()
            .write(true)
            .open(copy.join(&name))
            .unwrap();
        long.set_len(8 << 40).unwrap();
        let read = Reader::open(ReaderConfig::new(&copy)).map(drop);
        let opened = open(config(&copy)).map(|s| {
            let got = history(&s.reader(), id);
            shut(s);
            got
        });
        let shown = format!("{}: {read:?}, {opened:?}", name.display());
        // The mark's slots, and what the log gives a derived file again, do not need the length.
        let refused = name.starts_with("STORE")
            || name.starts_with("MANIFEST")
            || name.extension().is_some_and(|x| x == "open" || x == "kvl");
        assert_eq!(opened.is_err(), refused, "{shown}");
        assert!(opened.is_err() || opened.unwrap().len() == 1, "{shown}");
        std::fs::remove_dir_all(&copy).unwrap();
    }
}

/// Q-13159: a gap of ids with its two neighbours present is a gap; a mark whose segment is not there is an error to
/// readers.
#[test]
fn a_store_with_a_far_gap_opens_and_reads_and_a_far_mark_with_no_segment_is_an_error_until_a_start()
{
    let d = Dir::new("far-mark");
    let dir = d.store();
    let id = filled(&dir);
    assert_eq!(facts(&dir, id).len(), 1);
    let path = dir.join("log/MARK");
    let mark = std::fs::read(&path).unwrap();
    let store_id = mark[16..32].try_into().unwrap();
    let far = 1 << 17;
    let slots = read_slots(&mark, &store_id).map(|s| match s {
        SlotRead::Valid(m) => Some(MarkSlot { file_id: far, ..m }),
        _ => None,
    });
    let generation = slots.iter().flatten().next().unwrap().generation;
    std::fs::write(&path, encode_mark_file(slots)).unwrap();
    let r = Reader::open(ReaderConfig::new(&dir)).unwrap();
    for _ in 0..2 {
        match r.facts(id, at(0)..at(9), View::History).map(drop) {
            Err(QueryError::NotAvailable { reason }) => {
                assert_eq!(reason, format!("segment {far} is missing"));
            }
            got => panic!("{got:?}"),
        }
    }
    drop(r);
    // A start moves the mark to a segment that is there (Q-13592).
    let kept = d.0.join("kept");
    copied(&dir, &kept);
    let s = open(config(&dir)).unwrap();
    assert_eq!(facts(&dir, id).len(), 1);
    assert_eq!(history(&s.reader(), id).len(), 1);
    shut(s);
    shut(open(config(&dir)).unwrap());
    assert_eq!(facts(&dir, id).len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::rename(&kept, &dir).unwrap();

    std::fs::write(&path, mark).unwrap();
    let ahead = dir.join(format!("log/{generation:08x}-{far:016x}.open"));
    std::fs::write(ahead, b"").unwrap();
    let above = format!("{generation:08x}-{far:016x}");
    let sealed_above = || {
        let names = std::fs::read_dir(dir.join("log")).unwrap();
        names
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .any(|n| n > above && n.ends_with(".kvl"))
    };
    let mut c = config(&dir);
    c.log.seal_interval = Duration::from_millis(20);
    let s = open(c).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut n = 1;
    while !sealed_above() {
        assert!(Instant::now() < deadline, "no segment above the gap");
        n += 1;
        emit(&s, n);
        std::thread::sleep(Duration::from_millis(10));
    }
    let all = |r: &Reader| history(r, id).len() as i64;
    assert_eq!(all(&s.reader()), n);
    shut(s);
    assert_eq!(all(&Reader::open(ReaderConfig::new(&dir)).unwrap()), n);
    shut(open(config(&dir)).unwrap());
}
