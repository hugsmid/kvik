//! Damage below the seed found after the open (Q-1115 (b)), what meets it before the scan does (Q-928), and the seed's
//! own checks (Q-1116).

use std::sync::Arc;

use kvik_log::directory::Family;
use kvik_log::fs::FaultOp;

use super::super::{PROBE, Probe};
use super::world::*;
use crate::config::ReaderConfig;
use crate::consume::{DeliveryKind, Select, Start};
use crate::durable::scan::{Gate, SCAN_GATES};
use crate::health::{Health, LossKind, LossReport, Reason};
use crate::read::View;
use crate::time::{TimeRange, Timestamp};
use crate::types::{Outcome, Position, SeriesId};
use crate::{Reader, Store};

fn all() -> TimeRange {
    TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    }
}

fn data_lost(store: &Store) -> Vec<LossReport> {
    store
        .losses()
        .into_iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .collect()
}

/// A store with three sealed segments of facts of every series and a consumer that confirmed none, shut down
/// cleanly with a series directory through its newest batch; the first fact batch, in the oldest sealed segment, is
/// then damaged.
fn damaged_below_the_seed() -> World {
    damaged_below_the_seed_with(false)
}

/// As [`damaged_below_the_seed`]; if `compacted`, the compaction job has compacted the oldest sealed segment before
/// the shutdown, so a live compacted file holds the damaged batch.
fn damaged_below_the_seed_with(compacted: bool) -> World {
    let mut w = World::with_compaction(compacted);
    w.step(&Step::Route(0, 0));
    for round in 0..3u8 {
        for k in 0..4u8 {
            w.step(&Step::Emit(
                vec![
                    (1, 0, k, 0, false),
                    (2, 0, k, round, false),
                    (3, 0, k, 0, false),
                ],
                false,
            ));
            w.step(&Step::Advance(1));
        }
        w.step(&Step::Seal);
    }
    w.step(&Step::Emit(vec![(1, 0, 5, 0, false)], false));
    w.shut();
    if compacted {
        // A job that saw a seal's skew mid-run can stay idle (Q-11655); one opened after the skew compacts at once.
        w.reopen();
        compacted_through(w.store(), 12);
        w.shut();
    }
    assert!(sealed(&w.fs, &w.dir) >= 3);
    write_directory(&w.env, &w.dir, newest_batch(&w.env, &w.dir));
    assert_eq!(damage(&w.fs, &w.env, &w.dir, 0), vec![1, 2, 3]);
    w
}

/// Opens `w`'s store with its background scan held until the gate returned opens.
fn open_held(w: &World) -> (Store, Arc<Gate>) {
    let gate = Arc::new(Gate::default());
    SCAN_GATES
        .lock()
        .unwrap()
        .insert(w.dir.clone(), gate.clone());
    let env = env_on(&w.fs, &w.clock, w.boot);
    let store = open_with(&w.dir, &env, false, w.compacting);
    (store, gate)
}

/// Waits until the compaction job of `store` has compacted `rows` facts.
fn compacted_through(store: &Store, rows: u64) {
    for _ in 0..4_000 {
        if store.stats().maintenance.rows_compacted >= rows {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!(
        "fewer than {rows} facts compacted: {:?}",
        store.stats().maintenance
    );
}

fn history(store: &Store, series: u32) -> usize {
    store
        .reader()
        .facts(SeriesId(series), all(), View::History)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .len()
}

#[test]
fn damage_below_the_seed_is_reported_once_the_scan_ends_and_the_next_start_reads_the_whole_log() {
    let w = damaged_below_the_seed();
    let (store, gate) = open_held(&w);
    let stats = store.stats().ingest;
    assert!(stats.start_seeded && stats.start_scanning);
    assert!(data_lost(&store).is_empty());
    gate.open();
    store.writer().unwrap().wait_scan();
    let found = data_lost(&store);
    assert_eq!(found.len(), 1);
    assert!(!found[0].recorded);
    assert!(!store.stats().ingest.start_scanning);
    block_on(store.shutdown()).unwrap();
    // The fold broke (Q-1002): no directory is left to seed the next start.
    assert!(kvik_log::directory::generations(&*w.env.fs, &w.dir, Family::Series).is_empty());
    let next = open(&w.dir, &env_on(&w.fs, &w.clock, w.boot), false);
    assert!(!next.stats().ingest.start_seeded);
    let again = data_lost(&next);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].identity, found[0].identity);
    block_on(next.shutdown()).unwrap();
}

