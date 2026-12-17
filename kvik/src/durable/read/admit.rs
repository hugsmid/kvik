//! Admission of heavy reads by query slots (the query design's §3.4 and A1.5, `format.md` A.12): the writer makes the
//! store's slot files under `leases/`; a heavy read holds one file's exclusive lock, which the operating system frees
//! if its process dies. A reader with no slot file it can open and lock admits by a semaphore of its own (Q-8337).

use std::cell::Cell;
use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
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
    let (slot, waited) = r.admit.slots.admit()?;
    let admission = slot.admission();
    take_as_of_files();
    let mut slot = Some(slot);
    let out = f(r.clone(), &mut slot);
    drop(slot);
    *lock(&r.admit.last) = Some(QueryStats {
        admission,
        waited,
        as_of_files: take_as_of_files(),
    });
    out
}

/// A reader's admission state and its last heavy read's stats.
#[derive(Debug)]
pub(crate) struct Admit {
    slots: Slots,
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
                wait: Duration::from_secs(2),
                state: Mutex::default(),
            }),
            last: Mutex::default(),
        }
    }

    /// Sets `ReaderConfig::query_slots` and `admission_wait`, before any read.
    pub(crate) fn configure(&mut self, local: u32, wait: Duration) {
        let i = &self.slots.inner;
        self.slots = Slots::new(Inner {
            fs: i.fs.clone(),
            store: i.store.clone(),
            store_id: i.store_id,
            clock: i.clock.clone(),
            local,
            wait,
            state: Mutex::default(),
        });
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
    wait: Duration,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    next: u64,
    queue: VecDeque<u64>,
    local_held: u32,
    /// Heavy reads seen holding a slot at the last try.
    running: u32,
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
            let mut s = lock(&i.state);
            s.local_held = s.local_held.saturating_sub(1);
        }
    }
}

#[derive(Debug)]
struct Hold {
    held: Mutex<Option<Held>>,
    admission: Admission,
    /// The reader's monotonic time, in nanoseconds, when the stream last returned to its consumer.
    active: AtomicU64,
    /// Inside a `next`: never idle.
    working: AtomicBool,
}

/// One admitted heavy read's slot; given up when dropped.
#[derive(Debug)]
pub(crate) struct Slot {
    hold: Arc<Hold>,
    inner: Arc<Inner>,
}

enum Tried {
    Got(Held, Admission),
    Busy(u32),
}

impl Inner {
    fn now(&self) -> u64 {
        self.clock.monotonic().0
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
    fn try_take(self: &Arc<Self>, s: &mut State, listing: &[u32]) -> Tried {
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
        if s.local_held < self.local {
            s.local_held += 1;
            return Tried::Got(Held::Local(self.clone()), Admission::Local);
        }
        Tried::Busy(s.local_held)
    }

    /// Gives up the slots of streams left unread for [`IDLE`]; returns them to be dropped outside the state lock.
    fn sweep(&self, s: &mut State, out: &mut Vec<Held>) {
        let now = self.now();
        s.streams.retain(|w| {
            let Some(h) = w.upgrade() else {
                return false;
            };
            if h.working.load(Ordering::SeqCst)
                || now.saturating_sub(h.active.load(Ordering::SeqCst)) < IDLE.as_nanos() as u64
            {
                return true;
            }
            out.extend(lock(&h.held).take());
            false
        });
    }
}

impl Slots {
    fn new(inner: Inner) -> Self {
        Slots {
            inner: Arc::new(inner),
        }
    }

    /// A slot, waiting up to `admission_wait` in polls of [`POLL`]; `Busy` if none came free. Also the waiters' sweep
    /// of idle streams.
    pub(crate) fn admit(&self) -> Result<(Slot, Duration), QueryError> {
        let inner = &self.inner;
        let start = inner.now();
        let ticket = {
            let mut s = lock(&inner.state);
            let t = s.next;
            s.next += 1;
            s.queue.push_back(t);
            t
        };
        let polls =
            u64::try_from(inner.wait.as_nanos().div_ceil(POLL.as_nanos())).unwrap_or(u64::MAX);
        let mut listing: Option<Vec<u32>> = None;
        let mut tried = 0u64;
        loop {
            let mut freed = Vec::new();
            inner.sweep(&mut lock(&inner.state), &mut freed);
            // Released before this poll's try, so that it can take what the sweep gave up.
            drop(freed);
            let got = {
                let mut s = lock(&inner.state);
                if s.queue.front() == Some(&ticket) {
                    let l = listing.get_or_insert_with(|| inner.listing());
                    match inner.try_take(&mut s, l) {
                        Tried::Got(held, admission) => {
                            s.queue.pop_front();
                            Some((held, admission))
                        }
                        Tried::Busy(n) => {
                            s.running = n;
                            None
                        }
                    }
                } else {
                    None
                }
            };
            if let Some((held, admission)) = got {
                let slot = Slot {
                    hold: Arc::new(Hold {
                        held: Mutex::new(Some(held)),
                        admission,
                        active: AtomicU64::new(inner.now()),
                        working: AtomicBool::new(false),
                    }),
                    inner: inner.clone(),
                };
                return Ok((
                    slot,
                    Duration::from_nanos(inner.now().saturating_sub(start)),
                ));
            }
            if tried >= polls {
                let mut s = lock(&inner.state);
                s.queue.retain(|&t| t != ticket);
                return Err(QueryError::Busy {
                    running: s.running,
                    retry_after: inner.wait,
                });
            }
            std::thread::sleep(POLL);
            tried += 1;
        }
    }
}

impl Slot {
    pub(crate) fn admission(&self) -> Admission {
        self.hold.admission
    }

    /// Makes the slot a stream's: given up once the stream goes unread for [`IDLE`].
    pub(crate) fn for_stream(&self) {
        self.hold.active.store(self.inner.now(), Ordering::SeqCst);
        let start = {
            let mut s = lock(&self.inner.state);
            s.streams.push(Arc::downgrade(&self.hold));
            !std::mem::replace(&mut s.reaper, true)
        };
        if start {
            reaper(Arc::downgrade(&self.inner));
        }
    }

    /// Enters a stream's `next`: `false` if its slot was given up, or is given up now, for idleness.
    pub(crate) fn enter(&self) -> bool {
        let idle = self
            .inner
            .now()
            .saturating_sub(self.hold.active.load(Ordering::SeqCst))
            >= IDLE.as_nanos() as u64;
        let mut held = lock(&self.hold.held);
        // Dropped after the guard: a local slot's release takes the state lock, which the sweep holds before this one.
        let given_up = if idle { held.take() } else { None };
        let on = held.is_some();
        if on {
            self.hold.working.store(true, Ordering::SeqCst);
        }
        drop(held);
        drop(given_up);
        on
    }

    /// Leaves a stream's `next`: idle from now.
    pub(crate) fn leave(&self) {
        self.hold.active.store(self.inner.now(), Ordering::SeqCst);
        self.hold.working.store(false, Ordering::SeqCst);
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
                let mut freed = Vec::new();
                let mut s = lock(&i.state);
                i.sweep(&mut s, &mut freed);
                if s.streams.is_empty() {
                    s.reaper = false;
                    return;
                }
                drop(s);
                drop(freed);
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
