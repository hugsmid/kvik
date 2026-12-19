use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kvik_backup::fake::{MemSink, block_on};
use kvik_chunk::file::{CompactedFile, Identity};
use kvik_log::fs::{Fs, MemFs, OpenMode};
use kvik_log::store::read_descriptor;

use super::*;
use crate::CompactionConfig;
use crate::series::{IntervalLength, Kind, SeriesSpec, ValueType};
use crate::types::SeriesId;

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
fn restored(r: &Rig) -> (SeriesId, u32) {
    let s = r.open(SRC).unwrap();
    let a = block_on(s.define_series(interval("site/a/energy"))).unwrap();
    for i in 0..4 {
        emit(&s, a, i, i as f64);
    }
    r.seal(&s, SRC);
    shut(s);
    let sink = Arc::new(MemSink::new());
    r.upload(SRC, &sink);
    r.restore(DST, sink).unwrap();
    let dst = r.open(DST).unwrap();
    let g = dst.stats().restore.generation;
    shut(dst);
    (a, g)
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
            let bytes =
                crate::durable::compact::run::read_whole(&*fs.open(&p, OpenMode::Read).ok()?)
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
        s.settle().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("{what}");
}

/// Q-9070: a run in a restored generation takes the definition of a series defined in an earlier generation.
#[test]
fn compaction_in_a_restored_generation_keeps_the_reach_of_a_series_defined_before_the_restore() {
    let r = Rig::new();
    let (a, g) = restored(&r);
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

fn released(r: &Rig, dir: &str, a: SeriesId) -> Vec<Fact> {
    let mut config = r
        .config(dir)
        .compaction(CompactionConfig::default().enabled(true));
    config.log.release_after = Some(Duration::from_secs(60));
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    crate::durable::compact::job::Q9071_RECORDED_BACKUP_IGNORED.set(true);
    let s = block_on(Store::open(config));
    crate::durable::compact::job::Q9071_RECORDED_BACKUP_IGNORED.set(false);
    crate::durable::LOG_ON_ENV_CLOCK.set(false);
    let s = s.unwrap();
    for round in 0..2 {
        for i in 0..4 {
            emit(&s, a, 100 * (round + 1) + i, i as f64);
        }
        r.seal(&s, dir);
    }
    until("no segment released", r, &s, || {
        s.stats().maintenance.released_segments > 0
    });
    let facts = s
        .reader()
        .facts(a, Timestamp(0)..Timestamp(i64::MAX / 2), View::History)
        .and_then(|f| f.collect::<Result<Vec<_>, _>>());
    shut(s);
    facts.unwrap()
}

/// Q-9071: a live read in a restored store serves every fact after the store releases a segment of its own generation.
#[test]
fn a_restored_store_reads_every_fact_after_releasing_a_segment_of_its_generation() {
    let r = Rig::new();
    let (a, _) = restored(&r);
    assert_eq!(released(&r, DST, a).len(), 12);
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
    assert_eq!(released(&r, SRC, a).len(), 12);
}

/// Q-9562: a restore record is a recorded backup, so a restored store that never attaches releases nothing.
#[test]
fn a_restored_store_that_never_attaches_releases_nothing() {
    let r = Rig::new();
    let (a, _) = restored(&r);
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
        s.stats().maintenance.awaiting_release.as_deref() == Some("BackupRegime")
    });
    assert_eq!(s.stats().maintenance.released_segments, 0);
    shut(s);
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
        s.settle().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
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
    assert!(
        m.awaiting_release
            .as_deref()
            .is_some_and(|w| w.starts_with("NoDeviceReadBack")),
        "{m:?}"
    );
}
