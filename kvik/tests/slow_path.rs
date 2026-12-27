//! The decision's and the deliverer's slow path (roadmap 11.0, spec §2.4): readings and facts outside the recent
//! window are judged from the local log, across seals, restarts and damage, and what cannot be read is flagged
//! `unchecked`, counted and reported in health (Q-750).

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::block_on;
use common::world::{World, drain, gauge, num};
use kvik::{
    ChangedAtKind, DeliveryKind, Funnel, Health, Outcome, Reading, Reason, Select, Start, Store,
};
use kvik_log::fs::FaultOp;

/// The reason `LocalDataUnreadable` in a store's health, if present: readings, deliveries, evaluations, regions.
fn unreadable(s: &Store) -> Option<(u64, u64, u64, u64)> {
    match s.health() {
        Health::Degraded { reasons } => reasons.into_iter().find_map(|r| match r {
            Reason::LocalDataUnreadable {
                readings,
                deliveries,
                evaluations,
                regions,
            } => Some((readings, deliveries, evaluations, regions)),
            _ => None,
        }),
        _ => None,
    }
}

/// A segment's file id, from its name (`format.md` A.12).
/// Waits, on the real clock the log's timers use, until one sealed segment holds the values `v` in a row (their bytes
/// as stored); returns it and their offset. A seal by time can fall anywhere between two calls, so a batch is found by
/// its content, not by the count of seals before it.
fn sealed_holding(w: &World, v: &[f64]) -> (PathBuf, usize) {
    let bytes: Vec<u8> = v.iter().flat_map(|x| x.to_bits().to_le_bytes()).collect();
    for _ in 0..4_000 {
        let held: Vec<_> = sealed(w, 0)
            .into_iter()
            .filter_map(|p| {
                let b = w.fs.read(&p).unwrap();
                let at = b.windows(bytes.len()).position(|x| x == bytes)?;
                Some((p, at))
            })
            .collect();
        if let [one] = &held[..] {
            return one.clone();
        }
        assert!(
            held.is_empty(),
            "the values are in more than one sealed segment"
        );
        thread::sleep(Duration::from_millis(5));
    }
    panic!("no sealed segment holds the values");
}

/// Damages the byte at `facts`, inside the batch [`sealed_holding`] found.
fn flip(w: &World, facts: &(PathBuf, usize)) {
    let (path, at) = facts;
    let bytes = w.fs.read(path).unwrap();
    w.fs.poke(path, *at, &[bytes[*at] ^ 0xFF]);
}

