//! Configuration values at the edges of their types: each opens a store or a reader that works, or is refused with an
//! error that names its key, alike on both backends. Run in both builds, as `edge_values.rs`.

mod common;
#[path = "edge_config/property.rs"]
mod property;

use std::time::Duration;

use common::durable::{gauge, num};
use common::{BACKENDS, at, block_on, config_on, forget_env, reader_on, start, store_on};
use kvik::env::ManualClock;
use kvik::{
    Backend, CompactionConfig, ConsumerError, EmitError, Health, MarkSync, OpenError, Reader,
    ReaderConfig, ReplayMax, Select, SeriesId, Start, Store, StoreConfig, TimeRange, Timestamp,
    View, Wait,
};

const LONGEST: Duration = Duration::from_nanos(i64::MAX as u64);
const PAST: Duration = Duration::from_nanos(i64::MAX as u64 + 1);
const NS: Duration = Duration::from_nanos(1);
const LEAST_COPY_WAIT: Duration = Duration::from_secs(600);

type Set = Box<dyn Fn(&mut StoreConfig)>;
type SetReader = Box<dyn Fn(ReaderConfig) -> ReaderConfig>;

fn of<T: Copy + 'static>(set: fn(&mut StoreConfig, T), values: &[T]) -> Vec<Set> {
    let one = |v: &T| {
        let v = *v;
        Box::new(move |c: &mut StoreConfig| set(c, v)) as Set
    };
    values.iter().map(one).collect()
}

fn open(b: Backend, name: &str, set: &Set) -> Result<(Store, ManualClock), OpenError> {
    let clock = ManualClock::new(start());
    let mut c = config_on(b, name, &clock);
    set(&mut c);
    block_on(Store::open(c)).map(|s| (s, clock))
}

/// Defines a series, takes a reading, reads it back, runs the timers and stops: the store works.
fn used(what: &str, s: &Store, clock: &ManualClock) -> SeriesId {
    let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
    let ack = block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    assert_eq!(ack.refused().count(), 0, "{what}");
    clock.advance(Duration::from_secs(5));
    s.tick().unwrap();
    let all = TimeRange::new(Timestamp::MIN, Timestamp(i64::MAX));
    let facts = s.reader().facts(id, all, View::Current).unwrap();
    assert_eq!(facts.count(), 1, "{what}");
    assert!(!matches!(s.health(), Health::ReadOnly { .. }), "{what}");
    block_on(s.shutdown()).unwrap();
    id
}

