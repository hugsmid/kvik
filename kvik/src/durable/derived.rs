//! The series directory's entries and the status file's content, supplied to `kvik-maint` through the seal hook
//! (`format.md` A.18). [`SeriesFold`] folds every durable batch the deliverer's
//! [`super::index::Index`] takes into bounded per-series state, in position order, and answers as of a position at
//! or below the last synced mark: batches above the mark known when they arrive wait in a short queue.
//!
//! Per series: the latest recorded `t` and the lateness reference (spec §2.2), the fact count and orphans (§2.1),
//! the live candidate (the latest current fact that is not bad and not ahead of the write time, §2.3) and the next
//! pending fact. Where bounded state cannot tell, the entry says so ([`SeriesEntry::candidate_unsure`],
//! [`SeriesEntry::pending_more`]) and a reader finds the fact in force instead.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use kvik_log::content::Item;
use kvik_log::directory::series::SeriesEntry;
use kvik_log::directory::status::{counter, health, reason};
use kvik_log::entries::{Entry, Versioning};
use kvik_log::manifest::LostRange;
use kvik_log::reader::ReadBatch;
use kvik_log::writer::{
    MaintWake, Position as LogPos, SealHook, SeriesEntries, StatusContent, lost_entries,
};

use super::index::log_pos;
use super::loss::Latch;
use super::reasons::Sources;
use super::repair::rebuild::Lost;
use crate::health::LossKind;
use state::State;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A batch above the synced mark, waiting.
#[derive(Debug)]
struct Queued {
    last: LogPos,
    received_at: i64,
    items: Vec<(LogPos, Item)>,
}

#[derive(Debug, Default)]
struct Fold {
    /// Every batch up to here is folded.
    applied: LogPos,
    queued: VecDeque<Queued>,
    series: BTreeMap<u32, State>,
    /// Defined series, and whether each is versioned.
    defined: BTreeMap<u32, bool>,
    /// The fold's `now`: the latest receive time or write time it has seen.
    horizon: i64,
    /// A void or a lost range reached what was folded, or a batch a recorded one: no directory is made from it.
    broken: bool,
    /// The lost ranges the manifest held at the start. A find that one holds is passed over (Q-12631), as no fact of
    /// one is folded: a batch that reaches into one, read whole again, breaks the fold (Q-12661).
    recorded: Vec<LostRange>,
    /// The lost ranges the states were judged without, those of files lost in this run among them: what a directory made
    /// from them counts (Q-13718).
    counted: Vec<LostRange>,
    /// A file is being recorded lost: no directory is made until its series are judged. Between the judging and the
    /// release the states of those series lack the times of their earlier facts.
    held: bool,
    /// Series were judged since the hook was last asked ([`SealHook::series_judged`]).
    judged: bool,
    /// The last synced mark known.
    synced: LogPos,
    /// The latch's closed ranges already looked at.
    closed_seen: usize,
    /// The highest position of an entry taken that changes the registry.
    last_entry: Option<LogPos>,
}

impl Fold {
    fn taken(&self) -> LogPos {
        let queued = self.queued.back();
        queued.map_or(self.applied, |q| q.last.max(self.applied))
    }

    fn take(&mut self, received_at: i64, last: LogPos, items: &[(LogPos, &Item)]) {
        self.horizon = self.horizon.max(received_at);
        for (p, item) in items {
            match item {
                Item::Entry(e) => {
                    if let Entry::Definition(d) = &**e {
                        self.defined.insert(d.id, d.versioning != Versioning::None);
                    }
                    if !matches!(**e, Entry::Ignored { .. } | Entry::Label(_)) {
                        self.last_entry = self.last_entry.max(Some(*p));
                    }
                }
                Item::Fact(f) if *p > self.applied => {
                    let versioned = self.defined.get(&f.series_id).copied().unwrap_or(false);
                    self.series.entry(f.series_id).or_default().apply(
                        f,
                        *p,
                        received_at,
                        versioned,
                        self.horizon,
                    );
                }
                _ => {}
            }
        }
        self.applied = self.applied.max(last);
    }

