//! A sealed segment misnamed after a reader opened is found at the read that first needs it (`format.md` A.12, Q-12687).

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::durable::{World, gauge, num};
use common::{at, block_on};
use kvik::env::Fs;
use kvik::{Fact, QueryError, Reader, SeriesId, Store, View};

fn sealed(w: &World) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = w.segments().into_iter().map(|(p, _)| p).collect();
    v.retain(|p| p.extension().is_some_and(|e| e == "kvl"));
    v.sort();
    v
}

/// A shut store of one series with 10 facts in each of three sealed segments or more.
fn store(name: &str) -> (World, SeriesId) {
    let w = World::new(name);
    let mut c = w.config();
    c.log.seal_interval = Duration::from_millis(100);
    let s = block_on(Store::open(c)).unwrap();
    let g = block_on(s.define_series(gauge("a/b/c"))).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    for k in 0..3 {
        let facts: Vec<_> = (k * 10..k * 10 + 10).map(|i| num(g, i, i as f64)).collect();
        block_on(s.emit(&facts)).unwrap();
        while sealed(&w).len() <= k as usize {
            assert!(Instant::now() < deadline, "no sealed segment");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    block_on(s.shutdown()).unwrap();
    (w, g)
}

fn facts(r: &Reader, g: SeriesId) -> Result<Vec<Fact>, QueryError> {
    r.facts(g, at(0)..at(30), View::History)?.collect()
}

#[test]
fn facts_over_segments_swapped_after_the_open_fail_as_misnamed_and_name_the_file() {
    let (w, g) = store("misnamed-facts");
    assert_eq!(facts(&w.reader(), g).unwrap().len(), 30);
    let r = w.reader();
    let all = sealed(&w);
    let tmp = Path::new(&w.dir).join("log/tmp");
    w.fs.rename(&all[0], &tmp).unwrap();
    w.fs.rename(&all[1], &all[0]).unwrap();
    w.fs.rename(&tmp, &all[1]).unwrap();
    for _ in 0..2 {
        match facts(&r, g) {
            Err(QueryError::Misnamed { file, detail }) => {
                assert!(all[..2].contains(&file), "{file:?}");
                assert!(detail.contains("in the header"), "{detail}");
            }
            other => panic!("{other:?}"),
        }
    }
}
