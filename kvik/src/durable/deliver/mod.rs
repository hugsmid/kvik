//! Delivery on the durable backend (`spec.md` §4, §6; roadmap 5.2): consumers, their bounded queues, condition
//! funnels, latches and durable cursors.
//!
//! Everything is read from the committed log. A [`Deliverer`] holds its own log reader and takes each batch, in commit
//! order, once it is acknowledged (a batch holding an entry that is not a fact, or the first batch in a segment
//! (Q-630), once the mark is synced past it, and every later batch behind it). Taking a batch applies its entries to
//! the routing table and registry, enqueues its facts for the live consumers whose fact funnels select them, and
//! evaluates their condition funnels ([`funnels`]) as the reference model does (`kvik_model::condition`), on the live
//! state of roadmap 5.4. A consumer that is behind (resuming after a restart, or whose queue filled) reads the log from
//! its position with the routes in force at each position, pausing at every reset point for a `resync` carrying
//! `forget_above`, and ends a resume with a `resync` that carries each funnel's state now ([`resync`]). Confirmations
//! move the cursor and the latches, which the cursor file holds ([`confirm`]).
//!
//! The work is done on the calling thread of the call that needs it (a poll, a confirmation, [`crate::Store::tick`]) and
//! by the `kvik-deliver` thread ([`Hub`]), never on the writer thread. An emit only notes when its batch was
//! acknowledged and that the timers are due ([`owed`]). Cursor files are written ([`cursors`]) and a catch-up's reads
//! of the log made ([`catch_read`]) with the deliverer free. After a fault each consumer gets what is ready and owed,
//! then its end ([`ending`]).
//! Timers run on `Env`'s monotonic clock; `now` and live staleness are the writer's ([`super::clock`]).
//!
//! Not here yet: starting at a time, timer sequences in the cursor file and the
//! catch-up statistics (roadmap 5.3).

mod catch_read;
mod confirm;
mod cursors;
mod ending;
mod folds;
mod funnels;
mod gate_history;
mod gate_resume;
pub(crate) use gate_resume::GateConfig;
mod gates;
mod held;
mod hub;
mod intake;
mod owed;
mod published;
mod recent;
mod resync;
mod seeded;
mod signal;
mod take;

pub(crate) use catch_read::ReadBack;
pub(crate) use cursors::CursorError;
pub(crate) use ending::ends_consumers;
#[cfg(test)]
pub(crate) use gates::GatePoint;
pub(crate) use hub::Hub;
#[cfg(test)]
pub(crate) use hub::IDLE_READ_AT_OPEN;
pub(crate) use resync::Polled;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::task::Waker;
use std::time::{Duration, Instant};

use kvik_log::content::Item;
use kvik_log::cursor::{self, Latch};
use kvik_log::entries::Entry;
use kvik_log::reader::{
    LogReader, ReadBatch, ReadEvent, ReaderConfig as LogReaderConfig, ReaderError, Update,
};
use kvik_log::writer::{Position as LogPos, Watch};
use kvik_model::condition::{ConditionState as MState, Runner};

use super::LogClock;
use super::clock::Clocks;
use super::index::{Index, Stored};
use super::loss::{Finder, Latch as LossLatch, Regions};
use super::routing::{View, funnel_out};
use crate::backend::Error;
use crate::consume::{Delivery, Funnel, FunnelId, ResyncCause, TriggerCause};
use crate::env::Env;
use crate::health::DeliveryStats;

/// Items the open takes from the log at a time.
const LOAD_PART: usize = 1 << 16;

/// Part sizes tests set for the store in a directory, in place of [`LOAD_PART`].
#[cfg(test)]
pub(crate) static LOAD_PARTS: std::sync::Mutex<Vec<(std::path::PathBuf, usize)>> =
    std::sync::Mutex::new(Vec::new());

/// Items the deliverer's reads of the whole log take at a time.
fn load_part(dir: &Path) -> usize {
    #[cfg(test)]
    if let Some((_, p)) = LOAD_PARTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(d, _)| d == dir)
    {
        return *p;
    }
    let _ = dir;
    LOAD_PART
}

/// How often a consumer's cursor file is written at most, and the timer cadence (`spec.md` §4 Consumer state, §6
/// Cadence).
pub(crate) const SECOND: i64 = 1_000_000_000;

