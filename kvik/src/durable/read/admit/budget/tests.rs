use std::path::Path;
use std::sync::Mutex;

use kvik_backup::fake::block_on;
use kvik_log::directory::status::StatusFile;
use kvik_log::directory::{Family, Frame, write_file};
use kvik_log::fs::MemFs;

use super::*;
use crate::env::ManualClock;
use crate::time::Timestamp;
use crate::{Kind, Reader, ReaderConfig, SeriesSpec, Store, StoreConfig};

const ID: [u8; 16] = [7; 16];
const SEC: u64 = 1_000_000_000;
const INTERVAL: Duration = Duration::from_secs(60);

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    paused: Arc<Mutex<Vec<Duration>>>,
    env: Env,
}

fn rig() -> Rig {
    let fs = MemFs::new();
    let clock = ManualClock::new(Timestamp(1_000 * SEC as i64));
    let paused = Arc::new(Mutex::new(Vec::new()));
    let p = paused.clone();
    let env = Env {
        fs: Arc::new(fs.clone()),
        store: PathBuf::from("/s"),
        store_id: ID,
        clock: Arc::new(clock.clone()),
        pause: Pause(Arc::new(move |d| p.lock().unwrap().push(d))),
    };
    Rig {
        fs,
        clock,
        paused,
        env,
    }
}

impl Rig {
    /// Writes a status file with the flag set, `age` before now.
    fn flag(&self, file_id: u64, age: Duration) {
        let s = StatusFile {
            interval_ns: Some(INTERVAL.as_nanos() as u64),
            mark_synced: Default::default(),
            health: 0,
            flags: 0,
            stop: 0,
            pressure: true,
            pressure_since: Some(1),
            slot_count: 1,
            reasons: vec![],
            counters: vec![],
        };
        let frame = Frame {
            generation: 1,
            file_id,
            written_at: self.clock_wall() - age.as_nanos() as i64,
        };
        write_file(
            &self.fs,
            Path::new("/s"),
            Family::Status,
            file_id,
            &s.encode(frame, ID).unwrap(),
        )
        .unwrap();
    }

    fn clock_wall(&self) -> i64 {
        self.clock.wall().0
    }

    fn last_pause(&self) -> Duration {
        self.paused
            .lock()
            .unwrap()
            .last()
            .copied()
            .unwrap_or_default()
    }
}

fn rows(rate: u64) -> Rates {
    Rates {
        rows: Some(rate),
        ..Rates::default()
    }
}

#[test]
fn a_bucket_waits_off_its_debt_at_its_rate_after_one_second_banked() {
    let mut b = Bucket::new(100, 0);
    assert_eq!(b.charge(100, 0, false), Duration::ZERO);
    assert_eq!(b.charge(50, 0, false), Duration::from_millis(500));
    assert_eq!(b.charge(50, 2 * SEC, false), Duration::ZERO);
}

#[test]
fn a_bucket_under_pressure_refills_at_half_its_rate() {
    let mut b = Bucket::new(100, 0);
    b.charge(100, 0, true);
    assert_eq!(b.charge(50, 0, true), Duration::from_secs(2));
}

#[test]
fn the_first_16_mib_of_a_query_are_not_charged() {
    let r = rig();
    let b = Budget::new(
        &r.env,
        Rates {
            bytes: Some(1 << 20),
            ..Rates::default()
        },
    )
    .unwrap();
    b.charge((16 << 20) + (1 << 20), 0);
    assert_eq!(r.last_pause(), Duration::ZERO);
    b.charge(1 << 20, 0);
    assert_eq!(r.last_pause(), Duration::from_secs(1));
}

#[test]
fn a_query_with_an_empty_budget_waits_on_its_own_thread() {
    let r = rig();
    let b = Budget::new(&r.env, rows(10)).unwrap();
    b.charge(0, 30);
    assert_eq!(r.last_pause(), Duration::from_secs(2));
    assert_eq!(b.waited(), Duration::from_secs(2));
}

#[test]
fn the_pressure_flag_halves_the_budgets_from_the_slot_taken() {
    let r = rig();
    r.flag(1, Duration::ZERO);
    let b = Budget::new(&r.env, rows(10)).unwrap();
    b.charge(0, 20);
    assert_eq!(r.last_pause(), Duration::from_secs(3));
}

#[test]
fn a_flag_older_than_twice_the_status_interval_is_ignored() {
    let r = rig();
    r.flag(1, 2 * INTERVAL + Duration::from_nanos(1));
    let b = Budget::new(&r.env, rows(10)).unwrap();
    b.charge(0, 20);
    assert_eq!(r.last_pause(), Duration::from_secs(1));
}

