//! A new consumer's `start: time` over a released prefix (`spec.md` §4 New consumer, §2.3 As-of time; Q-8082).

use super::executor::{appender, compacted, drive, later, present, releaser};
use super::*;
use crate::consume::{Funnel, Select, Start};
use crate::store::Store;

const MINUTE_NS: i64 = 60 * 1_000_000_000;

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// Whether a new consumer of `id` started at each of `times`, through a fresh store, is sent a resync first.
fn resynced(r: &Rig, id: SeriesId, times: &[i64], tag: &str) -> Vec<bool> {
    resynced_from(r, Select::Ids(vec![id]), times, tag, false)
}

/// As `resynced`, routing `select`; with `whole`, the store starts from the whole log rather than a seed.
fn resynced_from(r: &Rig, select: Select, times: &[i64], tag: &str, whole: bool) -> Vec<bool> {
    crate::durable::seed::WHOLE.set(whole);
    let s = block_on(Store::open(r.config.clone()));
    crate::durable::seed::WHOLE.set(false);
    let s = s.unwrap();
    let out = times
        .iter()
        .enumerate()
        .map(|(k, t)| {
            // The test clock stands still; a routing entry waits for it to move.
            r.clock.advance(Duration::from_secs(1));
            let name = format!("{tag}{k}");
            let mut c =
                block_on(s.consumer(&name, Start::Time(Timestamp(*t)), Select::None)).unwrap();
            let mut resync = false;
            while let Some(d) = c.try_next().unwrap() {
                resync |= matches!(d.kind, crate::consume::DeliveryKind::Resync(_));
                block_on(c.confirm(d.id)).unwrap();
            }
            r.clock.advance(Duration::from_secs(1));
            block_on(c.route(Funnel::facts(select.clone()))).unwrap();
            while let Some(d) = c.try_next().unwrap() {
                resync |= matches!(d.kind, crate::consume::DeliveryKind::Resync(_));
                block_on(c.confirm(d.id)).unwrap();
            }
            resync
        })
        .collect();
    block_on(s.shutdown()).unwrap();
    out
}

fn times() -> Vec<i64> {
    let start: i64 = "2026-01-05T12:00:00Z".parse::<Timestamp>().unwrap().0;
    (0..=12).map(|k| start + 20 * k * MINUTE_NS).collect()
}

fn released(name: &str) -> (Rig, SeriesId) {
    let (r, id, descs, _) = compacted(name);
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    (r, id)
}

#[test]
fn a_start_at_a_time_inside_a_released_prefix_starts_at_the_compacted_batch_not_the_origin() {
    let (r, id) = released("start-time-released");
    let t = times();
    // Starts before the third batch fall below the kept log and are resynced; later ones start in it, as before the
    // release, with none.
    let want: Vec<bool> = (0..t.len()).map(|k| k < 4).collect();
    assert_eq!(resynced(&r, id, &t, "after"), want);
}

#[test]
fn an_unseeded_start_at_a_time_inside_a_released_prefix_starts_at_the_compacted_batch_not_the_origin()
 {
    let (r, _) = released("start-time-whole");
    let t = times();
    let want: Vec<bool> = (0..t.len()).map(|k| k < 4).collect();
    // Routing by id on an unseeded start over a released prefix is Q-8483.
    assert_eq!(resynced_from(&r, Select::All, &t, "whole", true), want);
}

/// The commit time of the last batch in the compacted files, found through `last_committed` itself.
fn last_compacted_commit(r: &Rig) -> i64 {
    use crate::durable::read::chunk_source::last_committed;
    let store_id = kvik_log::store::read_descriptor(&r.fs, &r.dir)
        .unwrap()
        .store_id;
    let chunks =
        crate::durable::read::chunks::Chunks::try_read(&r.fs, &r.dir, &store_id, u64::MAX).unwrap();
    let max = kvik_log::writer::Position {
        generation: u32::MAX,
        sequence: u64::MAX,
    };
    let at = |t| last_committed(&r.fs, &r.dir, store_id, &chunks, t, max).unwrap();
    let last = at(i64::MAX);
    assert!(last.is_some());
    let (mut lo, mut hi) = (times()[0], times()[12]);
    assert_eq!(at(hi), last);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if at(mid) == last { hi = mid } else { lo = mid }
    }
    hi
}

#[test]
fn a_start_at_the_last_released_commit_time_is_resynced_and_one_nanosecond_later_is_not() {
    let (r, id) = released("start-time-boundary");
    let c = last_compacted_commit(&r);
    assert_eq!(resynced(&r, id, &[c, c + 1], "edge"), vec![true, false]);
}

#[test]
fn a_start_at_a_time_inside_a_released_prefix_whose_compacted_file_is_gone_is_not_available() {
    let (r, _) = released("start-time-gone");
    let data = r.dir.join(crate::durable::compact::run::DATA_DIR);
    for e in r.fs.read_dir(&data).unwrap() {
        if e.name.ends_with(".kvc") {
            r.fs.remove_file(&data.join(&e.name)).unwrap();
        }
    }
    let s = block_on(Store::open(r.config.clone())).unwrap();
    r.clock.advance(Duration::from_secs(1));
    let early = block_on(s.consumer("early", Start::Time(Timestamp(times()[2])), Select::None));
    assert!(
        matches!(early, Err(crate::error::ConsumerError::NotAvailable { .. })),
        "{:?}",
        early.err()
    );
    r.clock.advance(Duration::from_secs(1));
    let late = block_on(s.consumer("late", Start::Time(Timestamp(times()[8])), Select::None));
    assert!(
        late.is_ok(),
        "a time in the kept log needs no compacted file"
    );
    drop(late);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_start_at_a_time_inside_a_released_prefix_with_the_manifest_damaged_after_the_open_is_not_available()
 {
    let (r, _) = released("start-time-manifest");
    let s = block_on(Store::open(r.config.clone())).unwrap();
    r.fs.poke(&r.dir.join(MANIFEST), 0, b"XXXXXXXX");
    r.clock.advance(Duration::from_secs(1));
    let early = block_on(s.consumer("early", Start::Time(Timestamp(times()[2])), Select::None));
    assert!(
        matches!(early, Err(crate::error::ConsumerError::NotAvailable { .. })),
        "{:?}",
        early.err()
    );
    block_on(s.shutdown()).unwrap();
}