fn next(p: LogPos) -> LogPos {
    LogPos {
        generation: p.generation,
        sequence: p.sequence + 1,
    }
}

fn before(p: LogPos) -> LogPos {
    LogPos {
        generation: p.generation,
        sequence: p.sequence.saturating_sub(1),
    }
}

/// Refreshes `r`, unless it is at the writer's durable position, where a refresh would read nothing: only this
/// process changes the log while it holds the store lock, and the manifest only at a start (Q-704). Then the lease
/// is only kept alive.
fn read_new(r: &mut LogReader, writer: Option<LogPos>) -> Result<Option<Update>, ReaderError> {
    if writer.is_some_and(|w| r.state().durable >= w) {
        r.keep_alive().map(|_| None)
    } else {
        r.refresh().map(Some)
    }
}

/// What a call gives the deliverer: the writer's progress and the clocks now.
pub(crate) struct Ctx<'a> {
    pub(crate) watch: Option<&'a Watch>,
    pub(crate) env: &'a Env,
    pub(crate) dir: &'a Path,
    /// The writer's window clock and live staleness instants.
    pub(crate) clocks: &'a Clocks,
    /// The store's `now` (`spec.md` §6).
    pub(crate) now: i64,
    pub(crate) wall: i64,
    pub(crate) mono: i64,
}

impl Ctx<'_> {
    fn stamp(&self) -> Stamp {
        Stamp {
            now: self.now,
            wall: self.wall,
            mono: self.mono,
        }
    }
}

/// The clocks at an instant: the store's `now`, the wall clock and the monotonic clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Stamp {
    pub(crate) now: i64,
    pub(crate) wall: i64,
    pub(crate) mono: i64,
}

impl Stamp {
    fn max(self, o: Stamp) -> Stamp {
        Stamp {
            now: self.now.max(o.now),
            wall: self.wall.max(o.wall),
            mono: self.mono.max(o.mono),
        }
    }
}

/// A kept fact and whether it was outranked when it was committed (`spec.md` §4 Outranked facts).
#[derive(Debug)]
struct FactRec {
    stored: Stored,
    outranked: bool,
    /// Its key's earlier facts could not all be read, so `outranked` rests on those that could (Q-750).
    unchecked: bool,
}

/// A record of the kept log; facts are shared with the queues that hold them.
#[derive(Clone, Debug)]
enum Rec {
    Fact(Arc<FactRec>),
    Entry(Entry),
}

/// A funnel's part of a resync.
#[derive(Clone, Debug)]
struct FState {
    funnel: u32,
    incarnation: LogPos,
    live: Vec<(u32, crate::read::Live)>,
    condition: Option<(MState, bool)>,
}

/// A delivery waiting in a consumer's queue.
#[derive(Clone, Debug)]
enum Pend {
    Fact {
        rec: Arc<FactRec>,
        replayed: bool,
    },
    Trigger {
        funnel: u32,
        incarnation: LogPos,
        sequence: u64,
        state: MState,
        cause: TriggerCause,
        position: LogPos,
        unchecked: bool,
        window: Option<folds::WindowValue>,
    },
    /// A gate transition (spec §6 Gates).
    Transition {
        t: Box<kvik_model::gate::Transition>,
        replayed: bool,
    },
    Resync {
        cause: ResyncCause,
        forget_above: Option<LogPos>,
        position: LogPos,
        funnels: Vec<FState>,
        /// Each gate instance's state, and the frontier the core was at.
        gates: Vec<crate::gate::GateInstanceState>,
        gate_frontier: Option<crate::gates::Frontier>,
        /// It is, or ends with, a reset point: its confirmation records its id in the cursor file (field 3).
        reset: bool,
        unchecked: bool,
    },
}

/// A delivery handed out and not yet confirmed.
#[derive(Clone, Debug)]
struct Out {
    id: crate::consume::DeliveryId,
    position: LogPos,
    /// The condition states it carries: funnel, incarnation, state.
    latches: Vec<(u32, LogPos, MState)>,
    /// A resync carrying `forget_above`: its confirmation writes the cursor file at once.
    forced: bool,
    /// A reset point's resync.
    reset: bool,
    /// The gate cursor its confirmation sets.
    gate: Option<gates::GatePoint>,
}