/// Waits, on the real clock the log's timers use, until the store's log has `n` sealed segments.
fn sealed(w: &World, n: usize) -> Vec<PathBuf> {
    for _ in 0..4_000 {
        let v: Vec<_> =
            w.fs.paths()
                .into_iter()
                .filter(|p| {
                    p.starts_with(Path::new(&w.dir).join("log"))
                        && p.extension().is_some_and(|e| e == "kvl")
                })
                .collect();
        if v.len() >= n {
            return v;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("fewer than {n} sealed segments");
}

#[test]
fn a_reading_outside_the_recent_window_is_checked_against_the_log_across_seals_restarts_and_damage()
{
    let w = World::new("slow-path");
    let mut config = w.config();
    config.log.seal_interval = Duration::from_millis(20);
    // Log-only premise: a compacted copy would still hold the damaged facts (spec §8 Corrupt block).
    config.compaction.enabled = false;
    let open = || block_on(Store::open(config.clone())).unwrap();
    let s = open();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    sealed(&w, 1);
    block_on(s.emit(&[num(g, 0, 1.0), num(g, 1, 2.0)])).unwrap();
    let facts = sealed_holding(&w, &[1.0, 2.0]);
    // An hour later: the first readings leave the recent window, and the segment holding them is sealed.
    block_on(s.emit(&[num(g, 3_600, 3.0)])).unwrap();
    sealed(&w, 3);
    let ack = block_on(s.emit(&[num(g, 0, 1.0), num(g, 1, 9.0), num(g, 1, 2.0)])).unwrap();
    assert!(matches!(ack.outcomes[0], Outcome::Duplicate));
    assert!(matches!(
        ack.outcomes[1],
        Outcome::Recorded {
            unchecked: false,
            ..
        }
    ));
    assert!(matches!(ack.outcomes[2], Outcome::Duplicate));
    assert_eq!(s.stats().ingest.slow_path, 3);
    block_on(s.shutdown()).unwrap();
    drop(s);

    // After a restart the key revised outside the window is read from the log again.
    let s = open();
    let ack = block_on(s.emit(&[num(g, 1, 9.0), num(g, 0, 1.0), num(g, 2, 4.0)])).unwrap();
    assert!(matches!(ack.outcomes[0], Outcome::Duplicate));
    assert!(matches!(ack.outcomes[1], Outcome::Duplicate));
    assert!(matches!(
        ack.outcomes[2],
        Outcome::Recorded {
            unchecked: false,
            ..
        }
    ));
    assert_eq!(s.stats().ingest.slow_path, 3);
    // Damage while the store runs, in the batch of the first readings: never read as "no such key".
    common::scanned(&s);
    flip(&w, &facts);
    let ack = block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
    assert!(
        matches!(
            ack.outcomes[0],
            Outcome::Recorded {
                unchecked: true,
                ..
            }
        ),
        "{:?}",
        ack.outcomes
    );
    assert_eq!(s.series_stats(g).unwrap().duplicates_unchecked, 1);
    assert_eq!(unreadable(&s), Some((1, 0, 0, 0)));
    // The unchecked reading is in the log now: a repeat is a duplicate of it.
    let ack = block_on(s.emit(&[num(g, 0, 1.0)])).unwrap();
    assert!(matches!(ack.outcomes[0], Outcome::Duplicate));
    block_on(s.shutdown()).unwrap();
    drop(s);

    // A start passes over the damaged region as lost (spec §3 Recovery rule 2): its facts are out of the log.
    // It passes over the damaged region, which no lost range records: health stays degraded (Q-755).
    let s = open();
    // A seeded start scans below its seed after the open returns (Q-1115).
    common::scanned(&s);
    assert_eq!(unreadable(&s), Some((0, 0, 0, 1)));
    let ack = block_on(s.emit(&[num(g, 1, 2.0)])).unwrap();
    assert!(
        matches!(
            ack.outcomes[0],
            Outcome::Recorded {
                unchecked: false,
                ..
            }
        ),
        "{:?}",
        ack.outcomes
    );
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_reading_that_leaves_the_window_before_its_call_is_acknowledged_is_still_found() {
    // At the adaptive batch-sync interval's floor and with the interval fixed at its ceiling (invariant I1: a call seen
    // acknowledged is shown by a lookup, whatever the interval).
    for (name, floor) in [
        ("left-before-acknowledged", Duration::from_millis(1)),
        ("left-before-acknowledged-ceiling", Duration::from_secs(1)),
    ] {
        left_before_acknowledged(name, floor);
    }
}

fn left_before_acknowledged(name: &str, floor: Duration) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    let w = World::new(name);
    let mut config = w.config();
    config.log.sync_interval_floor = floor;
    let s = block_on(kvik::Store::open(config)).unwrap();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    let armed = Arc::new(AtomicBool::new(false));
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    let hook_armed = armed.clone();
    w.fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
        let in_use = p
            .to_str()
            .is_some_and(|p| p.ends_with("-0000000000000001.open"));
        if in_use && hook_armed.swap(false, Ordering::SeqCst) {
            entered_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
        }
    })));
    armed.store(true, Ordering::SeqCst);
    // One call whose second reading moves the window an hour past its first: the first leaves the window while the
    // call is not yet in the log.
    let original = s.try_emit(&[num(g, 0, 1.0), num(g, 3_600, 2.0)]).unwrap();
    entered
        .recv_timeout(Duration::from_secs(5))
        .expect("the original's sync started");
    let mut duplicate = std::pin::pin!(s.try_emit(&[num(g, 0, 1.0)]).unwrap());
    let woken = Arc::new(common::Flag::default());
    assert!(common::poll_once(duplicate.as_mut(), &woken).is_pending());
    release.send(()).unwrap();
    assert_eq!(block_on(original).unwrap().recorded(), 2);
    assert_eq!(
        block_on(duplicate.as_mut()).unwrap().outcomes,
        vec![Outcome::Duplicate]
    );
    w.fs.set_sync_hook(None);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_consumer_behind_stays_behind_while_the_log_cannot_be_read_again() {
    let w = World::new("behind-reread-fails");
    let s = w.open();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![g])))).unwrap();
    for i in 0..2 {
        block_on(s.emit(&[num(g, i, i as f64)])).unwrap();
    }
    drain(&mut c);
    let unconfirmed: Vec<_> = (2..5)
        .map(|i| {
            block_on(s.emit(&[num(g, i, i as f64)]))
                .unwrap()
                .first()
                .unwrap()
        })
        .collect();
    block_on(s.shutdown()).unwrap();
    drop((c, s));
    let s = w.open();
    // The consumer resumes behind: its records are read from the log again, with a reader whose lease cannot be
    // created this once.
    w.fs.fail_nth(FaultOp::Create, "leases", 0, std::io::ErrorKind::Other);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let first = drain(&mut c);
    assert!(
        first
            .iter()
            .all(|d| !matches!(d.kind, DeliveryKind::Fact(_))),
        "nothing replayed while the read fails: {first:?}"
    );
    assert!(s.stats().delivery.refresh_errors >= 1);
    let replayed: Vec<_> = drain(&mut c)
        .into_iter()
        .filter_map(|d| match d.kind {
            DeliveryKind::Fact(f) => Some(f.position),
            _ => None,
        })
        .collect();
    assert_eq!(replayed, unconfirmed);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_fact_whose_earlier_facts_cannot_be_read_is_delivered_unchecked() {
    let w = World::new("delivered-unchecked");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let v = block_on(s.define_series(gauge("site/price/now").versioned(ChangedAtKind::Version)))
        .unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![v])))).unwrap();
    sealed(&w, 1);
    let version = |secs, value, c| Reading {
        changed_at: Some(c),
        ..num(v, secs, value)
    };
    block_on(s.emit(&[version(0, 1.0, 5)])).unwrap();
    let facts = sealed_holding(&w, &[1.0]);
    // An hour on, in event time and on the clock: the first key leaves both windows.
    w.clock.advance(Duration::from_secs(3_600));
    block_on(s.emit(&[version(3_600, 2.0, 5)])).unwrap();
    sealed(&w, 3);
    drain(&mut c);
    common::scanned(&s);
    flip(&w, &facts);
    // A lower version of the first key: outranked, but the fact that outranks it cannot be read.
    let ack = block_on(s.emit(&[version(0, 3.0, 3)])).unwrap();
    assert!(matches!(
        ack.outcomes[0],
        Outcome::Recorded {
            unchecked: true,
            ..
        }
    ));
    let delivered: Vec<_> = drain(&mut c)
        .into_iter()
        .filter(|d| matches!(d.kind, DeliveryKind::Fact(_)))
        .collect();
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0].flags.unchecked && !delivered[0].flags.outranked);
    assert_eq!(s.stats().delivery.unchecked, 1);
    assert_eq!(unreadable(&s), Some((1, 1, 0, 0)));
    block_on(s.shutdown()).unwrap();
}

