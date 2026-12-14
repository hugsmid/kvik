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
