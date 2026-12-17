//! The scheduled check of live local files against the catalogue's hashes (`spec.md` §8 Hashes; repair design
//! 2.2). A finder only: a compacted file is marked for the chunk job, a log segment is held in the check's own set.

mod maintenance;
mod source;
pub(crate) mod state;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_files::desc::kind;
use kvik_log::fs::Fs;

pub(crate) use self::maintenance::Maintenance;
pub(crate) use self::source::SlotSource;
use self::state::State;
use super::lock;
use super::loss::Latch;
use super::release::DeviceReadBack;
use crate::env::Clock;
use crate::health::{Reason, ScrubStats};
use crate::time::Timestamp;

/// Bytes one step reads: the share charges at most its piece a step, so a larger one would exceed `io_rate`.
pub(crate) const PIECE: usize = kvik_log::writer::share::PIECE as usize;
/// How long the check idles after its state file could not be written.
const RETRY: Duration = Duration::from_secs(60);
/// Passes in a row a segment must fail to read before health names it.
const UNREADABLE_PASSES: u32 = 3;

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
}

/// The due time of the file after `done` of the pass's `total` bytes: spread evenly by bytes over `period`.
pub(crate) fn due(pass_start: i64, period: Duration, done: u64, total: u64) -> i64 {
    if total == 0 {
        return pass_start;
    }
    let off = period.as_nanos() * u128::from(done.min(total)) / u128::from(total);
    pass_start.saturating_add(i64::try_from(off).unwrap_or(i64::MAX))
}

/// What the store reads of the check, and the queue of suspect files (repair design 2.6, Q-10247).
#[derive(Debug, Default)]
pub(crate) struct Handle(Mutex<Shared>);

#[derive(Debug, Default)]
struct Shared {
    stats: ScrubStats,
    due: Option<i64>,
    suspects: VecDeque<(u8, u64)>,
    /// Segments found damaged and named by no quarantine record yet, with what they were compared against.
    damaged: BTreeMap<u64, Item>,
    /// Scheduled reads that failed, by file: passes in a row.
    unreadable: BTreeMap<Key, u32>,
}

impl Handle {
    /// Puts a file whose hash one other read found different at the head of the queue; one mismatching device read
    /// then makes the finding. The backup's upload note calls it (`backup-81d.md` B1).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn suspect(&self, kind: u8, file_id: u64) {
        let mut s = lock(&self.0);
        if !s.suspects.contains(&(kind, file_id)) {
            s.suspects.push_back((kind, file_id));
        }
    }

    pub(crate) fn stats(&self, now: Timestamp) -> ScrubStats {
        let s = lock(&self.0);
        let mut out = s.stats.clone();
        out.behind = s
            .due
            .and_then(|d| u64::try_from(now.0.saturating_sub(d)).ok())
            .map_or(Duration::ZERO, Duration::from_nanos);
        out
    }

    /// Damaged segments no record names yet, and segments unreadable for [`UNREADABLE_PASSES`] passes.
    pub(crate) fn reasons(&self) -> Vec<Reason> {
        let s = lock(&self.0);
        let damaged = s
            .damaged
            .keys()
            .map(|&file_id| Reason::SegmentDamaged { file_id });
        let unreadable = s
            .unreadable
            .iter()
            .filter(|(k, n)| k.kind == kind::LOG_SEGMENT && **n >= UNREADABLE_PASSES)
            .map(|(k, _)| Reason::SegmentUnreadable { file_id: k.file_id });
        damaged.chain(unreadable).collect()
    }
}

/// A file of the pass with its length when the pass fixed its list.
#[derive(Clone, Copy, Debug)]
struct Entry {
    item: Item,
    len: u64,
    /// Bytes of the pass before it.
    before: u64,
}

#[derive(Debug)]
struct Pass {
    start: i64,
    total: u64,
    todo: VecDeque<Entry>,
    /// Findings no quarantine record names yet: the stored cursor stays on the first (I-3).
    held: BTreeMap<Key, (Item, u64)>,
    last_complete: Option<i64>,
    through: bool,
}

impl Pass {
    fn cursor(&self) -> (Key, u64) {
        let next = self
            .todo
            .front()
            .map_or((Key::END, self.total), |e| (e.item.key, e.before));
        self.held
            .iter()
            .next()
            .map(|(k, (_, before))| (*k, *before))
            .filter(|h| h.0 < next.0)
            .unwrap_or(next)
    }

    fn state(&self) -> State {
        let (next, done) = self.cursor();
        State {
            pass_start: self.start,
            total: self.total,
            done,
            next,
            last_complete: self.last_complete,
        }
    }
}

/// One read under way: the first, or the confirming read of a mismatch (Q-10256).
struct Reading {
    entry: Entry,
    scheduled: bool,
    second: bool,
    rb: DeviceReadBack,
}