/// The deliverer's reads of a key skip a region the process has found lost: the fact that outranked a later version is
/// gone, so the later version is delivered checked.
#[test]
fn a_fact_whose_earlier_facts_were_found_lost_is_delivered_checked() {
    let w = World::new("delivered-after-a-loss");
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let v = block_on(s.define_series(gauge("site/price/now").versioned(ChangedAtKind::Version)))
        .unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![v])))).unwrap();
    sealed(&w, 1);
    let version = |secs, value, c| Reading {
        changed_at: Some(c),
        ..num(v, secs, value)
    };
    block_on(s.emit(&[version(0, 1.0, 5)])).unwrap();
    let facts = sealed_holding(&w, &[1.0]);
    w.clock.advance(Duration::from_secs(3_600));
    block_on(s.emit(&[version(3_600, 2.0, 5)])).unwrap();
    sealed(&w, 3);
    drain(&mut c);
    common::scanned(&s);
    flip(&w, &facts);
    assert_eq!(s.losses().len(), 1);
    let ack = block_on(s.emit(&[version(0, 3.0, 3)])).unwrap();
    assert!(matches!(
        ack.outcomes[0],
        Outcome::Recorded {
            unchecked: false,
            ..
        }
    ));
    let delivered: Vec<_> = drain(&mut c)
        .into_iter()
        .filter(|d| matches!(d.kind, DeliveryKind::Fact(_)))
        .collect();
    assert_eq!(delivered.len(), 1);
    assert!(!delivered[0].flags.unchecked && !delivered[0].flags.outranked);
    assert_eq!(s.stats().delivery.unchecked, 0);
    block_on(s.shutdown()).unwrap();
}

