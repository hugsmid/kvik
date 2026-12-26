//! Pause points for the unit tests, armed per store directory.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Point {
    /// Under the decision lock, after a call's facts are taken for provisional streams, before its offer.
    BeforeOffer,
    /// Right after a call's decision.
    AfterDecision,
    /// After a call's acknowledgement, before its delivery step.
    AfterAck,
    /// A call that met a full ingest queue, with the decision lock dropped, before it waits for room.
    WaitingForRoom,
    /// An entry is decided with the deliverer, before the decision lock is taken to queue it.
    EntryPrepared,
    /// An entry is queued and in progress, before its acknowledgement is waited for, with no lock held.
    EntryQueued,
    /// In `take_consumer`, once the start point is read, under the deliverer's lock.
    StartRead,
    /// In `take_consumer`, once its routing change is committed, if it has one, with no lock held.
    TakeCommitted,
    /// In `take_consumer`, under the deliverer's lock, before the pump that sets the consumer up.
    SetUpPump,
    /// In `take_consumer`, once the consumer is set up.
    TakeSetUp,
    /// In a turn of the deliverer, under its lock, between the reads of the turn's bound and of its clocks.
    TurnClocks,
    /// In a turn of the deliverer, under its lock, once what it judges by is read.
    TurnBegun,
    /// In the `kvik-deliver` thread's loop, before it runs the deliverer.
    DeliverThread,
    /// In the `kvik-deliver` thread's loop, once it has decided to read acknowledged batches back.
    DeliverRead,
    /// In the tree job's call for the store's reader, on `kvik-maint`.
    TreeReaders,
    /// In the repair turn's step, on `kvik-maint`.
    RepairTurn,
    /// In the open, before the chunk job's manifest writer opens.
    ManifestOpen,
    /// In the open, once the chunk job's manifest writer has opened or failed.
    ManifestOpened,
    /// In the tree job's begin of a checkpoint, once its cut is taken.
    TreeCut,
    /// In a settle's batch, under the tree job's state lock.
    SettleBatch,
    /// In a confirmation and in the take of a consumer, past the closed check, before the deliverer is held.
    BeforeDeliverer,
    /// Before a catch-up's read of the log, with the deliverer free.
    CatchUpRead,
    /// In a cursor file write, before the file is touched, with no lock held.
    CursorWrite,
    /// In a clean shutdown, under the deliverer's lock, before the cursor files are written.
    ShutdownCursors,
    /// In a shutdown, once the store's lock is free, before the deliverer is closed.
    ShutdownStopped,
    /// In a live session's `next`, with nothing to hand out, before it waits to be rung.
    NextWaits,
    /// A gate's start is claimed, before it is judged; no lock is held.
    GateJudge,
    /// It is judged and not yet put in place; no lock is held.
    GateInstall,
    /// In the listing of a lost file whose copy is back, the duplicate check told of it, before the record.
    Relisting,
    /// In the same, right after the record.
    Relisted,
}

type Hook = Arc<dyn Fn() + Send + Sync>;

static HOOKS: Mutex<Vec<(PathBuf, Point, Hook)>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Runs the hook armed for `dir` at `point`, if any.
pub(crate) fn at(dir: &Path, point: Point) {
    let hook = lock(&HOOKS)
        .iter()
        .find(|(d, p, _)| d == dir && *p == point)
        .map(|(_, _, h)| h.clone());
    if let Some(h) = hook {
        h();
    }
}

fn arm(dir: &Path, point: Point, hook: Hook) {
    let mut hooks = lock(&HOOKS);
    hooks.retain(|(d, p, _)| !(d == dir && *p == point));
    hooks.push((dir.to_path_buf(), point, hook));
}

fn disarm(dir: &Path, point: Point) {
    lock(&HOOKS).retain(|(d, p, _)| !(d == dir && *p == point));
}

/// Runs a hook on every thread that reaches the point until dropped.
pub(crate) struct Hooked(PathBuf, Point);

