//! The hot path's disk ladder through the store (design retention-local-cold §3): notices and warnings are reasons
//! only, with hysteresis, and the estimator's samples survive a reopen.

use std::path::Path;
use std::time::Duration;

use kvik_log::fs::{Fs, MemFs};

use super::low_mark_tests::block_on;
use crate::LogConfig;
use crate::config::{DiskLow, Limits};
use crate::env::{Env, ManualClock};
use crate::health::{FillLevel, Health, PathKind, Reason};
use crate::time::Timestamp;
use crate::{Store, StoreConfig};

const TOTAL: u64 = 1_000_000_000;

fn open(fs: &MemFs, clock: &ManualClock) -> Store {
    let mut env = Env::test(clock.clone());
    env.fs = std::sync::Arc::new(fs.clone());
    let limits = Limits {
        disk_low: DiskLow {
            fraction: 0.05,
            bytes: 1_000,
        },
        disk_critical: 100,
        ..Limits::default()
    };
    block_on(Store::open(
        StoreConfig::new("ladder", "Etc/UTC")
            .create_if_missing(true)
            .log(LogConfig {
                segment_size: 16 << 20,
                ..LogConfig::default()
            })
            .limits(limits)
            .env(env),
    ))
    .unwrap()
}

fn setup() -> (MemFs, ManualClock, Store) {
    let fs = MemFs::new();
    fs.set_total_space(TOTAL);
    fs.set_free_space(TOTAL / 2);
    let clock = ManualClock::new(Timestamp(1_767_225_600_000_000_000));
    let store = open(&fs, &clock);
    segment_landed(&fs);
    (fs, clock, store)
}

/// The first 16 MiB segment is created in the background and charged to the free space; the tests set absolute
/// free-space levels, so they wait for it first.
fn segment_landed(fs: &MemFs) {
    let landed = TOTAL / 2 - (16 << 20);
    let read = || fs.space(Path::new(".")).unwrap().free;
    for _ in 0..6000 {
        let before = read();
        std::thread::sleep(Duration::from_millis(20));
        if before <= landed && read() == before {
            return;
        }
    }
    panic!("the first segment did not land");
}

fn filling(store: &Store) -> Option<(FillLevel, bool)> {
    let h = store.health();
    let attention = h.needs_attention();
    match h {
        Health::Degraded { reasons } => reasons.into_iter().find_map(|r| match r {
            Reason::DiskFilling { level, paths, .. } => {
                assert_eq!(paths, vec![PathKind::Hot]);
                Some((level, attention))
            }
            _ => None,
        }),
        _ => None,
    }
}

fn at_used(fs: &MemFs, store: &Store, permille: u64) -> Option<(FillLevel, bool)> {
    let free = TOTAL - TOTAL / 1000 * permille;
    fs.set_free_space(free);
    assert_eq!(
        fs.space(Path::new(".")).unwrap().free,
        free,
        "a write landed"
    );
    super::reasons::tests::agree(store.writer().unwrap());
    filling(store)
}

#[test]
fn fraction_levels_trigger_and_clear_with_two_points_of_hysteresis() {
    let (fs, _clock, store) = setup();
    assert_eq!(at_used(&fs, &store, 799), None);
    assert!(!store.health().needs_attention());
    assert_eq!(at_used(&fs, &store, 800), Some((FillLevel::Notice, false)));
    assert_eq!(at_used(&fs, &store, 900), Some((FillLevel::Warning, true)));
    assert_eq!(at_used(&fs, &store, 881), Some((FillLevel::Warning, true)));
    assert_eq!(at_used(&fs, &store, 879), Some((FillLevel::Notice, false)));
    assert_eq!(at_used(&fs, &store, 781), Some((FillLevel::Notice, false)));
    assert_eq!(at_used(&fs, &store, 779), None);
    assert!(matches!(store.health(), Health::Ok));
}

#[test]
fn a_notice_or_warning_leaves_the_writer_writable() {
    let (fs, _clock, store) = setup();
    assert_eq!(at_used(&fs, &store, 950), Some((FillLevel::Warning, true)));
    assert!(matches!(store.health(), Health::Degraded { .. }));
    assert!(store.tick().is_ok());
}