/// Spec §6 lost range, Q-10445: damage below the seed whose positions a live compacted file holds is read from the
/// copy. A seeded start reads every fact and reports no loss, before the scan, after it and at the next start.
#[test]
fn damage_below_the_seed_a_compacted_copy_holds_is_read_from_the_copy_and_reported_by_no_start() {
    let w = damaged_below_the_seed_with(true);
    let (store, gate) = open_held(&w);
    assert!(store.stats().ingest.start_seeded);
    assert_eq!(history(&store, 1), 13);
    assert!(data_lost(&store).is_empty());
    gate.open();
    store.writer().unwrap().wait_scan();
    assert!(data_lost(&store).is_empty());
    assert_eq!(history(&store, 1), 13);
    block_on(store.shutdown()).unwrap();
    let next = open_with(&w.dir, &env_on(&w.fs, &w.clock, w.boot), false, true);
    assert!(data_lost(&next).is_empty());
    assert_eq!(history(&next, 1), 13);
    block_on(next.shutdown()).unwrap();
}

/// Q-2870: the void outlives a removal of the series directories that fails on every attempt.
#[test]
fn a_removal_of_voided_series_directories_failing_every_time_still_makes_the_next_start_read_the_whole_log()
 {
    let w = damaged_below_the_seed();
    for _ in 0..10_000 {
        w.fs.fail_nth(FaultOp::Remove, "series-", 0, std::io::ErrorKind::Other);
    }
    let (store, gate) = open_held(&w);
    assert!(store.stats().ingest.start_seeded);
    gate.open();
    store.writer().unwrap().wait_scan();
    let found = data_lost(&store);
    assert_eq!(found.len(), 1);
    block_on(store.shutdown()).unwrap();
    assert!(!kvik_log::directory::generations(&*w.env.fs, &w.dir, Family::Series).is_empty());
    let next = open(&w.dir, &env_on(&w.fs, &w.clock, w.boot), false);
    assert!(!next.stats().ingest.start_seeded);
    let again = data_lost(&next);
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].identity, found[0].identity);
    block_on(next.shutdown()).unwrap();
}

fn reader_on(w: &World) -> Reader {
    Reader::open(ReaderConfig::new(&w.dir).env(env_on(&w.fs, &w.clock, w.boot))).unwrap()
}

fn reader_seed(r: &Reader) -> Option<Position> {
    r.durable()?.ok()?.seeded_through()
}

fn reader_data_lost(r: &Reader) -> Vec<LossReport> {
    r.losses()
        .into_iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .collect()
}

/// Q-2900: the marker voids the directory for a reader as it does for the start.
#[test]
fn a_reader_opened_with_a_voided_series_directory_on_disk_reads_the_whole_log_and_reports_the_loss()
{
    let w = damaged_below_the_seed();
    w.fs.fail_nth(FaultOp::Remove, "series-", 0, std::io::ErrorKind::Other);
    assert!(kvik_log::directory::void_series(&*w.env.fs, &w.dir).is_err());
    assert!(kvik_log::directory::series_voided(&*w.env.fs, &w.dir));
    assert!(!kvik_log::directory::generations(&*w.env.fs, &w.dir, Family::Series).is_empty());
    let r = reader_on(&w);
    let seen = reader_data_lost(&r);
    assert_eq!(reader_seed(&r), None);
    assert_eq!(seen.len(), 1);
}

/// Q-2900 with Q-2870: a reader opened between two starts, every removal of the voided directory having failed.
#[test]
fn a_reader_opened_between_starts_whose_void_removal_failed_every_time_reports_the_loss_the_start_found()
 {
    let w = damaged_below_the_seed();
    for _ in 0..10_000 {
        w.fs.fail_nth(FaultOp::Remove, "series-", 0, std::io::ErrorKind::Other);
    }
    let (store, gate) = open_held(&w);
    gate.open();
    store.writer().unwrap().wait_scan();
    let found = data_lost(&store);
    assert_eq!(found.len(), 1);
    block_on(store.shutdown()).unwrap();
    assert!(kvik_log::directory::series_voided(&*w.env.fs, &w.dir));
    assert!(!kvik_log::directory::generations(&*w.env.fs, &w.dir, Family::Series).is_empty());
    let r = reader_on(&w);
    let seen = reader_data_lost(&r);
    assert_eq!(reader_seed(&r), None);
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].identity, seen[0].first, seen[0].last),
        (found[0].identity, found[0].first, found[0].last)
    );
    let next = open(&w.dir, &env_on(&w.fs, &w.clock, w.boot), false);
    assert!(!next.stats().ingest.start_seeded);
    assert_eq!(data_lost(&next).len(), 1);
    block_on(next.shutdown()).unwrap();
}

