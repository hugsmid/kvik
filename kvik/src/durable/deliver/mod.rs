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
//! of the log ([`catch_read`]) and those of a start at a time ([`start_time`]) made with the deliverer free. After a fault each consumer gets what is ready and owed,
//! then its end ([`ending`]).
//! Timers run on `Env`'s monotonic clock; `now` and live staleness are the writer's ([`super::clock`]).
//!
//! Not here yet: timer sequences in the cursor file and the catch-up statistics (roadmap 5.3).

mod age;
mod catch_read;
mod confirm;
mod cursors;
mod doubt;
mod ending;
mod folds;
mod funnels;
mod gate_history;
mod gate_losses;
mod gate_resume;
mod gate_start;
pub(crate) use gate_resume::GateConfig;
mod gates;
mod held;
mod holes;
mod hub;
mod intake;
mod lasting;
mod opening;
mod owed;
mod published;
mod recent;
mod resync;
mod seeded;
mod signal;
mod skipped;
mod start_time;
mod take;

pub(crate) use catch_read::ReadBack;
pub(crate) use cursors::CursorError;
#[cfg(test)]
pub(crate) use gates::GatePoint;
pub(crate) use hub::Hub;
#[cfg(test)]
pub(crate) use hub::IDLE_READ_AT_OPEN;
pub(crate) use opening::Below;
#[cfg(test)]
pub(crate) use opening::LOAD_PARTS;
pub(crate) use resync::Polled;
pub(crate) use start_time::StartRead;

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
use kvik_log::reader::{LogReader, ReadBatch, ReadEvent, ReaderError, Update};
use kvik_log::writer::{Fault as LogFault, Position as LogPos, Watch};
use kvik_model::condition::{ConditionState as MState, Runner};

use self::doubt::Doubted;
use super::clock::Clocks;
use super::index::{Index, Stored};
use super::loss::{Finder, Latch as LossLatch, Regions};
use super::manifest::log_pos;
use super::routing::{View, funnel_out};
use super::wfold_tree::TreeSeat;
use crate::backend::Error;
use crate::consume::{Delivery, Funnel, FunnelId, ResyncCause, TriggerCause};
use crate::env::Env;
use crate::health::DeliveryStats;

/// How often a consumer's cursor file is written at most, and the timer cadence (`spec.md` §4 Consumer state, §6
/// Cadence).
pub(crate) const SECOND: i64 = 1_000_000_000;

fn next(p: LogPos) -> LogPos {
    LogPos {
        generation: p.generation,
        sequence: p.sequence.saturating_add(1),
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
    /// How far the turn takes batches; `None` without a writer, for all that are read.
    pub(crate) bound: Option<Bound>,
    /// The store's fault as the turn began. One set since is judged by a later turn, which has the batches before it.
    pub(crate) fault: Option<&'a LogFault>,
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

/// The writer's durable position and synced mark as the turn's clocks were read. A batch committed later would be taken
/// as of an instant before its commit, its fact then in the future (`spec.md` §4 Future facts); one committed earlier
/// and left would be passed by the turn's timers (Q-1119).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bound {
    pub(super) durable: LogPos,
    pub(super) mark_synced: LogPos,
}

impl Bound {
    fn of(w: &Watch) -> Bound {
        let s = w.stats();
        Bound {
            durable: s.durable,
            mark_synced: s.mark_synced,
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
    /// The commit time of a batch whose last position holds neither.
    End(i64),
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
    /// `behind` is in a hole not yet settled: when to read the log again, on the monotonic clock.
    owed: Option<i64>,
    /// The routes and registry as of the position before `behind`, while behind.
    view: Option<(LogPos, View)>,
    /// A resume replays up to this position, then sends its resync.
    resume: Option<LogPos>,
    /// A queued `CursorBehindLog` passes over every position from here on: the confirmation of a transition before it
    /// does not move the cursor past one (Q-13917).
    passes_from: Option<LogPos>,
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
    /// Its gates are being started off the writer's lock (Q-13449): what is judged once they are.
    gate_start: Option<gate_start::Start>,
    /// Where its gates stood at a take made during that start: what the start gives up to it was due before the take,
    /// so it is `replayed` (Q-12815).
    gate_retaken: Option<crate::gates::Frontier>,
    runners: BTreeMap<u32, Runner>,
    /// A void changed the funnels in force: the runners are synced at the next evaluation.
    stale_runners: bool,
    emitted: BTreeMap<u32, MState>,
    /// Per condition funnel, the last transition not queued while behind, not counted yet ([`skipped`]).
    skipped: BTreeMap<u32, MState>,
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
    /// The `forget_above` of a loss at or below the checkpoint, not yet confirmed: no checkpoint is written until it is.
    gate_lost: Option<LogPos>,
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct Deliverer {
    /// Also read for facts outside the recent window, from calls that hold the deliverer shared ([`recent`]).
    reader: RefCell<Option<LogReader>>,
    store_id: [u8; 16],
    /// The sealed segment the reader was started past, with every one before it (Q-7645).
    past: Option<(u32, u64)>,
    /// The registry and entries of the kept log and the commit times of its newest batches; no facts (roadmap 11.0).
    index: Index,
    /// The greatest `t` of each series in the compacted files a start read below the kept log (Q-13610).
    released: BTreeMap<u32, i64>,
    recent: recent::Recent,
    /// Window folds of condition funnels with an operator.
    folds: RefCell<folds::Folds>,
    lasting: RefCell<lasting::Lasting>,
    /// Stored nodes for those folds; `None` in a store without a tree.
    tree: Option<TreeSeat>,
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
    /// A read of the log for facts outside the recent window met data it could not read since this was last reset, or a
    /// window was deferred with no tree to wait for (Q-12928).
    incomplete: Cell<bool>,
    /// A funnel's window evaluation was deferred since this was last reset (Q-12926).
    deferred: Cell<bool>,
    /// Deliveries and condition evaluations decided without all they rest on.
    doubted: Doubted,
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
    holes: holes::Holes,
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
    /// The seed of a seeded start.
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
    judging: gate_start::Judging,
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
    /// The losses recorded when this process started, which its gates leave out.
    gate_losses: gate_losses::GateLosses,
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

impl Deliverer {
    /// The store runs in generation `to`, started by a restore of generation `from`.
    pub(crate) fn set_restored(&mut self, from: u32, to: u32) {
        self.restored = Some((from, to));
    }

    #[cfg(test)]
    pub(crate) fn arrival_taken(&self, s: u32) -> Option<i64> {
        self.last_arrival.get(s).copied()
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
            unchecked: self.doubted.deliveries,
            evaluations_unchecked: self.doubted.evaluations,
            window_deferred: self.doubted.deferred,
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

    /// Closes the log reader (its lease is deleted) and lets go of the tree's files; no cursor file is written from then on.
    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.tree = None;
        if let Some(r) = self.reader.get_mut().take() {
            let _ = r.close();
        }
    }
}

#[cfg(test)]
mod commit_times_tests;
#[cfg(test)]
mod held_bound;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wide_tests;
