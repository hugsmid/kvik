//! A gate's start judged off the writer's lock (Q-13449): a `watch` with a window input, and a consumer's first take
//! in a run (Q-8153). The start leaves the core at its frontier just before it and keeps every later item of the
//! consumer; its caller judges a copy of the core over a history of its own ([`job`]) and puts it in place under the
//! lock, then the items kept follow it. Every read is as of a position already taken, so what is judged is what the
//! lock would have given. A job that fails is judged again under the lock.

mod job;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use kvik_log::writer::Position as LogPos;
use kvik_model::gate::{Input, Selector, Transition as MTransition};
use kvik_model::types::SeriesId;

use super::gate_history::{Matching, log_pos, note_matching};
use super::gate_resume::{Attach, AttachJudged};
use super::gates::{Placed, Row, after, before, enqueue};
use super::{Ctx, Deliverer, Pend, next};
use crate::gates::{Body, Core, Item};
pub(crate) use job::Starts;
use job::{Done, Job, Judged, Work};

/// Facts and other entries kept that are judged as the start is put in place; more are judged off the lock first.
const HERE: usize = if cfg!(test) { 4 } else { 256 };

/// Jobs in a row that judge such items, after which the lock is held for the rest: a writer faster than they are
/// waits for them.
const ROUNDS: u32 = if cfg!(test) { 3 } else { 16 };

/// Items kept for one consumer, past which the start is judged under the lock.
const KEPT: usize = if cfg!(test) { 48 } else { 1 << 16 };

/// The calls that judge starts, and the starts so far.
#[derive(Debug, Default)]
pub(super) struct Judging {
    /// The calls in progress, by consumer.
    calls: BTreeMap<String, usize>,
    /// The epoch given last.
    epoch: u64,
    /// The tests' oracle: every start is judged under the lock.
    #[cfg(test)]
    here: bool,
    /// Every delivery not yet begun waits, as while a gate starts.
    #[cfg(test)]
    withhold: bool,
    /// Jobs that failed, whose starts were judged under the lock.
    #[cfg(test)]
    failed: u64,
}

/// A consumer's gates being started.
#[derive(Debug)]
pub(super) struct Start {
    /// Names what a job judges: one that began under another epoch is discarded.
    epoch: u64,
    /// A job judges it.
    claimed: bool,
    /// A take's; else what starts is a watch, or items kept.
    attach: Option<Arc<Attach>>,
    /// The items the job judges.
    round: Arc<Vec<Row>>,
    /// Every later item, in position order.
    kept: VecDeque<Row>,
    /// What the patterns of the watches among them match, each as of its own.
    matching: Matching,
    /// The names of gates watched meanwhile.
    pub(super) names: BTreeMap<u32, String>,
    rounds: u32,
}

impl Start {
    fn new(epoch: u64, attach: Option<Arc<Attach>>) -> Self {
        Start {
            epoch,
            claimed: false,
            attach,
            round: Arc::default(),
            kept: VecDeque::new(),
            matching: Matching::new(),
            names: BTreeMap::new(),
            rounds: 0,
        }
    }

    fn first(&self) -> Option<&Row> {
        self.round.first().or(self.kept.front())
    }

    fn overdue(&self) -> bool {
        self.round.len() + self.kept.len() > KEPT
    }
}

/// What a caller finds of a start.
pub(crate) enum Claim {
    /// Nothing of its own is starting.
    None,
    /// Another caller judges it.
    Busy,
    Job(Box<Job>),
}

fn windowed(i: &Item) -> bool {
    matches!(&i.body, Body::Watch { gate, .. } if matches!(gate.input, Input::Window(_)))
}

fn plain(i: &Item) -> bool {
    matches!(i.body, Body::Fact { .. } | Body::Other)
}

impl super::Rt {
    /// Whether `t`, which a start gives, was due before the take made during it.
    pub(super) fn judged_before_take(&self, t: &MTransition) -> bool {
        self.gate_retaken.is_some_and(|f| !after(&t.id, f))
    }
}

impl Deliverer {
    /// A call that judges the starts of `name` begins; until it ends they are left to it.
    fn starter(&mut self, name: &str) {
        *self.judging.calls.entry(name.to_owned()).or_default() += 1;
    }

    /// It ended, with the job of `claimed` unfinished.
    fn starter_gone(&mut self, name: &str, claimed: Option<u64>) {
        if let Some(n) = self.judging.calls.get_mut(name) {
            *n -= 1;
            if *n == 0 {
                self.judging.calls.remove(name);
            }
        }
        if let Some(s) = self.start_of(name)
            && Some(s.epoch) == claimed
        {
            s.claimed = false;
        }
    }