/// Q-10447: over log damage a live compacted file serves, ingest and delivery both read the earlier fact from the
/// chunk: version `changed_at` of the key is checked at ingest and delivered checked, outranked when below the compacted
/// copy's 5, and nothing is counted unread.
fn over_compacted_damage(name: &str, changed_at: u64) {
    let w = World::new(name);
    let mut config = w.config();
    config.compaction.enabled = true;
    config.log.seal_interval = Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let v = block_on(s.define_series(gauge("site/price/now").versioned(ChangedAtKind::Version)))
        .unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![v])))).unwrap();
    sealed(&w, 1);
    let version = |secs, value, c| Reading {
        changed_at: Some(c),
        ..num(v, secs, value)
    };
    block_on(s.emit(&[version(0, 1.0, 5)])).unwrap();
    let facts = sealed_holding(&w, &[1.0]);
    w.clock.advance(Duration::from_secs(3_600));
    block_on(s.emit(&[version(3_600, 2.0, 5)])).unwrap();
    sealed(&w, 3);
    for _ in 0..4_000 {
        if s.stats().maintenance.rows_compacted >= 2 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        s.stats().maintenance.rows_compacted >= 2,
        "both facts compacted"
    );
    drain(&mut c);
    common::scanned(&s);
    flip(&w, &facts);
    let ack = block_on(s.emit(&[version(0, 3.0, changed_at)])).unwrap();
    assert!(
        matches!(
            ack.outcomes[0],
            Outcome::Recorded {
                unchecked: false,
                ..
            }
        ),
        "{:?}",
        ack.outcomes[0]
    );
    let delivered: Vec<_> = drain(&mut c)
        .into_iter()
        .filter(|d| matches!(d.kind, DeliveryKind::Fact(_)))
        .collect();
    assert_eq!(delivered.len(), 1);
    assert!(!delivered[0].flags.unchecked);
    assert_eq!(delivered[0].flags.outranked, changed_at < 5);
    assert_eq!(s.stats().delivery.unchecked, 0);
    assert_eq!(s.series_stats(v).unwrap().duplicates_unchecked, 0);
    assert_eq!(unreadable(&s), None);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_fact_outranked_by_a_compacted_copy_of_damaged_log_is_checked_at_ingest_and_delivery() {
    over_compacted_damage("delivered-over-compacted-damage", 3);
}

#[test]
fn a_fact_above_a_compacted_copy_of_damaged_log_is_delivered_checked_not_outranked() {
    over_compacted_damage("delivered-above-compacted-damage", 7);
}

