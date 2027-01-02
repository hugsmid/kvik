//! The scheduled check of live local files against the catalogue's hashes (`spec.md` §8 Hashes; repair design
//! 2.2; Q-10375, Q-10385, Q-10386, Q-10389). A finder only: a compacted file is marked for the chunk job, a log segment is
//! held in the check's own set (never in the latch, whose marks the job takes as compacted files).

mod handle;
mod maintenance;
mod record;
mod source;
pub(crate) mod state;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use kvik_files::desc::kind;
use kvik_log::fs::Fs;
use kvik_log::name::SegmentName;
use kvik_log::store::LOG_DIR;
use kvik_log::writer::share::Next;

pub(crate) use self::handle::Handle;
pub(crate) use self::maintenance::Maintenance;
pub(crate) use self::source::SlotSource;
use self::state::State;
use super::lock;
use super::loss::Latch;
use super::manifest::listing::sealed_in_log;
use super::release::DeviceReadBack;
use crate::env::Clock;
use crate::time::Timestamp;

/// Bytes one step reads: the share charges at most its piece a step, so a larger one would exceed `io_rate`.
pub(crate) const PIECE: usize = kvik_log::writer::share::PIECE as usize;
/// How long the check idles after its state file could not be written.
const RETRY: Duration = Duration::from_secs(60);
/// Q-640's waits between reads of a file that failed: 10 s doubling to 10 min, where health names it.
const RETRY_FIRST: Duration = kvik_log::writer::DESCRIBE_RETRY_INTERVAL;
const RETRY_MAX: Duration = kvik_log::writer::DESCRIBE_RETRY_MAX;
/// Q-10389: how long, on the monotonic clock, the wall clock must stay behind a pass's start before the pass restarts.
const BEHIND_RESET: Duration = Duration::from_secs(3_600);
/// How often an idle check counts the unlisted segments again.
const RECOUNT: Duration = Duration::from_secs(3_600);

/// A file's place in a pass: `(kind, generation, file_id)` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Key {
    pub(crate) kind: u8,
    pub(crate) generation: u32,
    pub(crate) file_id: u64,
}

impl Key {
    /// After every file: the cursor of a pass that is through.
    pub(crate) const END: Key = Key {
        kind: u8::MAX,
        generation: u32::MAX,
        file_id: u64::MAX,
    };
}

/// A live local file the check reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub(crate) key: Key,
    pub(crate) hash: [u8; 32],
}

/// What the catalogue says of a file now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// Listed live with this hash and named damaged on hot by no uncleared quarantine record.
    Live([u8; 32]),
    /// A quarantine record names it damaged on hot (reason 1).
    Quarantined,
    /// Retired or unknown.
    Gone,
}

/// The catalogue as the check sees it; `None` while it cannot be read now (the slot is driven).
pub(crate) trait Source: Send {
    /// The live local segments and compacted files with a hash and no uncleared reason 1 finding, in key order.
    fn live(&mut self) -> Option<Vec<Item>>;
    /// One file.
    fn look(&mut self, key: Key) -> Option<Look>;
    /// Every log segment a record names, live or not, as `(generation, file_id)`.
    fn named_segments(&mut self) -> Option<BTreeSet<(u32, u64)>>;
}

/// The due time of the file after `done` of the pass's `total` bytes: spread evenly by bytes over `period`.
pub(crate) fn due(pass_start: i64, period: Duration, done: u64, total: u64) -> i64 {
    if total == 0 {
        return pass_start;
    }
    let (p, d, t) = (
        period.as_nanos(),
        u128::from(done.min(total)),
        u128::from(total),
    );
    let off = p.checked_mul(d).map_or_else(|| p / t * d, |x| x / t);
    pass_start.saturating_add(i64::try_from(off).unwrap_or(i64::MAX))
}

/// A file of the pass with its length when the pass fixed its list.
#[derive(Clone, Copy, Debug)]
struct Entry {
    item: Item,
    len: u64,
    /// Bytes of the pass before it.
    before: u64,
    /// The compacted file's repairs before its read (Q-11994).
    repairs: u64,
}