#[test]
fn a_read_that_meets_damage_below_the_seed_before_the_scan_reports_it_and_the_scan_completes_the_report()
 {
    let w = damaged_below_the_seed();
    let (store, gate) = open_held(&w);
    let facts = store
        .reader()
        .facts(SeriesId(1), all(), View::History)
        .unwrap()
        .collect::<Vec<_>>();
    assert!(facts.iter().all(Result::is_ok));
    assert_eq!(facts.len(), 12);
    let found = data_lost(&store);
    assert_eq!(found.len(), 1);
    assert!(store.stats().ingest.start_scanning);
    gate.open();
    store.writer().unwrap().wait_scan();
    let after = data_lost(&store);
    assert_eq!(after.len(), 1);
    assert_eq!(
        (after[0].identity, after[0].first, after[0].last),
        (found[0].identity, found[0].first, found[0].last)
    );
    // The scan read the batch after the region, as the start from the whole log does.
    assert!(after[0].commit_time_after.is_some());
    block_on(store.shutdown()).unwrap();
}

#[test]
fn a_replay_of_a_lost_fact_decided_before_the_scan_meets_the_damage_and_is_recorded_unchecked() {
    let w = damaged_below_the_seed();
    let (store, gate) = open_held(&w);
    let lost = to_readings(T0, &[(1, 0, 0, 0, false)]);
    let ack = block_on(store.emit(&lost)).unwrap();
    assert!(matches!(
        ack.outcomes[..],
        [Outcome::Recorded {
            unchecked: true,
            ..
        }]
    ));
    gate.open();
    store.writer().unwrap().wait_scan();
    assert_eq!(data_lost(&store).len(), 1);
    block_on(store.shutdown()).unwrap();
}

#[test]
fn a_consumer_behind_the_seed_that_meets_its_damage_before_the_scan_skips_it_and_the_scan_reports_it()
 {
    let w = damaged_below_the_seed();
    let (store, gate) = open_held(&w);
    let mut c = block_on(store.consumer(CONSUMERS[0], Start::Now, Select::None)).unwrap();
    let mut facts = Vec::new();
    while let Ok(Some(d)) = c.try_next() {
        let _ = block_on(c.confirm(d.id));
        if let DeliveryKind::Fact(f) = d.kind {
            facts.push(f.position);
        }
    }
    // Every fact but the damaged batch's three; a region a consumer meets first is counted, not reported (Q-928).
    assert_eq!(facts.len(), 3 * 4 * 3 + 1 - 3);
    assert!(data_lost(&store).is_empty());
    assert!(
        matches!(store.health(), Health::Degraded { reasons } if reasons.iter().any(|r| matches!(r,
            Reason::LocalDataUnreadable { regions, .. } if *regions > 0)))
    );
    gate.open();
    store.writer().unwrap().wait_scan();
    let found = data_lost(&store);
    assert_eq!(found.len(), 1);
    let lost = found[0].first.unwrap()..=found[0].last.unwrap();
    assert!(facts.iter().all(|p| !lost.contains(p)));
    drop(c);
    block_on(store.shutdown()).unwrap();
}

#[test]
fn a_registry_file_behind_the_seed_makes_the_start_read_the_whole_log() {
    let mut w = World::new();
    w.step(&Step::Emit(vec![(1, 0, 1, 0, false)], false));
    w.shut();
    write_directory(&w.env, &w.dir, newest_batch(&w.env, &w.dir));
    let store_id = kvik_log::store::read_descriptor(&*w.env.fs, &w.dir)
        .unwrap()
        .store_id;
    let (_, mut file) = kvik_log::registry::read_latest(&*w.env.fs, &w.dir, &store_id)
        .unwrap()
        .unwrap();
    let keep = file.entries.len() - 1;
    file.entries.truncate(keep);
    file.through = file.entries.last().map_or(0, |(s, _, _)| *s);
    kvik_log::registry::write(&*w.env.fs, &w.dir, store_id, w.clock.wall().0, &file).unwrap();
    PROBE.set(Probe::default());
    let store = open(&w.dir, &env_on(&w.fs, &w.clock, w.boot), false);
    assert!(!store.stats().ingest.start_seeded);
    assert!(store.series(SeriesId(3)).is_ok());
    block_on(store.shutdown()).unwrap();
}