#[test]
fn a_restart_across_several_parts_of_the_log_decides_as_before() {
    let w = World::new("restart-in-parts");
    let s = w.open();
    let ids: Vec<_> = (0..40)
        .map(|i| block_on(s.define_series(gauge(&format!("site/m{i}/power")))).unwrap())
        .collect();
    // More than two parts of 65,536 items, and fewer than the 262,144 positions after which a directory is written
    // before the stop (format A.18 Cadence): 100 minutes of one reading a second per series.
    for chunk in (0..6_000).collect::<Vec<i64>>().chunks(400) {
        let readings: Vec<Reading> = chunk
            .iter()
            .flat_map(|&t| ids.iter().map(move |&id| num(id, t, t as f64)))
            .collect();
        block_on(s.emit(&readings)).unwrap();
    }
    let recorded = s.series_stats(ids[7]).unwrap().recorded;
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = w.open();
    assert_eq!(s.series_stats(ids[7]).unwrap().recorded, recorded);
    let probe = [
        num(ids[0], 10, 10.0),
        num(ids[1], 3_000, 3_000.0),
        num(ids[2], 5_800, 5_800.0),
        num(ids[3], 10, 11.0),
        num(ids[4], 5_999, 1.0),
    ];
    let ack = block_on(s.emit(&probe)).unwrap();
    let got: Vec<bool> = ack
        .outcomes
        .iter()
        .map(|o| matches!(o, Outcome::Duplicate))
        .collect();
    assert_eq!(got, [true, true, true, false, false]);
    // The clean stop wrote a series directory through the mark, so the start is seeded and its decision windows
    // hold no fact at or below each series' latest `t`: every probe reads its key from the log (spec §3 Order of a
    // start, seeded start). A start from the whole log finds the two recent ones in its windows.
    let seeded = s.stats().ingest.start_seeded;
    assert!(seeded);
    assert_eq!(s.stats().ingest.slow_path, 5);
    block_on(s.shutdown()).unwrap();
}

#[test]
fn an_evaluation_without_its_facts_is_counted_although_it_delivers_nothing() {
    let w = World::new("evaluation-unchecked");
    let mut config = w.config();
    config.log.seal_interval = Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel {
        series: Select::Ids(vec![g]),
        operator: None,
        condition: Some(kvik::Condition::above(10.0)),
    }))
    .unwrap();
    sealed(&w, 1);
    block_on(s.emit(&[num(g, 0, 20.0)])).unwrap();
    let facts = sealed_holding(&w, &[20.0]);
    drain(&mut c);
    // An hour on, a reading without a value: the live-state fact is the first, before the window.
    w.clock.advance(Duration::from_secs(3_600));
    block_on(s.emit(&[num(g, 3_600, f64::NAN)])).unwrap();
    sealed(&w, 3);
    drain(&mut c);
    assert_eq!(s.stats().delivery.evaluations_unchecked, 0);
    common::scanned(&s);
    flip(&w, &facts);
    block_on(s.emit(&[num(g, 3_601, f64::NAN)])).unwrap();
    let ds = drain(&mut c);
    assert!(
        ds.iter()
            .all(|d| !matches!(d.kind, DeliveryKind::Trigger(_))),
        "{ds:?}"
    );
    assert!(s.stats().delivery.evaluations_unchecked >= 1);
    assert!(unreadable(&s).is_some_and(|(_, _, e, _)| e >= 1));
    block_on(s.shutdown()).unwrap();
}

#[test]
fn a_region_a_consumers_read_meets_after_the_open_is_counted() {
    let w = World::new("reread-region");
    let mut config = w.config();
    config.log.seal_interval = Duration::from_millis(20);
    let open = || block_on(Store::open(config.clone())).unwrap();
    let s = open();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![g])))).unwrap();
    drain(&mut c);
    sealed(&w, 1);
    block_on(s.emit(&[num(g, 0, 1.0), num(g, 1, 2.0)])).unwrap();
    let facts = sealed_holding(&w, &[1.0, 2.0]);
    block_on(s.emit(&[num(g, 2, 3.0)])).unwrap();
    block_on(s.shutdown()).unwrap();
    drop((c, s));
    let s = open();
    assert_eq!(unreadable(&s), None);
    // Damage after the open, in records the consumer has still to be sent: its read of the log passes over it.
    common::scanned(&s);
    flip(&w, &facts);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    drain(&mut c);
    assert_eq!(s.stats().delivery.regions_unread, 1);
    assert!(unreadable(&s).is_some_and(|(_, _, _, r)| r >= 1));
    block_on(s.shutdown()).unwrap();
}