#[derive(Debug)]
struct Pass {
    start: i64,
    total: u64,
    todo: VecDeque<Entry>,
    /// Findings past [`PENDING_CAP`]: the stored cursor stays on the first.
    held: BTreeMap<Key, u64>,
    last_complete: Option<i64>,
    through: bool,
}

impl Pass {
    fn state(&self, pending: &BTreeSet<Key>) -> State {
        self.state_after(pending, false, None, 0)
    }

    /// The state once the front file is popped (if `pop`) and `hold` is held, before either is applied.
    fn state_after(
        &self,
        pending: &BTreeSet<Key>,
        pop: bool,
        hold: Option<(Key, u64)>,
        now: i64,
    ) -> State {
        let next = self
            .todo
            .get(usize::from(pop))
            .map_or((Key::END, self.total), |e| (e.item.key, e.before));
        let (next, done) = self
            .held
            .iter()
            .map(|(k, b)| (*k, *b))
            .chain(hold)
            .filter(|h| h.0 < next.0)
            .min()
            .unwrap_or(next);
        let through = pop && self.todo.len() == 1 && !self.through;
        State {
            pass_start: self.start,
            total: self.total,
            done,
            next,
            last_complete: if through {
                Some(now)
            } else {
                self.last_complete
            },
            pending: pending.iter().copied().collect(),
        }
    }
}

/// Why a file is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
    Scheduled,
    /// A suspect or a pending finding: one mismatching read is the finding.
    Suspect,
    /// After a failed read (Q-10385).
    Retry,
}

/// One read under way: the first, or the confirming read of a mismatch (Q-10256).
struct Reading {
    entry: Entry,
    why: Why,
    second: bool,
    rb: DeviceReadBack,
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Clean {
        verified: bool,
    },
    Mismatch,
    Unreadable,
    /// Retired, replaced or quarantined since it was queued: not read.
    Skipped,
}

enum Work {
    None,
    Read(Box<Reading>),
    Record {
        entry: Entry,
        why: Why,
        outcome: Outcome,
    },
}

/// The check: one turn of the maintenance thread, after every other task is idle.
pub(crate) struct Scrub {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
    clock: Arc<dyn Clock>,
    period: Duration,
    source: Box<dyn Source>,
    latch: Arc<Latch>,
    handle: Arc<Handle>,
    pass: Option<Pass>,
    pending: BTreeSet<Key>,
    /// The hash each pending or held finding of this process was read against (Q-10754); a pending key loaded at a
    /// start has none and is read again as a suspect.
    found: BTreeMap<Key, [u8; 32]>,
    /// The synced state is behind memory: a pending entry left, or a pass start was reset.
    dirty: bool,
    loaded: bool,
    work: Work,
    retry_at: Option<i64>,
    busy: bool,
    behind_since: Option<u64>,
    /// When `unlisted` was last counted, monotonic nanoseconds.
    counted_at: Option<u64>,
}

/// What the check is built from.
pub(crate) struct Parts {
    pub(crate) fs: Arc<dyn Fs>,
    pub(crate) dir: PathBuf,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) period: Duration,
    pub(crate) source: Box<dyn Source>,
    pub(crate) latch: Arc<Latch>,
    pub(crate) handle: Arc<Handle>,
}

/// The check and its handle for a writer whose manifest takes records; `None` with `scrub.period` off.
pub(crate) fn build(
    config: &crate::config::StoreConfig,
    env: &crate::env::Env,
    dir: &Path,
    latch: &Arc<Latch>,
    slot: &SlotSource,
) -> Option<(Scrub, Arc<Handle>)> {
    let period = config.scrub.period?;
    let handle = Arc::new(Handle::default());
    let scrub = Scrub::new(Parts {
        fs: env.fs.clone(),
        dir: dir.to_path_buf(),
        clock: env.clock.clone(),
        period,
        source: Box::new(slot.clone()),
        latch: latch.clone(),
        handle: handle.clone(),
    });
    Some((scrub, handle))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Idle,
    Load,
    Save,
    Read,
    Record,
    Suspect,
    Retry,
    Start,
    Count,
}

