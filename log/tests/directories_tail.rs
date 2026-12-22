//! The positions above the series directory (`format.md` A.18 Cadence, Q-12706): bounded on the real threads while
//! nothing seals and the timed mark sync is an hour away.

mod dirs_rig;

use std::time::Instant;

use dirs_rig::*;
use kvik_log::writer::{Log, SystemClock};

const POSITIONS: u64 = 1 << 18;

/// Entries as of the limit asked for.
#[derive(Debug)]
struct Current;

impl SealHook for Current {
    fn series(&self, limit: Position, written_at: i64) -> Option<SeriesEntries> {
        Some(SeriesEntries {
            through: limit,
            judged_at: written_at,
            entries: Vec::new(),
        })
    }
}

fn covered(fs: &MemFs) -> u64 {
    read_latest(fs, &dir(), Family::Series, |b| {
        SeriesDirectory::decode(b, &STORE_ID)
    })
    .unwrap()
    .map_or(0, |(_, d)| d.through.sequence)
}

fn until(what: &str, f: impl Fn() -> bool) {
    let at = Instant::now();
    while !f() {
        assert!(at.elapsed() < Duration::from_secs(20), "never {what}");
        std::thread::sleep(MS);
    }
}

fn store(fs: &MemFs) -> StoreDir {
    let new = NewStore {
        store_id: STORE_ID,
        created_at: T0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "kvik test".into(),
    };
    StoreDir::open(Arc::new(fs.clone()), &dir(), Some(&new)).unwrap()
}

#[test]
fn a_bulk_load_in_one_open_segment_is_covered_without_a_seal_or_a_timed_mark_sync() {
    const CALL: u64 = 1 << 14;
    let fs = MemFs::new();
    let cfg = WriterConfig {
        disk_critical: 0,
        disk_low_bytes: 0,
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..WriterConfig::default()
    };
    let w = LogWriter::open(store(&fs), cfg, Some([1; 16]), Duration::ZERO, T0).unwrap();
    let opts = DirectoryOptions {
        hook: Some(Arc::new(Current)),
        status_interval: None,
    };
    let log = Log::start_with(w, Arc::new(SystemClock::default()), Some(opts)).unwrap();
    let mut n = 0;
    while n < 4 * POSITIONS {
        let items = (0..CALL)
            .map(|k| fact(1, (n + k) as i64, Quality::Good))
            .collect();
        log.submit(items).unwrap().wait().unwrap();
        n += CALL;
        until("covered", || n - covered(&fs).min(n) <= POSITIONS);
    }
    assert_eq!(log.stats().sealed_segments, 0);
    log.shutdown().unwrap();
}
