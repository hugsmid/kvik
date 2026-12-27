//! What a clean shutdown writes under the store's lock, and what is refused once it has (`docs/api.md` Handles and
//! life cycle; `spec.md` §3 Single writer).

use std::path::PathBuf;
use std::time::Duration;

use kvik_log::fs::FaultOp;

use super::*;
use crate::Store;
use crate::consume::{Condition, Delivery, DeliveryId, DeliveryKind, Funnel, Select, Start};
use crate::durable::pause::{Gate, Point};
use crate::durable::tests::block_on;
use crate::env::{ManualClock, MemFs};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Reading, SeriesId, Value};

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    config: StoreConfig,
    s: Store,
    w: Arc<Writer>,
    id: SeriesId,
}

/// A store with the consumer `c`, which takes every fact and a condition above 10.
fn rig(name: &str) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    let dir = PathBuf::from(format!("durable-unit/shutdown/{name}"));
    let config = StoreConfig::new(dir, "Etc/UTC")
        .create_if_missing(true)
        .env(env);
    let s = block_on(Store::open(config.clone())).unwrap();
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    let id = block_on(s.define_series(SeriesSpec::new("a/b/c", kind, "W"))).unwrap();
    let w = s.writer().unwrap().clone();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.route("c", &Funnel::facts(Select::All)).unwrap();
    let above = Funnel {
        series: Select::Ids(vec![id]),
        operator: None,
        condition: Some(Condition::above(10.0)),
    };
    w.route("c", &above).unwrap();
    Rig {
        fs,
        clock,
        config,
        s,
        w,
        id,
    }
}

fn ready(w: &Writer) -> Vec<Delivery> {
    std::iter::from_fn(|| w.poll_delivery("c", None).unwrap()).collect()
}

impl Rig {
    fn cursor(&self) -> Option<Vec<u8>> {
        self.fs.read(&self.config.dir.join("cursors/c.cur"))
    }

    fn registry(&self) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut files = self.fs.paths();
        files.retain(|p| p.starts_with(self.config.dir.join("registry")));
        files.sort();
        let read = |p: PathBuf| (p.clone(), self.fs.read(&p));
        files.into_iter().map(read).collect()
    }

    /// Records a value and hands out what it gives `c`: the last delivery.
    fn deliver(&self, v: f64) -> DeliveryId {
        self.clock.advance(Duration::from_millis(1));
        let r = Reading::new(self.id, self.clock.wall(), Value::F64(v));
        block_on(self.s.emit(&[r])).unwrap();
        ready(&self.w).last().unwrap().id
    }

    /// Confirms a condition, which is written at once, then a fact less than a second later, which is not.
    fn confirm_one_unwritten(&self) {
        self.w.confirm("c", self.deliver(20.0)).unwrap();
        let written = self.cursor();
        self.w.confirm("c", self.deliver(21.0)).unwrap();
        assert_eq!(self.cursor(), written, "the second confirmation is written");
    }

    /// Has the sync of one more reading fail: of the segment in use, as `kvik-maint` may still be creating the next one,
    /// whose sync would take the fault once the reading is acknowledged.
    fn fail_the_log(&self) {
        let paths = self.fs.paths().into_iter();
        let in_use = paths.filter(|p| p.extension().is_some_and(|e| e == "open"));
        let in_use = in_use.min().unwrap();
        let name = in_use.file_name().unwrap().to_str().unwrap();
        self.fs
            .fail_nth(FaultOp::Sync, name, 0, io::ErrorKind::Other);
        let reading = Reading::new(self.id, self.clock.wall(), Value::F64(1.0));
        assert!(block_on(self.s.emit(&[reading])).is_err());
    }

    /// Opens the store again: `c` is told nothing it confirmed, and the lock was free.
    fn nothing_comes_again(self) {
        let w = Writer::open(&self.config).unwrap();
        w.take_consumer("c", Start::Now, &Select::None).unwrap();
        let again: Vec<Delivery> = ready(&w)
            .into_iter()
            .filter(|d| !matches!(d.kind, DeliveryKind::Resync(_)))
            .collect();
        assert!(again.is_empty(), "{again:?}");
        w.shutdown().unwrap();
    }
}

