//! The bytes a consumer segments behind reads from the log: each chunk from the segment that holds its first position,
//! not from the log's start (Q-13339).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use super::*;
use crate::durable::compact::job::counting::{Bytes, Counting};
use crate::durable::restore::open_tests::{Rig, gauge, settle};

const DIR: &str = "held-bound-bytes";
/// Facts of the first series in one segment.
const HOUR: i64 = 3_600;
/// Segments written: the fewest that take four reads, as the last 12,288 positions are held.
const HOURS: i64 = 8;
/// Bytes one read of the log may take besides the segments: the mark, the manifest and headers.
const ASIDE: u64 = 64 << 10;

#[test]
fn a_consumer_segments_behind_reads_each_chunk_from_its_own_segment() {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    let r = Rig::new();
    r.clock.advance(Duration::from_secs(2 * DAY as u64));
    let bytes = Arc::new(Bytes::default());
    let mut config = r.config(DIR);
    config.env.fs = Arc::new(Counting {
        inner: config.env.fs.clone(),
        bytes: bytes.clone(),
    });
    config.chunk_job = false;
    config.log.min_sync_interval = Duration::ZERO;
    config.log.seal_interval = Duration::from_secs(1);
    config.limits.consumer_queue = 16;
    config.env.delivery_records = Some(16 << 10);
    let s = block_on(Store::open(config)).unwrap();
    for name in ["a/b/one", "a/b/two"] {
        block_on(s.define_series(gauge(name))).unwrap();
    }
    let mut c = route(&s);
    for h in 0..HOURS {
        emit(&s, h * HOUR, (h + 1) * HOUR);
        let log = s.writer().unwrap().log();
        for _ in 0..10_000 {
            if log.as_ref().unwrap().stats().sealed_segments > h as u64 {
                break;
            }
            r.clock.advance(Duration::from_millis(100));
            s.tick().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let log = Path::new(DIR).join(kvik_log::store::LOG_DIR);
    let sealed: Vec<u64> =
        r.fs.paths()
            .iter()
            .filter(|p| p.starts_with(&log) && p.extension().is_some_and(|e| e == "kvl"))
            .map(|p| r.fs.read(p).unwrap().len() as u64)
            .collect();
    let (whole, longest) = (sealed.iter().sum::<u64>(), *sealed.iter().max().unwrap());
    assert!(sealed.len() >= HOURS as usize, "{} segments", sealed.len());

    // The maintenance reads the log too: all it has to do is done before the bytes are counted.
    settle(&s);
    let reads = log_reads(&s);
    let read = bytes.read.load(Relaxed);
    each_once_in_order(&drain(&mut c), 0, HOURS * HOUR);
    let reads = log_reads(&s) - reads;
    let read = bytes.read.load(Relaxed) - read;
    println!(
        "{read} bytes in {reads} reads of a log of {whole} bytes in {} segments, the longest {longest}",
        sealed.len()
    );
    assert!(reads >= 4, "{reads} reads: too few chunks to tell");
    // A chunk is a little longer than a segment, so it touches at most three.
    assert!(
        read <= reads * (3 * longest + ASIDE),
        "{read} bytes in {reads} reads, the longest segment {longest}"
    );
    block_on(s.shutdown()).unwrap();
}