    fn drain(&mut self, limit: LogPos) {
        while self.queued.front().is_some_and(|q| q.last <= limit) {
            let q = self.queued.pop_front().expect("looked at above");
            let items: Vec<(LogPos, &Item)> = q.items.iter().map(|(p, i)| (*p, i)).collect();
            self.take(q.received_at, q.last, &items);
        }
    }
}

/// The writer's last synced mark, as the fold reads it.
type Synced = Box<dyn Fn() -> LogPos + Send + Sync>;

/// See the module documentation.
#[derive(Default)]
pub(crate) struct SeriesFold {
    fold: Mutex<Fold>,
    synced: OnceLock<Synced>,
    /// The process's losses: a range found lost after the fold took it breaks the fold, as a void below it does
    /// (A.18: a file is a function of the kept log only while nothing at or below `through` is lost since).
    latch: OnceLock<Arc<Latch>>,
    /// Wakes `kvik-maint` for the directory a judged loss asks for.
    wake: OnceLock<MaintWake>,
    /// Held over a whole call that records a file lost, which holds the fold back past the manifest slot.
    losing: Mutex<()>,
}

impl std::fmt::Debug for SeriesFold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeriesFold").finish_non_exhaustive()
    }
}

impl SeriesFold {
    /// A fold whose batches up to `synced` (the last synced mark at the start) are folded as they arrive.
    pub(crate) fn new(synced: LogPos) -> Self {
        SeriesFold {
            fold: Mutex::new(Fold {
                synced,
                horizon: i64::MIN,
                ..Fold::default()
            }),
            synced: OnceLock::new(),
            latch: OnceLock::new(),
            wake: OnceLock::new(),
            losing: Mutex::new(()),
        }
    }

    /// Breaks the fold on every range the latch takes from now on that reaches what it took, folded or waiting, unless
    /// a lost range of `recorded`, the manifest's at the start, holds it.
    pub(crate) fn watch_losses(&self, latch: Arc<Latch>, recorded: &[LostRange]) {
        self.recorded(recorded);
        let mut f = lock(&self.fold);
        let _ = latch.closed_since(&mut f.closed_seen);
        let _ = self.latch.set(latch);
    }

    /// Gives the fold the manifest's lost ranges at the start, before its first batch: it breaks on a batch that
    /// reaches into one.
    pub(crate) fn recorded(&self, recorded: &[LostRange]) {
        let mut f = lock(&self.fold);
        f.recorded = recorded.to_vec();
        f.counted = recorded.to_vec();
    }

    /// Whether a lost range reached what the fold took, as of now.
    pub(crate) fn broken(&self) -> bool {
        let mut f = lock(&self.fold);
        self.take_losses(&mut f);
        f.broken
    }

    /// The last position of the batches taken, folded or waiting.
    #[cfg(test)]
    pub(crate) fn taken(&self) -> (u32, u64) {
        let p = lock(&self.fold).taken();
        (p.generation, p.sequence)
    }

    /// Breaks the fold for the rest of the run: it lacks facts the store holds.
    pub(crate) fn give_up(&self) {
        lock(&self.fold).broken = true;
    }

    fn take_losses(&self, f: &mut Fold) {
        let Some(latch) = self.latch.get() else {
            return;
        };
        // Q-13774: the fold may have been seeded above a region that reads whole again, whose facts it then lacks.
        f.broken |= latch.holds_any();
        let taken = f.taken();
        for (first, last) in latch.closed_since(&mut f.closed_seen) {
            if first <= taken && !positions_recorded(&f.recorded, first, last) {
                f.broken = true;
            }
        }
    }

