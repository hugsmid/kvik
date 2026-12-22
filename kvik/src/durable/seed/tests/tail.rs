//! The log above the seed after a kill under a bulk load (`format.md` A.18 Cadence, Q-12706).

use super::*;
use kvik_log::directory::cadence::SERIES_POSITIONS;

fn covered(w: &World) -> u64 {
    let store_id = kvik_log::store::read_descriptor(&*w.env.fs, &w.dir)
        .unwrap()
        .store_id;
    kvik_log::directory::read_latest(&*w.env.fs, &w.dir, Family::Series, |b| {
        SeriesDirectory::decode(b, &store_id)
    })
    .unwrap()
    .map_or(0, |(_, d)| d.through.sequence)
}

/// Nothing seals in this world, so the sealed-bytes rule never asks for a directory.
#[test]
fn a_bulk_writer_killed_in_an_open_segment_leaves_a_bounded_tail_above_the_seed() {
    const CHUNK: i64 = 20_000;
    let mut w = World::new();
    let mut k = 0;
    for _ in 0..2 {
        for _ in 0..20 {
            let chunk: Vec<Reading> = (k..k + CHUNK)
                .map(|k| Reading::new(SeriesId(1), Timestamp(T0 - k * S), Value::F64(1.0)))
                .collect();
            block_on(w.store().emit(&chunk)).unwrap();
            k += CHUNK;
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while k as u64 - covered(&w).min(k as u64) > SERIES_POSITIONS {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{} positions above the directory",
                    k as u64 - covered(&w)
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        w.kill();
        w.reopen();
        assert!(w.store().stats().ingest.start_seeded);
    }
    w.shut();
}
