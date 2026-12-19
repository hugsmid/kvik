//! Admission of heavy reads by query slots (the query design's §3.4 and A1.5, `format.md` A.12): the writer makes the
//! store's slot files under `leases/`; a heavy read holds one file's exclusive lock, which the operating system frees
//! if its process dies. A reader with no slot file it can open and lock admits by a semaphore of its own (Q-8337).

use std::cell::Cell;
use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use kvik_log::directory::status::StatusFile;
use kvik_log::directory::{Family, read_latest};
use kvik_log::fs::{Fs, FsFile, OpenMode};
use kvik_log::lease::{parse_slot_name, slot_name};
use kvik_log::store::LEASES_DIR;

use crate::durable::DurableReader;
use crate::env::Clock;
use crate::error::QueryError;
use crate::read::{Admission, QueryStats};

pub(crate) mod budget;

use budget::{Budget, Light, Rates};

/// How often a waiting read tries the slots again (§3.4).
pub(crate) const POLL: Duration = Duration::from_millis(20);
/// How long a stream may go unread before it gives its slot up (§3.4).
pub(crate) const IDLE: Duration = Duration::from_secs(10);

/// Makes `leases/` hold exactly the slot files `0..count` (Q-8338); only once `STORE` is valid, since a `leases/`
/// that is not empty reads as a finished creation (`format.md` A.12). An error leaves those made so far.
pub(crate) fn make_slots(fs: &dyn Fs, store: &Path, count: u32) -> io::Result<()> {
    let dir = store.join(LEASES_DIR);
    let mut have = BTreeSet::new();
    for e in fs.read_dir(&dir)? {
        let Some(n) = parse_slot_name(&e.name) else {
            continue;
        };
        if n < count {
            have.insert(n);
            continue;
        }
        match fs.remove_file(&dir.join(&e.name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    for n in (0..count).filter(|n| !have.contains(n)) {
        match fs.open(&dir.join(slot_name(n)), OpenMode::CreateNew) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

thread_local! {
    static AS_OF_FILES: Cell<u64> = const { Cell::new(0) };
}

/// Counts compacted files read to place an as-of time, for the running call's [`QueryStats`] (Q-8327).
pub(crate) fn as_of_files_read(n: u64) {
    AS_OF_FILES.with(|c| c.set(c.get().saturating_add(n)));
}

fn take_as_of_files() -> u64 {
    AS_OF_FILES.with(|c| c.replace(0))
}

/// Runs heavy read `f` once admitted, before it takes a cut, so that waiting never ages one (A1.10). `f` may take the
/// slot to hold it past its return (a stream); otherwise the slot is given up when `f` returns.
pub(crate) fn heavy<R>(
    r: Arc<DurableReader>,
    f: impl FnOnce(Arc<DurableReader>, &mut Option<Slot>) -> Result<R, QueryError>,
) -> Result<R, QueryError> {
    heavy_with_stats(r, f).map(|(out, _)| out)
}

/// As [`heavy`], also giving the read's own stats, which another call on the reader cannot replace.
pub(crate) fn heavy_with_stats<R>(
    r: Arc<DurableReader>,
    f: impl FnOnce(Arc<DurableReader>, &mut Option<Slot>) -> Result<R, QueryError>,
) -> Result<(R, QueryStats), QueryError> {
    let (slot, waited) = r.admit.slots.admit()?;
    let admission = slot.admission();
    take_as_of_files();
    let budget = slot.budget.clone();
    let scope = budget::scope(budget.clone());
    let mut slot = Some(slot);
    let out = f(r.clone(), &mut slot);
    drop(slot);
    drop(scope);
    let stats = QueryStats {
        admission,
        waited: waited + budget.map_or(Duration::ZERO, |b| b.waited()),
        as_of_files: take_as_of_files(),
    };
    *lock(&r.admit.last) = Some(stats);
    out.map(|o| (o, stats))
}

/// A reader's admission state and its last heavy read's stats.
#[derive(Debug)]
pub(crate) struct Admit {
    slots: Slots,
    light: Option<Light>,
    last: Mutex<Option<QueryStats>>,
}

impl Admit {
    pub(crate) fn new(
        fs: Arc<dyn Fs>,
        store: &Path,
        store_id: [u8; 16],
        clock: Arc<dyn Clock>,
    ) -> Self {
        Admit {
            slots: Slots::new(Inner {
                fs,
                store: store.to_path_buf(),
                store_id,
                clock,
                local: crate::config::DEFAULT_QUERY_SLOTS,
                local_held: AtomicU32::new(0),
                wait: Duration::from_secs(2),
                rates: Rates::default(),
                pause: budget::Pause::default(),
                state: Mutex::default(),
                turn: Condvar::new(),
            }),
            light: None,
            last: Mutex::default(),
        }
    }

    /// Sets `ReaderConfig::query_slots`, `admission_wait` and the budgets' rates, before any read.
    pub(crate) fn configure(&mut self, local: u32, wait: Duration, rates: Rates) {
        let pause = self.slots.inner.pause.clone();
        self.configure_with(local, wait, rates, pause);
    }

    /// As [`Admit::configure`], with how a throttled query waits.
    pub(crate) fn configure_with(
        &mut self,
        local: u32,
        wait: Duration,
        rates: Rates,
        pause: budget::Pause,
    ) {
        let i = &self.slots.inner;
        self.slots = Slots::new(Inner {
            fs: i.fs.clone(),
            store: i.store.clone(),
            store_id: i.store_id,
            clock: i.clock.clone(),
            local,
            local_held: AtomicU32::new(0),
            wait,
            rates,
            pause,
            state: Mutex::default(),
            turn: Condvar::new(),
        });
        self.light = Light::new(&self.slots.inner.env(), rates);
    }

    /// Takes one light unit when a light rate is configured; `Busy` when the wait would pass `admission_wait`.
    pub(crate) fn light(&self) -> Result<(), QueryError> {
        match &self.light {
            Some(l) => l
                .take(self.slots.inner.wait)
                .map_err(|retry_after| QueryError::Busy {
                    running: 0,
                    retry_after,
                }),
            None => Ok(()),
        }
    }

    pub(crate) fn last(&self) -> Option<QueryStats> {
        *lock(&self.last)
    }
}

/// The slots of one reader: first come, first served within the process (§3.4).
#[derive(Debug)]
pub(crate) struct Slots {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    fs: Arc<dyn Fs>,
    store: PathBuf,
    store_id: [u8; 16],
    clock: Arc<dyn Clock>,
    /// The process-local semaphore's size (`ReaderConfig::query_slots`).
    local: u32,
    /// Local slots held; kept outside `state` so that giving one up never takes a lock (a sweep drops holds under it).
    local_held: AtomicU32,
    wait: Duration,
    rates: Rates,
    pause: budget::Pause,
    state: Mutex<State>,
    /// Signalled when the queue's front leaves it.
    turn: Condvar,
}

#[derive(Debug, Default)]
struct State {
    next: u64,
    queue: VecDeque<u64>,
    /// Streams' holds, for the idle release.
    streams: Vec<Weak<Hold>>,
    reaper: bool,
}

#[derive(Debug)]
enum Held {
    File { _lock: Box<dyn FsFile> },
    Local(Arc<Inner>),
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Held::Local(i) = self {
            i.local_held.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// A stream's word: its `next` calls in multiples of [`COUNT`], and these flags. The stream sets [`WORKING`] and
/// sweeps set [`REVOKED`] by exchange, so that a `next` and the idle release never both win (I2).
const WORKING: u64 = 1;
/// No `next` has ended since the last sweep looked; the first to end stamps its time.
const LOOKED: u64 = 2;
const REVOKED: u64 = 4;
const COUNT: u64 = 8;

/// A stream is timed without a clock read per row (Q-10221): the first `next` after a sweep's look stamps the time.
#[derive(Debug)]
struct Hold {
    held: Mutex<Option<Held>>,
    admission: Admission,
    word: AtomicU64,
    stamp_at: AtomicU64,
    /// The word's count at the stamp.
    stamp_count: AtomicU64,
    /// The latest time, as of the last look, at which the stream may have returned to its consumer.
    since: AtomicU64,
}

impl Hold {
    /// A sweep's look, under the state lock: gives the slot up, and is `true`, once the stream went unread for [`IDLE`];
    /// at most one look late (Q-10540).
    fn look(&self, now: u64) -> bool {
        let w = self.word.load(Ordering::Acquire);
        if w & WORKING != 0 {
            return false;
        }
        let last = if w & LOOKED != 0 {
            self.since.load(Ordering::Relaxed)
        } else if self.stamp_count.load(Ordering::Relaxed) == w & !(COUNT - 1) {
            self.stamp_at.load(Ordering::Relaxed)
        } else {
            now
        };
        self.since.store(last, Ordering::Relaxed);
        let idle = now.saturating_sub(last) >= IDLE.as_nanos() as u64;
        let next = w | LOOKED | if idle { REVOKED } else { 0 };
        if self
            .word
            .compare_exchange(w, next, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        if idle {
            drop(lock(&self.held).take());
        }
        idle
    }
}

/// One admitted heavy read's slot; given up when dropped.
#[derive(Debug)]
pub(crate) struct Slot {
    hold: Arc<Hold>,
    inner: Arc<Inner>,
    budget: Option<Arc<Budget>>,
}

enum Tried {
    Got(Held, Admission),
    Busy(u32),
}

impl Inner {
    fn now(&self) -> u64 {
        self.clock.monotonic().0
    }

    fn env(&self) -> budget::Env {
        budget::Env {
            fs: self.fs.clone(),
            store: self.store.clone(),
            store_id: self.store_id,
            clock: self.clock.clone(),
            pause: self.pause.clone(),
        }
    }

    /// The slot numbers to try: below the status file's count, or every one found when it cannot be read (Q-8338).
    fn listing(&self) -> Vec<u32> {
        let count = read_latest(&*self.fs, &self.store, Family::Status, |b| {
            StatusFile::decode(b, &self.store_id)
        })
        .ok()
        .flatten()
        .map(|(_, s)| s.slot_count)
        .filter(|&n| n > 0);
        let Ok(entries) = self.fs.read_dir(&self.store.join(LEASES_DIR)) else {
            return Vec::new();
        };
        let mut v: Vec<u32> = entries
            .iter()
            .filter_map(|e| parse_slot_name(&e.name))
            .filter(|&n| count.is_none_or(|c| n < c))
            .collect();
        v.sort_unstable();
        v
    }

    /// One try: a slot file's lock, else this process's semaphore when no slot file can be opened and locked.
    fn try_take(self: &Arc<Self>, listing: &[u32]) -> Tried {
        let dir = self.store.join(LEASES_DIR);
        let mut running = 0u32;
        for &n in listing {
            let Ok(f) = self.fs.open(&dir.join(slot_name(n)), OpenMode::Read) else {
                continue;
            };
            match f.try_lock_exclusive() {
                Ok(true) => return Tried::Got(Held::File { _lock: f }, Admission::Shared),
                Ok(false) => running += 1,
                Err(_) => {}
            }
        }
        if running > 0 {
            return Tried::Busy(running);
        }
        match self
            .local_held
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.local).then_some(n + 1)
            }) {
            Ok(_) => Tried::Got(Held::Local(self.clone()), Admission::Local),
            Err(n) => Tried::Busy(n),
        }
    }

    /// Gives up the slots of streams left unread for [`IDLE`].
    fn sweep(&self, s: &mut State) {
        let now = self.now();
        s.streams
            .retain(|w| w.upgrade().is_some_and(|h| !h.look(now)));
    }
}

impl Slots {
    fn new(inner: Inner) -> Self {
        Slots {
            inner: Arc::new(inner),
        }
    }

    /// A slot, waiting up to `admission_wait` in polls of [`POLL`]; `Busy` if none came free. Callers try in arrival
    /// order, each at least once (Q-10222); a caller spends a poll only on its own failed try or a poll's wait behind
    /// another. The front caller also sweeps idle streams.
    pub(crate) fn admit(&self) -> Result<(Slot, Duration), QueryError> {
        let inner = &self.inner;
        let start = inner.now();
        let polls =
            u64::try_from(inner.wait.as_nanos().div_ceil(POLL.as_nanos())).unwrap_or(u64::MAX);
        let ticket = {
            let mut s = lock(&inner.state);
            let t = s.next;
            s.next += 1;
            s.queue.push_back(t);
            t
        };
        let _queued = Queued { inner, ticket };
        let mut listing: Option<Vec<u32>> = None;
        let mut spent = 0u64;
        let mut s = lock(&inner.state);
        loop {
            if s.queue.front() != Some(&ticket) {
                let (g, t) = inner
                    .turn
                    .wait_timeout(s, POLL)
                    .unwrap_or_else(PoisonError::into_inner);
                s = g;
                if t.timed_out() {
                    spent += 1;
                }
                continue;
            }
            inner.sweep(&mut s);
            let l = listing.get_or_insert_with(|| inner.listing());
            match inner.try_take(l) {
                Tried::Got(held, admission) => {
                    drop(s);
                    let now = inner.now();
                    let slot = Slot {
                        hold: Arc::new(Hold {
                            held: Mutex::new(Some(held)),
                            admission,
                            word: AtomicU64::new(LOOKED),
                            stamp_at: AtomicU64::new(0),
                            stamp_count: AtomicU64::new(0),
                            since: AtomicU64::new(now),
                        }),
                        inner: inner.clone(),
                        budget: Budget::new(&inner.env(), inner.rates),
                    };
                    return Ok((slot, Duration::from_nanos(now.saturating_sub(start))));
                }
                Tried::Busy(running) if spent >= polls => {
                    drop(s);
                    return Err(QueryError::Busy {
                        running,
                        retry_after: inner.wait,
                    });
                }
                Tried::Busy(_) => {
                    drop(s);
                    std::thread::sleep(POLL);
                    spent += 1;
                    s = lock(&inner.state);
                }
            }
        }
    }
}

/// A caller's place in the queue, left on return or unwind so that no caller waits on one gone.
struct Queued<'a> {
    inner: &'a Inner,
    ticket: u64,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        lock(&self.inner.state).queue.retain(|&t| t != self.ticket);
        self.inner.turn.notify_all();
    }
}

impl Slot {
    pub(crate) fn admission(&self) -> Admission {
        self.hold.admission
    }

    /// Makes the slot a stream's: given up once the stream goes unread for [`IDLE`].
    pub(crate) fn for_stream(&self) {
        self.hold.since.store(self.inner.now(), Ordering::SeqCst);
        let start = {
            let mut s = lock(&self.inner.state);
            s.streams.push(Arc::downgrade(&self.hold));
            !std::mem::replace(&mut s.reaper, true)
        };
        if start {
            reaper(Arc::downgrade(&self.inner));
        }
    }

    /// Makes this slot's budget the one the thread's reads charge until the guard drops.
    pub(crate) fn charging(&self) -> budget::Scope {
        budget::scope(self.budget.clone())
    }

    /// Enters a stream's `next`: `false` if its slot was given up for idleness.
    pub(crate) fn enter(&self) -> bool {
        let word = &self.hold.word;
        let mut w = word.load(Ordering::Acquire);
        loop {
            if w & REVOKED != 0 {
                return false;
            }
            match word.compare_exchange_weak(w, w | WORKING, Ordering::Acquire, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) => w = now,
            }
        }
    }

    /// Leaves a stream's `next`.
    pub(crate) fn leave(&self) {
        let h = &self.hold;
        // A plain store: while WORKING is set no sweep's exchange can succeed, so the word is this stream's alone.
        let w = h.word.load(Ordering::Relaxed);
        let count = (w & !(COUNT - 1)).wrapping_add(COUNT);
        if w & LOOKED != 0 {
            h.stamp_at.store(self.inner.now(), Ordering::Relaxed);
            h.stamp_count.store(count, Ordering::Relaxed);
        }
        h.word.store(count, Ordering::Release);
    }
}

/// The idle release while no read of this process waits (a paused consumer, §3.4): a thread that lives while streams
/// hold slots.
fn reaper(inner: Weak<Inner>) {
    let again = inner.clone();
    let spawned = std::thread::Builder::new()
        .name("kvik-slots".into())
        .spawn(move || {
            loop {
                std::thread::sleep(IDLE / 10);
                let Some(i) = inner.upgrade() else {
                    return;
                };
                let mut s = lock(&i.state);
                i.sweep(&mut s);
                if s.streams.is_empty() {
                    s.reaper = false;
                    return;
                }
            }
        });
    if spawned.is_err()
        && let Some(i) = again.upgrade()
    {
        lock(&i.state).reaper = false;
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(word: u64) -> Hold {
        Hold {
            held: Mutex::new(None),
            admission: Admission::Shared,
            word: AtomicU64::new(word),
            stamp_at: AtomicU64::new(0),
            stamp_count: AtomicU64::new(COUNT),
            since: AtomicU64::new(0),
        }
    }

    #[test]
    fn a_look_never_gives_up_the_slot_of_a_stream_inside_next() {
        let late = 2 * IDLE.as_nanos() as u64;
        for word in [COUNT | WORKING, COUNT | WORKING | LOOKED] {
            let h = hold(word);
            assert!(!h.look(late));
            assert_eq!(h.word.load(Ordering::SeqCst), word);
        }
        assert!(hold(COUNT | LOOKED).look(late));
    }
}