    /// Judges every start under the lock, as the tests' oracle.
    #[cfg(test)]
    pub(crate) fn start_here(&mut self, here: bool) {
        self.judging.here = here;
    }

    /// Polls take everything but the delivery, until it is `false` again.
    #[cfg(test)]
    pub(crate) fn withhold(&mut self, withhold: bool) {
        self.judging.withhold = withhold;
    }

    fn start_of(&mut self, name: &str) -> Option<&mut Start> {
        self.consumers.get_mut(name)?.gate_start.as_mut()
    }

    /// Whether a call is there to judge a start of `name` off the lock.
    fn apart(&self, name: &str) -> bool {
        #[cfg(test)]
        if self.judging.here {
            return false;
        }
        self.judging.calls.contains_key(name)
    }

    fn next_epoch(&mut self) -> u64 {
        self.judging.epoch += 1;
        self.judging.epoch
    }

    pub(super) fn gate_starting(&self, name: &str) -> bool {
        self.consumers
            .get(name)
            .is_some_and(|rt| rt.gate_start.is_some())
    }

    /// Whether `name` has no run yet: its take's start is being judged.
    pub(super) fn gate_attaching(&self, name: &str) -> bool {
        self.consumers
            .get(name)
            .is_some_and(|rt| rt.gate_start.as_ref().is_some_and(|s| s.attach.is_some()))
    }

    /// Whether the next delivery of `name` must wait for a start: a transition of it may come before, or it is a resync,
    /// which carries the states as it is handed out (Q-2003). Every such transition is at or above the core's frontier.
    pub(super) fn gate_withholds(&self, name: &str) -> bool {
        #[cfg(test)]
        if self.judging.withhold {
            return true;
        }
        let Some(rt) = self.consumers.get(name) else {
            return false;
        };
        let (Some(_), Some(run)) = (&rt.gate_start, &rt.gates) else {
            return false;
        };
        let bar = log_pos(run.core.frontier().at);
        rt.queue.front().is_some_and(|p| match p {
            Pend::Fact { rec, .. } => rec.stored.position > bar,
            Pend::Trigger { position, .. } => *position >= bar,
            Pend::Transition { .. } => false,
            Pend::Resync { .. } => true,
        })
    }

    /// One item for `name`: judged, kept for a start, or a start itself.
    pub(super) fn gate_feed(&mut self, name: &str, row: Row) {
        let starting = self.gate_starting(name);
        if !starting && !(windowed(&row.2) && self.apart(name)) {
            self.gate_judge(name, &row, Placed::Last);
            return;
        }
        if !starting {
            let start = Start::new(self.next_epoch(), None);
            if let Some(rt) = self.consumers.get_mut(name) {
                rt.gate_start = Some(start);
            }
        }
        let mut matching = Matching::new();
        if let Body::Watch { gate, .. } = &row.2.body {
            note_matching(&self.view, [gate], row.2.position, &mut matching);
        }
        if let Some(s) = self.start_of(name) {
            s.matching.extend(matching);
            s.kept.push_back(row);
        }
    }

    /// Starts the gates of `name` at its first take in this run.
    pub(super) fn gate_attach(&mut self, name: &str, attach: Attach) {
        if attach.idle() || !self.apart(name) {
            let run = self.attach_here(name, &attach);
            if let Some(rt) = self.consumers.get_mut(name) {
                rt.gates = Some(run);
            }
            return;
        }
        let start = Start::new(self.next_epoch(), Some(Arc::new(attach)));
        if let Some(rt) = self.consumers.get_mut(name) {
            rt.gate_start = Some(start);
        }
    }

    /// What the log holds changed below its head: every job in progress is discarded and begun again.
    pub(super) fn gate_starts_void(&mut self) {
        let names: Vec<String> = self.starting();
        for name in names {
            let epoch = self.next_epoch();
            if let Some(s) = self.start_of(&name) {
                s.epoch = epoch;
                s.claimed = false;
            }
        }
    }