#[derive(Clone, Debug)]
enum Outcome {
    Clean {
        verified: bool,
    },
    Mismatch,
    Unreadable,
    /// Retired, replaced or quarantined since the pass fixed its list: not read.
    Skipped,
}

enum Work {
    None,
    Read(Box<Reading>),
    Record {
        entry: Entry,
        scheduled: bool,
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
    loaded: bool,
    work: Work,
    retry_at: Option<i64>,
    busy: bool,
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
    dir: &std::path::Path,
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
    Read,
    Record,
    Suspect,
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
            loaded: false,
            work: Work::None,
            retry_at: None,
            busy: false,
        }
    }

    fn now(&self) -> i64 {
        self.clock.wall().0
    }

    fn action(&mut self) -> Action {
        let now = self.now();
        if std::mem::take(&mut self.busy) || self.retry_at.is_some_and(|r| now < r) {
            return Action::Idle;
        }
        if let Some(p) = &mut self.pass
            && p.start > now
        {
            p.start = now;
        }
        match &self.work {
            Work::Read(_) => return Action::Read,
            Work::Record { .. } => return Action::Record,
            Work::None => {}
        }
        if !self.loaded {
            return Action::Load;
        }
        if !lock(&self.handle.0).suspects.is_empty() {
            return Action::Suspect;
        }
        let Some(p) = &self.pass else {
            return Action::Start;
        };
        if p.through {
            let next_start = p
                .start
                .saturating_add(i64::try_from(self.period.as_nanos()).unwrap_or(i64::MAX));
            lock(&self.handle.0).due = None;
            return if now >= next_start {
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
        let mut before = s.done;
        let todo = items
            .into_iter()
            .map(|item| {
                let len = self.len_of(item.key);
                let e = Entry { item, len, before };
                before = before.saturating_add(len);
                e
            })
            .collect::<VecDeque<_>>();
        let through = todo.is_empty();
        self.set_started(s.pass_start, s.last_complete);
        self.pass = Some(Pass {
            start: s.pass_start,
            total: s.total,
            todo,
            held: BTreeMap::new(),
            last_complete: s.last_complete,
            through,
        });
    }

    fn start(&mut self) {
        let Some(live) = self.source.live() else {
            self.busy = true;
            return;
        };
        let now = self.now();
        let mut before = 0u64;
        let todo: VecDeque<Entry> = live
            .into_iter()
            .map(|item| {
                let len = self.len_of(item.key);
                let e = Entry { item, len, before };
                before = before.saturating_add(len);
                e
            })
            .collect();
        let through = todo.is_empty();
        let last_complete = if through {
            Some(now)
        } else {
            self.pass.as_ref().and_then(|p| p.last_complete)
        };
        let pass = Pass {
            start: now,
            total: before,
            through,
            todo,
            held: BTreeMap::new(),
            last_complete,
        };
        if let Err(e) = state::write(&*self.fs, &self.dir, &pass.state()) {
            self.failed_write(e);
            return;
        }
        self.set_started(now, last_complete);
        self.pass = Some(pass);
        self.resolve_held();
    }

    fn set_started(&self, start: i64, last: Option<i64>) {
        let mut s = lock(&self.handle.0);
        s.stats.pass_started = Some(Timestamp(start));
        s.stats.last_pass_completed = last.map(Timestamp);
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

    fn begin(&mut self, entry: Entry, scheduled: bool, second: bool) {
        let path = self.path(entry.item.key);
        self.work = match DeviceReadBack::start(&*self.fs, &path, entry.item.hash, self.now()) {
            Ok(rb) => Work::Read(Box::new(Reading {
                entry,
                scheduled,
                second,
                rb,
            })),
            Err(_) => Work::Record {
                entry,
                scheduled,
                outcome: Outcome::Unreadable,
            },
        };
    }

    fn suspect(&mut self) {
        let Some(live) = self.source.live() else {
            self.busy = true;
            return;
        };
        let Some((k, id)) = lock(&self.handle.0).suspects.pop_front() else {
            return;
        };
        if let Some(item) = live
            .into_iter()
            .find(|i| i.key.kind == k && i.key.file_id == id)
        {
            let len = self.len_of(item.key);
            self.begin(
                Entry {
                    item,
                    len,
                    before: 0,
                },
                false,
                true,
            );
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
                self.begin(r.entry, r.scheduled, true);
                return;
            }
            Ok(Some(_)) => Outcome::Mismatch,
            Err(_) => Outcome::Unreadable,
        };
        self.work = Work::Record {
            entry: r.entry,
            scheduled: r.scheduled,
            outcome,
        };
    }

    /// Records a read's outcome: the catalogue check of a finding, the state file, then the mark (2.2 A finding).
    fn record(&mut self) {
        let Work::Record {
            entry,
            scheduled,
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
                        scheduled,
                        outcome,
                    };
                    return;
                }
                Some(Look::Live(h)) => h == entry.item.hash,
                Some(_) => false,
            },
            _ => false,
        };
        let resolved = self.resolve_held();
        if let (true, Some(p)) = (scheduled || resolved, &mut self.pass) {
            let ours = scheduled && p.todo.front().map(|e| e.item.key) == Some(key);
            let popped = if ours { p.todo.pop_front() } else { None };
            if finding && scheduled {
                p.held.insert(key, (entry.item, entry.before));
            }
            let through = p.todo.is_empty();
            let last = p.last_complete;
            if through && !p.through {
                p.last_complete = Some(self.clock.wall().0);
            }
            let st = p.state();
            if let Err(e) = state::write(&*self.fs, &self.dir, &st) {
                let p = self.pass.as_mut().expect("pass");
                if scheduled && finding {
                    p.held.remove(&key);
                }
                p.last_complete = last;
                if let Some(e) = popped {
                    p.todo.push_front(e);
                }
                self.work = Work::Record {
                    entry,
                    scheduled,
                    outcome,
                };
                self.failed_write(e);
                return;
            }
            p.through = through;
            if through {
                let mut s = lock(&self.handle.0);
                s.stats.last_pass_completed = p.last_complete.map(Timestamp);
            }
        }
        if !scheduled
            && finding
            && let Some(p) = &mut self.pass
        {
            // A suspect ahead of the cursor holds it; one behind it is read again by the next upload's note.
            if p.todo.iter().any(|e| e.item.key == key) {
                p.held.insert(key, (entry.item, entry.before));
            }
        }
        self.retry_at = None;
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
                if scheduled {
                    *s.unreadable.entry(key).or_default() += 1;
                }
            }
            Outcome::Mismatch | Outcome::Skipped => {
                s.unreadable.remove(&key);
            }
        }
        s.stats.unreadable = s.unreadable.len() as u64;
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

    /// Drops held findings and damaged segments that a quarantine record now names, or that are gone; whether a
    /// held finding went.
    fn resolve_held(&mut self) -> bool {
        let mut any = false;
        let mut keys: BTreeSet<Key> = lock(&self.handle.0)
            .damaged
            .values()
            .map(|i| i.key)
            .collect();
        if let Some(p) = &self.pass {
            keys.extend(p.held.keys().copied());
        }
        for key in keys {
            let hash = {
                let s = lock(&self.handle.0);
                s.damaged
                    .get(&key.file_id)
                    .filter(|i| i.key == key)
                    .map(|i| i.hash)
            }
            .or_else(|| {
                self.pass
                    .as_ref()
                    .and_then(|p| p.held.get(&key))
                    .map(|h| h.0.hash)
            });
            let resolved = match self.source.look(key) {
                None => false,
                Some(Look::Live(h)) => Some(h) != hash,
                Some(_) => true,
            };
            if resolved {
                if let Some(p) = &mut self.pass {
                    any |= p.held.remove(&key).is_some();
                }
                let mut s = lock(&self.handle.0);
                if s.damaged.get(&key.file_id).is_some_and(|i| i.key == key) {
                    s.damaged.remove(&key.file_id);
                }
            }
        }
        any
    }

    fn failed_write(&mut self, e: std::io::Error) {
        self.retry_at = Some(self.now().saturating_add(RETRY.as_nanos() as i64));
        lock(&self.handle.0).stats.error = Some(format!("the state file cannot be written: {e}"));
    }

    /// What the next step does.
    pub(crate) fn next(&mut self) -> kvik_log::writer::share::Next {
        use kvik_log::writer::share::Next;
        match self.action() {
            Action::Idle => Next::Idle,
            Action::Load | Action::Start => Next::Cpu,
            Action::Record => Next::Device(0),
            Action::Read | Action::Suspect => Next::Device(PIECE as u64),
        }
    }

    /// Runs one step.
    pub(crate) fn step(&mut self) {
        match self.action() {
            Action::Idle => {}
            Action::Load => self.load(),
            Action::Start => self.start(),
            Action::Suspect => self.suspect(),
            Action::Record => self.record(),
            Action::Read => {
                if matches!(self.work, Work::None) {
                    let e = *self
                        .pass
                        .as_ref()
                        .and_then(|p| p.todo.front())
                        .expect("a due file");
                    match self.source.look(e.item.key) {
                        None => {
                            self.busy = true;
                            return;
                        }
                        Some(Look::Live(h)) if h == e.item.hash => self.begin(e, true, false),
                        Some(_) => {
                            self.work = Work::Record {
                                entry: e,
                                scheduled: true,
                                outcome: Outcome::Skipped,
                            };
                            return;
                        }
                    }
                }
                self.read();
            }
        }
    }
}

#[cfg(test)]
mod tests;