    /// Breaks the fold where one of `lost` reaches what it took.
    fn lose<'a>(&self, mut lost: impl Iterator<Item = &'a Lost>) {
        let mut f = lock(&self.fold);
        let taken = f.taken();
        f.broken |= lost.any(|(first, _)| *first <= (taken.generation, taken.sequence));
    }

    /// The highest position of an entry taken that changes the registry.
    pub(crate) fn last_entry(&self) -> Option<LogPos> {
        lock(&self.fold).last_entry
    }

    /// Continues from a series directory found valid: its entries as of `through`, written at `written_at`.
    pub(crate) fn seed(&self, through: LogPos, written_at: i64, entries: &[SeriesEntry]) {
        let mut f = lock(&self.fold);
        f.applied = through;
        f.horizon = f.horizon.max(written_at);
        f.series = entries
            .iter()
            .map(|e| (e.series_id, State::of_entry(e, written_at)))
            .collect();
    }

    /// Whether the fold continues a series directory.
    pub(crate) fn continued(&self) -> bool {
        lock(&self.fold).applied != LogPos::default()
    }

    /// Drops a directory continued that ends below `through`: the fold is then as at a start with none.
    pub(crate) fn restart_below(&self, through: LogPos) {
        let mut f = lock(&self.fold);
        if f.applied < through {
            f.applied = LogPos::default();
            f.series.clear();
        }
    }

    /// Takes the states of the facts below the kept log, before its first batch (`format.md` A.18): `applied` stays
    /// at the origin, so that every kept fact is folded on them. They are judged at `now`, and nothing after earlier.
    pub(crate) fn below(&self, states: BTreeMap<u32, State>, now: i64) {
        let mut f = lock(&self.fold);
        f.horizon = f.horizon.max(now);
        f.series = states;
    }

    /// The last arrival of each series whose last fact cannot have been outranked.
    pub(crate) fn arrivals(&self) -> BTreeMap<u32, i64> {
        lock(&self.fold)
            .series
            .iter()
            .filter_map(|(id, s)| Some((*id, s.last_arrival()?)))
            .collect()
    }

    /// Takes the registry entries the fold is not given as batches, those at or below a seeded start's seed or below
    /// the kept log: the series defined and the last entry (`spec.md` §3 Order of a start).
    pub(crate) fn seed_entries<'a>(&self, entries: impl IntoIterator<Item = (LogPos, &'a Entry)>) {
        let mut f = lock(&self.fold);
        for (p, e) in entries {
            if let Entry::Definition(d) = e {
                f.defined.insert(d.id, d.versioning != Versioning::None);
            }
            if !matches!(e, Entry::Ignored { .. } | Entry::Label(_)) {
                f.last_entry = f.last_entry.max(Some(p));
            }
        }
    }

    /// Follows the writer's synced mark from now on, as `synced` reads it.
    pub(crate) fn follow(&self, synced: impl Fn() -> LogPos + Send + Sync + 'static) {
        let _ = self.synced.set(Box::new(synced));
    }

    /// A batch the index took, in position order. One at or below the synced mark is folded as it is, with nothing
    /// copied; only one above it waits, and a fact at or below what is folded is neither folded nor kept.
    pub(crate) fn batch(&self, b: &ReadBatch) {
        let synced = self.synced.get().map(|f| f());
        let mut f = lock(&self.fold);
        self.take_losses(&mut f);
        if reaches_recorded(&f.recorded, b.first, b.last) {
            f.broken = true;
        }
        if let Some(s) = synced {
            f.synced = f.synced.max(s);
        }
        let limit = f.synced;
        f.drain(limit);
        let mut sequence = b.first.sequence;
        let items: Vec<(LogPos, &Item)> = b
            .content
            .items
            .iter()
            .map(|i| {
                let p = LogPos {
                    generation: b.first.generation,
                    sequence,
                };
                sequence += i.sequences();
                (p, i)
            })
            .collect();
        if b.last <= f.synced && f.queued.is_empty() {
            f.take(b.content.received_at, b.last, &items);
            return;
        }
        let applied = f.applied;
        let kept = items
            .into_iter()
            .filter(|(p, i)| matches!(i, Item::Entry(_)) || *p > applied)
            .map(|(p, i)| (p, i.clone()))
            .collect();
        f.queued.push_back(Queued {
            last: b.last,
            received_at: b.content.received_at,
            items: kept,
        });
    }

    /// The index voided everything above `above`.
    pub(crate) fn void(&self, above: LogPos) {
        let mut f = lock(&self.fold);
        f.queued.retain(|q| q.last <= above);
        if f.applied > above {
            f.broken = true;
        }
    }

    /// The entries as of a position at or below `limit`, judged at the latest of `written_at`, every receive
    /// time folded and the time [`SeriesFold::below`] was given.
    pub(crate) fn entries(&self, limit: LogPos, written_at: i64) -> Option<SeriesEntries> {
        let mut f = lock(&self.fold);
        self.take_losses(&mut f);
        if f.broken || f.held {
            return None;
        }
        f.synced = f.synced.max(limit);
        f.drain(limit);
        let horizon = f.horizon.max(written_at);
        f.horizon = horizon;
        let defined = f.defined.clone();
        let entries = f
            .series
            .iter_mut()
            .map(|(id, s)| {
                let versioned = defined.get(id).copied().unwrap_or(false);
                s.promote(horizon, versioned);
                s.entry(*id, defined.contains_key(id))
            })
            .collect();
        Some(SeriesEntries {
            through: f.applied,
            judged_at: horizon,
            entries,
            lost: Some(lost_entries(&f.counted)),
        })
    }
}

