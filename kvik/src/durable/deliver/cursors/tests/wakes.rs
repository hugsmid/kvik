//! An executor may run a task where it is woken: no waker finds a cursor file write of its own thread running.

use std::sync::Weak;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Wake, Waker};
use std::time::Instant;

use super::*;
use crate::durable::pause::Run;

/// Takes what is ready for `c`, confirms it and waits again, unless a write runs: its confirmation would wait for it.
struct Inline {
    w: Weak<Writer>,
    woken: AtomicUsize,
    beside_a_write: AtomicUsize,
    confirmed: AtomicUsize,
}

impl Inline {
    fn new(w: &Arc<Writer>) -> Arc<Inline> {
        Arc::new(Inline {
            w: Arc::downgrade(w),
            woken: AtomicUsize::new(0),
            beside_a_write: AtomicUsize::new(0),
            confirmed: AtomicUsize::new(0),
        })
    }

    /// Waits for `c`, which has nothing ready.
    fn wait(self: &Arc<Self>, w: &Writer) {
        let waker = Waker::from(self.clone());
        assert!(w.poll_delivery("c", Some(&waker)).unwrap().is_none());
    }

    /// Wakes so far, those of them beside a write, and confirmations returned.
    fn seen(&self) -> [usize; 3] {
        [&self.woken, &self.beside_a_write, &self.confirmed].map(|n| n.load(Ordering::SeqCst))
    }
}

impl Wake for Inline {
    fn wake(self: Arc<Self>) {
        self.woken.fetch_add(1, Ordering::SeqCst);
        let Some(w) = self.w.upgrade() else { return };
        if !w.hub.as_ref().unwrap().writes().running().is_empty() {
            self.beside_a_write.fetch_add(1, Ordering::SeqCst);
            return;
        }
        let waker = Waker::from(self.clone());
        let mut last = None;
        while let Ok(Some(d)) = w.poll_delivery("c", Some(&waker)) {
            last = Some(d.id);
        }
        if let Some(id) = last {
            w.confirm("c", id).unwrap();
            self.confirmed.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn condition(w: &Writer, name: &str, id: SeriesId) {
    let above = Funnel {
        series: Select::Ids(vec![id]),
        operator: None,
        condition: Some(Condition::above(10.0)),
    };
    w.route(name, &above).unwrap();
    w.route(name, &Funnel::facts(Select::Ids(vec![id])))
        .unwrap();
}

/// Each of `names` has a timed write to make, a second after its last.
fn timed(r: &Rig, names: &[&str]) -> (Arc<Writer>, SeriesId) {
    let (w, id) = r.open();
    for name in names {
        w.take_consumer(name, Start::Now, &Select::None).unwrap();
        condition(&w, name, id);
    }
    // The first changes the latch, the second does not.
    for v in [20.0, 21.0] {
        r.emit(&w, id, v);
        for name in names {
            let last = polled(&w, name).pop().unwrap();
            w.confirm(name, last.id).unwrap();
        }
    }
    let dirty = |d: &mut Deliverer| names.iter().all(|n| d.consumers[*n].dirty);
    assert!(w.hub().unwrap().run_quiet(|d, _| dirty(d)));
    (w, id)
}

#[test]
fn a_wake_beside_a_timed_write_that_is_due_may_confirm_in_place() {
    for thread in [false, true] {
        let r = rig(&format!("wakes-timed-{thread}"));
        let (w, id) = timed(&r, &["c"]);
        let task = Inline::new(&w);
        task.wait(&w);
        let held = (!thread).then(|| Hold::new(&r.config.dir, Point::DeliverThread));
        r.clock.advance(Duration::from_secs(2));
        // The latch changes, so its confirmation writes the cursor file at once.
        r.emit(&w, id, 5.0);
        if !thread {
            w.tick();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while task.seen()[1..] == [0, 0] && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(task.seen()[1..], [0, 1], "by the thread: {thread}");
        drop(held);
        w.shutdown().unwrap();
        assert_eq!(task.seen()[1], 0);
    }
}

#[test]
fn a_confirmation_wakes_with_no_write_begun() {
    let r = rig("wakes-confirm");
    let (w, id) = r.open();
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    condition(&w, "c", id);
    r.emit(&w, id, 20.0);
    let last = polled(&w, "c").pop().unwrap();
    let _held = Hold::new(&r.config.dir, Point::DeliverThread);
    let task = Inline::new(&w);
    task.wait(&w);
    w.confirm("c", last.id).unwrap();
    assert_eq!(task.seen(), [1, 0, 0]);
}

#[test]
fn the_end_of_a_reset_points_write_wakes_a_consumer_that_may_confirm_in_place() {
    let (r, w, id, resync) = reset("wakes-reset");
    condition(&w, "c", id);
    r.emit(&w, id, 20.0);
    let _held = Hold::new(&r.config.dir, Point::DeliverThread);
    let task = Inline::new(&w);
    task.wait(&w);
    w.confirm("c", resync).unwrap();
    // At the confirmation, with delivery paused, and at the end of its write.
    assert_eq!(task.seen()[1..], [0, 1]);
    assert!(polled(&w, "c").is_empty());
}

#[test]
fn a_wake_between_the_timed_writes_of_two_consumers_finds_neither_running() {
    let r = rig("wakes-between");
    let (w, _) = timed(&r, &["c", "d"]);
    let _held = Hold::new(&r.config.dir, Point::DeliverThread);
    let task = Inline::new(&w);
    task.wait(&w);
    r.clock.advance(Duration::from_secs(2));
    let hub = w.hub().unwrap().clone();
    let each = {
        let hub = hub.clone();
        Run::new(&r.config.dir, Point::CursorWrite, move || {
            hub.run_quiet(|d, _| d.wake_all_next());
        })
    };
    w.tick();
    drop(each);
    assert_eq!(task.seen(), [2, 0, 0]);
    assert!(hub.run_quiet(|d, _| ["c", "d"].iter().all(|n| !d.consumers[*n].dirty)));
}

#[test]
fn a_failed_write_wakes_once_it_is_over() {
    let r = rig("wakes-failed");
    let (w, _) = timed(&r, &["c"]);
    let _held = Hold::new(&r.config.dir, Point::DeliverThread);
    let task = Inline::new(&w);
    task.wait(&w);
    r.clock.advance(Duration::from_secs(2));
    r.fs.fail_nth(FaultOp::Sync, "/c.cur", 0, ErrorKind::Other);
    w.tick();
    assert!(w.hub().unwrap().run_quiet(|d, _| d.failed));
    assert_eq!(task.seen(), [1, 0, 0]);
}
