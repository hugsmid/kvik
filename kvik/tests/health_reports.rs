//! What `Store::health` says of a stalled backup and of a damaged compacted file, through the public interface.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::durable::{World, gauge, num};
use common::settle::settle_retrying;
use common::{at, block_on};
use kvik::env::{Fs, OpenMode};
use kvik::{BackupConfig, CompactionConfig, Encryption, Health, Reason, Store, View};
use kvik_backup::fake::MemSink;

const STALL: Duration = Duration::from_secs(600);

fn reasons(s: &Store) -> Vec<Reason> {
    match s.health() {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
        _ => Vec::new(),
    }
}

fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(t) = f() {
            return t;
        }
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Emits `facts` and waits until the segment that holds them is sealed.
fn seal(w: &World, s: &Store, id: kvik::SeriesId, facts: std::ops::Range<i64>) {
    let sealed = s.stats().log.sealed_segments;
    for i in facts {
        block_on(s.emit(&[num(id, i, i as f64)])).unwrap();
    }
    until("no segment was sealed", || {
        w.clock.advance(Duration::from_secs(1));
        s.tick().unwrap();
        (s.stats().log.sealed_segments > sealed).then_some(())
    });
}

fn open(w: &World) -> Store {
    let mut c = w
        .config()
        .compaction(CompactionConfig::default().enabled(true))
        .backup(BackupConfig::default().stall_after(STALL));
    c.log.seal_interval = Duration::from_millis(50);
    block_on(Store::open(c)).unwrap()
}

#[test]
fn a_stalled_backup_is_a_reason_with_the_files_that_wait() {
    let w = World::new("health-stalled");
    let s = open(&w);
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    let sink = Arc::new(MemSink::new());
    block_on(s.attach_backup(sink.clone(), Encryption::Key([7; 32]))).unwrap();
    seal(&w, &s, id, 0..5);
    until("the first files were never copied", || {
        let b = s.stats().backup;
        (b.backed_up_through.is_some() && b.queued_files == 0).then_some(())
    });
    assert!(reasons(&s).is_empty());
    sink.kill_at(Some(sink.ops()));
    seal(&w, &s, id, 5..10);
    seal(&w, &s, id, 10..15);
    let queued = until("the stall was never reported", || {
        w.clock.advance(Duration::from_secs(60));
        s.tick().unwrap();
        reasons(&s).into_iter().find_map(|r| {
            assert!(!matches!(r, Reason::BackupStalled { .. }) || r.needs_attention());
            match r {
                Reason::BackupStalled { queued_files, .. } => {
                    let counted = s.stats().backup.queued_files;
                    (queued_files > 0 && queued_files == counted).then_some(queued_files)
                }
                _ => None,
            }
        })
    });
    assert!(queued > 0);
    sink.kill_at(None);
    until("the stall never ended", || {
        w.clock.advance(Duration::from_secs(1));
        (reasons(&s).is_empty() && s.stats().backup.queued_files == 0).then_some(())
    });
    block_on(s.shutdown()).unwrap();
}

/// The compacted files under `data/`, by `file_id`.
fn compacted(fs: &dyn Fs, dir: &Path) -> Vec<(u64, PathBuf)> {
    let data = dir.join("data");
    let entries = fs.read_dir(&data).unwrap_or_default();
    let mut v: Vec<(u64, PathBuf)> = entries
        .iter()
        .filter_map(|e| {
            let name = Path::new(&e.name).file_stem()?.to_str()?;
            let id = u64::from_str_radix(name.rsplit('-').next()?, 16).ok()?;
            Some((id, data.join(&e.name)))
        })
        .collect();
    v.sort();
    v
}

#[test]
fn a_damaged_compacted_file_is_a_reason_that_names_it() {
    let w = World::new("health-compacted");
    let s = open(&w);
    let id = block_on(s.define_series(gauge("site/a/power"))).unwrap();
    seal(&w, &s, id, 0..200);
    settle_retrying(|| s.settle());
    let fs: &dyn Fs = &*w.fs;
    let files = until("no compacted file", || {
        Some(compacted(fs, Path::new(&w.dir))).filter(|v| !v.is_empty())
    });
    assert!(reasons(&s).is_empty());
    for (_, path) in &files {
        let f = fs.open(path, OpenMode::ReadWrite).unwrap();
        let mut b = [0u8; 1];
        f.read_at(&mut b, 200).unwrap();
        f.write_at(&[b[0] ^ 1], 200).unwrap();
    }
    let named = until("no read found the damage", || {
        let _ = s
            .reader()
            .facts(id, at(0)..at(500), View::History)
            .map(|f| f.count());
        reasons(&s).into_iter().find_map(|r| {
            let attention = r.needs_attention();
            match r {
                Reason::CompactedFileDamaged { file_id, .. } => Some((file_id, attention)),
                _ => None,
            }
        })
    });
    assert!(named.1);
    assert!(files.iter().any(|(f, _)| *f == named.0), "{named:?}");
    block_on(s.shutdown()).unwrap();
}