#[test]
fn an_open_while_a_clean_shutdown_writes_its_cursor_files_is_refused_as_locked() {
    let r = rig("locked");
    r.confirm_one_unwritten();
    let unwritten = r.cursor();
    let gate = Gate::new(&r.config.dir, Point::ShutdownCursors);
    let stopper = std::thread::spawn({
        let w = r.w.clone();
        move || w.shutdown()
    });
    gate.reached();
    assert_eq!(r.cursor(), unwritten);
    let second = Writer::open(&r.config);
    gate.release();
    stopper.join().unwrap().unwrap();
    assert!(
        matches!(second, Err(OpenError::Locked)),
        "opened before the cursor files were written: {:?}",
        second.err()
    );
    assert_ne!(r.cursor(), unwritten);
    r.nothing_comes_again();
}

/// Runs `call` until it is past its closed check, shuts the store down, then lets it go on.
fn across_a_shutdown<R: Send + 'static>(
    r: &Rig,
    call: impl FnOnce(&Writer) -> R + Send + 'static,
) -> R {
    let gate = Gate::new(&r.config.dir, Point::BeforeDeliverer);
    let caller = std::thread::spawn({
        let w = r.w.clone();
        move || call(&w)
    });
    gate.reached();
    r.w.shutdown().unwrap();
    gate.release();
    caller.join().unwrap()
}

#[test]
fn a_confirm_that_meets_a_finished_shutdown_writes_no_cursor_file_and_answers_closed() {
    let r = rig("confirm");
    r.w.confirm("c", r.deliver(20.0)).unwrap();
    let id = r.deliver(5.0);
    let written = r.cursor();
    let got = across_a_shutdown(&r, move |w| w.confirm("c", id));
    assert!(matches!(got, Err(crate::backend::Error::Closed)), "{got:?}");
    assert_eq!(r.cursor(), written);
}

#[test]
fn a_consumer_taken_across_a_finished_shutdown_gets_no_cursor_file_and_answers_closed() {
    let r = rig("take");
    let got = across_a_shutdown(&r, |w| w.take_consumer("d", Start::Now, &Select::None));
    assert!(matches!(got, Err(crate::backend::Error::Closed)), "{got:?}");
    assert_eq!(r.fs.read(&r.config.dir.join("cursors").join("d.cur")), None);
}

/// `confirm` refuses before it gets this far; the deliverer holds to it for every way in.
#[test]
fn a_deliverer_once_closed_writes_no_cursor_file_at_a_confirmation_nor_at_a_later_tick() {
    let r = rig("tick");
    r.w.confirm("c", r.deliver(20.0)).unwrap();
    let id = r.deliver(5.0);
    r.w.shutdown().unwrap();
    let written = r.cursor();
    let hub = r.w.hub.as_ref().unwrap();
    hub.confirm("c", id, || Ok(())).unwrap().unwrap();
    assert_eq!(r.cursor(), written);
    r.clock.advance(Duration::from_secs(3_600));
    r.w.tick();
    assert_eq!(r.cursor(), written);
}

#[test]
fn a_cursor_write_that_fails_in_a_shutdown_makes_it_read_only_and_releases_the_lock() {
    let r = rig("cursor-fault");
    r.confirm_one_unwritten();
    r.fs.fail_nth(FaultOp::Write, "/cursors/", 0, io::ErrorKind::Other);
    let got = r.w.shutdown();
    assert!(matches!(got, Err(WriteError::ReadOnly(_))), "{got:?}");
    Writer::open(&r.config).unwrap().shutdown().unwrap();
}

#[test]
fn a_registry_write_that_fails_in_a_shutdown_leaves_the_cursor_files_written() {
    let r = rig("registry-fault");
    r.confirm_one_unwritten();
    for _ in 0..2 {
        r.fs.fail_nth(FaultOp::Write, "/registry/", 0, io::ErrorKind::Other);
    }
    let got = r.w.shutdown();
    assert!(matches!(got, Err(WriteError::ReadOnly(_))), "{got:?}");
    r.fs.restart();
    r.nothing_comes_again();
}

#[test]
fn a_registry_write_that_failed_before_a_shutdown_is_not_tried_again_and_the_cursor_files_are_written()
 {
    let r = rig("registry-fault-before");
    r.confirm_one_unwritten();
    r.fs.fail_nth(FaultOp::Write, "/registry/", 0, io::ErrorKind::Other);
    let got = r.w.route("c", &Funnel::facts(Select::Ids(vec![r.id])));
    assert!(got.is_err());
    let registry = r.registry();
    assert!(!registry.is_empty());
    let got = r.w.shutdown();
    assert!(matches!(got, Err(WriteError::ReadOnly(_))), "{got:?}");
    assert_eq!(r.registry(), registry);
    r.nothing_comes_again();
}