/// What the status file is made from, shared with the store: none of it keeps the store alive, so the hook never
/// holds the last reference to the writer on `kvik-maint`.
struct Parts {
    sources: Arc<Sources>,
    slot_count: u32,
    /// The codes last given for the file: a store that turned read-only gives them again (Q-13673).
    codes: Mutex<Vec<u16>>,
}

/// The seal hook of a durable store.
pub(crate) struct Hook {
    pub(crate) fold: Arc<SeriesFold>,
    parts: OnceLock<Parts>,
    /// Brings the registry file up to the position given (Q-1001, Q-1116): whether it is there.
    registry: OnceLock<RegistryCover>,
    /// The summary tree's checkpoint job, stepped after the log's derived files.
    tree: OnceLock<Arc<super::tree::Job>>,
    wake: OnceLock<MaintWake>,
    /// The log directory is to be read again.
    reread: AtomicBool,
    /// The lost ranges recorded before the fold took anything.
    recorded: OnceLock<Vec<Lost>>,
}

/// See [`Hook::registry`].
type RegistryCover = Box<dyn Fn(LogPos) -> bool + Send + Sync>;

/// The `through` of the registry file this process last wrote or found current, under the lock that every write of
/// the file takes, so that the newest file is never one computed before another (Q-1001).
pub(crate) type RegistryWritten = Arc<Mutex<Option<LogPos>>>;

impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hook").finish_non_exhaustive()
    }
}

impl Hook {
    /// A second hook over a running store's `sources`, for a test to ask.
    #[cfg(test)]
    pub(crate) fn over(sources: Arc<Sources>) -> Hook {
        let hook = Hook {
            fold: Arc::new(SeriesFold::new(LogPos::default())),
            parts: OnceLock::new(),
            registry: OnceLock::new(),
            tree: OnceLock::new(),
            wake: OnceLock::new(),
            reread: AtomicBool::new(false),
            recorded: OnceLock::new(),
        };
        hook.share(sources, 0);
        hook
    }

    /// Gives the hook what the status file is made from, once the log runs.
    pub(crate) fn share(&self, sources: Arc<Sources>, slot_count: u32) {
        let _ = self.parts.set(Parts {
            sources,
            slot_count,
            codes: Mutex::default(),
        });
    }
}

/// The pressure flag's signal: ingest back-pressure in force (the query design's Q-8304).
fn ingest_pressure(reasons: &[u16]) -> bool {
    reasons.contains(&reason::INGEST_WAITING)
}

#[test]
fn pressure_follows_ingest_waiting_and_no_other_reason() {
    assert!(ingest_pressure(&[reason::DISK_LOW, reason::INGEST_WAITING]));
    assert!(!ingest_pressure(&[reason::DISK_LOW, reason::SEAL_BLOCKED]));
}

