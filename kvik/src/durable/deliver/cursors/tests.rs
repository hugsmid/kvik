use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use kvik_log::cursor::Checkpoint;
use kvik_log::fs::FaultOp;

use super::{Deliverer, Due, Step};
use crate::backend::Error;
use crate::config::{LogConfig, MarkSync, StoreConfig, TreeConfig};
use crate::consume::{Condition, Delivery, DeliveryId, DeliveryKind, Funnel, Select, Start};
use crate::durable::pause::{Gate, Hold, Point};
use crate::durable::tests::wait;
use crate::durable::{Emitted, Writer};
use crate::env::{Env, ManualClock, MemFs};
use crate::error::Fault;
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, SeriesId, Value};

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    config: StoreConfig,
}

fn rig(name: &str) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    let dir = PathBuf::from(format!("durable-unit/cursors/{name}"));
    // The mark is synced when a cursor file needs it, never by its timer or the tree's job.
    let log = LogConfig {
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..LogConfig::default()
    };
    let config = StoreConfig::new(dir, "UTC")
        .create_if_missing(true)
        .log(log)
        .tree(TreeConfig::default().enabled(false))
        .env(env);
    Rig { fs, clock, config }
}

impl Rig {
    fn open(&self) -> (Arc<Writer>, SeriesId) {
        let w = Writer::open(&self.config).unwrap();
        let kind = Kind::Gauge {
            value: ValueType::F64,
        };
        let id = w.define(&SeriesSpec::new("a/b/c", kind, "W")).unwrap();
        (w, id)
    }

    fn emit(&self, w: &Arc<Writer>, id: SeriesId, v: f64) {
        self.clock.advance(Duration::from_millis(1));
        let r = Reading::new(id, self.clock.wall(), Value::F64(v));
        match w.emit(&[r], Intent::Normal, true).unwrap() {
            Emitted::Queued(q) => drop(wait(q).unwrap()),
            Emitted::Ready(a) => panic!("{a:?}"),
        }
    }
}

fn polled(w: &Writer, name: &str) -> Vec<Delivery> {
    std::iter::from_fn(|| w.poll_delivery(name, None).unwrap()).collect()
}

/// The deliveries ready for `c`: the last one's id, and how many are facts.
fn ready(w: &Writer) -> (Option<DeliveryId>, usize) {
    let mut out = (None, 0);
    for d in polled(w, "c") {
        out.0 = Some(d.id);
        out.1 += usize::from(matches!(d.kind, DeliveryKind::Fact(_)));
    }
    out
}

/// A store whose consumer `c` has lost its cursor file and been handed the resync that says so.
fn reset(name: &str) -> (Rig, Arc<Writer>, SeriesId, DeliveryId) {
    let r = rig(name);
    let (w, id) = r.open();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.route("c", &Funnel::facts(Select::Ids(vec![id]))).unwrap();
    w.shutdown().unwrap();
    drop(w);
    kvik_log::fs::Fs::remove_file(&r.fs, &r.config.dir.join("cursors/c.cur")).unwrap();
    let (w, id) = r.open();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let (Some(resync @ DeliveryId::Resync { .. }), 0) = ready(&w) else {
        panic!("no resync");
    };
    (r, w, id, resync)
}

/// A consumer whose cursor file is lost is told to forget; what it reads next follows from its answer being kept.
#[test]
fn nothing_follows_a_reset_points_resync_until_its_cursor_file_is_synced() {
    let (r, w, id, resync) = reset("resync");
    r.emit(&w, id, 1.0);
    let writing = Gate::new(&r.config.dir, Point::CursorWrite);
    let (tx, answered) = mpsc::channel();
    let confirm = |tx: mpsc::Sender<()>| {
        let w = w.clone();
        std::thread::spawn(move || {
            w.confirm("c", resync).unwrap();
            tx.send(()).unwrap();
        })
    };
    let first = confirm(tx.clone());
    writing.reached();
    let between = ready(&w);
    let again = confirm(tx);
    let early = answered.recv_timeout(Duration::from_millis(200));
    writing.release();
    first.join().unwrap();
    again.join().unwrap();
    assert_eq!(between, (None, 0));
    assert!(early.is_err(), "confirmed before its file is synced");
    assert_eq!(ready(&w).1, 1);
    w.shutdown().unwrap();
}

