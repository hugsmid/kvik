use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_backup::fake::{MemSink, block_on};
use kvik_chunk::file::{CompactedFile, Identity};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::store::read_descriptor;

use super::*;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::{at, facts};
use crate::series::{IntervalLength, Kind, SeriesSpec, ValueType};
use crate::types::SeriesId;
use crate::{CompactionConfig, TimeRange};

/// An interval series of one-second intervals: its compacted reach is a second, where an unknown series' is a point.
fn interval(name: &str) -> SeriesSpec {
    let length = IntervalLength::Fixed {
        d: Duration::from_secs(1),
        phase: Duration::ZERO,
    };
    let kind = Kind::Interval {
        value: ValueType::F64,
        length,
    };
    SeriesSpec::new(name, kind, "Wh")
}

/// A source of one series `a`, uploaded and restored into `DST`: `a` and the restored generation.
fn restored(r: &Rig) -> (SeriesId, u32, Arc<MemSink>) {
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(interval("site/a/energy"))).unwrap();
    for i in 0..4 {
        emit(&s, a, i, i as f64);
    }
    r.seal(&s, SRC);
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink.clone()).unwrap();
    let dst = r.open(DST).unwrap();
    let g = dst.stats().restore.report.unwrap().generation;
    shut(dst);
    (a, g, sink)
}

/// How far past its greatest `t` the reach each compacted file of generation `g` in `dir` records for `series`.
fn compacted_in(fs: &MemFs, dir: &str, g: u32, series: u32) -> Vec<i64> {
    let dir = Path::new(dir);
    let store_id = read_descriptor(fs, dir).unwrap().store_id;
    let prefix = format!("{g:08x}-");
    fs.paths()
        .into_iter()
        .filter(|p| p.starts_with(dir.join("data")))
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?.to_owned();
            let id = name.strip_prefix(&prefix)?.strip_suffix(".kvc")?;
            let file_id = u64::from_str_radix(id, 16).ok()?;
            let bytes = kvik_log::fs::read_whole(
                &*fs.open(&p, OpenMode::Read).ok()?,
                kvik_log::fs::NO_LIMIT,
            )
            .ok()?;
            let identity = Identity {
                store_id,
                generation: g,
                file_id,
            };
            let f = CompactedFile::open(bytes.as_slice(), &identity, None).ok()?;
            f.index()
                .ok()?
                .iter()
                .find(|e| e.series_id == series)
                .map(|e| e.reach - e.max_t)
        })
        .collect()
}

fn until(what: &str, r: &Rig, s: &Store, mut done: impl FnMut() -> bool) {
    // A wall deadline, not a step count: the compaction thread may lag under load.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        if done() {
            return;
        }
        r.clock.advance(Duration::from_secs(30));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("{what}");
}

/// Q-9070: a run in a restored generation takes the definition of a series defined in an earlier generation.
#[test]
fn compaction_in_a_restored_generation_keeps_the_reach_of_a_series_defined_before_the_restore() {
    let r = Rig::new();
    let (a, g, _) = restored(&r);
    let config = r
        .config(DST)
        .compaction(CompactionConfig::default().enabled(true));
    let dst = block_on(Store::open(config)).unwrap();
    // The restored facts in a run of their own, so the next run starts above the definition.
    until("the restored facts not compacted", &r, &dst, || {
        dst.stats().maintenance.rows_compacted >= 4
    });
    for i in 0..4 {
        emit(&dst, a, 100 + i, i as f64);
    }
    r.seal(&dst, DST);
    until(
        "no compacted file of the restored generation",
        &r,
        &dst,
        || compacted_in(&r.fs, DST, g, a.0).len() >= 2,
    );
    shut(dst);
    let files = compacted_in(&r.fs, DST, g, a.0);
    assert!(files.len() >= 2, "{files:?}");
    assert!(
        files.iter().all(|&reach| reach == 1_000_000_000),
        "{files:?}"
    );
}

/// Releases a segment of the store in `dir`, attached to `sink` when given (3.3), and reads `a` back.
fn released(r: &Rig, dir: &str, a: SeriesId, sink: Option<Arc<MemSink>>) -> Vec<Fact> {
    released_after(r, dir, a, sink, |_| ())
}