impl Parts {
    /// The level and codes the file carries (A.18), or `None` while the loss reports were never read.
    fn health(&self) -> Option<(u8, Vec<u16>)> {
        let waited = self.sources.reports.log.ingest_waited().unwrap_or_default();
        self.sources
            .kept()
            .map(|r| super::reasons::status(&r, waited))
    }

    /// The process's counts, from memory.
    fn counters(&self) -> Vec<(u16, u64)> {
        let s = &self.sources;
        let log = &s.reports.log;
        let st = log.stats();
        let ns = |d: std::time::Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let (p50, p99, max) = {
            let c = lock(&s.counters);
            let mut sorted: Vec<std::time::Duration> = c.latencies.iter().copied().collect();
            sorted.sort_unstable();
            let pct = |q: usize| {
                sorted
                    .get((sorted.len() * q / 100).min(sorted.len().saturating_sub(1)))
                    .copied()
                    .unwrap_or_default()
            };
            (pct(50), pct(99), c.max_latency)
        };
        vec![
            (counter::QUEUE_DEPTH, log.queue_depth() as u64),
            (counter::WAITED_NS, ns(s.calls.now().waited)),
            (counter::BATCHES, st.batches),
            (counter::SYNCS, st.syncs),
            (counter::COMMIT_P50_NS, ns(p50)),
            (counter::COMMIT_P99_NS, ns(p99)),
            (counter::COMMIT_MAX_NS, ns(max)),
            (counter::SEALED_SEGMENTS, st.sealed_segments),
        ]
    }

    /// Whether a fault made the store read-only: one of the log's, its own or a cursor file's. It then writes one
    /// last status file (Q-13673).
    fn read_only(&self) -> bool {
        let r = &self.sources.reports;
        r.log.fault().is_some()
            || lock(&r.own_fault).is_some()
            || r.hub.upgrade().is_some_and(|h| lock(&h.fault).is_some())
    }
}

impl Hook {
    /// Gives the hook what makes the registry file cover the entries a series directory covers (Q-1001).
    pub(crate) fn registry(&self, cover: impl Fn(LogPos) -> bool + Send + Sync + 'static) {
        let _ = self.registry.set(Box::new(cover));
    }

    /// Gives the hook the summary tree's checkpoint job.
    pub(crate) fn tree(&self, job: Arc<super::tree::Job>) {
        let _ = self.tree.set(job);
        // Set before read, here and in `wake_with`, so that whichever runs second gives the job its wake.
        if let (Some(w), Some(t)) = (self.wake.get(), self.tree.get()) {
            t.wake_with(w.clone());
        }
    }
}

impl Hook {
    /// Has the log directory read again (`format.md` A.18), now that `MANIFEST` describes a sealed segment anew over
    /// the recorded losses `lost`. A loss the fold did not start with ends it: the reading counts that loss in every
    /// series directory written later, which would vouch for facts that are gone.
    pub(crate) fn ask_reread(&self, lost: &[Lost]) {
        let known = self.recorded.get().map_or(&[][..], Vec::as_slice);
        self.fold.lose(
            lost.iter()
                .filter(|l| !known.iter().any(|k| k.0 <= l.0 && l.1 <= k.1)),
        );
        self.reread.store(true, Ordering::SeqCst);
        if let Some(w) = self.wake.get() {
            w.wake();
        }
    }
}

impl SealHook for Hook {
    /// No series directory names a position the registry file is not at or above (Q-1001): a reader takes the
    /// registry from the file and the log above the directory's `through`, and a seeded start gives way to the whole
    /// log when the file is below it (Q-1116), which a crash after this directory would otherwise leave (Q-3430).
    fn series(&self, limit: LogPos, written_at: i64) -> Option<SeriesEntries> {
        let e = self.fold.entries(limit, written_at)?;
        match self.registry.get() {
            Some(cover) => cover(e.through).then_some(e),
            None => self.fold.last_entry().is_none().then_some(e),
        }
    }

    fn series_void(&self) -> bool {
        self.fold.broken()
    }

