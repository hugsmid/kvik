//! Live staleness of an observed series with no refreshing commit in this process (`docs/spec.md` §5.4, Q-16 (d),
//! Q-140): `now` less the commit time of the live-state fact's batch, after a restart on both backends and in a reader
//! process.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::block_on;
use kvik::env::{Env, ManualClock, MemFs};
use kvik::{
    Backend, Kind, Live, LogConfig, Reader, ReaderConfig, Reading, SeriesId, SeriesSpec, Span,
    Store, StoreConfig, Value, ValueType,
};

const MINUTE: Duration = Duration::from_secs(60);
/// The staleness limit S of every series here.
const LIMIT: Duration = Duration::from_secs(180);
const NANO: Duration = Duration::from_nanos(1);

struct World {
    clock: ManualClock,
    env: Env,
    dir: String,
    backend: Backend,
}

impl World {
    fn new(backend: Backend, name: &str) -> Self {
        let clock = ManualClock::new(common::start());
        let mut env = Env::test(clock.clone());
        env.fs = Arc::new(MemFs::new());
        World {
            clock,
            env,
            dir: format!("staleness/{name}-{backend:?}"),
            backend,
        }
    }

    fn open(&self) -> Store {
        let mut log = LogConfig::default();
        log.segment_size = 16 << 20;
        block_on(Store::open(
            StoreConfig::new(&self.dir, "Etc/UTC")
                .create_if_missing(true)
                .backend(self.backend)
                .env(self.env.clone())
                .log(log),
        ))
        .unwrap()
    }

    /// A reader of the same directory as another process has it.
    fn process(&self) -> Reader {
        Reader::open(ReaderConfig::new(&self.dir).env(self.env.clone())).unwrap()
    }

    /// Commits a reading stamped `behind` before the wall clock, or ahead of it when negative.
    fn emit(&self, s: &Store, id: SeriesId, behind: i64, v: f64) {
        let t = self.clock.wall() + Span::from_secs(-behind);
        block_on(s.emit(&[Reading::new(id, t, Value::F64(v))])).unwrap();
    }
}

fn feed(s: &Store) -> SeriesId {
    let gauge = Kind::Gauge {
        value: ValueType::F64,
    };
    let spec = SeriesSpec::new("a/b/feed", gauge, "W");
    block_on(s.define_series(spec.expected_interval(MINUTE).staleness(LIMIT))).unwrap()
}

fn live(r: &Reader, id: SeriesId) -> (Option<f64>, bool) {
    match r.live(id).unwrap() {
        Live::Value(v) => (v.fact.number(), v.stale),
        other => panic!("{other:?}"),
    }
}

#[test]
fn after_a_restart_a_late_stamped_feed_is_fresh_for_s_from_its_receipt() {
    for backend in [Backend::Model, Backend::Durable] {
        let w = World::new(backend, "late-feed");
        let s = w.open();
        let id = feed(&s);
        for v in [1.0, 2.0] {
            w.clock.advance(MINUTE);
            w.emit(&s, id, 600, v);
        }
        block_on(s.shutdown()).unwrap();
        let s = w.open();
        let mut readers = vec![s.reader()];
        if backend == Backend::Durable {
            readers.push(w.process());
        }
        let all = |want| {
            for r in &readers {
                assert_eq!(live(r, id), want, "{backend:?}");
            }
        };
        all((Some(2.0), false));
        w.clock.advance(LIMIT);
        all((Some(2.0), false));
        w.clock.advance(NANO);
        all((Some(2.0), true));
        // The next arrival makes it fresh again.
        w.emit(&s, id, 600, 3.0);
        all((Some(3.0), false));
        drop(readers);
        block_on(s.shutdown()).unwrap();
    }
}