/// `released`, with `then` run on the open store once a segment is released.
fn released_after(
    r: &Rig,
    dir: &str,
    a: SeriesId,
    sink: Option<Arc<MemSink>>,
    then: impl FnOnce(&Store),
) -> Vec<Fact> {
    let mut config = r
        .config(dir)
        .compaction(CompactionConfig::default().enabled(true));
    config.log.release_after = Some(Duration::from_secs(60));
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = block_on(Store::open(config));
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let s = s.unwrap();
    if let Some(sink) = sink {
        block_on(s.attach_backup(sink, crate::Encryption::Key([7; 32]))).unwrap();
    }
    for round in 0..2 {
        for i in 0..4 {
            emit(&s, a, 100 * (round + 1) + i, i as f64);
        }
        r.seal(&s, dir);
    }
    until("no segment released", r, &s, || {
        s.stats().maintenance.released_segments > 0
    });
    then(&s);
    let facts = s
        .reader()
        .facts(a, Timestamp(0)..Timestamp(i64::MAX / 2), View::History)
        .and_then(|f| f.collect::<Result<Vec<_>, _>>());
    shut(s);
    facts.unwrap()
}

/// Q-9071: a live read in a restored store serves every fact after the store, attached to its bucket, releases a
/// segment of its own generation under the backup rule.
#[test]
fn a_restored_store_reads_every_fact_after_releasing_a_segment_of_its_generation() {
    let r = Rig::new();
    let (a, _, sink) = restored(&r);
    assert_eq!(released(&r, DST, a, Some(sink)).len(), 12);
}

/// `q`'s live time and greatest `t`, by the store's own reader and by one opened now.
fn latest_of(r: &Rig, dir: &str, s: &Store, q: SeriesId) -> [(i64, Option<Timestamp>); 2] {
    let new = crate::Reader::open(crate::ReaderConfig::new(dir).env(r.env())).unwrap();
    [&s.reader(), &new].map(|x| {
        let crate::Live::Value(v) = x.live(q).unwrap() else {
            panic!("no live value");
        };
        let info = x.series(crate::SeriesKey::Id(q)).unwrap();
        (v.fact.t.0, info.latest_t)
    })
}

/// A series whose one fact lies in a released segment: with the store's series directories and, `voided`, without.
#[test]
fn a_restored_store_that_released_its_own_segment_serves_a_quiet_series_at_every_start() {
    for voided in [false, true] {
        let r = Rig::new();
        let (a, g, sink) = restored(&r);
        let mut config = r
            .config(DST)
            .compaction(CompactionConfig::default().enabled(true));
        config.log.release_after = Some(Duration::from_secs(60));
        let open = || {
            crate::durable::LOG_ON_ENV_CLOCK.set(true);
            let s = block_on(Store::open(config.clone()));
            crate::durable::LOG_ON_ENV_CLOCK.set(false);
            s.unwrap()
        };
        let s = open();
        block_on(s.attach_backup(sink, crate::Encryption::Key([7; 32]))).unwrap();
        let q = block_on(s.define_series(SeriesSpec::new("site/q/quiet", Kind::Text, ""))).unwrap();
        let text = crate::types::Value::Text("QUIET".into());
        let quiet = crate::types::Reading::new(q, Timestamp(50), text);
        block_on(s.emit(&[quiet])).unwrap();
        for round in 0..2 {
            for i in 0..4 {
                emit(&s, a, 100 * (round + 1) + i, i as f64);
            }
            r.seal(&s, DST);
        }
        let at = history(&s, q)[0].position;
        let id = s.writer().unwrap().store_id;
        until("the quiet segment not released", &r, &s, || {
            let path = Path::new(DST).join(kvik_log::store::MANIFEST);
            let bytes = r.fs.read(&path).unwrap();
            let m = kvik_log::manifest::read_manifest(&bytes, &id).unwrap();
            let through = kvik_log::manifest::released_prefix(&bytes, &m).and_then(|p| p.through);
            through.is_some_and(|t| (t.generation, t.sequence) >= (g, at.sequence))
        });
        assert_eq!(at.generation, g);
        let want = [(50, Some(Timestamp(50))); 2];
        assert_eq!(latest_of(&r, DST, &s, q), want, "running");
        shut(s);
        if voided {
            use kvik_log::directory::{Family, generations};
            for (_, p) in generations(&r.fs, Path::new(DST), Family::Series) {
                r.fs.remove_file(&p).unwrap();
            }
        }
        for start in 0..2 {
            let s = open();
            assert_eq!(
                latest_of(&r, DST, &s, q),
                want,
                "voided {voided}, start {start}"
            );
            assert_eq!(history(&s, q).len(), 1);
            shut(s);
        }
    }
}