#[test]
fn a_flag_exactly_twice_the_interval_old_is_still_in_force() {
    let r = rig();
    r.flag(1, 2 * INTERVAL);
    let b = Budget::new(&r.env, rows(10)).unwrap();
    b.charge(0, 20);
    assert_eq!(r.last_pause(), Duration::from_secs(3));
}

#[test]
fn a_running_query_reads_the_flag_again_after_a_second_and_not_before() {
    let r = rig();
    let b = Budget::new(&r.env, rows(10)).unwrap();
    r.flag(1, Duration::ZERO);
    r.clock.advance(Duration::from_millis(999));
    b.charge(0, 20);
    let unhalved = r.last_pause();
    r.clock.advance(Duration::from_secs(10));
    b.charge(0, 20);
    assert!(unhalved < Duration::from_millis(1_100), "{unhalved:?}");
    assert_eq!(r.last_pause(), Duration::from_secs(3));
}

#[test]
fn with_nothing_configured_no_budget_code_runs() {
    let r = rig();
    let before = CHARGES.with(Cell::get);
    assert!(Budget::new(&r.env, Rates::default()).is_none());
    assert!(
        Light::new(
            &r.env,
            Rates {
                bytes: Some(1),
                rows: Some(1),
                light: None
            }
        )
        .is_none()
    );
    let _s = scope(None);
    charge(1 << 30, 1 << 30);
    assert_eq!(CHARGES.with(Cell::get), before);
    assert!(r.paused.lock().unwrap().is_empty());
}

#[test]
fn light_calls_past_the_rate_wait() {
    let r = rig();
    let l = Light::new(
        &r.env,
        Rates {
            light: Some(2),
            ..Rates::default()
        },
    )
    .unwrap();
    let wait = Duration::from_secs(1);
    l.take(wait).unwrap();
    l.take(wait).unwrap();
    assert_eq!(r.last_pause(), Duration::ZERO);
    l.take(wait).unwrap();
    assert_eq!(r.last_pause(), Duration::from_millis(500));
}

#[test]
fn a_light_call_whose_wait_would_pass_the_limit_is_refused_and_takes_no_unit() {
    let r = rig();
    let l = Light::new(
        &r.env,
        Rates {
            light: Some(2),
            ..Rates::default()
        },
    )
    .unwrap();
    let wait = Duration::from_millis(500);
    l.take(wait).unwrap();
    l.take(wait).unwrap();
    l.take(wait).unwrap();
    assert_eq!(l.take(wait), Err(Duration::from_secs(1)));
    assert_eq!(
        l.take(wait),
        Err(Duration::from_secs(1)),
        "the refused unit was not taken"
    );
    r.clock.advance(Duration::from_millis(500));
    l.take(wait).unwrap();
    assert_eq!(r.last_pause(), Duration::from_millis(500));
}

#[test]
fn reads_charge_the_budget_in_scope_and_none_after() {
    let r = rig();
    let b = Budget::new(&r.env, rows(10)).unwrap();
    {
        let _s = scope(Some(b.clone()));
        charge(0, 20);
    }
    charge(0, 1_000);
    assert_eq!(b.waited(), Duration::from_secs(1));
}

#[test]
fn the_pressure_flag_halves_the_byte_budget_too() {
    let r = rig();
    r.flag(1, Duration::ZERO);
    let b = Budget::new(
        &r.env,
        Rates {
            bytes: Some(1 << 20),
            ..Rates::default()
        },
    )
    .unwrap();
    b.charge((16 << 20) + (2 << 20), 0);
    assert_eq!(r.last_pause(), Duration::from_secs(3));
}

/// Every wait of a light call follows a count, so three calls that count nothing waited for nothing.
#[test]
fn light_calls_with_no_light_rate_do_not_wait() {
    let mut env = crate::env::Env::test(ManualClock::new(Timestamp(1_000 * SEC as i64)));
    env.fs = Arc::new(MemFs::new());
    let config = StoreConfig::new("light-none", "Etc/UTC").create_if_missing(true);
    let s = block_on(Store::open(config.env(env.clone()))).unwrap();
    let id = block_on(s.define_series(SeriesSpec::new("a/b/c", Kind::Text, ""))).unwrap();
    let counted = |config: ReaderConfig| {
        let r = Reader::open(config.env(env.clone())).unwrap();
        let before = CHARGES.with(Cell::get);
        for _ in 0..3 {
            r.live(id).unwrap();
        }
        CHARGES.with(Cell::get) - before
    };
    let config = || ReaderConfig::new("light-none");
    assert_eq!(counted(config().query_budgets(1 << 40, 50)), 0);
    assert_eq!(counted(config().light_units(1 << 30)), 3);
    block_on(s.shutdown()).unwrap();
}