/// Keys with values each out of range.
fn out_of_range() -> Vec<(&'static str, Vec<Set>)> {
    vec![
        (
            "log.segment_size",
            of(
                |c, v| c.log.segment_size = v,
                &[
                    0,
                    1,
                    (16 << 20) - 4_096,
                    (16 << 20) + 1,
                    (1 << 30) + 4_096,
                    u64::MAX,
                ],
            ),
        ),
        (
            "log.seal_interval",
            of(
                |c, v| c.log.seal_interval = v,
                &[Duration::ZERO, PAST, Duration::MAX],
            ),
        ),
        (
            "log.max_batch_bytes",
            of(
                |c, v| c.log.max_batch_bytes = v,
                &[0, 1, (64 << 10) - 1, (8 << 20) + 1, u64::MAX],
            ),
        ),
        (
            "log.mark_sync",
            of(
                |c, v| c.log.mark_sync = MarkSync::Interval(v),
                &[Duration::ZERO, PAST, Duration::MAX],
            ),
        ),
        (
            "limits.ingest_queue",
            of(|c, v| c.limits.ingest_queue = v, &[0, 1, 1_023]),
        ),
        (
            "limits.ingest_queue_bytes",
            of(
                |c, v| c.limits.ingest_queue_bytes = v,
                &[0, 1, (8 << 20) - 1],
            ),
        ),
        (
            "limits.disk_low",
            of(
                |c, v| c.limits.disk_low.fraction = v,
                &[
                    -f64::MIN_POSITIVE,
                    -1.0,
                    1.0,
                    f64::MAX,
                    f64::NAN,
                    f64::INFINITY,
                ],
            ),
        ),
        (
            "limits.future_tolerance",
            of(|c, v| c.limits.future_tolerance = v, &[PAST, Duration::MAX]),
        ),
        (
            "limits.default_lateness_bound",
            of(
                |c, v| c.limits.default_lateness_bound = v,
                &[Duration::ZERO, PAST, Duration::MAX],
            ),
        ),
        (
            "limits.max_consumers",
            of(|c, v| c.limits.max_consumers = v, &[65_537, usize::MAX]),
        ),
        (
            "limits.consumer_queue",
            of(|c, v| c.limits.consumer_queue = v, &[0]),
        ),
        (
            "tiers.cold",
            of(|c, v: &str| c.tiers.cold = Some(v.into()), &["", "cold"]),
        ),
        (
            "limits.window_memory",
            of(|c, v| c.limits.window_memory = v, &[0, 1, 4_095]),
        ),
        (
            "limits.delivery_memory",
            of(|c, v| c.limits.delivery_memory = v, &[0, 1, 65_535]),
        ),
        (
            "scrub.period",
            of(
                |c, v| c.scrub.period = Some(v),
                &[
                    Duration::ZERO,
                    NS,
                    Duration::from_secs(86_400) - NS,
                    PAST,
                    Duration::MAX,
                ],
            ),
        ),
        (
            "compaction.run_bytes",
            of(|c, v| c.compaction.run_bytes = v, &[0]),
        ),
        (
            "query_slots",
            of(|c, v| c.query_slots = Some(v), &[0, 1_025, u32::MAX]),
        ),
        (
            "repair.resend_wait",
            of(|c, v| c.repair.resend_wait = v, &[PAST, Duration::MAX]),
        ),
        (
            "repair.lost_tries",
            of(|c, v| c.repair.lost_tries = v, &[0]),
        ),
        (
            "repair.suspect_after",
            of(|c, v| c.repair.suspect_after = v, &[0]),
        ),
        (
            "repair.suspect_within",
            of(|c, v| c.repair.suspect_within = v, &[PAST, Duration::MAX]),
        ),
        (
            "repair.copy_wait",
            of(
                |c, (wait, lost_over)| {
                    c.repair.copy_wait = wait;
                    c.repair.lost_over = lost_over;
                },
                &[
                    (Duration::ZERO, Duration::ZERO),
                    (LEAST_COPY_WAIT - NS, Duration::ZERO),
                    (LEAST_COPY_WAIT, LEAST_COPY_WAIT),
                    (Duration::MAX, Duration::MAX),
                ],
            ),
        ),
        (
            "maintenance.cpu_share",
            of(
                |c, v| c.maintenance.cpu_share = Some(v),
                &[0.0, -1.0, 1.0 + f64::EPSILON, f64::NAN, f64::INFINITY],
            ),
        ),
        (
            "maintenance.io_rate",
            of(|c, v| c.maintenance.io_rate = v, &[0, 1, (128 << 10) - 1]),
        ),
        (
            "maintenance.memory",
            of(|c, v| c.maintenance.memory = v, &[0, 1, (8 << 20) - 1]),
        ),
        (
            "conditions.replay_max",
            of(
                |c, v| c.conditions.replay_max.span = v,
                &[Duration::ZERO, PAST, Duration::MAX],
            ),
        ),
        (
            "conditions.checkpoint_interval",
            of(
                |c, v| c.conditions.checkpoint_interval = v,
                &[Duration::ZERO, PAST, Duration::MAX],
            ),
        ),
    ]
}