    fn reread(&self) -> bool {
        self.reread.swap(false, Ordering::SeqCst)
    }

    fn series_judged(&self) -> bool {
        self.fold.take_judged()
    }

    fn step(
        &self,
        synced: LogPos,
        now: std::time::Duration,
        stopping: bool,
    ) -> Option<std::time::Duration> {
        let tree = self.tree.get()?;
        #[cfg(test)]
        if !stopping && tree.hand_stepped() {
            return None;
        }
        tree.step(synced, now, stopping)
    }

    fn sealed(&self, last: LogPos) {
        if let Some(tree) = self.tree.get() {
            tree.sealed(last);
        }
    }

    fn wake_with(&self, wake: MaintWake) {
        let _ = self.fold.wake.set(wake.clone());
        let _ = self.wake.set(wake);
        if let (Some(w), Some(t)) = (self.wake.get(), self.tree.get()) {
            t.wake_with(w.clone());
        }
    }

    fn health(&self) -> Option<(u8, bool, Vec<u16>)> {
        let p = self.parts.get().filter(|p| !p.read_only())?;
        let (level, reasons) = p.health()?;
        Some((level, ingest_pressure(&reasons), reasons))
    }

    fn status(&self) -> Option<StatusContent> {
        let p = self.parts.get().filter(|p| !p.read_only())?;
        let (level, reasons) = p.health()?;
        lock(&p.codes).clone_from(&reasons);
        let r = &p.sources.reports;
        let mut counters = p.counters();
        let free = r.env.fs.space(&r.dir).map_or(0, |s| s.free);
        counters.push((counter::DISK_FREE, free));
        Some(StatusContent {
            health: level,
            partial: false,
            pressure: ingest_pressure(&reasons),
            reasons,
            counters,
            slot_count: p.slot_count,
        })
    }

    /// Where the losses were never read, as in a store closed at once, the file is partial.
    fn stop_status(&self) -> Option<StatusContent> {
        self.status().or_else(|| {
            let p = self.parts.get().filter(|p| !p.read_only())?;
            Some(StatusContent {
                health: health::OK,
                partial: true,
                pressure: false,
                reasons: Vec::new(),
                counters: p.counters(),
                slot_count: p.slot_count,
            })
        })
    }

    /// The codes are the last file's: making them again can read the log and write the growth sample.
    fn last_status(&self, halted: bool) -> Option<StatusContent> {
        let p = self.parts.get().filter(|p| halted || p.read_only())?;
        Some(StatusContent {
            health: health::READ_ONLY,
            partial: false,
            pressure: false,
            reasons: lock(&p.codes).clone(),
            counters: p.counters(),
            slot_count: p.slot_count,
        })
    }
}

/// The seal hook of a store opening: its fold continues from the newest series directory that is still a function of
/// the kept log (A.18 Validation, as the writer applies it) and carries the start counts, or starts empty. When the
/// start met a region that no lost range of the manifest holds (`latch`, `recorded`), the run writes no series
/// directory and removes those on disk (Q-952, Q-1002). The fold then watches `latch` for losses found later.
pub(crate) fn hook(
    writer: &kvik_log::writer::LogWriter,
    fs: &dyn kvik_log::fs::Fs,
    dir: &std::path::Path,
    store_id: [u8; 16],
    latch: &Arc<Latch>,
    recorded: &[LostRange],
) -> Arc<Hook> {
    let fold = SeriesFold::new(writer.stats().mark_synced);
    let start = writer.directory_start();
    if !lost_since(&latch.found(), recorded, END) {
        // A directory without the start counts is not continued: the fold, given the whole log, writes them.
        if let Some((f, d)) = kvik_log::writer::kept_series(fs, dir, &store_id, &start)
            .filter(|(_, d)| d.entries.iter().all(|e| e.counts.is_some()))
        {
            fold.seed(d.through, d.judged_at.max(f.written_at), &d.entries);
        }
    }
    of_fold(fold, latch, recorded)
}

