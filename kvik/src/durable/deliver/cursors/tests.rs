use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use kvik_log::fs::FaultOp;

use crate::backend::Error;
use crate::config::{LogConfig, MarkSync, StoreConfig};
use crate::consume::{Condition, DeliveryId, DeliveryKind, Funnel, Select, Start};
use crate::durable::pause::{Gate, Point};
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
    // The mark is synced when a cursor file needs it, never by its timer.
    let log = LogConfig {
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..LogConfig::default()
    };
    let config = StoreConfig::new(dir, "UTC")
        .create_if_missing(true)
        .log(log)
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

/// The deliveries ready for `c`: the last one's id, and how many are facts.
fn ready(w: &Writer) -> (Option<DeliveryId>, usize) {
    let mut out = (None, 0);
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        out.0 = Some(d.id);
        out.1 += usize::from(matches!(d.kind, DeliveryKind::Fact(_)));
    }
    out
}

/// A consumer whose cursor file is lost is told to forget; what it reads next follows from its answer being kept.
#[test]
fn nothing_follows_a_reset_points_resync_until_its_cursor_file_is_synced() {
    let r = rig("resync");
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
    assert!(matches!(got, Err(Error::ReadOnly(_))), "{got:?}");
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