impl Scrub {
    pub(crate) fn new(p: Parts) -> Self {
        Self {
            fs: p.fs,
            dir: p.dir,
            clock: p.clock,
            period: p.period,
            source: p.source,
            latch: p.latch,
            handle: p.handle,
            pass: None,
            pending: BTreeSet::new(),
            found: BTreeMap::new(),
            dirty: false,
            loaded: false,
            work: Work::None,
            retry_at: None,
            busy: false,
            behind_since: None,
            counted_at: None,
        }
    }

    fn now(&self) -> i64 {
        self.clock.wall().0
    }

    fn mono(&self) -> u64 {
        self.clock.monotonic().0
    }

    fn period_ns(&self) -> i64 {
        i64::try_from(self.period.as_nanos()).unwrap_or(i64::MAX)
    }

    fn action(&mut self) -> Action {
        let now = self.now();
        if std::mem::take(&mut self.busy) || self.retry_at.is_some_and(|r| now < r) {
            return Action::Idle;
        }
        if let Some(start) = self.pass.as_ref().map(|p| p.start) {
            if start > now {
                let mono = self.mono();
                let since = *self.behind_since.get_or_insert(mono);
                if mono.saturating_sub(since) < BEHIND_RESET.as_nanos() as u64 {
                    return Action::Idle;
                }
                self.pass.as_mut().expect("pass").start = now;
                self.dirty = true;
            }
            self.behind_since = None;
        }
        match &self.work {
            Work::Read(_) => return Action::Read,
            Work::Record { .. } => return Action::Record,
            Work::None => {}
        }
        if !self.loaded {
            return Action::Load;
        }
        if self.dirty && self.pass.is_some() {
            return Action::Save;
        }
        if !lock(&self.handle.0).suspects.is_empty() {
            return Action::Suspect;
        }
        let mono = self.mono();
        if lock(&self.handle.0)
            .unreadable
            .values()
            .any(|r| r.at <= mono)
        {
            return Action::Retry;
        }
        let Some(p) = &self.pass else {
            return Action::Start;
        };
        if p.through {
            lock(&self.handle.0).due = None;
            return if now >= p.start.saturating_add(self.period_ns()) {
                Action::Start
            } else if self
                .counted_at
                .is_none_or(|c| mono.saturating_sub(c) >= RECOUNT.as_nanos() as u64)
            {
                Action::Count
            } else {
                Action::Idle
            };
        }
        let Some(e) = p.todo.front() else {
            return Action::Idle;
        };
        let d = due(p.start, self.period, e.before, p.total);
        lock(&self.handle.0).due = Some(d);
        if now >= d {
            Action::Read
        } else if self
            .counted_at
            .is_none_or(|c| mono.saturating_sub(c) >= RECOUNT.as_nanos() as u64)
        {
            Action::Count
        } else {
            Action::Idle
        }
    }

    fn entries(&self, items: Vec<Item>, mut before: u64) -> VecDeque<Entry> {
        items
            .into_iter()
            .map(|item| {
                let len = self.len_of(item.key);
                let e = Entry {
                    item,
                    len,
                    before,
                    repairs: 0,
                };
                before = before.saturating_add(len);
                e
            })
            .collect()
    }

    fn load(&mut self) {
        let Some(live) = self.source.live() else {
            self.busy = true;
            return;
        };
        self.loaded = true;
        let Some(s) = state::read(&*self.fs, &self.dir) else {
            return;
        };
        let items: Vec<Item> = live.into_iter().filter(|i| i.key >= s.next).collect();
        let todo = self.entries(items, s.done);
        {
            let mut h = lock(&self.handle.0);
            for k in s.pending.iter().rev() {
                h.suspects.retain(|x| *x != (k.kind, k.file_id));
                h.suspects.push_front((k.kind, k.file_id));
            }
        }
        self.pending = s.pending.iter().copied().collect();
        let through = todo.is_empty();
        let last_complete = if through && s.next != Key::END {
            self.dirty = true;
            Some(self.now())
        } else {
            s.last_complete
        };
        self.set_started(s.pass_start, last_complete);
        self.pass = Some(Pass {
            start: s.pass_start,
            total: s.total,
            through,
            todo,
            held: BTreeMap::new(),
            last_complete,
        });
    }

