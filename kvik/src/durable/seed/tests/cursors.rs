//! A seeded start whose cursors directory cannot be listed (RC-16 row 10, Q-7230).

use kvik_log::fs::FaultOp;

use super::world::*;
use crate::{Store, StoreConfig};

#[test]
fn a_seeded_start_whose_cursors_directory_cannot_be_listed_fails_the_open() {
    let mut w = World::new();
    w.step(&Step::Route(0, 0));
    w.step(&Step::Emit(vec![(1, 0, 1, 0, false)], false));
    w.shut();
    write_directory(&w.env, &w.dir, newest_batch(&w.env, &w.dir));
    let open_with = |skip: Option<usize>| {
        if let Some(skip) = skip {
            w.fs.fail_nth(
                FaultOp::ReadDir,
                "cursors",
                skip,
                std::io::ErrorKind::PermissionDenied,
            );
        }
        let config = StoreConfig::new(&w.dir, "Etc/UTC")
            .log(log_config())
            .env(env_on(&w.fs, &w.clock, w.boot));
        let opened = block_on(Store::open(config));
        w.fs.restart();
        opened.map(|s| {
            let seeded = s.stats().ingest.start_seeded;
            block_on(s.shutdown()).unwrap();
            seeded
        })
    };
    assert!(open_with(None).unwrap(), "control: a seeded start");
    let failed = (0..6)
        .filter(|&skip| open_with(Some(skip)).is_err())
        .count();
    assert_eq!(failed, 1, "only the deliverer's listing fails the open");
}

/// Q-13233: the first batch the deliverer holds after a seeded start is above the seed, so its commit time is never the
/// answer for a cursor below.
#[test]
fn a_cursor_below_the_seed_has_its_true_age_or_none() {
    let e = || Step::Emit(vec![(1, 0, 1, 0, false), (3, 0, 2, 0, false)], false);
    for damaged in [false, true] {
        let mut w = World::new();
        w.step(&Step::Route(0, 0));
        w.step(&e());
        let committed = w.clock.wall();
        w.step(&Step::Drain(0, 1));
        // Sealed, or the start meets the damage and reads the log whole.
        w.step(&Step::Seal);
        for _ in 0..2 {
            w.step(&Step::Advance(10));
            w.step(&e());
        }
        let cursor = w.store().consumer_stats(CONSUMERS[0]).unwrap().cursor;
        w.shut();
        write_directory(&w.env, &w.dir, newest_batch(&w.env, &w.dir));
        if damaged {
            assert_eq!(damage(&w.fs, &w.env, &w.dir, 0), [1, 3]);
        }
        w.reopen();
        assert!(w.store().stats().ingest.start_seeded, "{damaged}");
        for _ in 0..2 {
            w.step(&Step::Advance(10));
            w.step(&e());
            // The first batch is taken above the seed.
            w.store().tick().unwrap();
            let st = w.store().consumer_stats(CONSUMERS[0]).unwrap();
            let since = u64::try_from(w.clock.wall().0 - committed.0).unwrap();
            let age = std::time::Duration::from_nanos(since);
            assert_eq!(st.cursor, cursor);
            assert_eq!(st.cursor_age, (!damaged).then_some(age));
        }
        let reads = w.store().stats().delivery.slow_path;
        w.store().consumer_stats(CONSUMERS[0]).unwrap();
        assert_eq!(w.store().stats().delivery.slow_path, reads, "read once");
        w.shut();
    }
}

/// The seed is the position of the last batch the directory covers, so no batch the index holds is at the cursor.
#[test]
fn a_cursor_at_the_seed_has_the_age_of_the_batch_there() {
    let e = || Step::Emit(vec![(1, 0, 1, 0, false)], false);
    let mut w = World::new();
    w.step(&Step::Route(0, 0));
    w.step(&e());
    let committed = w.clock.wall();
    w.step(&Step::Drain(0, usize::MAX));
    let cursor = w.store().consumer_stats(CONSUMERS[0]).unwrap().cursor;
    w.shut();
    write_directory(&w.env, &w.dir, newest_batch(&w.env, &w.dir));
    w.reopen();
    assert!(w.store().stats().ingest.start_seeded);
    w.step(&Step::Advance(10));
    w.step(&e());
    w.store().tick().unwrap();
    let st = w.store().consumer_stats(CONSUMERS[0]).unwrap();
    let since = u64::try_from(w.clock.wall().0 - committed.0).unwrap();
    assert_eq!(st.cursor, cursor);
    assert_eq!(st.cursor_age, Some(std::time::Duration::from_nanos(since)));
    w.shut();
}
