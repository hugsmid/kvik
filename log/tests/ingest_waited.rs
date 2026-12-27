//! How long ingest has waited, as the log's threads publish it (Q-13678).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use kvik_log::content::Item;
use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
use kvik_log::fs::MemFs;
use kvik_log::store::{NewStore, StoreDir};
use kvik_log::writer::{Clock, Log, LogWriter, Reason, Wait, WriterConfig};

const T0: i64 = 1_767_225_600_000_000_000;
const CRITICAL: u64 = 1 << 20;

/// A clock moved only by the test.
#[derive(Debug, Default)]
struct Manual(Mutex<Duration>);

impl Manual {
    fn advance(&self, secs: u64) {
        *self.0.lock().unwrap() += Duration::from_secs(secs);
    }
}

impl Clock for Manual {
    fn monotonic(&self) -> Duration {
        *self.0.lock().unwrap()
    }
    fn wall(&self) -> i64 {
        T0 + self.monotonic().as_nanos() as i64
    }
}

struct Rig {
    fs: MemFs,
    clock: Arc<Manual>,
    log: Log,
    /// `kvik-maint` stands in the creation of a segment while set.
    held: Arc<(Mutex<bool>, Condvar)>,
}

impl Rig {
    fn new() -> Rig {
        let fs = MemFs::new();
        let held = Arc::new((Mutex::new(false), Condvar::new()));
        let h = held.clone();
        fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
            let maint = std::thread::current().name() == Some("kvik-maint");
            if maint && p.extension().is_some_and(|e| e == "open") {
                drop(h.1.wait_while(h.0.lock().unwrap(), |h| *h).unwrap());
            }
        })));
        let new = NewStore {
            store_id: [7; 16],
            created_at: T0,
            site_zone: "Etc/UTC".into(),
            tzdata: "2026a".into(),
            software: "kvik test".into(),
        };
        let cfg = WriterConfig {
            segment_size: 16 << 10,
            max_batch_bytes: 4 << 10,
            disk_critical: CRITICAL,
            disk_low_bytes: 0,
            relaxed_limits: true,
            min_sync_interval: Duration::ZERO,
            ..WriterConfig::default()
        };
        let clock = Arc::new(Manual::default());
        let dir = PathBuf::from("store");
        let store = StoreDir::open(Arc::new(fs.clone()), &dir, Some(&new)).unwrap();
        let w = LogWriter::open(store, cfg, Some([5; 16]), Duration::ZERO, T0).unwrap();
        let log = Log::start(w, clock.clone()).unwrap();
        Rig {
            fs,
            clock,
            log,
            held,
        }
    }

    fn hold(&self, on: bool) {
        *self.held.0.lock().unwrap() = on;
        self.held.1.notify_all();
    }

    fn emit(&self) {
        let fact = |i| {
            Item::Fact(FactRow {
                series_id: 1,
                t: T0 + i,
                quality: Quality::Good,
                flags: FactFlags::default(),
                value: Value::F64(i as u64),
                changed_at: None,
            })
        };
        drop(self.log.submit((0..100).map(fact).collect()).unwrap());
    }

    fn cause(&self) -> Option<Wait> {
        self.log.reasons().into_iter().find_map(|r| match r {
            Reason::IngestWaiting(w) => Some(w),
            _ => None,
        })
    }

    /// Emits until the wait's cause satisfies `f`: each call brings the writer a turn.
    fn until(&self, what: &str, f: impl Fn(Option<Wait>) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !f(self.cause()) {
            assert!(Instant::now() < deadline, "{what}: {:?}", self.cause());
            self.emit();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn an_ingest_wait_is_timed_through_a_change_of_its_cause_and_anew_once_it_has_ended() {
    let r = Rig::new();
    r.until("no commit", |w| w.is_none() && r.log.stats().batches > 0);
    assert_eq!(r.log.ingest_waited(), None);
    r.hold(true);
    r.until("no wait", |w| w == Some(Wait::NoSegment));
    assert_eq!(r.log.ingest_waited(), Some(Duration::ZERO));
    r.clock.advance(4);
    assert_eq!(r.log.ingest_waited(), Some(Duration::from_secs(4)));
    r.fs.set_free_space(CRITICAL / 2);
    r.until("the disk never held ingest", |w| {
        matches!(w, Some(Wait::DiskCritical { .. }))
    });
    assert_eq!(r.log.watch().ingest_waited(), Some(Duration::from_secs(4)));
    r.clock.advance(6);
    assert_eq!(r.log.ingest_waited(), Some(Duration::from_secs(10)));
    r.fs.set_free_space(1 << 40);
    r.hold(false);
    r.until("the wait never ended", |w| w.is_none());
    r.hold(true);
    r.until("no second wait", |w| w == Some(Wait::NoSegment));
    assert_eq!(r.log.ingest_waited(), Some(Duration::ZERO));
    r.hold(false);
    r.log.shutdown().unwrap();
}