    fn starting(&self) -> Vec<String> {
        self.consumers
            .iter()
            .filter(|(_, rt)| rt.gate_start.is_some())
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Judges under the lock the starts whose callers are gone, and one that keeps too many items.
    pub(super) fn gate_starts_due(&mut self, ctx: &Ctx<'_>) {
        for name in self.starting() {
            let apart = self.apart(&name);
            let rt = self.consumers.get_mut(&name).expect("named above");
            if let Some(start) = rt.gate_start.take_if(|s| !apart || s.overdue()) {
                self.gate_start_here(&name, &start);
                self.gate_settle(&name, start, ctx);
            }
        }
    }

    /// A start of `name` for its caller to judge: a take's, a watch at or below `upto` (any with `None`), or what
    /// follows one.
    fn gate_claim(&mut self, name: &str, upto: Option<LogPos>) -> Claim {
        let Some(rt) = self.consumers.get_mut(name) else {
            return Claim::None;
        };
        let Some(s) = rt.gate_start.as_mut() else {
            return Claim::None;
        };
        let later = |r: &Row| windowed(&r.2) && upto.is_some_and(|u| r.0 > u);
        if s.attach.is_none() && s.first().is_some_and(later) {
            return Claim::None;
        }
        if s.claimed {
            return Claim::Busy;
        }
        if s.attach.is_none() && s.round.is_empty() {
            let more = s.kept.iter().skip(1).take_while(|r| plain(&r.2)).count();
            let round = s.kept.drain(..(1 + more).min(s.kept.len())).collect();
            s.round = Arc::new(round);
        }
        s.claimed = true;
        let epoch = s.epoch;
        let (work, series, matching) = match (&s.attach, &rt.gates) {
            (Some(a), _) => (Work::Attach(a.clone()), a.series(), a.matching.clone()),
            (None, Some(run)) => {
                let mut series: BTreeSet<SeriesId> = run.core.series_read().collect();
                series.extend(s.matching.values().flatten());
                if let Some(Body::Watch { gate, .. }) = s.first().map(|r| &r.2.body)
                    && let Selector::Series(one) = gate.selector
                {
                    series.insert(one);
                }
                let work = Work::Items(Box::new(run.core.clone()), s.round.clone());
                (work, series, s.matching.clone())
            }
            (None, None) => return Claim::None,
        };
        Claim::Job(Box::new(Job {
            epoch,
            work,
            known: self.known(series, matching),
            past: self.past,
            #[cfg(test)]
            fail: self.gate_fail_at,
        }))
    }

    /// Puts a job's result in place, unless its start was discarded meanwhile.
    fn gate_install(&mut self, name: &str, epoch: u64, done: Done, ctx: &Ctx<'_>) {
        let Some(rt) = self.consumers.get_mut(name) else {
            return;
        };
        let Some(start) = rt.gate_start.take_if(|s| s.epoch == epoch) else {
            return;
        };
        self.slow.set(self.slow.get() + done.reads.asked);
        #[cfg(test)]
        {
            self.gate_reads.set(self.gate_reads.get() + done.reads.read);
            let facts = self.gate_facts_read.get() + done.reads.facts;
            self.gate_facts_read.set(facts);
        }
        match (done.judged, &start.attach) {
            (Some(Judged::Attach(j)), Some(a)) => {
                let a = a.clone();
                self.gate_attached(name, &start, |d| d.attached_run(name, &a, *j));
            }
            (Some(Judged::Items(core, out)), None) => self.gate_judged(name, *core, out),
            _ => {
                #[cfg(test)]
                {
                    self.judging.failed += 1;
                }
                self.gate_start_here(name, &start);
            }
        }
        self.gate_settle(name, start, ctx);
        self.keep_window_budget();
    }

    fn gate_attached(
        &mut self,
        name: &str,
        start: &Start,
        run: impl FnOnce(&mut Deliverer) -> super::gates::GateRun,
    ) {
        let mut run = run(self);
        run.names.extend(start.names.clone());
        if let Some(rt) = self.consumers.get_mut(name) {
            rt.gates = Some(run);
        }
    }

    /// The core a job left, and what it judged.
    fn gate_judged(&mut self, name: &str, core: Core, out: Vec<MTransition>) {
        let Some(run) = self
            .consumers
            .get_mut(name)
            .and_then(|rt| rt.gates.as_mut())
        else {
            return;
        };
        // Of the core before the start, which a confirmation meanwhile may have let go of (G5).
        run.ready();
        let was = std::mem::replace(&mut run.core, core);
        run.core.shed_as(&was);
        self.stats.instances_refused += run.core.take_refused();
        for t in out {
            self.gate_emit(name, t, Placed::ById);
        }
    }

    /// Judges a start under the lock.
    fn gate_start_here(&mut self, name: &str, start: &Start) {
        if let Some(a) = start.attach.clone() {
            self.gate_attached(name, start, |d| d.attach_here(name, &a));
        }
        for row in start.round.iter() {
            self.gate_judge(name, row, Placed::ById);
        }
    }

    /// After a start: the items kept meanwhile, up to one that starts another or while they are few, then the timers.
    fn gate_settle(&mut self, name: &str, mut start: Start, ctx: &Ctx<'_>) {
        let over = start.overdue();
        start.attach = None;
        start.round = Arc::default();
        start.claimed = false;
        start.rounds += 1;
        self.changed(name);
        let mut commit = None;
        while let Some(row) = start.kept.front() {
            let many = start.kept.len() > HERE && start.rounds < ROUNDS && plain(&row.2);
            if !over && self.apart(name) && (windowed(&row.2) || many) {
                start.epoch = self.next_epoch();
                if let Some(rt) = self.consumers.get_mut(name) {
                    rt.gate_start = Some(start);
                }
                return;
            }
            let row = start.kept.pop_front().expect("looked at above");
            if commit.replace(row.1) != Some(row.1)
                && let Some(run) = self
                    .consumers
                    .get_mut(name)
                    .and_then(|rt| rt.gates.as_mut())
            {
                run.renew();
            }
            self.gate_judge(name, &row, Placed::ById);
        }
        if let Some(floor) = self.gate_floor_now(ctx) {
            self.gate_timers_of(name, floor, Placed::ById);
        }
        if let Some(rt) = self.consumers.get_mut(name) {
            rt.gate_retaken = None;
        }
    }

    /// Queues a transition the queue already reaches past, at its place; whether it did. The queue may hold twice its
    /// bound of them, then the run goes quiet until a resync carries the states (Q-2002).
    pub(super) fn gate_emit_late(&mut self, name: &str, t: &MTransition) -> bool {
        let (capacity, head) = (self.capacity, self.head);
        let at = log_pos(t.id.at);
        let Some(rt) = self.consumers.get(name) else {
            return false;
        };
        let passed = match rt.behind {
            Some(b) => at < b,
            None => rt.queue.back().is_some_and(|p| before(t, p)),
        };
        if !passed || rt.dormant || rt.gates.as_ref().is_none_or(|run| run.quiet) {
            return false;
        }
        // One judged earlier that a catch-up went past without an item at or after it.
        self.gate_flush(name, Some(at), false);
        let rt = self.consumers.get_mut(name).expect("looked up above");
        if rt.queue.len() < capacity.saturating_mul(2) {
            enqueue(rt, t.clone(), rt.judged_before_take(t));
            self.changed(name);
            return true;
        }
        let run = rt.gates.as_mut().expect("looked at above");
        run.hold();
        run.quiet = true;
        run.dropped = run.dropped.max(Some(t.id));
        rt.behind.get_or_insert(next(head));
        self.stats.transitions_not_delivered += 1;
        true
    }
}

#[cfg(test)]
impl Deliverer {
    /// Whether a start of `name` is in progress and claimed, and the items kept.
    pub(crate) fn start_state(&self, name: &str) -> Option<(bool, usize)> {
        let s = self.consumers.get(name)?.gate_start.as_ref()?;
        Some((s.claimed, s.kept.len()))
    }