/// Only segments of the running generation are released, so the source's are still there to be found installed.
#[test]
fn a_second_restore_after_a_release_is_refused_and_the_store_reopens() {
    let r = Rig::new();
    let (a, g, sink) = restored(&r);
    let source = ids_in(&r.fs, DST, "log", 0);
    assert!(!source.is_empty());
    let facts = released(&r, DST, a, Some(sink.clone()));
    let before = (r.fs.paths(), sink.objects(), sink.ops());
    let again = r.restore(DST, sink.clone());
    assert!(
        matches!(again, Err(BackupError::InService { generation }) if generation == g),
        "{again:?}"
    );
    assert_eq!((r.fs.paths(), sink.objects(), sink.ops()), before);
    assert_eq!(ids_in(&r.fs, DST, "log", 0), source);
    let config = r
        .config(DST)
        .compaction(CompactionConfig::default().enabled(true));
    let s = block_on(Store::open(config)).unwrap();
    assert_eq!(history(&s, a), facts);
    shut(s);
}

#[test]
fn an_unrestored_store_reads_every_fact_after_releasing_a_segment() {
    let r = Rig::new();
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(interval("site/a/energy"))).unwrap();
    for i in 0..4 {
        emit(&s, a, i, i as f64);
    }
    r.seal(&s, SRC);
    shut(s);
    assert_eq!(released(&r, SRC, a, None).len(), 12);
}

/// Every segment a restore puts back is there with no record of a release: none can be said to be gone above it
/// (Q-13843).
#[test]
fn a_restored_stores_manifest_names_no_released_segment() {
    let released_in = |r: &Rig, dir: &str| {
        let bytes = r.fs.read(&Path::new(dir).join("MANIFEST")).unwrap();
        let id = read_descriptor(&r.fs, Path::new(dir)).unwrap().store_id;
        let m = kvik_log::manifest::read_manifest(&bytes, &id).unwrap();
        kvik_log::manifest::released_segments(&bytes, &m).len()
    };
    let r = Rig::new();
    let (a, _, sink) = restored(&r);
    released(&r, DST, a, Some(sink.clone()));
    assert!(released_in(&r, DST) > 0);
    r.restore("again", sink).unwrap();
    assert_eq!(released_in(&r, "again"), 0);
}

/// Q-9562: a restore record is a recorded backup, so a restored store that never attaches releases nothing.
#[test]
fn a_restored_store_that_never_attaches_releases_nothing() {
    let r = Rig::new();
    let (a, _, _) = restored(&r);
    let mut config = r
        .config(DST)
        .compaction(CompactionConfig::default().enabled(true));
    config.log.release_after = Some(Duration::from_secs(60));
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = block_on(Store::open(config));
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let s = s.unwrap();
    for round in 0..2 {
        for i in 0..4 {
            emit(&s, a, 100 * (round + 1) + i, i as f64);
        }
        r.seal(&s, DST);
    }
    until("the release was never held by the backup", &r, &s, || {
        s.stats().maintenance.awaiting_release.as_deref() == Some("BackupDetached")
    });
    assert_eq!(s.stats().maintenance.released_segments, 0);
    shut(s);
}

fn awaits_read_back(m: &crate::MaintenanceStats) -> bool {
    m.awaiting_release
        .as_deref()
        .is_some_and(|w| w.starts_with("NoDeviceReadBack"))
}