impl Hooked {
    pub(crate) fn new(dir: &Path, point: Point, hook: impl Fn() + Send + Sync + 'static) -> Hooked {
        arm(dir, point, Arc::new(hook));
        Hooked(dir.to_path_buf(), point)
    }
}

impl Drop for Hooked {
    fn drop(&mut self) {
        disarm(&self.0, self.1);
    }
}

/// A one-shot pause: the first thread to reach the point stops there until [`Gate::release`].
pub(crate) struct Gate {
    dir: PathBuf,
    point: Point,
    reached: Receiver<()>,
    release: Sender<()>,
}

impl Gate {
    pub(crate) fn new(dir: &Path, point: Point) -> Gate {
        let (reached_tx, reached) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let armed = std::sync::atomic::AtomicBool::new(true);
        arm(
            dir,
            point,
            Arc::new(move || {
                if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    let _ = reached_tx.send(());
                    let _ = lock(&release_rx).recv();
                }
            }),
        );
        Gate {
            dir: dir.to_path_buf(),
            point,
            reached,
            release,
        }
    }

    /// Waits until a thread stops at the point.
    pub(crate) fn reached(&self) {
        self.reached
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("{:?} not reached", self.point));
    }

    /// Whether a thread has stopped at the point, once: a caller that may never reach it asks again.
    pub(crate) fn has_reached(&self) -> bool {
        self.reached.try_recv().is_ok()
    }

    pub(crate) fn release(self) {}
}

impl Drop for Gate {
    fn drop(&mut self) {
        disarm(&self.dir, self.point);
        let _ = self.release.send(());
    }
}

/// Runs a call each time a thread reaches the point, until dropped.
pub(crate) struct Run {
    dir: PathBuf,
    point: Point,
}

impl Run {
    pub(crate) fn new(dir: &Path, point: Point, f: impl Fn() + Send + Sync + 'static) -> Run {
        arm(dir, point, Arc::new(f));
        Run {
            dir: dir.to_path_buf(),
            point,
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        disarm(&self.dir, self.point);
    }
}

/// Holds every thread that reaches the point until dropped; [`Hold::new`] returns once one is held.
pub(crate) struct Hold {
    dir: PathBuf,
    point: Point,
    held: Arc<(Mutex<bool>, Condvar)>,
}

impl Hold {
    pub(crate) fn new(dir: &Path, point: Point) -> Hold {
        let held = Arc::new((Mutex::new(true), Condvar::new()));
        let (parked_tx, parked) = mpsc::channel();
        let parked_tx = Mutex::new(parked_tx);
        let h = held.clone();
        arm(
            dir,
            point,
            Arc::new(move || {
                let _ = lock(&parked_tx).send(());
                let (m, cv) = &*h;
                drop(
                    cv.wait_while(lock(m), |on| *on)
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
            }),
        );
        parked
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("{point:?} not held"));
        Hold {
            dir: dir.to_path_buf(),
            point,
            held,
        }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        disarm(&self.dir, self.point);
        let (m, cv) = &*self.held;
        *lock(m) = false;
        cv.notify_all();
    }
}

/// Counts the threads that reach the point until dropped, without holding them.
pub(crate) struct Count {
    dir: PathBuf,
    point: Point,
    n: Arc<std::sync::atomic::AtomicU64>,
}

impl Count {
    pub(crate) fn new(dir: &Path, point: Point) -> Count {
        let n = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let c = n.clone();
        arm(
            dir,
            point,
            Arc::new(move || {
                c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        Count {
            dir: dir.to_path_buf(),
            point,
            n,
        }
    }

    pub(crate) fn get(&self) -> u64 {
        self.n.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for Count {
    fn drop(&mut self) {
        disarm(&self.dir, self.point);
    }
}

/// Runs a call at the point, without holding the thread, until dropped.
pub(crate) struct Call {
    dir: PathBuf,
    point: Point,
}

impl Call {
    pub(crate) fn new(dir: &Path, point: Point, f: impl Fn() + Send + Sync + 'static) -> Call {
        arm(dir, point, Arc::new(f));
        Call {
            dir: dir.to_path_buf(),
            point,
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        disarm(&self.dir, self.point);
    }
}