#[test]
fn the_low_mark_is_listed_instead_of_a_warning() {
    let fs = MemFs::new();
    fs.set_total_space(TOTAL);
    fs.set_free_space(TOTAL / 25);
    let clock = ManualClock::new(Timestamp(1_767_225_600_000_000_000));
    let store = open(&fs, &clock);
    for _ in 0..2000 {
        if matches!(store.health(), Health::Degraded { ref reasons } if reasons.iter().any(|r| matches!(r, Reason::DiskLow { .. })))
        {
            break;
        }
        clock.advance(Duration::from_secs(1));
        let _ = store.tick();
        std::thread::sleep(Duration::from_millis(5));
    }
    let Health::Degraded { reasons } = store.health() else {
        panic!("not degraded")
    };
    assert!(reasons.iter().any(|r| matches!(r, Reason::DiskLow { .. })));
    assert!(
        !reasons
            .iter()
            .any(|r| matches!(r, Reason::DiskFilling { .. }))
    );
}

/// Free space falls 20 MB a day: after five days the estimate gives (free − low mark) / rate ≈ 22 days.
fn grow(fs: &MemFs, clock: &ManualClock, store: &Store, from_hour: u64, hours: u64) {
    grow_by(fs, clock, from_hour, hours, || {
        let _ = store.health();
    });
}

/// `look` is called once in each hour. The space is set before the hour begins, since the store's own thread may take
/// the hour's sample first.
fn grow_by(fs: &MemFs, clock: &ManualClock, from_hour: u64, hours: u64, look: impl Fn()) {
    let set = |h: u64| fs.set_free_space(600_000_000 - h / 24 * 20_000_000);
    set(from_hour);
    for h in from_hour..from_hour + hours {
        look();
        set(h + 1);
        clock.advance(Duration::from_secs(3600));
    }
}

#[test]
fn days_left_gives_a_notice_once_three_days_are_complete_and_clears_when_growth_stops() {
    let (fs, clock, store) = setup();
    grow(&fs, &clock, &store, 0, 24 * 3);
    assert_eq!(filling(&store), None, "under three complete days");
    grow(&fs, &clock, &store, 24 * 3, 24 * 3);
    assert_eq!(filling(&store), Some((FillLevel::Notice, false)));
    let p = store.stats().disk.paths;
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].growth_per_day, Some(20_000_000));
    let d = p[0].days_left.unwrap();
    assert!((15.0..30.0).contains(&d), "{d}");
    assert_eq!(p[0].same_device_as_hot, Some(true));
}

#[test]
fn samples_survive_a_reopen() {
    let (fs, clock, store) = setup();
    grow(&fs, &clock, &store, 0, 24 * 6);
    let before = store.stats().disk.paths[0].growth_per_day;
    assert!(before.is_some());
    drop(store);
    let store = open(&fs, &clock);
    assert_eq!(store.stats().disk.paths[0].growth_per_day, before);
}

#[test]
fn an_unknown_total_still_reaches_a_days_notice_from_free_bytes() {
    let fs = MemFs::new();
    fs.set_free_space(TOTAL / 2);
    let clock = ManualClock::new(Timestamp(1_767_225_600_000_000_000));
    let store = open(&fs, &clock);
    segment_landed(&fs);
    grow(&fs, &clock, &store, 0, 24 * 6);
    assert_eq!(filling(&store), Some((FillLevel::Notice, false)));
    assert_eq!(store.stats().disk.paths[0].growth_per_day, Some(20_000_000));
}

#[test]
fn samples_do_not_carry_over_when_the_generation_changes() {
    let key = |generation| crate::disk::samples_key(Path::new("d"), Some(1), generation, true);
    assert_ne!(key(1), key(2));
    assert_ne!(
        key(1),
        crate::disk::samples_key(Path::new("d"), Some(1), 1, false)
    );
}

/// The level the status file's reasons give, asked again while the store's own thread is at a look.
fn hook_filling(store: &Store) -> Option<FillLevel> {
    let sources = &store.writer().unwrap().sources;
    for _ in 0..200 {
        let level = sources.kept().unwrap().into_iter().find_map(|r| match r {
            Reason::DiskFilling { level, .. } => Some(level),
            _ => None,
        });
        if level.is_some() {
            return level;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

#[test]
fn after_a_reopen_the_status_file_lists_the_days_notice_before_any_caller_looks() {
    let (fs, clock, store) = setup();
    grow(&fs, &clock, &store, 0, 24 * 6);
    assert_eq!(filling(&store), Some((FillLevel::Notice, false)));
    drop(store);
    let store = open(&fs, &clock);
    assert_eq!(hook_filling(&store), Some(FillLevel::Notice));
    super::reasons::tests::agree(store.writer().unwrap());
}

#[test]
fn a_store_nobody_asks_for_health_still_lists_its_days_notice() {
    let (fs, clock, store) = setup();
    let sources = store.writer().unwrap().sources.clone();
    grow_by(&fs, &clock, 0, 24 * 6, || {
        let _ = sources.kept();
    });
    assert_eq!(hook_filling(&store), Some(FillLevel::Notice));
}