    fn start(&mut self) {
        let Some(live) = self.source.live() else {
            self.busy = true;
            return;
        };
        let now = self.now();
        let todo = self.entries(live, 0);
        let total = todo.back().map_or(0, |e| e.before + e.len);
        let through = todo.is_empty();
        let last_complete = if through {
            Some(now)
        } else {
            self.pass.as_ref().and_then(|p| p.last_complete)
        };
        let pass = Pass {
            start: now,
            total,
            through,
            todo,
            held: BTreeMap::new(),
            last_complete,
        };
        if let Err(e) = state::write(&*self.fs, &self.dir, &pass.state(&self.pending)) {
            self.failed_write(e);
            return;
        }
        self.dirty = false;
        self.set_started(now, last_complete);
        self.counted_at = None;
        self.pass = Some(pass);
        self.resolve();
    }

    fn save(&mut self) {
        let st = self.pass.as_ref().expect("pass").state(&self.pending);
        match state::write(&*self.fs, &self.dir, &st) {
            Ok(()) => self.dirty = false,
            Err(e) => self.failed_write(e),
        }
    }

    fn set_started(&self, start: i64, last: Option<i64>) {
        let mut s = lock(&self.handle.0);
        s.stats.pass_started = Some(Timestamp(start));
        s.stats.last_pass_completed = last.map(Timestamp);
    }

    /// Q-10375: the log's sealed segments that no record names, which no pass reads; and the strays beside them, which
    /// are none of them (format.md A.12).
    fn count_unlisted(&mut self) {
        let Some(named) = self.source.named_segments() else {
            self.busy = true;
            return;
        };
        self.counted_at = Some(self.mono());
        // Unreadable, or a misnamed file among them: what the last good look found stands.
        let strays = kvik_log::store::read_descriptor(&*self.fs, &self.dir)
            .ok()
            .and_then(|d| sealed_in_log(&*self.fs, &self.dir, d.store_id).ok())
            .map(|s| s.strays);
        let n = self.fs.read_dir(&self.dir.join(LOG_DIR)).map_or(0, |es| {
            es.iter()
                .filter_map(|e| SegmentName::parse(&e.name))
                .filter(|s| s.sealed)
                .map(|s| (s.generation, s.file_id))
                .filter(|s| {
                    !named.contains(s) && !strays.as_ref().is_some_and(|x| x.named.contains(s))
                })
                .count()
        });
        if let Some(s) = strays {
            self.latch.set_strays(s);
        }
        lock(&self.handle.0).stats.unlisted = n as u64;
    }

    fn len_of(&self, key: Key) -> u64 {
        self.fs
            .open(&self.path(key), kvik_log::fs::OpenMode::Read)
            .and_then(|f| f.len())
            .unwrap_or(0)
    }

    fn path(&self, key: Key) -> PathBuf {
        if key.kind == kind::COMPACTED {
            super::compact::publish::final_path(&self.dir, key.generation, key.file_id)
        } else {
            super::release_executor::segment_path(&self.dir, key.generation, key.file_id)
        }
    }

    fn begin(&mut self, mut entry: Entry, why: Why, second: bool) {
        // Before the open: a repair after it must not be marked by what the old file held.
        entry.repairs = self.repairs(entry.item.key);
        let path = self.path(entry.item.key);
        self.work = match DeviceReadBack::start(&*self.fs, &path, entry.item.hash, self.now()) {
            Ok(rb) => Work::Read(Box::new(Reading {
                entry,
                why,
                second,
                rb,
            })),
            Err(_) => Work::Record {
                entry,
                why,
                outcome: Outcome::Unreadable,
            },
        };
    }

