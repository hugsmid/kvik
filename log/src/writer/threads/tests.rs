use std::path::Path;

use super::*;
use crate::content::Item;
use crate::entries::Entry;
use crate::fs::MemFs;
use crate::store::{NewStore, StoreDir};
use crate::writer::WriterConfig;

#[test]
fn the_batch_is_held_while_its_calls_are_acknowledged_and_freed_just_after() {
    let new = NewStore {
        store_id: [1; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(MemFs::new()), Path::new("s"), Some(&new)).unwrap();
    let w = LogWriter::open(
        store,
        WriterConfig::default(),
        Some([2; 16]),
        Duration::ZERO,
        0,
    )
    .unwrap();
    let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    let alias = |id| {
        Item::from(Entry::Alias {
            id,
            name: format!("a{id}"),
        })
    };
    log.submit(vec![alias(1), alias(2)])
        .unwrap()
        .wait()
        .unwrap();
    let start = std::time::Instant::now();
    let held = loop {
        if let Some(h) = *lock(&log.shared.held) {
            break h;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no batch acknowledged"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    log.shutdown().unwrap();
    assert_eq!(
        held,
        (3, 0),
        "two entries and one call held at the acknowledgement, none after"
    );
}

#[test]
fn signalling_a_detached_stop_sets_every_flag_and_lets_go_of_both_threads() {
    let new = NewStore {
        store_id: [1; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(MemFs::new()), Path::new("s"), Some(&new)).unwrap();
    let w = LogWriter::open(
        store,
        WriterConfig::default(),
        Some([2; 16]),
        Duration::ZERO,
        0,
    )
    .unwrap();
    let mut log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    let shared = log.shared.clone();
    log.signal_stop_detached();
    assert!(shared.stopping.load(Ordering::SeqCst));
    assert!(lock(&shared.front).shutdown);
    assert!(lock(&shared.maint).stop);
    assert!(log.writer.is_none() && log.maint.is_none());
}

/// A clock moved by hand whose wall reads on the writer thread can be held, each returning the time it was
/// read at once released.
#[derive(Debug, Default)]
struct HeldClock {
    state: Mutex<Held>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct Held {
    wall: i64,
    on: bool,
    reads: usize,
    released: usize,
}

impl HeldClock {
    fn set(&self, wall: i64) {
        lock(&self.state).wall = wall;
    }
    fn hold(&self, on: bool) {
        lock(&self.state).on = on;
        self.cv.notify_all();
    }
    /// Waits until the writer is held in its `n`th wall read since the hold began.
    fn held_in(&self, n: usize) {
        let s = lock(&self.state);
        drop(
            self.cv
                .wait_while(s, |s| s.reads < n)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
    fn release_one(&self) {
        lock(&self.state).released += 1;
        self.cv.notify_all();
    }
}

impl Clock for HeldClock {
    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
    fn wall(&self) -> i64 {
        let mut s = lock(&self.state);
        let at = s.wall;
        if s.on && std::thread::current().name() == Some("kvik-writer") {
            s.reads += 1;
            let me = s.reads;
            self.cv.notify_all();
            s = self
                .cv
                .wait_while(s, |s| s.on && s.released < me)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(s);
        at
    }
}

#[test]
fn a_call_queued_after_the_writer_read_the_clock_commits_no_earlier_than_it_was_queued() {
    let new = NewStore {
        store_id: [1; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(MemFs::new()), Path::new("s"), Some(&new)).unwrap();
    let w = LogWriter::open(
        store,
        WriterConfig::default(),
        Some([2; 16]),
        Duration::ZERO,
        0,
    )
    .unwrap();
    let clock = Arc::new(HeldClock::default());
    clock.set(52);
    let log = Log::start(w, clock.clone()).unwrap();
    let alias = |id| {
        Item::from(Entry::Alias {
            id,
            name: format!("a{id}"),
        })
    };
    log.submit(vec![alias(1)]).unwrap().wait().unwrap();
    clock.hold(true);
    log.shared.wake_writer();
    // A writer's turn reads the wall clock once handing work to maintenance, then for its step.
    clock.held_in(1);
    clock.release_one();
    clock.held_in(2);
    clock.set(157);
    let pending = log.submit(vec![alias(2)]).unwrap();
    clock.hold(false);
    pending.wait().unwrap();
    let committed = log
        .shutdown_then(|w| w.commit_clock().floor(i64::MIN).0)
        .unwrap();
    assert_eq!(committed, 157);
}

#[test]
fn wait_totals_count_every_creation_and_seal_wait_under_its_own_kind() {
    use crate::facts::{FactFlags, FactRow, Quality, Value};
    let new = NewStore {
        store_id: [1; 16],
        created_at: 0,
        site_zone: "Etc/UTC".into(),
        tzdata: "2026a".into(),
        software: "test".into(),
    };
    let store = StoreDir::open(Arc::new(MemFs::new()), Path::new("s"), Some(&new)).unwrap();
    let cfg = WriterConfig {
        segment_size: 4 << 10,
        max_batch_bytes: 2 << 10,
        disk_critical: 0,
        disk_low_bytes: 0,
        relaxed_limits: true,
        ..WriterConfig::default()
    };
    let w = LogWriter::open(store, cfg, Some([2; 16]), Duration::ZERO, 0).unwrap();
    let log = Log::start(w, Arc::new(SystemClock::default())).unwrap();
    let fact = |t: i64| {
        Item::Fact(FactRow {
            series_id: 1,
            t,
            quality: Quality::Good,
            flags: FactFlags::default(),
            value: Value::F64(t as u64),
            changed_at: None,
        })
    };
    let mut t = 0;
    while log.maint_waits().seal.len() < 2 {
        t += 1;
        assert!(t < 1000, "two seals");
        log.submit((0..8).map(|i| fact(t * 8 + i)).collect())
            .unwrap()
            .wait()
            .unwrap();
    }
    let of = |v: &[Duration]| WaitTotals {
        count: v.len() as u64,
        total: v.iter().sum(),
        longest: v.iter().copied().max().unwrap_or_default(),
    };
    {
        let w = lock(&log.shared.waits);
        assert_eq!(
            (w.creation_totals, w.seal_totals),
            (of(&w.creation), of(&w.seal))
        );
    }
    log.shutdown().unwrap();
}
