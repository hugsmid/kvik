//! The scheduled check of live local files against the catalogue's hashes (`spec.md` §8 Hashes; repair design
//! 2.2 with amendments S1-A to S1-E). A finder only: a compacted file is marked for the chunk job, a log segment is
//! held in the check's own set (never in the latch, whose marks the job takes as compacted files).

mod handle;
mod maintenance;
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
use self::handle::Retry;
pub(crate) use self::maintenance::Maintenance;
pub(crate) use self::source::SlotSource;
use self::state::{PENDING_CAP, State};
use super::lock;
use super::loss::Latch;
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
/// S1-D: how long, on the monotonic clock, the wall clock must stay behind a pass's start before the pass restarts.
const BEHIND_RESET: Duration = Duration::from_secs(3_600);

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
    /// Listed live with this hash and named by no uncleared quarantine record.
    Live([u8; 32]),
    /// A quarantine record names it.
    Quarantined,
    /// Retired or unknown.
    Gone,
}

/// The catalogue as the check sees it; `None` while it cannot be read now (the slot is driven).
pub(crate) trait Source: Send {
    /// The live local segments and compacted files with a hash and no uncleared finding, in key order.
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
}

#[derive(Clone, Debug)]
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
        let next = self
            .todo
            .front()
            .map_or((Key::END, self.total), |e| (e.item.key, e.before));
        let (next, done) = self
            .held
            .iter()
            .next()
            .map(|(k, before)| (*k, *before))
            .filter(|h| h.0 < next.0)
            .unwrap_or(next);
        State {
            pass_start: self.start,
            total: self.total,
            done,
            next,
            last_complete: self.last_complete,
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
    /// After a failed read (S1-C).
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
    /// The synced state is behind memory: a pending entry left, or a pass start was reset.
    dirty: bool,
    loaded: bool,
    work: Work,
    retry_at: Option<i64>,
    busy: bool,
    behind_since: Option<u64>,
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
            dirty: false,
            loaded: false,
            work: Work::None,
            retry_at: None,
            busy: false,
            behind_since: None,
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
            } else {
                Action::Idle
            };
        }
        let d = p
            .todo
            .front()
            .map_or(p.start, |e| due(p.start, self.period, e.before, p.total));
        lock(&self.handle.0).due = Some(d);
        if now >= d { Action::Read } else { Action::Idle }
    }

    fn entries(&self, items: Vec<Item>, mut before: u64) -> VecDeque<Entry> {
        items
            .into_iter()
            .map(|item| {
                let len = self.len_of(item.key);
                let e = Entry { item, len, before };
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
        self.set_started(s.pass_start, s.last_complete);
        self.count_unlisted();
        self.pass = Some(Pass {
            start: s.pass_start,
            total: s.total,
            through: todo.is_empty(),
            todo,
            held: BTreeMap::new(),
            last_complete: s.last_complete,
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
        self.count_unlisted();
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

    /// S1-B: sealed segments in the log directory that no record names, which no pass reads.
    fn count_unlisted(&mut self) {
        let Some(named) = self.source.named_segments() else {
            return;
        };
        let n = self.fs.read_dir(&self.dir.join(LOG_DIR)).map_or(0, |es| {
            es.iter()
                .filter_map(|e| SegmentName::parse(&e.name))
                .filter(|s| s.sealed && !named.contains(&(s.generation, s.file_id)))
                .count()
        });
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

    fn begin(&mut self, entry: Entry, why: Why, second: bool) {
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
        };
        match self.source.look(item.key) {
            None => self.busy = true,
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

    /// Records a read's outcome: the catalogue check of a finding, the synced state, then the mark (2.2 A finding,
    /// S1-A: the cursor passes a finding once it is pending in a synced `SCRUB`).
    fn record(&mut self) {
        let Work::Record {
            entry,
            why,
            outcome,
        } = std::mem::replace(&mut self.work, Work::None)
        else {
            return;
        };
        let key = entry.item.key;
        let finding = match outcome {
            Outcome::Mismatch => match self.source.look(key) {
                None => {
                    self.busy = true;
                    self.work = Work::Record {
                        entry,
                        why,
                        outcome,
                    };
                    return;
                }
                Some(Look::Live(h)) => h == entry.item.hash,
                Some(_) => false,
            },
            _ => false,
        };
        self.resolve();
        let mut pending = self.pending.clone();
        match outcome {
            Outcome::Clean { .. } | Outcome::Skipped => {
                pending.remove(&key);
            }
            _ => {}
        }
        let mut pass = self.pass.clone();
        if finding && !pending.contains(&key) {
            if pending.len() < PENDING_CAP {
                pending.insert(key);
            } else if let (Why::Scheduled, Some(p)) = (why, &mut pass) {
                p.held.insert(key, entry.before);
            }
        }
        let scheduled = why == Why::Scheduled;
        if let (true, Some(p)) = (scheduled, &mut pass)
            && p.todo.front().map(|e| e.item.key) == Some(key)
        {
            p.todo.pop_front();
            if p.todo.is_empty() && !p.through {
                p.through = true;
                p.last_complete = Some(self.now());
            }
        }
        if let Some(p) = &pass
            && (scheduled || self.dirty || pending != self.pending)
        {
            if let Err(e) = state::write(&*self.fs, &self.dir, &p.state(&pending)) {
                self.work = Work::Record {
                    entry,
                    why,
                    outcome,
                };
                self.failed_write(e);
                return;
            }
            self.dirty = false;
        }
        if let Some(p) = &pass
            && p.through
        {
            lock(&self.handle.0).stats.last_pass_completed = p.last_complete.map(Timestamp);
        }
        self.pass = pass;
        self.pending = pending;
        self.retry_at = None;
        self.apply(entry, why, outcome, finding);
    }

    /// Counts the outcome and makes the mark, after the state that names the finding is synced.
    fn apply(&mut self, entry: Entry, why: Why, outcome: Outcome, finding: bool) {
        let key = entry.item.key;
        let mono = self.mono();
        let mut s = lock(&self.handle.0);
        s.stats.error = None;
        match outcome {
            Outcome::Clean { verified } => {
                s.stats.files_checked += 1;
                s.stats.bytes_checked += entry.len;
                if !verified {
                    s.stats.unverified += 1;
                }
                s.unreadable.remove(&key);
            }
            Outcome::Unreadable => {
                let wait = match (why, s.unreadable.get(&key)) {
                    (Why::Retry, Some(r)) => (r.wait * 2).min(RETRY_MAX),
                    (_, Some(r)) => r.wait,
                    (_, None) => RETRY_FIRST,
                };
                s.unreadable.insert(
                    key,
                    Retry {
                        item: entry.item,
                        wait,
                        at: mono.saturating_add(wait.as_nanos() as u64),
                    },
                );
            }
            Outcome::Mismatch | Outcome::Skipped => {
                s.unreadable.remove(&key);
            }
        }
        s.recount();
        if finding {
            let new = if key.kind == kind::COMPACTED {
                let f = (key.generation, key.file_id);
                let new = self.latch.damage(f).is_none();
                self.latch.mark_damaged(
                    f,
                    "the scheduled check read a hash other than the catalogue's twice".into(),
                );
                new && self.latch.damage(f).is_some()
            } else {
                s.damaged.insert(key.file_id, entry.item).is_none()
            };
            if new {
                s.stats.findings += 1;
            }
        }
    }

    /// Drops pending and held findings, damaged segments and retries that a quarantine record now names or that are
    /// gone; a dropped pending entry makes the state dirty.
    fn resolve(&mut self) {
        let mut keys: BTreeMap<Key, Option<[u8; 32]>> = BTreeMap::new();
        {
            let s = lock(&self.handle.0);
            keys.extend(s.damaged.values().map(|i| (i.key, Some(i.hash))));
            keys.extend(
                s.unreadable
                    .values()
                    .map(|r| (r.item.key, Some(r.item.hash))),
            );
        }
        keys.extend(self.pending.iter().map(|k| (*k, None)));
        if let Some(p) = &self.pass {
            keys.extend(p.held.keys().map(|k| (*k, None)));
        }
        for (key, hash) in keys {
            let resolved = match self.source.look(key) {
                None => false,
                Some(Look::Live(h)) => hash.is_some_and(|x| x != h),
                Some(_) => true,
            };
            if !resolved {
                continue;
            }
            if self.pending.remove(&key) {
                self.dirty = true;
            }
            if let Some(p) = &mut self.pass
                && p.held.remove(&key).is_some()
            {
                self.dirty = true;
            }
            let mut s = lock(&self.handle.0);
            if s.damaged.get(&key.file_id).is_some_and(|i| i.key == key) {
                s.damaged.remove(&key.file_id);
            }
            s.unreadable.remove(&key);
            s.recount();
        }
    }

    fn failed_write(&mut self, e: std::io::Error) {
        self.retry_at = Some(self.now().saturating_add(RETRY.as_nanos() as i64));
        lock(&self.handle.0).stats.error = Some(format!("the state file cannot be written: {e}"));
    }

    /// What the next step does.
    pub(crate) fn next(&mut self) -> Next {
        match self.action() {
            Action::Idle => Next::Idle,
            Action::Load | Action::Start => Next::Cpu,
            Action::Record | Action::Save => Next::Device(0),
            Action::Read | Action::Suspect | Action::Retry => Next::Device(PIECE as u64),
        }
    }

    /// Runs one step.
    pub(crate) fn step(&mut self) {
        match self.action() {
            Action::Idle => {}
            Action::Load => self.load(),
            Action::Save => self.save(),
            Action::Start => self.start(),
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