#[test]
fn a_mark_sync_the_log_refuses_is_the_logs_fault_and_leaves_delivery_running() {
    let r = rig("log-fault");
    let (w, id) = r.open();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let above = Funnel {
        series: Select::Ids(vec![id]),
        operator: None,
        condition: Some(Condition::above(10.0)),
    };
    w.route("c", &above).unwrap();
    r.emit(&w, id, 20.0);
    let at = ready(&w).0.unwrap();
    r.fs.fail_nth(FaultOp::Sync, "/MARK", 0, ErrorKind::Other);
    let got = w.confirm("c", at);
    assert!(
        matches!(got, Err(Error::Fault(Fault::SyncFailed { .. }))),
        "{got:?}"
    );
    let hub = w.hub().unwrap();
    assert!(hub.fault.lock().unwrap().is_none());
    assert!(w.fault().is_some());
    assert!(hub.run(|d, _| d.consumers["c"].dirty && !d.failed));
    // Nothing is ready nor owed: Q-13321.
    let end = w.poll_delivery("c", None);
    assert!(
        matches!(end, Err(Error::Fault(Fault::SyncFailed { .. }))),
        "{end:?}"
    );
}

/// As at a first confirmation made while the file is written for an earlier change.
#[test]
fn a_write_begun_before_a_reset_point_was_confirmed_lets_nothing_follow_it() {
    let (r, w, id, resync) = reset("begun-before");
    r.emit(&w, id, 1.0);
    let hub = w.hub().unwrap();
    hub.run(|d, c| {
        d.consumers.get_mut("c").unwrap().touch();
        let Step::Write(job) = d.cursor_job("c", Due::Now, false, c).unwrap() else {
            panic!("nothing to write");
        };
        assert_eq!(d.confirm("c", resync).unwrap(), Some(Due::Now));
        let wrote = job.write(c.watch, c.env, c.dir);
        assert!(d.cursor_done(job, wrote).unwrap());
    });
    assert_eq!(ready(&w), (None, 0));
    w.confirm("c", resync).unwrap();
    assert_eq!(ready(&w).1, 1);
    w.shutdown().unwrap();
}

#[test]
fn the_mark_is_synced_past_a_new_checkpoint_that_names_more_than_the_state() {
    let r = rig("checkpoint");
    let (w, id) = r.open();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    r.emit(&w, id, 1.0);
    w.hub().unwrap().run(|d, c| {
        d.pump(c);
        d.consumers.get_mut("c").unwrap().touch();
        let Step::Write(mut job) = d.cursor_job("c", Due::Now, false, c).unwrap() else {
            panic!("nothing to write");
        };
        let watch = c.watch.unwrap();
        assert!(job.state.highest() <= watch.mark_synced());
        assert!(d.head > watch.mark_synced());
        job.checkpoint = Some(Arc::new(Checkpoint {
            lost: 0,
            through: d.head,
            now: c.now,
            instances: Vec::new(),
            series: Vec::new(),
        }));
        job.fresh = true;
        job.write(Some(watch), c.env, c.dir).unwrap().unwrap();
        assert!(d.head <= watch.mark_synced());
        // The file ends elsewhere than the consumer's state says.
        d.consumers.get_mut("c").unwrap().file_end = None;
    });
    w.shutdown().unwrap();
}

/// The refusal is met by a confirmation before the pass, or by the pass itself.
#[test]
fn a_consumer_the_log_refuses_a_mark_sync_keeps_no_other_from_its_timed_write() {
    for within in [false, true] {
        let r = rig(&format!("refused-beside-{within}"));
        let (w, id) = r.open();
        for name in ["c", "d"] {
            w.take_consumer(name, Start::Now, &Select::None).unwrap();
            w.route(name, &Funnel::facts(Select::Ids(vec![id])))
                .unwrap();
        }
        r.emit(&w, id, 1.0);
        r.emit(&w, id, 2.0);
        let [c, d] = ["c", "d"].map(|n| polled(&w, n));
        r.clock.advance(Duration::from_secs(2));
        w.confirm("c", c[1].id).unwrap();
        w.confirm("d", d[0].id).unwrap();
        // Within a second of its last write: left to the next one due.
        w.confirm("d", d[1].id).unwrap();
        r.emit(&w, id, 3.0);
        let above = ready(&w).0.unwrap();
        // The tick below makes the one pass.
        let thread = Hold::new(&r.config.dir, Point::DeliverThread);
        r.fs.fail_nth(FaultOp::Sync, "/MARK", 0, ErrorKind::Other);
        if within {
            w.confirm("c", above).unwrap();
            r.clock.advance(Duration::from_secs(2));
        } else {
            r.clock.advance(Duration::from_secs(2));
            w.confirm("c", above).unwrap_err();
        }
        let hub = w.hub().unwrap();
        hub.tick();
        let got = hub.run(|d, _| {
            assert!(!d.failed);
            ["c", "d"].map(|n| (d.consumers[n].refused, d.consumers[n].dirty))
        });
        assert_eq!(got, [(true, true), (false, false)], "within: {within}");
        r.clock.advance(Duration::from_secs(2));
        assert!(hub.run(|d, c| hub.next_due(d, None, c).is_none()));
        drop(thread);
        w.shutdown().unwrap_err();
    }
}

mod wakes;