    pub(crate) fn starts_failed(&self) -> u64 {
        self.judging.failed
    }

    /// Makes every job in progress begin again.
    pub(crate) fn void_starts(&mut self) {
        self.gate_starts_void();
    }

    /// Takes in a damaged region, of a segment no log has.
    pub(crate) fn note_damage(&mut self) {
        let region = kvik_log::scan::InvalidRegion {
            start: 0,
            end: 1,
            last_sequence_before: None,
            first_sequence_after: None,
            cause: kvik_log::scan::LossCause::Corruption,
        };
        let file_id = u64::MAX;
        self.take_events(
            vec![super::ReadEvent::Corruption {
                file_id,
                generation: 0,
                earlier: false,
                region,
                through: None,
            }],
            self.head,
        );
    }

    /// The states `name`'s core holds and its frontier.
    pub(crate) fn gate_states(&self, name: &str) -> Option<String> {
        let core = &self.consumers.get(name)?.gates.as_ref()?.core;
        Some(format!("{:?} {:?}", core.frontier(), core.snapshot()))
    }

    /// The checkpoint a cursor write now would carry.
    pub(crate) fn checkpoint_now(&mut self, name: &str) -> Option<kvik_log::cursor::Checkpoint> {
        self.checkpoint_content(name)
    }
}