/// Maintenance statistics after a fixed run of steps on a compacted store, with or without the file system's cache drop.
fn released_with_cache_drop(drops: bool) -> crate::MaintenanceStats {
    let r = Rig::new();
    r.fs.without_cache_drop(!drops);
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(interval("site/a/energy"))).unwrap();
    for i in 0..4 {
        emit(&s, a, i, i as f64);
    }
    r.seal(&s, SRC);
    shut(s);
    let mut config = r
        .config(SRC)
        .compaction(CompactionConfig::default().enabled(true));
    config.log.release_after = Some(Duration::from_secs(60));
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let s = block_on(Store::open(config));
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let s = s.unwrap();
    for round in 0..2 {
        for i in 0..4 {
            emit(&s, a, 100 * (round + 1) + i, i as f64);
        }
        r.seal(&s, SRC);
    }
    until("no device read-back", &r, &s, || {
        let m = s.stats().maintenance;
        m.read_back_cache_kept > 0 || m.released_segments > 0
    });
    // The same fixed steps either way: the run without cache drop gets every chance the run with it gets.
    for _ in 0..400 {
        r.clock.advance(Duration::from_secs(30));
        s.tick().unwrap();
        crate::settle_retry::settle_retrying(|| s.settle());
        std::thread::sleep(Duration::from_millis(1));
    }
    // A merge restarts the hold, and only the maintenance thread, at its own pace, merges and checks again.
    until("the last check still waits for the hold", &r, &s, || {
        let m = s.stats().maintenance;
        m.released_segments > 0 || awaits_read_back(&m)
    });
    let m = s.stats().maintenance;
    shut(s);
    m
}

#[test]
fn a_store_whose_file_system_drops_cached_pages_releases_within_the_fixed_steps() {
    let m = released_with_cache_drop(true);
    assert!(m.released_segments > 0, "{m:?}");
    assert_eq!(m.read_back_cache_kept, 0);
}

/// Spec §7 Release, Q-4331, Q-4531: a file system that cannot drop cached pages releases nothing and says why.
#[test]
fn a_store_on_a_file_system_that_keeps_its_cache_releases_nothing_and_counts_the_kept_read_back() {
    let m = released_with_cache_drop(false);
    assert_eq!(m.released_segments, 0, "{m:?}");
    assert!(m.read_back_cache_kept > 0, "{m:?}");
    assert!(m.awaiting_release_bytes > 0, "{m:?}");
    // Nothing licensed: no release was recorded to be held at the unlink, and the check names the missing evidence.
    assert_eq!(m.held_at_unlink, 0, "{m:?}");
    assert!(awaits_read_back(&m), "{m:?}");
}

fn data_files(fs: &MemFs, dir: &str) -> usize {
    fs.paths()
        .iter()
        .filter(|p| p.starts_with(Path::new(dir).join("data")))
        .count()
}

/// I-10 and E23: a restore from a bucket holding compacted files installs log segments only and serves every fact
/// the source held; the restored store compacts and uploads to the same bucket, and every source object keeps its
/// content (`MemSink` refuses a key put with other content, which would fail the upload).
#[test]
fn a_restore_over_compacted_objects_installs_log_only_and_its_uploads_reuse_no_key() {
    let r = Rig::new();
    let on = |dir| {
        r.config(dir)
            .compaction(CompactionConfig::default().enabled(true))
    };
    let s = block_on(Store::open(on(SRC))).unwrap();
    let a = block_on(s.define_series(interval("site/a/energy"))).unwrap();
    for i in 0..8 {
        emit(&s, a, i, i as f64);
    }
    r.seal(&s, SRC);
    until("no compacted file in the source", &r, &s, || {
        data_files(&r.fs, SRC) > 0
    });
    let want = history(&s, a);
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    let before = sink.objects();
    assert!(before.keys().any(|k| k.contains("/files/02/")));
    r.restore(DST, sink.clone()).unwrap();
    assert_eq!(data_files(&r.fs, DST), 0);
    let dst = block_on(Store::open(on(DST))).unwrap();
    let g = dst.stats().restore.report.unwrap().generation;
    assert_eq!(history(&dst, a), want);
    for i in 0..4 {
        emit(&dst, a, 100 + i, i as f64);
    }
    r.seal(&dst, DST);
    until(
        "no compacted file of the restored generation",
        &r,
        &dst,
        || !compacted_in(&r.fs, DST, g, a.0).is_empty(),
    );
    shut(dst);
    r.upload(DST, &sink);
    let after = sink.objects();
    for (k, v) in &before {
        assert_eq!(after.get(k), Some(v), "{k}");
    }
    let new_kind2 = after
        .keys()
        .filter(|k| k.contains("/files/02/") && !before.contains_key(*k))
        .count();
    assert!(new_kind2 > 0);
}