/// The seal hook of a seeded start: its fold continues from the seed's directory, with the registry entries at or
/// below it. [`settle`] completes it once the pass over the log above the seed has run.
pub(crate) fn seeded_hook(
    writer: &kvik_log::writer::LogWriter,
    seed: &super::seed::Seed,
) -> Arc<Hook> {
    let fold = SeriesFold::new(writer.stats().mark_synced);
    fold.seed(seed.through, seed.judged_at, &seed.series);
    fold.seed_entries(seed.entries().map(|(p, _, e)| (p, e)));
    Arc::new(Hook {
        fold: Arc::new(fold),
        parts: OnceLock::new(),
        registry: OnceLock::new(),
        tree: OnceLock::new(),
        wake: OnceLock::new(),
        reread: AtomicBool::new(false),
        recorded: OnceLock::new(),
    })
}

/// Completes a seeded start's hook as [`hook`] makes it: broken when the pass met a region that no lost range of the
/// manifest holds, and watching `latch` from now on.
pub(crate) fn settle(hook: &Hook, latch: &Arc<Latch>, recorded: &[LostRange]) {
    if lost_since(&latch.found(), recorded, END) {
        lock(&hook.fold.fold).broken = true;
    }
    let _ = hook
        .recorded
        .set(recorded.iter().map(|r| (r.first, r.last)).collect());
    hook.fold.watch_losses(latch.clone(), recorded);
}

/// A start that passed over a missing segment (Q-11661) or could not read released facts (Q-13621): the fold never met
/// its facts, so it writes no series directory and voids those on disk; every reader then seeds from the kept log and
/// meets the gap (Q-12015).
pub(crate) fn passed_over(hook: &Hook) {
    hook.fold.give_up();
}

/// Above every position.
pub(crate) const END: LogPos = LogPos {
    generation: u32::MAX,
    sequence: u64::MAX,
};

fn of_fold(fold: SeriesFold, latch: &Arc<Latch>, recorded: &[LostRange]) -> Arc<Hook> {
    let hook = Arc::new(Hook {
        fold: Arc::new(fold),
        parts: OnceLock::new(),
        registry: OnceLock::new(),
        tree: OnceLock::new(),
        wake: OnceLock::new(),
        reread: AtomicBool::new(false),
        recorded: OnceLock::new(),
    });
    settle(&hook, latch, recorded);
    hook
}

/// Whether a lost range in `found` begins at or below `through` and no lost range of the manifest holds it.
pub(crate) fn lost_since<'a>(
    found: impl IntoIterator<Item = &'a crate::health::LossReport>,
    recorded: &[LostRange],
    through: LogPos,
) -> bool {
    found
        .into_iter()
        .filter(|l| l.kind == LossKind::DataLost)
        .filter_map(|l| Some((log_pos(l.first?), log_pos(l.last?))))
        .any(|(first, last)| first <= through && !positions_recorded(recorded, first, last))
}

/// Whether a lost range of `recorded` holds every position of `first..=last`; lost positions are never reused.
fn positions_recorded(recorded: &[LostRange], first: LogPos, last: LogPos) -> bool {
    let at = |p: LogPos| (p.generation, p.sequence);
    recorded
        .iter()
        .any(|r| r.first <= at(first) && at(last) <= r.last)
}

/// Whether a lost range of `recorded` holds any position of `first..=last`.
fn reaches_recorded(recorded: &[LostRange], first: LogPos, last: LogPos) -> bool {
    let at = |p: LogPos| (p.generation, p.sequence);
    recorded
        .iter()
        .any(|r| r.first <= at(last) && at(first) <= r.last)
}

/// The options `kvik-maint` writes the derived files with.
pub(crate) fn options(hook: &Arc<Hook>) -> kvik_log::writer::DirectoryOptions {
    kvik_log::writer::DirectoryOptions {
        hook: Some(hook.clone()),
        status_interval: Some(kvik_log::writer::STATUS_INTERVAL),
    }
}

pub(crate) mod lost;
pub(crate) mod state;
#[cfg(test)]
mod tests;
