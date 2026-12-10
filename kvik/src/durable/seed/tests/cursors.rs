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