fn ids_in(fs: &MemFs, dir: &str, sub: &str, g: u32) -> Vec<u64> {
    let prefix = format!("{g:08x}-");
    let mut v: Vec<u64> = fs
        .paths()
        .into_iter()
        .filter(|p| p.starts_with(Path::new(dir).join(sub)))
        .filter_map(|p| {
            let n = p.file_name()?.to_str()?.to_owned();
            let id = n.strip_prefix(&prefix)?.split('.').next()?.to_owned();
            u64::from_str_radix(&id, 16).ok()
        })
        .collect();
    v.sort();
    v
}

/// Q-11441: a reopened restored store numbers its next log segment from its own log
/// segments, whatever ids its compaction has published.
#[test]
fn a_reopened_restored_store_numbers_its_next_segment_from_its_log_segments_only() {
    let r = Rig::new();
    let (a, g, _) = restored(&r);
    let on = || {
        r.config(DST)
            .compaction(CompactionConfig::default().enabled(true))
    };
    let dst = block_on(Store::open(on())).unwrap();
    until("restored facts", &r, &dst, || {
        dst.stats().maintenance.rows_compacted >= 4
    });
    for round in 0..3i64 {
        let runs = dst.stats().maintenance.runs;
        for i in 0..8 {
            emit(&dst, a, 1_000_000 * (round + 1) + i * 90_000, i as f64);
        }
        r.seal(&dst, DST);
        until("round", &r, &dst, || dst.stats().maintenance.runs > runs);
    }
    shut(dst);
    let log = ids_in(&r.fs, DST, "log", g);
    let data = ids_in(&r.fs, DST, "data", g);
    let last = *log.last().unwrap();
    assert!(
        data.last().is_some_and(|d| *d > last + 1),
        "log {log:?} data {data:?}"
    );
    let dst = block_on(Store::open(on())).unwrap();
    emit(&dst, a, 9_000_000, 1.0);
    r.seal(&dst, DST);
    shut(dst);
    let next: Vec<u64> = ids_in(&r.fs, DST, "log", g)
        .into_iter()
        .filter(|i| !log.contains(i))
        .collect();
    assert_eq!(
        next.first(),
        Some(&(last + 1)),
        "log {log:?} data {data:?} next {next:?}"
    );
}

/// `format.md` A.19: only `kvik verify` reads a label part in 1.0, so the bytes of these files need not be a part's.
#[test]
fn a_store_leaves_label_parts_untouched_through_its_whole_life() {
    let with_ext = |r: &Rig, ext: &str| -> BTreeSet<PathBuf> {
        let mut paths = r.fs.paths();
        paths.retain(|p| p.extension().is_some_and(|e| e == ext));
        paths.into_iter().collect()
    };
    for attached in [false, true] {
        let r = Rig::new();
        let s = r.open(SRC).unwrap();
        let a = block_on(s.define_series(interval("site/a/energy"))).unwrap();
        for i in 0..4 {
            emit(&s, a, i, i as f64);
        }
        r.seal(&s, SRC);
        shut(s);

        let labels = Path::new(SRC).join("registry/labels");
        r.fs.create_dir_all(&labels).unwrap();
        let parts: BTreeMap<PathBuf, Vec<u8>> = [
            (0u64, 2u64, 1u64, vec![0x4c; 300]),
            (2, 3, 0xffff_ffff, b"not a label part".to_vec()),
        ]
        .into_iter()
        .map(|(after, through, id, bytes)| {
            let path = labels.join(format!(
                "00000000-{after:016x}-{through:016x}-{id:016x}.lab"
            ));
            let f = r.fs.open(&path, OpenMode::CreateNew).unwrap();
            f.write_at(&bytes, 0).unwrap();
            f.sync_all().unwrap();
            (path, bytes)
        })
        .collect();
        r.fs.sync_dir(&labels).unwrap();
        r.fs.sync_dir(labels.parent().unwrap()).unwrap();
        let untouched = |phase: &str| {
            let now: BTreeMap<_, _> =
                r.fs.paths()
                    .into_iter()
                    .filter(|p| p.starts_with(&labels))
                    .map(|p| (p.clone(), r.fs.read(&p).unwrap()))
                    .collect();
            assert_eq!(now, parts, "{phase}, backup {attached}");
        };

        let before = with_ext(&r, "reg");
        let sink = attached.then(|| Arc::new(MemSink::new()));
        released_after(&r, SRC, a, sink.clone(), |s| {
            let m = s.stats().maintenance;
            assert!(m.rows_compacted > 0 && m.released_segments > 0, "{m:?}");
            assert!(!with_ext(&r, "kvc").is_empty());
            untouched("compaction and release");
            block_on(s.define_series(interval("site/b/energy"))).unwrap();
            r.seal(s, SRC);
            until("the registry file not written again", &r, s, || {
                !with_ext(&r, "reg").is_subset(&before)
            });
            untouched("a registry rewrite");
        });
        untouched("shutdown");
        let hour = Duration::from_secs(3_600);
        let reader =
            crate::durable::reader::DurableReader::open(Path::new(SRC), &r.env(), hour, hour)
                .unwrap();
        untouched("a reader's open");
        drop(reader);
        shut(r.open(SRC).unwrap());
        untouched("a second open and shutdown");
        if let Some(sink) = sink {
            let objects = sink.objects();
            assert!(objects.keys().any(|k| k.contains("/log/")));
            assert!(!objects.keys().any(|k| k.contains("/labels/")));
        }
    }
}

