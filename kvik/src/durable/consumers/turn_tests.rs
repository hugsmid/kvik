//! A change decided with the deliverer that another entry passed: from then on no other entry passes it (Q-13316).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::task::{Wake, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::super::pause::{Call, Hold, Point};
use super::super::{Emitted, Writer};
use crate::config::StoreConfig;
use crate::consume::{Funnel, Select, Start};
use crate::env::{Env, ManualClock, MemFs};
use crate::error::{EmitError, Wait};
use crate::gate::{Gate, Input, Level};
use crate::series::{Kind, SeriesSpec, ValueType};
use crate::types::{Intent, Reading, SeriesId, Value};

const LIMIT: Duration = Duration::from_secs(10);

fn gauge(name: &str) -> SeriesSpec {
    let kind = Kind::Gauge {
        value: ValueType::F64,
    };
    SeriesSpec::new(name, kind, "W")
}

struct Rig {
    w: Arc<Writer>,
    fs: MemFs,
    dir: PathBuf,
    clock: ManualClock,
    id: SeriesId,
}

fn open(name: &str) -> Rig {
    let clock = ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let fs = MemFs::new();
    let mut env = Env::test(clock.clone());
    env.fs = Arc::new(fs.clone());
    env.background_timers = false;
    let dir = PathBuf::from(format!("durable-unit/turn/{name}"));
    let mut config = StoreConfig::new(&dir, "UTC")
        .create_if_missing(true)
        .env(env);
    config.limits.ingest_queue = 1_024;
    let w = Writer::open(&config).unwrap();
    let id = w.define(&gauge("plant/a/power")).unwrap();
    Rig {
        w,
        fs,
        dir,
        clock,
        id,
    }
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Each time a change is decided, has a definition committed, unless it has to wait for the change.
struct Definer {
    decided: Arc<AtomicUsize>,
    defining: Arc<Mutex<Vec<JoinHandle<()>>>>,
    call: Call,
}

/// Definitions made at most, so that a change they always pass ends too.
const PASS: usize = 6;

impl Definer {
    fn new(w: &Arc<Writer>, dir: &Path, name: &'static str) -> Definer {
        let decided = Arc::<AtomicUsize>::default();
        let defining = Arc::<Mutex<Vec<JoinHandle<()>>>>::default();
        let (w, n, all) = (w.clone(), decided.clone(), defining.clone());
        let call = Call::new(dir, Point::EntryPrepared, move || {
            let k = n.fetch_add(1, Ordering::SeqCst);
            if k == PASS {
                return;
            }
            let w2 = w.clone();
            let t = std::thread::spawn(move || {
                w2.define(&gauge(&format!("plant/{name}{k}/power")))
                    .unwrap();
            });
            until("the definition neither ended nor waited", || {
                t.is_finished() || w.waiting.now().reasons.contains(&Wait::EntryInProgress)
            });
            all.lock().unwrap().push(t);
        });
        Definer {
            decided,
            defining,
            call,
        }
    }

    /// How often the change was decided.
    fn end(self) -> usize {
        drop(self.call);
        for t in self.defining.lock().unwrap().drain(..) {
            t.join().unwrap();
        }
        self.decided.load(Ordering::SeqCst)
    }
}

#[test]
fn a_change_beside_a_stream_of_definitions_is_decided_at_most_twice() {
    let Rig {
        w, dir, clock, id, ..
    } = open("stream");
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    let level = Gate::levels(Input::value(id), [Level::above(1.0)]);
    type Change<'a> = (&'static str, Box<dyn Fn() + 'a>);
    let changes: [Change<'_>; 4] = [
        (
            "route",
            Box::new(|| {
                let all = Funnel::facts(Select::Ids(vec![id]));
                w.route("c", &all).unwrap();
            }),
        ),
        (
            "watch",
            Box::new(|| {
                w.watch("c", "level", &level).unwrap();
            }),
        ),
        (
            "take",
            Box::new(|| {
                let emits = Select::Ids(vec![id]);
                w.take_consumer("d", Start::Time(clock.wall()), &emits)
                    .unwrap();
            }),
        ),
        ("alias", Box::new(|| w.alias(id, "plant/b/power").unwrap())),
    ];
    for (name, change) in changes {
        let definer = Definer::new(&w, &dir, name);
        change();
        assert_eq!(definer.end(), 2, "{name}");
    }
    w.shutdown().unwrap();
}

/// The answer of an emit that does not wait.
fn offered(w: &Arc<Writer>, r: Reading) -> Result<Emitted, Wait> {
    w.emit(&[r], Intent::Normal, false).map_err(|e| match e {
        EmitError::Busy(w) => w,
        e => panic!("{e:?}"),
    })
}

/// Has the first decision of a change passed by an entry, runs `then` before that change is decided again and `again`
/// once it is.
fn passed(
    w: &Arc<Writer>,
    dir: &Path,
    then: impl Fn(&Arc<Writer>) + Send + Sync + 'static,
    again: impl Fn(&Arc<Writer>) + Send + Sync + 'static,
) -> Call {
    let (w, n) = (w.clone(), AtomicUsize::new(0));
    Call::new(dir, Point::EntryPrepared, move || {
        match n.fetch_add(1, Ordering::SeqCst) {
            0 => {
                w.define(&gauge("plant/passing/power")).unwrap();
                then(&w);
            }
            1 => again(&w),
            _ => {}
        }
    })
}

/// Calls the store from the wake, as an executor that polls in place may.
struct Defines(Arc<Writer>, AtomicUsize);

impl Wake for Defines {
    fn wake(self: Arc<Self>) {
        self.0.define(&gauge("plant/woken/power")).unwrap();
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn a_change_decided_again_answers_an_offer_at_once_and_wakes_consumers_only_after_it() {
    let r = open("wakes");
    let (w, id) = (&r.w, r.id);
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    w.route("c", &Funnel::facts(Select::Ids(vec![id]))).unwrap();
    let thread = Hold::new(&r.dir, Point::DeliverThread);
    let woken = Arc::new(Defines(w.clone(), AtomicUsize::new(0)));
    let waker = Waker::from(woken.clone());
    assert!(w.poll_delivery("c", Some(&waker)).unwrap().is_none());
    let (tx, answers) = mpsc::channel();
    let at = r.clock.wall();
    let point = passed(
        w,
        &r.dir,
        move |w| {
            let Emitted::Queued(q) = offered(w, Reading::new(id, at, Value::F64(1.0))).unwrap()
            else {
                panic!("nothing queued");
            };
            super::super::tests::wait(q).unwrap();
        },
        {
            let woken = woken.clone();
            move |w| {
                let r = offered(w, Reading::new(id, at, Value::F64(2.0))).map(|_| ());
                tx.send((r, woken.1.load(Ordering::SeqCst))).unwrap();
            }
        },
    );
    let (done, ended) = mpsc::channel();
    let w2 = w.clone();
    std::thread::spawn(move || done.send(w2.alias(id, "plant/b/power")).unwrap());
    let got = ended.recv_timeout(LIMIT).expect("the change never ended");
    got.unwrap();
    assert_eq!(
        answers.recv_timeout(LIMIT).unwrap(),
        (Err(Wait::EntryInProgress), 0)
    );
    assert_eq!(woken.1.load(Ordering::SeqCst), 1);
    drop((point, thread));
    w.shutdown().unwrap();
}

#[test]
fn a_change_decided_again_waits_for_room_without_holding_up_other_calls() {
    let r = open("room");
    let (w, id) = (&r.w, r.id);
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    // Whether a sync of the log was met, and whether they are held.
    let held = Arc::new((Mutex::new((false, true)), Condvar::new()));
    let (fs, h, clock) = (r.fs.clone(), held.clone(), r.clock.clone());
    let point = passed(
        w,
        &r.dir,
        move |w| {
            let h2 = h.clone();
            fs.set_sync_hook(Some(Arc::new(move |p: &Path| {
                if p.to_string_lossy().contains(".open") {
                    let mut g = h2.0.lock().unwrap();
                    g.0 = true;
                    drop(h2.1.wait_while(g, |(_, on)| *on).unwrap());
                }
            })));
            let fill = |n: usize| {
                let readings: Vec<Reading> = (0..n)
                    .map(|_| {
                        clock.advance(Duration::from_millis(1));
                        Reading::new(id, clock.wall(), Value::F64(1.0))
                    })
                    .collect();
                drop(w.emit(&readings, Intent::Normal, false).unwrap());
            };
            fill(1);
            until("no sync was held", || h.0.lock().unwrap().0);
            until("the first batch was never taken", || {
                w.stats().ingest.queue_depth == 0
            });
            fill(1_024);
        },
        |_| {},
    );
    let w2 = w.clone();
    let route = std::thread::spawn(move || w2.route("c", &Funnel::facts(Select::Ids(vec![id]))));
    until("the change never waited for room", || {
        w.waiting.now().reasons.contains(&Wait::QueueFull)
    });
    let r2 = Reading::new(id, r.clock.wall(), Value::F64(2.0));
    let answer = offered(w, r2).map(|_| ());
    r.fs.set_sync_hook(None);
    held.0.lock().unwrap().1 = false;
    held.1.notify_all();
    route.join().unwrap().unwrap();
    assert_eq!(answer, Err(Wait::QueueFull));
    drop(point);
    w.shutdown().unwrap();
}