/// Q-929: a region a consumer's read met counts until a scanning reader of the process reports it; then the damage is
/// `DataLost`, not `LocalDataUnreadable`.
#[test]
fn a_region_a_consumer_met_first_is_no_longer_counted_once_the_process_reports_it() {
    let w = World::new("consumer-first");
    let mut config = w.config();
    config.log.seal_interval = Duration::from_millis(20);
    let open = || block_on(Store::open(config.clone())).unwrap();
    let s = open();
    let g = block_on(s.define_series(gauge("site/meter/power"))).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![g])))).unwrap();
    drain(&mut c);
    sealed(&w, 1);
    // Older than the live read's first look back from now, so a take's resync reads the live fact alone and decides
    // nothing unchecked whether or not the deliverer has taken the reopened log yet.
    block_on(s.emit(&[num(g, -2000, 1.0), num(g, -1999, 2.0)])).unwrap();
    let facts = sealed_holding(&w, &[1.0, 2.0]);
    block_on(s.emit(&[num(g, 0, 3.0)])).unwrap();
    block_on(s.shutdown()).unwrap();
    drop((c, s));
    let s = open();
    common::scanned(&s);
    flip(&w, &facts);
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    drain(&mut c);
    assert!(unreadable(&s).is_some_and(|(_, _, _, r)| r >= 1));
    // The store's own reader reads the kept log at its first query and finds the region (Q-928).
    let _ = s
        .reader()
        .facts(g, common::at(-3000)..common::at(10), kvik::View::History)
        .unwrap()
        .count();
    assert_eq!(unreadable(&s), None);
    // The log's own check of the sealed segment may name it as well (`SegmentDamaged`).
    let health = s.health();
    assert!(
        matches!(&health, Health::Degraded { reasons } if reasons.iter().all(|r| matches!(r, Reason::DataLost(_) | Reason::SegmentDamaged { .. })) && reasons.iter().any(|r| matches!(r, Reason::DataLost(_)))),
        "{health:?}"
    );
    block_on(s.shutdown()).unwrap();
}

/// Two versions of a key, the later one outranked, read back from the log for a consumer behind: the flags of the
/// second, `damage` having been done to the first before.
fn read_back_behind(name: &str, damage: bool) -> kvik::DeliveryFlags {
    let mut w = World::new(name);
    w.delivery_records = Some(4);
    w.consumer_queue = Some(2);
    // Log-only premise: a compacted copy would still hold the damaged or removed facts (spec §8 Corrupt block).
    let mut config = w.config();
    config.compaction.enabled = false;
    config.log.seal_interval = Duration::from_millis(20);
    let s = block_on(Store::open(config)).unwrap();
    let v = block_on(s.define_series(gauge("site/price/now").versioned(ChangedAtKind::Version)))
        .unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    block_on(c.route(Funnel::facts(Select::Ids(vec![v])))).unwrap();
    sealed(&w, 1);
    let version = |secs, value, c| Reading {
        changed_at: Some(c),
        ..num(v, secs, value)
    };
    block_on(s.emit(&[version(0, 1.0, 5)])).unwrap();
    let facts = sealed_holding(&w, &[1.0]);
    w.clock.advance(Duration::from_secs(3_600));
    block_on(s.emit(&[version(3_600, 2.0, 5)])).unwrap();
    sealed(&w, 3);
    drain(&mut c);
    common::scanned(&s);
    if damage {
        flip(&w, &facts);
    }
    // Past the queue and the records kept.
    for i in 1..10 {
        block_on(s.emit(&[version(3_600 + i, 2.0, 5)])).unwrap();
    }
    block_on(s.emit(&[version(0, 3.0, 3)])).unwrap();
    for i in 10..30 {
        block_on(s.emit(&[version(3_600 + i, 2.0, 5)])).unwrap();
    }
    let got = drain(&mut c);
    let flags = got
        .iter()
        .find_map(|d| match &d.kind {
            DeliveryKind::Fact(f) if f.t == num(v, 0, 0.0).t => Some(d.flags),
            _ => None,
        })
        .expect("the version was delivered");
    assert_eq!(got.len(), 30);
    assert!(flags.replayed, "not read back: {flags:?}");
    drop(c);
    block_on(s.shutdown()).unwrap();
    flags
}

#[test]
fn a_versioned_fact_read_back_for_a_consumer_behind_keeps_its_outranked_and_unchecked_flags() {
    let whole = read_back_behind("read-back-whole", false);
    assert!(whole.outranked && !whole.unchecked, "{whole:?}");
    let damaged = read_back_behind("read-back-damaged", true);
    assert!(!damaged.outranked && damaged.unchecked, "{damaged:?}");
}