/// Spec §8 Restore step 1: what a restore set aside stays unserved once it is compacted.
#[test]
fn a_restored_store_serves_no_set_aside_fact_after_compaction() {
    let (r, a, end, past) = restored_with_set_aside();
    let want = {
        let s = r.open(DST).unwrap();
        let h = history(&s, a);
        shut(s);
        h
    };
    assert!(!past.is_empty() && want.iter().all(|f| f.position <= end));
    let config = r
        .config(DST)
        .compaction(CompactionConfig::default().enabled(true));
    let dst = block_on(Store::open(config)).unwrap();
    until("the facts not compacted", &r, &dst, || {
        dst.stats().maintenance.rows_compacted >= (want.len() + past.len()) as u64
    });
    assert_eq!(history(&dst, a), want);
    shut(dst);
}

/// Q-13726: the reads of a restored store ask the log between C(g) of the generation before the restore and its own
/// too, and answer as the log alone.
#[test]
fn a_restored_store_with_both_generations_compacted_reads_as_its_log_alone() {
    let r = Rig::new();
    let (a, g, _) = restored(&r);
    let config = r
        .config(DST)
        .compaction(CompactionConfig::default().enabled(true));
    let dst = block_on(Store::open(config)).unwrap();
    until("the restored facts not compacted", &r, &dst, || {
        dst.stats().maintenance.rows_compacted >= 4
    });
    for i in 0..4 {
        // Two of them revise restored facts.
        emit(&dst, a, 2 + i, 100.0 + i as f64);
    }
    r.seal(&dst, DST);
    until("nothing of the restored generation", &r, &dst, || {
        dst.stats().maintenance.rows_compacted >= 8
    });
    emit(&dst, a, 3, 200.0);
    emit(&dst, a, 7, 201.0);
    shut(dst);
    let hour = Duration::from_secs(3_600);
    let reader = || DurableReader::open(Path::new(DST), &r.config(DST).env, hour, hour).unwrap();
    let (chunks, log) = (Arc::new(reader()), Arc::new(reader()));
    log.log_only.store(true, Ordering::Relaxed);
    let v = chunks.snapshot().unwrap();
    let through = v.chunks().through();
    assert!(
        through.len() == 2 && through.contains_key(&g),
        "{through:?}"
    );
    let all = TimeRange::new(Timestamp(i64::MIN), Timestamp(i64::MAX));
    let read = |r: &Arc<DurableReader>, view| {
        let f = facts(r.clone(), a, all, view).unwrap();
        f.collect::<Result<Vec<_>, _>>().unwrap()
    };
    let history = read(&log, View::History);
    assert_eq!(history.len(), 10);
    let mut views = vec![View::Current, View::History];
    views.extend(history.iter().map(|f| View::AsOf(f.position)));
    for view in views {
        assert_eq!(read(&chunks, view), read(&log, view), "{view:?}");
        for f in &history {
            assert_eq!(
                at(&chunks, a, f.t, view).unwrap(),
                at(&log, a, f.t, view).unwrap(),
                "{view:?} {:?}",
                f.t
            );
        }
    }
}