#[test]
fn a_reader_process_measures_staleness_from_the_commit_time() {
    let w = World::new(Backend::Durable, "process");
    let s = w.open();
    let id = feed(&s);
    w.emit(&s, id, 600, 1.0);
    let (own, process) = (s.reader(), w.process());
    w.clock.advance(MINUTE);
    // A fact older than the live one refreshes the writer's process; no file says so, and a reader process keeps to
    // the live fact's receipt, never fresher than the true age.
    w.emit(&s, id, 1_200, 0.5);
    w.clock.advance(LIMIT - MINUTE);
    assert_eq!(live(&own, id), (Some(1.0), false));
    assert_eq!(live(&process, id), (Some(1.0), false));
    w.clock.advance(NANO);
    assert_eq!(live(&own, id), (Some(1.0), false));
    assert_eq!(live(&process, id), (Some(1.0), true));
    w.clock.advance(MINUTE);
    assert_eq!(live(&own, id), (Some(1.0), true));
    block_on(s.shutdown()).unwrap();
}

/// Q-12981: the model backend keeps its `now` over the restart, so the age goes on from there.
#[test]
fn a_wall_clock_behind_the_receipt_reads_fresh_until_it_has_passed_it() {
    const STEP: Duration = Duration::from_secs(3_600);
    for backend in [Backend::Model, Backend::Durable] {
        let w = World::new(backend, "wall-behind");
        let s = w.open();
        let id = feed(&s);
        w.emit(&s, id, 7_200, 1.0);
        block_on(s.shutdown()).unwrap();
        w.clock.jump_wall(Span::from_secs(-(STEP.as_secs() as i64)));
        let s = w.open();
        let mut readers = vec![s.reader()];
        if backend == Backend::Durable {
            readers.push(w.process());
        }
        let all = |stale| {
            for r in &readers {
                assert_eq!(live(r, id), (Some(1.0), stale), "{backend:?}");
            }
        };
        all(false);
        w.clock.advance(LIMIT + NANO);
        all(backend == Backend::Model);
        w.clock.advance(STEP - NANO);
        all(backend == Backend::Model);
        w.clock.advance(NANO);
        all(true);
        drop(readers);
        block_on(s.shutdown()).unwrap();
    }
}

/// Q-12980.
#[test]
fn a_future_fact_that_falls_due_after_a_restart_is_aged_from_its_receipt() {
    for backend in [Backend::Model, Backend::Durable] {
        let w = World::new(backend, "future");
        let s = w.open();
        let id = feed(&s);
        w.emit(&s, id, 0, 1.0);
        w.emit(&s, id, -600, 2.0);
        block_on(s.shutdown()).unwrap();
        let s = w.open();
        assert_eq!(live(&s.reader(), id), (Some(1.0), false), "{backend:?}");
        w.clock.advance(Duration::from_secs(600));
        assert_eq!(live(&s.reader(), id), (Some(2.0), true), "{backend:?}");
        if backend == Backend::Durable {
            assert_eq!(live(&w.process(), id), (Some(2.0), true));
        }
        block_on(s.shutdown()).unwrap();
    }
}

/// The commit time of a batch is never below that of the batch before it, so a step back of the wall clock is no part
/// of the age of a fact stamped ahead of that clock.
#[test]
fn a_wall_clock_step_back_before_a_commit_adds_nothing_to_the_age_of_its_fact() {
    for backend in [Backend::Model, Backend::Durable] {
        let w = World::new(backend, "step-before-commit");
        let s = w.open();
        let id = feed(&s);
        w.clock.jump_wall(Span::from_secs(-600));
        w.emit(&s, id, -600, 1.0);
        let r = s.reader();
        let Live::Value(v) = r.live(id).unwrap() else {
            panic!("no live state");
        };
        assert!(v.fact.flags.future, "{backend:?}");
        assert_eq!(live(&r, id), (Some(1.0), false), "{backend:?}");
        w.clock.advance(LIMIT);
        assert_eq!(live(&r, id), (Some(1.0), false), "{backend:?}");
        w.clock.advance(NANO);
        assert_eq!(live(&r, id), (Some(1.0), true), "{backend:?}");
        block_on(s.shutdown()).unwrap();
    }
}
