//! `kvik verify` and both manifest parsers over what a real store records when its bucket loses objects (`spec.md` §8
//! Self-repair; `format.md` A.14).

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Fixture, block_on};
use kvik::env::Fs;
use kvik::{CompactionConfig, Encryption, Reading, Store, StoreConfig, Value};
use kvik_backup::fake::MemSink;
use kvik_backup::keys::Keys;
use kvik_files::catalogue::{Catalogue, Tier};
use kvik_files::desc::{FileDescription, kind};
use kvik_files::quarantine::{Quarantine, Reason};
use kvik_files::record::{Body, Record};
use kvik_log::manifest::{LossCause, read_manifest};

fn until(f: &Fixture, step: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        f.clock.advance(step);
        f.store.as_ref().unwrap().tick().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn records(f: &Fixture) -> Vec<Record> {
    let b = f.fs.read(&f.dir.join("MANIFEST")).unwrap();
    let image = kvik_files::image::read(&b, &f.store_id()).unwrap();
    image.records().cloned().collect()
}

/// The sealed segments a copy record names, in id order.
fn uploaded(f: &Fixture) -> Vec<FileDescription> {
    let c = Catalogue::replay(&records(f)).unwrap();
    c.live()
        .filter(|e| e.description.kind == kind::LOG_SEGMENT && e.verified.contains(&Tier::Deep))
        .map(|e| e.description.clone())
        .collect()
}

fn path(f: &Fixture, d: &FileDescription) -> PathBuf {
    f.dir
        .join(format!("log/{:08x}-{:016x}.kvl", d.generation, d.file_id))
}

fn judged_lost(f: &Fixture) -> usize {
    let all = records(f);
    all.iter()
        .filter_map(|r| Quarantine::from_body(&r.body))
        .filter(|q| q.as_ref().unwrap().reason == Reason::LostInBucket)
        .count()
}

fn causes(f: &Fixture) -> Vec<LossCause> {
    let all = records(f);
    all.iter()
        .filter_map(|r| match &r.body {
            Body::LostRange(l) => Some(l.cause),
            _ => None,
        })
        .collect()
}

fn compacted(f: &Fixture) -> bool {
    let c = Catalogue::replay(&records(f)).unwrap();
    c.live().any(|e| e.description.kind == kind::COMPACTED)
}

/// A shut store with two uploaded segments whose objects the check judged lost, and the second segment. Its file is
/// removed as well unless `local`.
fn after_a_bucket_loss(local: bool) -> (Fixture, FileDescription) {
    (0..50)
        .find_map(|_| try_bucket_loss(local))
        .expect("every attempt compacted the removed segment")
}

/// `None` when the chunk job compacted the removed segment first, whose positions are then not lost.
fn try_bucket_loss(local: bool) -> Option<(Fixture, FileDescription)> {
    let mut f = Fixture::new();
    f.shut();
    let mut config = StoreConfig::new(&f.dir, "Etc/UTC")
        .compaction(
            CompactionConfig::default()
                .enabled(true)
                .run_bytes(u64::MAX),
        )
        .env(f.env.clone());
    config.log.seal_interval = Duration::from_millis(20);
    config.log.release_after = None;
    f.store = Some(block_on(Store::open(config)).unwrap());
    let sink = Arc::new(MemSink::new());
    let key = Encryption::Key([7; 32]);
    block_on(f.store.as_ref().unwrap().attach_backup(sink.clone(), key)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    while uploaded(&f).len() < 2 {
        assert!(Instant::now() < deadline, "no two segments went up");
        f.clock.advance(Duration::from_secs(1));
        let r = Reading::new(f.ids[0], f.at(0), Value::F64(1.0));
        f.emit(&[r]);
        f.store.as_ref().unwrap().tick().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let check = |f: &Fixture| f.store.as_ref().unwrap().stats().backup.check;
    until(&f, Duration::from_secs(1), "no first pass", || {
        check(&f).last_pass_completed.is_some()
    });
    let of = uploaded(&f);
    let keys = Keys::new(f.store_id());
    for d in &of[..2] {
        sink.remove(&keys.file(d, 0));
    }
    if !local {
        f.fs.remove_file(&path(&f, &of[1])).unwrap();
    }
    f.clock.advance(Duration::from_secs(30 * 86_400));
    until(&f, Duration::from_secs(60), "not judged", || {
        judged_lost(&f) == 2 && (local || compacted(&f) || !causes(&f).is_empty())
    });
    if !local && causes(&f).is_empty() {
        return None;
    }
    until(&f, Duration::from_secs(60), "not uploaded again", || {
        sink.objects().contains_key(&keys.file(&of[0], 0))
            && uploaded(&f).iter().any(|d| d == &of[0])
    });
    f.shut();
    Some((f, of[1].clone()))
}

fn read_by_both_parsers(f: &Fixture) {
    let b = f.fs.read(&f.dir.join("MANIFEST")).unwrap();
    let log = read_manifest(&b, &f.store_id()).unwrap();
    let files = records(f);
    assert_eq!(log.records.len(), files.len());
    let lost: Vec<LossCause> = log.lost_ranges().map(|l| l.cause).collect();
    assert_eq!(lost, causes(f));
}

/// The rows that are not ok, but for a compaction output still in flight at shutdown (Q-7661).
fn not_ok(f: &Fixture) -> Vec<String> {
    let (out, _) = f.run_both("verify --no-lease --format csv", f.env.clone());
    assert!(out.contains("MANIFEST,manifest,ok,"), "{out}");
    out.lines()
        .skip(1)
        .filter(|r| !r.contains(",ok,") && !r.contains(",temp,warning,A.12,"))
        .map(String::from)
        .collect()
}

#[test]
fn a_store_that_uploaded_lost_objects_again_reads_back_and_verifies_clean() {
    let (f, _) = after_a_bucket_loss(true);
    assert_eq!(causes(&f), []);
    read_by_both_parsers(&f);
    assert_eq!(not_ok(&f), Vec::<String>::new());
}

#[test]
fn a_segment_lost_on_disk_and_in_the_bucket_verifies_clean_as_no_command_could_clear_its_row() {
    let (f, gone) = after_a_bucket_loss(false);
    assert_eq!(causes(&f), [LossCause::LostInBucket]);
    read_by_both_parsers(&f);
    assert_eq!(not_ok(&f), Vec::<String>::new());
    let name = |d: &FileDescription| {
        let p = path(&f, d);
        p.file_name().unwrap().to_str().unwrap().to_owned()
    };
    let (out, _) = f.run_both("verify --no-lease --format csv", f.env.clone());
    let row = out.lines().find(|r| r.contains(&name(&gone))).unwrap();
    assert!(row.contains("recorded as lost in the bucket"), "{row}");
    // A listed segment no loss covers is an error still, whatever the bucket holds.
    let other = uploaded(&f).into_iter().find(|d| d != &gone).unwrap();
    f.fs.remove_file(&path(&f, &other)).unwrap();
    let bad = not_ok(&f);
    assert!(
        bad.iter()
            .any(|r| r.contains(&name(&other)) && r.contains(",error,")),
        "{bad:?}"
    );
}
