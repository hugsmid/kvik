//! A store on real files opened again within a boot over an open log segment cut below the durable mark
//! (`spec.md` §3 Recovery rule 2, Q-13588).

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::block_on;
use common::durable::gauge;
use kvik::{
    LogConfig, LossKind, Position, Reader, ReaderConfig, Reading, SeriesId, Store, StoreConfig,
    Timestamp, Value, View,
};

fn config(dir: &Path, seal: Duration) -> StoreConfig {
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = seal;
    StoreConfig::new(dir, "Europe/London")
        .create_if_missing(true)
        .log(log)
}

fn values(r: &Reader, g: SeriesId, from: Timestamp) -> Vec<i64> {
    r.facts(g, from..Timestamp(from.0 + 1_000), View::Current)
        .unwrap()
        .map(|f| f.unwrap().number().unwrap() as i64)
        .collect()
}

/// The open segment that holds batches, and its bytes up to the last that is not zero.
fn written_segment(dir: &Path) -> (PathBuf, u64) {
    let mut found = Vec::new();
    for e in std::fs::read_dir(dir.join("log")).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|e| e == "open") {
            let b = std::fs::read(&p).unwrap();
            let end = b.iter().rposition(|&x| x != 0).map_or(0, |i| i as u64 + 1);
            if end > 64 {
                found.push((p, end));
            }
        }
    }
    assert_eq!(found.len(), 1, "{found:?}");
    found.remove(0)
}

fn await_sealed(open: &Path) {
    let sealed = open.with_extension("kvl");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !sealed.exists() {
        assert!(Instant::now() < deadline, "{sealed:?} is not there");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_store_on_real_files_goes_on_after_its_open_segment_was_cut_below_the_mark() {
    // The first commit after the start rolls the segment, or the seal interval does before any commit.
    for (name, seal) in [("commit", 300_000), ("interval", 100)] {
        let dir = std::env::temp_dir().join(format!("kvik-short-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let long = Duration::from_secs(300);
        let s = block_on(Store::open(config(&dir, long))).unwrap();
        let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
        let t0 = s.now();
        let emit = |s: &Store, k: i64| -> Position {
            let r = Reading::new(g, Timestamp(t0.0 + k), Value::F64(k as f64));
            let ack = block_on(s.emit(&[r])).unwrap();
            assert_eq!(ack.recorded(), 1);
            ack.first().unwrap()
        };
        let mut at = Vec::new();
        for k in 0..4 {
            at.push(emit(&s, k));
        }
        block_on(s.shutdown()).unwrap();
        drop(s);

        let (p, end) = written_segment(&dir);
        // Inside the last batch's commit block.
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(end - 20).unwrap();
        drop(f);

        let s = block_on(Store::open(config(&dir, Duration::from_millis(seal)))).unwrap();
        let lost = |s: &Store| -> Vec<_> {
            s.losses()
                .into_iter()
                .map(|l| (l.kind, l.first, l.last, l.recorded))
                .collect()
        };
        let expected = vec![(LossKind::DataLost, Some(at[3]), Some(at[3]), true)];
        assert_eq!(lost(&s), expected);
        let other = Reader::open(ReaderConfig::new(&dir)).unwrap();
        assert_eq!(values(&s.reader(), g, t0), [0, 1, 2]);
        assert_eq!(values(&other, g, t0), [0, 1, 2]);
        if name == "interval" {
            await_sealed(&p);
        }
        at.push(emit(&s, 4));
        assert!(at[4] > at[3]);
        await_sealed(&p);
        at.push(emit(&s, 5));
        assert_eq!(values(&s.reader(), g, t0), [0, 1, 2, 4, 5]);
        assert_eq!(values(&other, g, t0), [0, 1, 2, 4, 5]);
        assert_eq!(at.iter().collect::<BTreeSet<_>>().len(), at.len());
        block_on(s.shutdown()).unwrap();
        drop(s);

        let s = block_on(Store::open(config(&dir, long))).unwrap();
        assert_eq!(lost(&s), expected);
        assert_eq!(values(&s.reader(), g, t0), [0, 1, 2, 4, 5]);
        block_on(s.shutdown()).unwrap();
        drop((s, other));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_store_on_real_files_opens_after_its_open_segment_was_cut_to_nothing_and_takes_readings() {
    let dir = std::env::temp_dir().join(format!("kvik-short-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let long = Duration::from_secs(300);
    let define = |s: &Store| block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let s = block_on(Store::open(config(&dir, long))).unwrap();
    let g = define(&s);
    let t0 = s.now();
    let first = block_on(s.emit(&[Reading::new(g, t0, Value::F64(1.0))])).unwrap();
    block_on(s.shutdown()).unwrap();
    drop(s);
    let (p, _) = written_segment(&dir);
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    f.set_len(0).unwrap();
    drop(f);

    // The definition was in the segment too.
    let s = block_on(Store::open(config(&dir, long))).unwrap();
    let l = &s.losses()[..];
    assert!(matches!(l, [l] if l.kind == LossKind::DataLost && l.recorded));
    assert_eq!(l[0].last, first.last());
    let g = define(&s);
    let ack = block_on(s.emit(&[Reading::new(g, t0, Value::F64(2.0))])).unwrap();
    assert_eq!(ack.recorded(), 1);
    assert!(ack.first() > first.last());
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(Store::open(config(&dir, long))).unwrap();
    assert_eq!(values(&s.reader(), g, t0), [2]);
    assert_eq!(s.losses().len(), 1);
    block_on(s.shutdown()).unwrap();
    drop(s);
    std::fs::remove_dir_all(&dir).unwrap();
}
