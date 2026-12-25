use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Wake, Waker};
use std::time::{Duration, Instant};

use kvik_log::fs::{Fs, MemFs};

use super::ends_consumers;
use crate::backend::Error;
use crate::config::{LogConfig, MarkSync, StoreConfig};
use crate::consume::{Condition, DeliveryId, Funnel, Select, Start};
use crate::durable::pause::{Hold, Point};
use crate::durable::tests::wait;
use crate::durable::{Emitted, Writer};
use crate::env::{Env, ManualClock};
use crate::error::Fault;
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, SeriesId, Value};

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    config: StoreConfig,
}

/// A store whose timers run only when it is called and whose mark is synced only when a cursor file needs it.
fn rig(name: &str) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    let log = LogConfig {
        mark_sync: MarkSync::Interval(Duration::from_secs(3_600)),
        ..LogConfig::default()
    };
    let config = StoreConfig::new(PathBuf::from(format!("durable-unit/ending/{name}")), "UTC")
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
        let spec = SeriesSpec::new("a/b/c", kind, "W").expected_interval(Duration::from_secs(1));
        let id = w.define(&spec).unwrap();
        (w, id)
    }

    fn emit(&self, w: &Arc<Writer>, id: SeriesId) {
        self.clock.advance(Duration::from_millis(1));
        let r = Reading::new(id, self.clock.wall(), Value::F64(1.0));
        match w.emit(&[r], Intent::Normal, true).unwrap() {
            Emitted::Queued(q) => drop(wait(q).unwrap()),
            Emitted::Ready(a) => panic!("{a:?}"),
        }
    }
}

/// Consumers `facts`, owed nothing by its timers, and `silence`, always owed a trigger.
fn two(w: &Writer, id: SeriesId) {
    for name in ["facts", "silence"] {
        w.take_consumer(name, Start::Now, &Select::None).unwrap();
    }
    let series = Select::Ids(vec![id]);
    w.route("facts", &Funnel::facts(series.clone())).unwrap();
    let silent = Funnel {
        series,
        operator: None,
        condition: Some(Condition::stale_for(Duration::from_secs(60))),
    };
    w.route("silence", &silent).unwrap();
}

#[derive(Default)]
struct Woken(AtomicUsize);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// Has `name` wait.
fn waiting(w: &Writer, name: &str) -> Arc<Woken> {
    let woken = Arc::<Woken>::default();
    let waker = Waker::from(woken.clone());
    // A turn may find something that woke it already: a wake is for what came before it waited.
    loop {
        let n = woken.0.load(Ordering::SeqCst);
        assert!(w.poll_delivery(name, Some(&waker)).unwrap().is_none());
        if woken.0.load(Ordering::SeqCst) == n {
            woken.0.store(0, Ordering::SeqCst);
            return woken;
        }
    }
}

fn ended(w: &Writer, name: &str) -> Option<Fault> {
    match w.poll_delivery(name, None) {
        Err(Error::Fault(f)) => Some(f),
        Ok(None) => None,
        other => panic!("{other:?}"),
    }
}

/// With the `kvik-deliver` thread held, only the call itself can wake them.
#[test]
fn a_store_superseded_wakes_every_consumer_and_the_end_names_the_generation() {
    let r = rig("superseded");
    let (w, id) = r.open();
    two(&w, id);
    let thread = Hold::new(&r.config.dir, Point::DeliverThread);
    let woken = ["facts", "silence"].map(|n| waiting(&w, n));
    w.supersede(9);
    for f in &woken {
        assert_eq!(f.0.load(Ordering::SeqCst), 1);
    }
    let f = ended(&w, "facts");
    assert!(matches!(f, Some(Fault::Superseded { generation: 9 })));
    assert!(ended(&w, "silence").is_none(), "a trigger is owed");
    drop(thread);
    w.shutdown().unwrap_err();
}

#[test]
fn a_registry_file_that_cannot_be_written_wakes_every_consumer_in_the_call_that_wrote_it() {
    let r = rig("unwritten");
    let (w, id) = r.open();
    two(&w, id);
    let thread = Hold::new(&r.config.dir, Point::DeliverThread);
    w.take_consumer("other", Start::Now, &Select::None).unwrap();
    let woken = ["facts", "silence"].map(|n| waiting(&w, n));
    r.fs.fail_nth(kvik_log::fs::FaultOp::Sync, "registry", 0, ErrorKind::Other);
    let all = Funnel::facts(Select::Ids(vec![id]));
    w.route("other", &all).unwrap_err();
    for f in &woken {
        assert_eq!(f.0.load(Ordering::SeqCst), 1);
    }
    assert!(ended(&w, "facts").is_some());
    drop(thread);
    w.shutdown().unwrap_err();
}