#[test]
fn a_shutdown_after_a_log_fault_writes_no_cursor_file_and_releases_the_lock() {
    let r = rig("log-fault");
    r.confirm_one_unwritten();
    let unwritten = r.cursor();
    r.fail_the_log();
    let got = r.w.shutdown();
    assert!(matches!(got, Err(WriteError::ReadOnly(_))), "{got:?}");
    assert_eq!(r.cursor(), unwritten);
    Writer::open(&r.config).unwrap().shutdown().unwrap();
}

#[test]
fn a_cursor_write_that_failed_before_a_shutdown_leaves_the_registry_file_as_it_was() {
    let r = rig("cursor-fault-before");
    let id = r.deliver(20.0);
    r.fs.fail_nth(FaultOp::Write, "/cursors/", 0, io::ErrorKind::Other);
    assert!(r.w.confirm("c", id).is_err());
    let registry = r.registry();
    assert!(!registry.is_empty());
    let got = r.w.shutdown();
    assert!(matches!(got, Err(WriteError::ReadOnly(_))), "{got:?}");
    assert_eq!(r.registry(), registry);
}

#[test]
fn a_tick_after_a_faulted_shutdown_writes_no_cursor_file_over_a_second_writer() {
    let r = rig("log-fault-tick");
    r.confirm_one_unwritten();
    r.w.log().as_ref().unwrap().sync_mark().unwrap();
    let unwritten = r.cursor();
    r.fail_the_log();
    let got = r.w.shutdown();
    assert!(matches!(got, Err(WriteError::ReadOnly(_))), "{got:?}");
    let second = Writer::open(&r.config).unwrap();
    r.clock.advance(Duration::from_secs(3_600));
    r.w.tick();
    assert_eq!(r.cursor(), unwritten);
    second.shutdown().unwrap();
}

#[test]
fn a_pass_between_a_faulted_shutdown_s_release_and_its_end_leaves_a_second_writer_s_cursor_file_alone()
 {
    let r = rig("log-fault-window");
    r.confirm_one_unwritten();
    r.w.log().as_ref().unwrap().sync_mark().unwrap();
    let unwritten = r.cursor();
    r.fail_the_log();
    let window = Gate::new(&r.config.dir, Point::ShutdownStopped);
    let stopper = std::thread::spawn({
        let w = r.w.clone();
        move || w.shutdown()
    });
    window.reached();
    let second = Writer::open(&r.config).unwrap();
    second
        .take_consumer("c", Start::Now, &Select::None)
        .unwrap();
    second
        .confirm("c", ready(&second).last().unwrap().id)
        .unwrap();
    let confirmed = r.cursor();
    assert_ne!(confirmed, unwritten);
    r.clock.advance(Duration::from_secs(3_600));
    r.w.tick();
    let after = r.cursor();
    window.release();
    let got = stopper.join().unwrap();
    assert!(matches!(got, Err(WriteError::ReadOnly(_))), "{got:?}");
    assert_eq!(after, confirmed);
    assert_eq!(r.cursor(), confirmed);
    second.shutdown().unwrap();
    r.nothing_comes_again();
}

#[test]
fn a_shutdown_waits_for_a_cursor_write_in_progress_before_it_releases_the_lock() {
    for faulted in [false, true] {
        let r = rig(&format!("write-in-progress-{faulted}"));
        let id = r.deliver(20.0);
        let writing = Gate::new(&r.config.dir, Point::CursorWrite);
        let confirmer = std::thread::spawn({
            let w = r.w.clone();
            move || w.confirm("c", id)
        });
        writing.reached();
        if faulted {
            r.fail_the_log();
        }
        let before = r.cursor();
        let (tx, stopped) = std::sync::mpsc::channel();
        let stopper = std::thread::spawn({
            let w = r.w.clone();
            move || tx.send(w.shutdown().is_err()).unwrap()
        });
        let early = stopped.recv_timeout(Duration::from_millis(200));
        let second = Writer::open(&r.config);
        let meanwhile = r.cursor();
        writing.release();
        assert!(early.is_err(), "faulted {faulted}: the shutdown returned");
        assert!(
            matches!(second, Err(OpenError::Locked)),
            "faulted {faulted}: opened while a cursor file is written: {:?}",
            second.err()
        );
        assert_eq!(meanwhile, before);
        confirmer.join().unwrap().unwrap();
        stopper.join().unwrap();
        assert_eq!(stopped.recv().unwrap(), faulted);
        assert_ne!(r.cursor(), before);
        Writer::open(&r.config).unwrap().shutdown().unwrap();
    }
}