#[test]
fn each_configuration_key_out_of_range_is_refused_by_its_key() {
    let mut wrong = Vec::new();
    for (key, sets) in &out_of_range() {
        for (i, set) in sets.iter().enumerate() {
            for b in BACKENDS {
                let name = format!("edge-key-{key}-{i}");
                let got = open(b, &name, set);
                forget_env(&name);
                if !matches!(&got, Err(OpenError::Config { key: k, .. }) if k == key) {
                    let got = got.map(|_| "open").map_err(|e| e.to_string());
                    wrong.push(format!("{key} {i} on {b:?}: {got:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Keys with their least and largest values.
fn in_range() -> Vec<(&'static str, Vec<Set>)> {
    let most = Some(Duration::MAX);
    vec![
        (
            "seal_interval",
            of(|c, v| c.log.seal_interval = v, &[LONGEST]),
        ),
        (
            "mark_sync",
            of(
                |c, v| c.log.mark_sync = MarkSync::Interval(v),
                &[NS, LONGEST],
            ),
        ),
        (
            "min_sync_interval",
            of(
                |c, v| c.log.min_sync_interval = v,
                &[Duration::ZERO, NS, Duration::MAX],
            ),
        ),
        (
            "sync_interval_floor",
            of(
                |c, v| c.log.sync_interval_floor = v,
                &[Duration::ZERO, NS, Duration::MAX],
            ),
        ),
        (
            "release_after",
            of(
                |c, v| {
                    c.compaction = CompactionConfig::default().enabled(true);
                    c.log.release_after = v;
                },
                &[None, Some(Duration::ZERO), most],
            ),
        ),
        (
            "future_tolerance",
            of(
                |c, v| c.limits.future_tolerance = v,
                &[Duration::ZERO, NS, LONGEST],
            ),
        ),
        (
            "default_lateness_bound",
            of(|c, v| c.limits.default_lateness_bound = v, &[NS, LONGEST]),
        ),
        (
            "max_consumers",
            of(|c, v| c.limits.max_consumers = v, &[0, 1, 65_536]),
        ),
        (
            "disk_low.fraction",
            of(
                |c, v| c.limits.disk_low.fraction = v,
                &[0.0, f64::MIN_POSITIVE, 0.995, 1.0 - f64::EPSILON],
            ),
        ),
        (
            "disk_low.bytes",
            of(|c, v| c.limits.disk_low.bytes = v, &[0, u64::MAX]),
        ),
        ("disk_critical", of(|c, v| c.limits.disk_critical = v, &[0])),
        (
            "ingest_queue",
            of(|c, v| c.limits.ingest_queue = v, &[1_024, usize::MAX]),
        ),
        (
            "ingest_queue_bytes",
            of(|c, v| c.limits.ingest_queue_bytes = v, &[u64::MAX]),
        ),
        (
            "series_ceiling",
            of(|c, v| c.limits.series_ceiling = v, &[1, u32::MAX]),
        ),
        (
            "consumer_queue",
            of(|c, v| c.limits.consumer_queue = v, &[1, usize::MAX]),
        ),
        (
            "window_memory",
            of(|c, v| c.limits.window_memory = v, &[4_096, u64::MAX]),
        ),
        (
            "delivery_memory",
            of(|c, v| c.limits.delivery_memory = v, &[65_536, u64::MAX]),
        ),
        (
            "scrub.period",
            of(
                |c, v| c.scrub.period = Some(v),
                &[Duration::from_secs(86_400), LONGEST],
            ),
        ),
        (
            "run_bytes",
            of(
                |c, v| c.compaction = CompactionConfig::default().enabled(true).run_bytes(v),
                &[1, u64::MAX],
            ),
        ),
        (
            "query_slots",
            of(|c, v| c.query_slots = Some(v), &[1, 1_024]),
        ),
        (
            "resend_wait",
            of(|c, v| c.repair.resend_wait = v, &[Duration::ZERO, LONGEST]),
        ),
        (
            "lost_tries",
            of(|c, v| c.repair.lost_tries = v, &[1, u32::MAX]),
        ),
        (
            "suspect_after",
            of(|c, v| c.repair.suspect_after = v, &[1, u32::MAX]),
        ),
        (
            "suspect_within",
            of(
                |c, v| c.repair.suspect_within = v,
                &[Duration::ZERO, LONGEST],
            ),
        ),
        (
            "copy_wait",
            of(
                |c, (wait, lost_over)| {
                    c.repair.copy_wait = wait;
                    c.repair.lost_over = lost_over;
                },
                &[
                    (LEAST_COPY_WAIT, Duration::ZERO),
                    (Duration::MAX, Duration::MAX - NS),
                ],
            ),
        ),
        (
            "sample_download",
            of(|c, v| c.backup.sample_download = v, &[false]),
        ),
        (
            "cpu_share",
            of(
                |c, v| c.maintenance.cpu_share = Some(v),
                &[f64::MIN_POSITIVE, 1.0],
            ),
        ),
        (
            "io_rate",
            of(|c, v| c.maintenance.io_rate = v, &[128 << 10, u64::MAX]),
        ),
        (
            "memory",
            of(|c, v| c.maintenance.memory = v, &[8 << 20, u64::MAX]),
        ),
        (
            "replay_max",
            of(
                |c, v| c.conditions.replay_max = v,
                &[ReplayMax::new(NS, 0), ReplayMax::new(LONGEST, u64::MAX)],
            ),
        ),
        (
            "checkpoint_interval",
            of(|c, v| c.conditions.checkpoint_interval = v, &[NS, LONGEST]),
        ),
        (
            "stall_after",
            of(
                |c, v| c.backup.stall_after = v,
                &[Duration::ZERO, Duration::MAX],
            ),
        ),
        // Unused, so any value opens.
        (
            "eviction_age",
            of(
                |c, v| c.tiers.eviction_age = v,
                &[Duration::ZERO, Duration::MAX],
            ),
        ),
        (
            "fill_threshold",
            of(
                |c, v| c.tiers.fill_threshold = v,
                &[-1.0, 0.0, 1.0, f64::MAX, f64::NAN, f64::INFINITY],
            ),
        ),
    ]
}

#[test]
fn each_configuration_key_at_its_largest_value_opens_and_takes_a_reading() {
    for (key, sets) in &in_range() {
        for (i, set) in sets.iter().enumerate() {
            for b in BACKENDS {
                let name = format!("edge-most-{key}-{i}");
                let what = format!("{key} {i} on {b:?}");
                for _ in 0..2 {
                    let (s, clock) = open(b, &name, set).unwrap_or_else(|e| panic!("{what}: {e}"));
                    used(&what, &s, &clock);
                }
                forget_env(&name);
            }
        }
    }
}

/// Free space never reaches the mark and a segment together: the sum must not wrap to a small one.
#[test]
fn a_critical_disk_mark_no_disk_reaches_makes_an_emit_wait_and_says_so() {
    for b in BACKENDS {
        let (s, _clock) = store_on(b, "edge-critical");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        block_on(s.shutdown()).unwrap();
        let set: Set = Box::new(|c| c.limits.disk_critical = u64::MAX);
        let (s, clock) = open(b, "edge-critical", &set).unwrap();
        clock.advance(Duration::from_secs(5));
        s.tick().unwrap();
        // The durable backend queues calls until the writer has looked at the disk.
        let mut calls = (0..500).map(|i| {
            std::thread::sleep(Duration::from_millis(if i == 0 { 0 } else { 10 }));
            s.try_emit(&[num(id, i, 1.0)]).map(drop)
        });
        let got = calls.find(Result::is_err);
        assert!(
            matches!(got, Some(Err(EmitError::Busy(Wait::DiskFull)))),
            "{b:?}: {got:?}"
        );
        assert!(!matches!(s.health(), Health::Ok), "{b:?}");
        block_on(s.shutdown()).unwrap();
    }
    forget_env("edge-critical");
}

#[test]
fn a_store_of_no_consumers_refuses_the_first_and_of_65_536_takes_it() {
    for b in BACKENDS {
        for most in [0, 65_536] {
            let set: Set = Box::new(move |c| c.limits.max_consumers = most);
            let name = format!("edge-consumers-{most}");
            let (s, _clock) = open(b, &name, &set).unwrap();
            forget_env(&name);
            let got = block_on(s.consumer("c", Start::Now, Select::None));
            match most {
                0 => assert!(
                    matches!(got, Err(ConsumerError::TooManyConsumers(0))),
                    "{b:?}"
                ),
                _ => assert!(got.is_ok(), "{b:?}: {:?}", got.err()),
            }
        }
    }
}

#[test]
fn a_seal_interval_of_292_years_never_seals_by_time() {
    let set: Set = Box::new(|c| {
        c.log.seal_interval = LONGEST;
        c.log.mark_sync = MarkSync::Interval(LONGEST);
    });
    let (s, clock) = open(Backend::Durable, "edge-seal", &set).unwrap();
    clock.advance(Duration::from_secs(1));
    let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
    for i in 0..4 {
        block_on(s.emit(&[num(id, i, 1.0)])).unwrap();
        clock.advance(Duration::from_secs(400 * 86_400));
        s.tick().unwrap();
    }
    assert_eq!(s.stats().log.sealed_segments, 0);
    assert!(!matches!(s.health(), Health::ReadOnly { .. }));
    block_on(s.shutdown()).unwrap();
    forget_env("edge-seal");
}

#[test]
fn each_reader_key_out_of_range_is_refused_by_its_key() {
    fn of<T: Copy + 'static>(
        set: fn(ReaderConfig, T) -> ReaderConfig,
        values: &[T],
    ) -> Vec<SetReader> {
        let one = |v: &T| {
            let v = *v;
            Box::new(move |c| set(c, v)) as SetReader
        };
        values.iter().map(one).collect()
    }
    let half_hour = Duration::from_secs(1_800);
    let hour = Duration::from_secs(3_600);
    let table: Vec<(&str, Vec<SetReader>, Vec<SetReader>)> = vec![
        (
            "lease_refresh",
            of(
                ReaderConfig::lease_refresh,
                &[half_hour + NS, Duration::MAX],
            ),
            of(
                ReaderConfig::lease_refresh,
                &[Duration::ZERO, NS, half_hour],
            ),
        ),
        (
            "cut_max_age",
            of(
                ReaderConfig::cut_max_age,
                &[Duration::ZERO, hour + NS, Duration::MAX],
            ),
            of(ReaderConfig::cut_max_age, &[hour]),
        ),
        (
            "memory",
            of(ReaderConfig::memory, &[0, 1, (32 << 20) - 1]),
            of(ReaderConfig::memory, &[32 << 20, u64::MAX]),
        ),
        (
            "query_slots",
            of(ReaderConfig::query_slots, &[0, 1_025, u32::MAX]),
            of(ReaderConfig::query_slots, &[1, 1_024]),
        ),
        (
            "admission_wait",
            Vec::new(),
            of(
                ReaderConfig::admission_wait,
                &[Duration::ZERO, NS, Duration::MAX],
            ),
        ),
        (
            "query_bytes_per_sec",
            of(|c, v| c.query_budgets(v, 1), &[0]),
            of(|c, v| c.query_budgets(v, u64::MAX), &[u64::MAX]),
        ),
        (
            "query_rows_per_sec",
            of(|c, v| c.query_budgets(1, v), &[0]),
            of(|c, v| c.query_budgets(u64::MAX, v), &[u64::MAX]),
        ),
        (
            "light_units_per_sec",
            of(ReaderConfig::light_units, &[0]),
            of(ReaderConfig::light_units, &[u64::MAX]),
        ),
        (
            "max_scan",
            of(ReaderConfig::max_scan, &[Some(0)]),
            of(ReaderConfig::max_scan, &[None, Some(1), Some(u64::MAX)]),
        ),
    ];
    for b in BACKENDS {
        let (s, clock) = store_on(b, "edge-reader");
        let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
        block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
        clock.advance(Duration::from_secs(5));
        s.tick().unwrap();
        let mut wrong = Vec::new();
        for (key, refused, taken) in &table {
            for (i, set) in refused.iter().enumerate() {
                let got = Reader::open(set(reader_on(b, "edge-reader", &clock)));
                if !matches!(&got, Err(OpenError::Config { key: k, .. }) if k == key) {
                    let got = got.map(|_| "open").map_err(|e| e.to_string());
                    wrong.push(format!("{key} {i} on {b:?}: {got:?}"));
                }
            }
            for (i, set) in taken.iter().enumerate() {
                let r = Reader::open(set(reader_on(b, "edge-reader", &clock)))
                    .unwrap_or_else(|e| panic!("{key} {i} on {b:?}: {e}"));
                for _ in 0..3 {
                    r.live(id).unwrap();
                    let facts = r.facts(id, at(0)..at(1), View::Current).unwrap();
                    assert_eq!(facts.count(), 1, "{key} {i} on {b:?}");
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        block_on(s.shutdown()).unwrap();
    }
    forget_env("edge-reader");
}

#[test]
fn a_read_told_to_wait_for_ever_for_a_slot_has_it_once_it_is_free() {
    let one: Set = Box::new(|c| c.query_slots = Some(1));
    let (s, clock) = open(Backend::Durable, "edge-wait", &one).unwrap();
    let id = block_on(s.define_series(gauge("p/g/a"))).unwrap();
    block_on(s.emit(&[num(id, 0, 1.0)])).unwrap();
    let config = reader_on(Backend::Durable, "edge-wait", &clock);
    let r = Reader::open(config.admission_wait(Duration::MAX)).unwrap();
    let held = r.statement().unwrap();
    std::thread::scope(|scope| {
        let second = scope.spawn(|| r.statement().map(drop));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!second.is_finished());
        drop(held);
        second.join().unwrap().unwrap();
    });
    block_on(s.shutdown()).unwrap();
    forget_env("edge-wait");
}