/// No thread runs the timers once the writer's own has ended: what they owe is not waited for.
#[test]
fn a_writer_thread_that_ends_in_a_panic_ends_the_consumers_owed_a_trigger_too() {
    let r = rig("panicked");
    let (w, id) = r.open();
    two(&w, id);
    let woken = waiting(&w, "silence");
    // The `kvik-maint` thread syncs there too.
    r.fs.set_sync_hook(Some(Arc::new(|p: &std::path::Path| {
        let writer = std::thread::current().name() == Some("kvik-writer");
        let log = p.to_string_lossy().contains("log");
        assert!(!(writer && log), "as a defect would");
    })));
    let reading = Reading::new(id, r.clock.wall(), Value::F64(1.0));
    let _ = w.emit(&[reading], Intent::Normal, true);
    let t = Instant::now();
    // A poll can give the end before the `kvik-deliver` thread has woken who waits.
    while ended(&w, "silence").is_none() || woken.0.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(20), "it waits for ever");
        std::thread::sleep(Duration::from_millis(5));
    }
    r.fs.set_sync_hook(None);
    // Joining the thread passes its panic on.
    let shut = std::panic::AssertUnwindSafe(|| w.shutdown());
    assert!(std::panic::catch_unwind(shut).is_err());
}

/// Its confirmation cannot reach the disk, so nothing may follow it, however much is ready behind it.
#[test]
fn a_consumer_whose_reset_point_cannot_be_confirmed_after_a_log_fault_ends() {
    let r = rig("closing");
    let (w, id) = r.open();
    two(&w, id);
    w.shutdown().unwrap();
    drop(w);
    Fs::remove_file(&r.fs, &r.config.dir.join("cursors/facts.cur")).unwrap();
    let (w, id) = r.open();
    // Not synced past by the mark, and the resync is at it.
    r.emit(&w, id);
    w.take_consumer("facts", Start::Now, &Select::None).unwrap();
    let mut last = None;
    while let Some(d) = w.poll_delivery("facts", None).unwrap() {
        last = Some(d.id);
    }
    let Some(resync @ DeliveryId::Resync { .. }) = last else {
        panic!("no resync");
    };
    r.emit(&w, id);
    assert!(w.poll_delivery("facts", None).unwrap().is_none());
    r.fs.fail_nth(kvik_log::fs::FaultOp::Sync, "/MARK", 0, ErrorKind::Other);
    w.confirm("facts", resync).unwrap_err();
    assert!(ended(&w, "facts").is_some());
    // Nor is one more write of its file waited for: the log refuses it as well.
    assert!(!w.hub().unwrap().run(|d, c| d.owes("facts", true, c)));
    w.shutdown().unwrap_err();
}

/// Its own confirmations make room, also where all that is ready is still in the log.
#[test]
fn a_consumer_held_back_with_more_to_read_from_the_log_is_not_ended() {
    let mut r = rig("held-back");
    r.config.limits.consumer_queue = 1;
    let (w, id) = r.open();
    two(&w, id);
    for _ in 0..3 {
        r.emit(&w, id);
    }
    assert!(w.poll_delivery("facts", None).unwrap().is_some());
    assert!(w.poll_delivery("facts", None).unwrap().is_none());
    w.supersede(9);
    assert!(ended(&w, "facts").is_none());
    w.hub().unwrap().run(|d, _| {
        let rt = &d.consumers["facts"];
        assert!(rt.queue.is_empty() && rt.behind.is_some());
    });
    w.shutdown().unwrap_err();
}

#[test]
fn timers_are_waited_for_until_both_clocks_have_passed_their_bound() {
    const HOUR: i64 = 3_600_000_000_000;
    let r = rig("clocks");
    let (w, id) = r.open();
    two(&w, id);
    w.supersede(9);
    for (mono, now, owed) in [(HOUR, 0, true), (0, HOUR, true), (HOUR, HOUR, false)] {
        let got = w.hub().unwrap().run(|d, c| {
            let at = c.stamp();
            d.faulted = Some(super::super::Stamp {
                mono: at.mono - mono,
                now: at.now - now,
                ..at
            });
            d.owes("silence", false, c)
        });
        assert_eq!(got, owed, "{mono} ns monotonic, {now} ns by the clock");
    }
    w.shutdown().unwrap_err();
}

#[test]
fn a_corrupt_manifest_alone_does_not_end_a_consumer() {
    assert!(!ends_consumers(&Fault::ManifestCorrupt { epoch: 7 }));
    let path = PathBuf::from("log");
    for f in [
        Fault::Io {
            op: "write",
            path: path.clone(),
            kind: std::io::ErrorKind::Other,
        },
        Fault::SyncFailed { path: path.clone() },
        Fault::NoSpace { path },
        Fault::Drill,
        Fault::Superseded { generation: 2 },
    ] {
        assert!(ends_consumers(&f), "{f}");
    }
}