/// A consumer as this process runs it.
#[derive(Debug, Default)]
struct Rt {
    /// A handle is live.
    handle: bool,
    /// A handle was taken in this run.
    attached: bool,
    /// Known (routes or an unreadable cursor file) but without a cursor, and not taken in this run: it starts with a
    /// resync when it is (`spec.md` §4 Resync, a consumer with no cursor file).
    dormant: bool,
    queue: VecDeque<Pend>,
    parts: VecDeque<(Delivery, Out)>,
    unconfirmed: Vec<Out>,
    /// The last part of a resync was handed out: nothing further until it is confirmed.
    gate: Option<u32>,
    /// Reading from the log from this position (a resume or a catch-up).
    behind: Option<LogPos>,
    /// The routes and registry as of the position before `behind`, while behind.
    view: Option<(LogPos, View)>,
    /// A resume replays up to this position, then sends its resync.
    resume: Option<LogPos>,
    /// A reset point's resync is queued and nothing routed has followed it yet.
    reset_open: bool,
    /// When its last read of the log failed, until it may read again ([`catch_read`]).
    read_failed: Option<Instant>,
    /// Reading stopped at a reset point until its resync is confirmed and its cursor file synced.
    paused: bool,
    /// The `forget_above` of a `NoCursor` resync not yet confirmed: a second take in this run sends it again.
    forget: Option<LogPos>,
    /// Its gates, from its first watch applied in this run or its take with gates in force.
    gates: Option<gates::GateRun>,
    runners: BTreeMap<u32, Runner>,
    /// A void changed the funnels in force: the runners are synced at the next evaluation.
    stale_runners: bool,
    emitted: BTreeMap<u32, MState>,
    /// The `now` of each condition funnel's last evaluation, to tell whether its timer is due.
    evaluated: BTreeMap<u32, i64>,
    // Durable state.
    has_cursor: bool,
    cursor: LogPos,
    latches: BTreeMap<u32, Latch>,
    reset: Option<LogPos>,
    file_end: Option<u64>,
    dirty: bool,
    /// Changes to that state in this run: a write clears `dirty` only when none was made since it began.
    changes: u64,
    /// `changes` at the confirmation of a resync carrying `forget_above`, until a write that covers it is synced:
    /// nothing further is delivered meanwhile.
    closing: Option<u64>,
    /// The log could not sync the mark past its state, nor ever will: its file gets no timed write any more, and a
    /// confirmation that asks for one is refused.
    refused: bool,
    last_write: Option<i64>,
    /// The gate cursor the cursor file holds (field 4), for a consumer whose gates are not judged in this run.
    gate_saved: Option<kvik_log::cursor::GateCursor>,
    /// The last valid gate checkpoint the cursor file holds: replayed from at the first take, carried into a file
    /// written again (`format.md` A.15).
    checkpoint: Option<Arc<kvik_log::cursor::Checkpoint>>,
    /// When the last checkpoint was written, on the monotonic clock.
    checkpoint_at: Option<i64>,
    /// The gate cursor moved since the last checkpoint was written (cond2 design §4.3).
    gate_dirty: bool,
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct Deliverer {
    /// Also read for facts outside the recent window, from calls that hold the deliverer shared ([`recent`]).
    reader: RefCell<Option<LogReader>>,
    store_id: [u8; 16],
    /// The sealed segment the reader was started past, with every one before it (Q-7645).
    past: Option<(u32, u64)>,
    /// The registry, entries and commit times of the kept log; no facts (roadmap 11.0).
    index: Index,
    recent: recent::Recent,
    /// Window folds of condition funnels with an operator.
    folds: RefCell<folds::Folds>,
    /// The deliverer's half of `limits.window_memory`, over `recent` and every window fold (live-54 §3.5).
    window_budget: usize,
    /// Folds shed to stay within `window_budget`.
    window_shed: u64,
    /// Invalid regions the reader passed over, by segment and offset: lost (Q-750).
    damaged: Regions,
    /// Finds the losses in what the reader returns, for the latch of the process (Q-930).
    finder: Finder,
    latch: Arc<LossLatch>,
    /// The generation before the latest restore and the one it started: a consumer with no cursor file is sent
    /// `generation_changed` and a resync of that cause (restore-83 §5; Q-8960).
    restored: Option<(u32, u32)>,
    /// Key history at or below C(g), beside the log's (chunk track design §6.2 C3d, Q-4440).
    chunks: RefCell<crate::durable::keys::chunks::ChunkFacts>,
    /// The latch's closed ranges already taken.
    closed_seen: usize,
    /// Reads of the log for facts outside the recent window.
    slow: Cell<u64>,
    /// A read of the log for facts outside the recent window met data it could not read since this was last reset.
    incomplete: Cell<bool>,
    /// Deliveries decided without every fact they rest on (Q-750).
    unchecked: u64,
    /// Condition evaluations made without every fact they rest on (Q-750).
    evaluations_unchecked: u64,
    /// Damaged regions a consumer's read of the log met beyond those passed over at the open (Q-750).
    unread: std::cell::RefCell<Regions>,
    regions_unread: Cell<u64>,
    /// The kept log by position, from `items_from` up (the lowest cursor); below it, a consumer that needs older
    /// records has them read from the log again ([`Deliverer::restore_items`]).
    items: BTreeMap<LogPos, Rec>,
    items_from: LogPos,
    /// Records `items` and one catch-up read may hold, from `limits.delivery_memory` (Q-12516).
    items_cap: usize,
    /// Times [`Deliverer::void`] ran: a read of the log from before one is not used.
    voids: u64,
    /// The last catch-up read from the log, kept across polls within the bound's reserve for one read (Q-12556).
    side: Option<intake::SideSlot>,
    /// Every entry that is not a fact, by position: the routes and registry at any position.
    entries: BTreeMap<LogPos, Entry>,
    /// Batches read and not yet taken.
    pending: VecDeque<ReadBatch>,
    /// When emits were acknowledged, by the last position of each call: a batch is taken as of the earliest
    /// acknowledgement inside it, wherever and whenever it is read back.
    stamps: BTreeMap<LogPos, Stamp>,
    /// The latest instant a batch was taken as of: instants never go back.
    stamped: Stamp,
    /// Per series, the receive time of its last fact that was not outranked (`spec.md` §6 Restart and resume).
    last_arrival: crate::durable::by_id::ById<i64>,
    /// Series whose last fact at a seeded start's seed may have been outranked: their last arrival is read from the
    /// log when first needed, unless one was taken since (`None` until read).
    arrival_unknown: RefCell<BTreeMap<u32, Option<Option<i64>>>>,
    /// The seed of a seeded start: commit times below it are read from the log when needed.
    seeded: Option<LogPos>,
    view: View,
    /// Entries applied to `view` and times it was rebuilt.
    view_changes: u64,
    head: LogPos,
    /// The commit time of the batch at `head`.
    last_commit_time: i64,
    /// The last commit floor gate timers fired under.
    gate_floor: Option<i64>,
    /// `conditions.replay_max` and `conditions.checkpoint_interval`, in nanoseconds and facts (spec §6 Gates, Resume).
    gate_config: gate_resume::GateConfig,
    /// A floor the tests set in place of the commit clock's.
    #[cfg(test)]
    floor_hold: Option<(i64, LogPos)>,
    /// The position whose gate call the tests make fail.
    #[cfg(test)]
    gate_fail_at: Option<LogPos>,
    /// Gate history reads from the log.
    #[cfg(test)]
    gate_reads: Cell<u64>,
    #[cfg(test)]
    gate_facts_read: Cell<u64>,
    /// Reset points by id: their `forget_above` (`spec.md` §4 Resync).
    resets: BTreeMap<LogPos, LogPos>,
    /// Per consumer named in a recovery entry (field 47: its cursor file was missing or unreadable), the lowest
    /// `after` among those entries.
    lost: BTreeMap<String, LogPos>,
    consumers: BTreeMap<String, Rt>,
    /// Consumers whose take is committing its routing change: each holds its name, and a slot if it is new.
    taking: BTreeSet<String>,
    /// Condition delivery sequences, per consumer and funnel, from 1 at every start (`spec.md` §4 Order).
    sequences: BTreeMap<(String, u32), u64>,
    capacity: usize,
    max_consumers: usize,
    /// Per consumer, the wakers of its polls that found nothing.
    wakers: BTreeMap<String, Vec<Waker>>,
    /// The consumers something they may be waiting for changed for since their wakers were last woken: only they are
    /// woken, so a delivery or a confirm costs no wake of any other consumer.
    notify: BTreeSet<String>,
    /// Every waker is to be woken, not only those of `notify`.
    wake_all: bool,
    /// When the store's fault was first seen here: what the timers still owe is bounded from then (Q-13321).
    faulted: Option<Stamp>,
    /// A cursor file write or sync failed: no cursor file is written again and nothing further is delivered until a
    /// restart (`spec.md` §3 Write or sync failure: a failed sync is never retried).
    failed: bool,
    /// Runs of the timers emits noted (Q-13317).
    owed: owed::Owed,
    /// The latest instant the timers ran as of.
    ticked_at: Stamp,
    /// The timers of every consumer ran since the hub last looked: a poll that returns before them must not count
    /// as a run.
    ticked: bool,
    stats: DeliveryStats,
    loading: bool,
    /// The index held every batch up to the mark the clean shutdown synced when the reader was closed.
    closed_complete: bool,
    /// A shutdown has pumped: only [`Deliverer::flush_all`] writes a cursor file, under the store's lock (Q-13298).
    stopping: bool,
    /// Closed by a clean shutdown: the store's lock is released next, so no cursor file is written any more.
    closed: bool,
    /// Records taken batches put in `items`.
    #[cfg(test)]
    records: u64,
    /// The most records `items` and a catch-up read held at once.
    #[cfg(test)]
    held_peak: usize,
}

/// Bytes one held record costs: its map slot and its shared fact, as measured on a day-sized feed (Q-12516).
const RECORD_BYTES: u64 = 224;

/// The reset points the registry file's recovery entries give at a start in `generation`, with the consumers each
/// names as having no cursor file: every entry of that generation that no recorded lost range holds (`spec.md` §4
/// Resync, §11 Health; Q-1033).
fn kept_resets<'a>(
    file: &'a kvik_log::registry::RegistryFile,
    generation: u32,
    lost: &'a [kvik_log::manifest::LostRange],
) -> impl Iterator<Item = (LogPos, LogPos, &'a [String])> + 'a {
    file.entries
        .iter()
        .filter(move |_| file.generation == generation)
        .filter_map(move |(seq, _, e)| {
            let Entry::Recovery(r) = e else {
                return None;
            };
            let at = (file.generation, *seq);
            if lost
                .iter()
                .any(|l| (l.first.0, l.first.1) <= at && at <= (l.last.0, l.last.1))
            {
                return None;
            }
            let pos = |sequence| LogPos {
                generation: file.generation,
                sequence,
            };
            Some((pos(*seq), pos(r.after), r.consumers.as_slice()))
        })
}

/// What a start from the log restored from the compacted files below the kept log.
#[derive(Default)]
pub(crate) struct Below {
    pub(crate) rows: Vec<crate::durable::read::chunk_source::EntryRow>,
    /// Each series' latest key in the compacted copy, when it stands in for a released or torn prefix.
    pub(crate) latest: Option<BTreeMap<u32, i64>>,
}

impl Deliverer {
    /// The store runs in generation `to`, started by a restore of generation `from`.
    pub(crate) fn set_restored(&mut self, from: u32, to: u32) {
        self.restored = Some((from, to));
    }

    #[cfg(test)]
    pub(crate) fn arrival_taken(&self, s: u32) -> Option<i64> {
        self.last_arrival.get(s).copied()
    }

    /// Takes what the compacted files hold below the kept log before the log is loaded, so the load ranks and
    /// routes against it (Q-11702, Q-12055, Q-12056).
    fn take_below(&mut self, below: Below) {
        let Below { mut rows, latest } = below;
        rows.retain(|r| !r.2.is_label());
        rows.sort_by_key(|r| r.0);
        rows.dedup_by_key(|r| r.0);
        if self.index.restore_below(rows.iter().cloned()) {
            for (p, _, e) in rows {
                self.view.apply(p, &e);
                self.entries.insert(p, e);
            }
        }
        // Q-11640: the kept log alone cannot say which keys the released or torn prefix held.
        for (id, t) in latest.into_iter().flatten() {
            let span = crate::durable::history::span_of(&self.view.registry, id);
            self.recent.claim_through(id, t, span);
        }
    }

    /// Opens the deliverer on the kept log, before the writer's threads take calls: reads the whole log, the
    /// manifest's lost ranges and every cursor file, and sets each known consumer up to resume (`spec.md` §3 Order of
    /// a start, step 7).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        dir: &Path,
        env: &Env,
        clocks: &Clocks,
        store_id: [u8; 16],
        capacity: usize,
        max_consumers: usize,
        window_budget: usize,
        latch: Arc<LossLatch>,
        fold: Option<Arc<super::derived::SeriesFold>>,
        generation: u32,
        past: Option<(u32, u64)>,
        below: Below,
    ) -> io::Result<Deliverer> {
        let mut d = Deliverer::new(
            dir,
            env,
            store_id,
            capacity,
            max_consumers,
            window_budget,
            latch,
            fold,
        )?;
        // The start's origin read passed over this segment and those before it as a torn prefix (Q-7645).
        if let Some((g, f)) = past
            && let Some(r) = d.reader.get_mut().as_mut()
            && r.start_past(g, f)
                .map_err(|e| io::Error::other(e.to_string()))?
                .is_none()
        {
            return Err(io::Error::other(format!(
                "no segment after {f} to start past"
            )));
        }
        d.past = past;
        d.take_below(below);
        d.load(dir, env, clocks)?;
        d.finish(dir, env, generation)?;
        Ok(d)
    }

    /// A deliverer with its log reader open and nothing taken.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        dir: &Path,
        env: &Env,
        store_id: [u8; 16],
        capacity: usize,
        max_consumers: usize,
        window_budget: usize,
        latch: Arc<LossLatch>,
        fold: Option<Arc<super::derived::SeriesFold>>,
    ) -> io::Result<Deliverer> {
        let mut id = [0u8; 16];
        env.entropy.fill(&mut id);
        let mut cfg = LogReaderConfig::new(
            dir,
            env.fs.clone(),
            Arc::new(LogClock::new(env.clock.clone())),
            env.boot.current(),
            id,
        );
        cfg.lease_refresh = Duration::from_secs(30 * 60);
        cfg.set_aside = (*env.set_aside).clone();
        let reader = LogReader::open(cfg).map_err(|e| io::Error::other(e.to_string()))?;
        let mut d = Deliverer {
            restored: None,
            reader: RefCell::new(Some(reader)),
            store_id,
            past: None,
            index: Index::without_facts(),
            recent: recent::Recent::with_limits(
                crate::durable::history::WINDOW_FACTS,
                window_budget,
            ),
            folds: RefCell::default(),
            window_budget,
            window_shed: 0,
            damaged: Regions::default(),
            finder: Finder::default(),
            chunks: RefCell::new(crate::durable::keys::chunks::ChunkFacts::new(
                env.fs.clone(),
                dir.to_path_buf(),
                store_id,
                latch.clone(),
            )),
            latch,
            closed_seen: 0,
            slow: Cell::new(0),
            incomplete: Cell::new(false),
            unchecked: 0,
            evaluations_unchecked: 0,
            unread: std::cell::RefCell::new(Regions::default()),
            regions_unread: Cell::new(0),
            items: BTreeMap::new(),
            items_from: LogPos::default(),
            items_cap: intake::cap_of(crate::config::DELIVERY_MEMORY_DEFAULT),
            voids: 0,
            entries: BTreeMap::new(),
            pending: VecDeque::new(),
            stamps: BTreeMap::new(),
            stamped: Stamp::default(),
            last_arrival: crate::durable::by_id::ById::default(),
            arrival_unknown: RefCell::new(BTreeMap::new()),
            seeded: None,
            view: View::default(),
            view_changes: 0,
            head: LogPos::default(),
            last_commit_time: i64::MIN,
            gate_floor: None,
            gate_config: gate_resume::GateConfig::default(),
            #[cfg(test)]
            floor_hold: None,
            #[cfg(test)]
            gate_fail_at: None,
            #[cfg(test)]
            gate_reads: Cell::new(0),
            #[cfg(test)]
            gate_facts_read: Cell::new(0),
            resets: BTreeMap::new(),
            lost: BTreeMap::new(),
            consumers: BTreeMap::new(),
            taking: BTreeSet::new(),
            sequences: BTreeMap::new(),
            capacity,
            max_consumers,
            wakers: BTreeMap::new(),
            notify: BTreeSet::new(),
            wake_all: false,
            faulted: None,
            failed: false,
            owed: owed::Owed::default(),
            ticked_at: Stamp::default(),
            ticked: false,
            stats: DeliveryStats::default(),
            loading: true,
            closed_complete: false,
            stopping: false,
            closed: false,
            side: None,
            #[cfg(test)]
            records: 0,
            #[cfg(test)]
            held_peak: 0,
        };
        if let Some(f) = fold {
            d.index.set_fold(f);
        }
        Ok(d)
    }

    /// The context the open takes the log with: `now` places the recent window (roadmap 11.0).
    pub(crate) fn loading_ctx<'a>(dir: &'a Path, env: &'a Env, clocks: &'a Clocks) -> Ctx<'a> {
        Ctx {
            watch: None,
            env,
            dir,
            clocks,
            now: clocks.now(),
            wall: 0,
            mono: 0,
        }
    }

    /// Takes the whole kept log, in parts, before anything is delivered: a read that fails stops the open.
    fn load(&mut self, dir: &Path, env: &Env, clocks: &Clocks) -> io::Result<()> {
        let ctx = Deliverer::loading_ctx(dir, env, clocks);
        loop {
            let read = self
                .reader
                .get_mut()
                .as_mut()
                .map(|r| r.refresh_some(load_part(dir)))
                .transpose()
                .map_err(|e| io::Error::other(e.to_string()))?;
            let Some((u, more)) = read else { break };
            self.take_events(u.events, u.state.durable);
            self.take_pending(&ctx);
            if !more {
                break;
            }
        }
        Ok(())
    }

    /// Ends the open once the log is taken: the reset points of the manifest's lost ranges and the registry file's
    /// recovery entries, and every consumer with or without a cursor file set up to resume.
    pub(crate) fn finish(&mut self, dir: &Path, env: &Env, generation: u32) -> io::Result<()> {
        let d = self;
        d.loading = false;
        // Lost ranges not described by a recovery entry are reset points: `forget_above` the position before, id
        // its last position (`spec.md` §4 Resync).
        let lost: Vec<_> = d
            .reader
            .get_mut()
            .as_ref()
            .map(|r| r.lost_ranges().to_vec())
            .unwrap_or_default();
        let store_id = d.store_id;
        if let Ok(Some((_, file))) = kvik_log::registry::read_latest(&*env.fs, dir, &store_id) {
            for (p, after, consumers) in kept_resets(&file, generation, &lost) {
                d.resets.entry(p).or_insert(after);
                for c in consumers {
                    let l = d.lost.entry(c.clone()).or_insert(after);
                    *l = (*l).min(after);
                }
            }
        }
        for l in lost {
            let first = LogPos {
                generation: l.first.0,
                sequence: l.first.1,
            };
            let last = LogPos {
                generation: l.last.0,
                sequence: l.last.1,
            };
            let described = d
                .resets
                .get(&next(last))
                .is_some_and(|after| super::saved::describes(next(last), *after, &l));
            if !described {
                let fa = before(first);
                let e = d.resets.entry(last).or_insert(fa);
                *e = (*e).min(fa);
            }
        }
        // Consumers with a cursor file resume after it; known ones without a readable one start without a cursor.
        for (name, r) in cursor::read_all_cursors(&*env.fs, dir, &store_id)? {
            let rt = d.consumers.entry(name).or_default();
            match r {
                Ok(f) => {
                    rt.has_cursor = true;
                    rt.cursor = f.state.position;
                    rt.latches = f.state.latches.iter().map(|l| (l.funnel, *l)).collect();
                    rt.reset = f.state.reset;
                    rt.gate_saved = f.state.gate;
                    rt.checkpoint = f.checkpoint.map(Arc::new);
                    rt.file_end = Some(f.end);
                    rt.behind = Some(next(f.state.position));
                    rt.resume = Some(d.head);
                }
                Err(_) => rt.dormant = true,
            }
        }
        let known: Vec<String> = d
            .view
            .consumers
            .keys()
            .chain(d.lost.keys())
            .cloned()
            .collect();
        for name in known {
            d.consumers.entry(name).or_insert_with(|| Rt {
                dormant: true,
                ..Rt::default()
            });
        }
        d.prune();
        Ok(())
    }

    /// The routes and registry in force.
    pub(crate) fn view(&self) -> &View {
        &self.view
    }

    /// The last position taken.
    #[cfg(test)]
    pub(crate) fn head(&self) -> LogPos {
        self.head
    }

    /// Whether any consumer is known: taken in this run, or named by a cursor file or the log.
    pub(crate) fn has_consumers(&self) -> bool {
        !self.consumers.is_empty()
    }

    /// Counts of what taking the log met.
    pub(crate) fn delivery_stats(&self) -> DeliveryStats {
        DeliveryStats {
            slow_path: self.slow.get(),
            window_shed: self.window_shed,
            unchecked: self.unchecked,
            evaluations_unchecked: self.evaluations_unchecked,
            regions_unread: self.regions_unread.get(),
            ..self
                .folds
                .borrow()
                .stats(self.stats.clone(), self.gate_fold_counts())
        }
    }

    /// Queues a fact for a consumer it is routed to. Returns whether the consumer has more to take: the fact queued,
    /// or a catch-up begun or still running.
    fn deliver_live(&mut self, name: &str, rec: &Arc<FactRec>) -> bool {
        let Some(rt) = self.consumers.get_mut(name) else {
            return false;
        };
        if rt.dormant {
            return false;
        }
        if rt.behind.is_some() {
            return true;
        }
        if !self.view.routed(name, rec.stored.row.series_id) {
            return false;
        }
        if rt.queue.len() < self.capacity {
            rt.queue.push_back(Pend::Fact {
                rec: rec.clone(),
                replayed: false,
            });
        } else {
            // Catch up from the first position not enqueued in this session (`spec.md` §4 Overflow).
            rt.behind = Some(rec.stored.position);
        }
        true
    }

    /// The latest instant a batch was taken as of.
    #[cfg(test)]
    pub(crate) fn stamped(&self) -> Stamp {
        self.stamped
    }

    /// Notes that something consumer `name` may be waiting for changed.
    pub(super) fn changed(&mut self, name: &str) {
        self.notify.insert(name.to_owned());
    }

    /// The handle was dropped.
    pub(crate) fn release(&mut self, name: &str) {
        if let Some(rt) = self.consumers.get_mut(name) {
            rt.handle = false;
        }
    }

    fn writable(&self) -> Result<(), Error> {
        if self.failed {
            return Err(Error::ReadOnly("a cursor file write failed".into()));
        }
        Ok(())
    }

    fn bound(&self, name: &str) -> Result<&Rt, Error> {
        match self.consumers.get(name) {
            Some(rt) if rt.handle => Ok(rt),
            _ => Err(Error::Closed),
        }
    }

    /// The funnels in force for a bound consumer.
    pub(crate) fn routes(&self, name: &str) -> Result<Vec<(FunnelId, Funnel)>, Error> {
        self.bound(name)?;
        Ok(self
            .view
            .funnels(name)
            .map(|(id, f)| (FunnelId(id), funnel_out(f, &self.view.registry)))
            .collect())
    }

    /// Drops a removed funnel's latch (`spec.md` §6 Latch).
    pub(crate) fn forget_latch(&mut self, name: &str, funnel: u32) {
        if let Some(rt) = self.consumers.get_mut(name) {
            rt.latches.remove(&funnel);
        }
    }

    /// Whether a consumer is bound to a live handle.
    pub(crate) fn is_bound(&self, name: &str) -> bool {
        self.bound(name).is_ok()
    }

    /// Registers a waker of consumer `name` to wake when its deliveries may be ready.
    pub(crate) fn register(&mut self, name: &str, w: &Waker) {
        let ws = match self.wakers.get_mut(name) {
            Some(ws) => ws,
            None => self.wakers.entry(name.to_owned()).or_default(),
        };
        if !ws.iter().any(|x| x.will_wake(w)) {
            ws.push(w.clone());
        }
    }

    /// The wakers to wake once the lock is released: every one with `all`, else those of the consumers something
    /// changed for since they were last woken.
    pub(crate) fn take_wakers(&mut self, all: bool) -> Vec<Waker> {
        let all = std::mem::take(&mut self.wake_all) || all;
        let notify = std::mem::take(&mut self.notify);
        if all {
            return std::mem::take(&mut self.wakers)
                .into_values()
                .flatten()
                .collect();
        }
        notify
            .iter()
            .filter_map(|n| self.wakers.remove(n))
            .flatten()
            .collect()
    }

    /// Leaves the cursor files to a clean shutdown's last write.
    pub(crate) fn stopping(&mut self) {
        self.stopping = true;
    }

    /// Closes the log reader (its lease is deleted); no cursor file is written from then on.
    pub(crate) fn close(&mut self) {
        self.closed = true;
        if let Some(r) = self.reader.get_mut().take() {
            let _ = r.close();
        }
    }
}

#[cfg(test)]
mod held_bound;
#[cfg(test)]
mod tests;