    /// Begins a read of a queued file if the catalogue still lists it with the queued hash; else records a skip.
    fn begin_listed(&mut self, item: Item, before: u64, why: Why) {
        let entry = Entry {
            item,
            len: self.len_of(item.key),
            before,
            repairs: 0,
        };
        match self.source.look(item.key) {
            None => {
                self.busy = true;
                if why == Why::Suspect {
                    let k = (item.key.kind, item.key.file_id);
                    let mut h = lock(&self.handle.0);
                    if !h.suspects.contains(&k) {
                        h.suspects.push_front(k);
                    }
                }
            }
            Some(Look::Live(h)) if h == item.hash => {
                self.begin(entry, why, why == Why::Suspect);
            }
            Some(_) => {
                self.work = Work::Record {
                    entry,
                    why,
                    outcome: Outcome::Skipped,
                };
            }
        }
    }

    fn suspect(&mut self) {
        let Some(live) = self.source.live() else {
            self.busy = true;
            return;
        };
        let Some((k, id)) = lock(&self.handle.0).suspects.pop_front() else {
            return;
        };
        match live
            .into_iter()
            .find(|i| i.key.kind == k && i.key.file_id == id)
        {
            Some(item) => self.begin_listed(item, 0, Why::Suspect),
            None => {
                let gone: Vec<Key> = self
                    .pending
                    .iter()
                    .filter(|p| p.kind == k && p.file_id == id)
                    .copied()
                    .collect();
                for p in gone {
                    self.pending.remove(&p);
                    self.dirty = true;
                }
            }
        }
    }

    fn retry(&mut self) {
        let mono = self.mono();
        let due = lock(&self.handle.0)
            .unreadable
            .values()
            .find(|r| r.at <= mono)
            .map(|r| r.item);
        if let Some(item) = due {
            self.begin_listed(item, 0, Why::Retry);
        }
    }

    fn read(&mut self) {
        let Work::Read(mut r) = std::mem::replace(&mut self.work, Work::None) else {
            return;
        };
        let outcome = match r.rb.step(PIECE) {
            Ok(None) => {
                self.work = Work::Read(r);
                return;
            }
            Ok(Some(rb)) if rb.matched => Outcome::Clean {
                verified: rb.cache_dropped,
            },
            Ok(Some(_)) if !r.second => {
                self.begin(r.entry, r.why, true);
                return;
            }
            Ok(Some(_)) => Outcome::Mismatch,
            Err(_) => Outcome::Unreadable,
        };
        self.work = Work::Record {
            entry: r.entry,
            why: r.why,
            outcome,
        };
    }

    /// What the next step does.
    pub(crate) fn next(&mut self) -> Next {
        match self.action() {
            Action::Idle => Next::Idle,
            Action::Count => Next::Cpu,
            Action::Load | Action::Start | Action::Record | Action::Save => Next::Device(0),
            Action::Read | Action::Suspect | Action::Retry => Next::Device(PIECE as u64),
        }
    }

    /// Whether the last step met the manifest held; the next turn is then put off.
    #[cfg(test)]
    pub(crate) fn met_it_held(&self) -> bool {
        self.busy
    }

    /// Runs one step.
    pub(crate) fn step(&mut self) {
        match self.action() {
            Action::Idle => {}
            Action::Load => self.load(),
            Action::Save => self.save(),
            Action::Start => self.start(),
            Action::Count => self.count_unlisted(),
            Action::Suspect => self.suspect(),
            Action::Retry => self.retry(),
            Action::Record => self.record(),
            Action::Read => {
                if matches!(self.work, Work::None) {
                    let e = *self
                        .pass
                        .as_ref()
                        .and_then(|p| p.todo.front())
                        .expect("a due file");
                    self.begin_listed(e.item, e.before, Why::Scheduled);
                    if !matches!(self.work, Work::Read(_)) {
                        return;
                    }
                }
                self.read();
            }
        }
    }
}

#[cfg(test)]
mod tests;
