//! Holes that come while the store runs, over a whole store with consumers and window gates: each consumer gets every
//! fact outside the lost ranges once and in order, one reset point for a range it is behind, nothing after it before
//! its confirmation, and an end; its gates end as [`kvik_model::gate::judge`] has them (`docs/spec.md` §4 Resync, §6
//! Gates, §8 Corrupt block; Q-13016, Q-13017, Q-13991).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use kvik_model::gate as mg;
use kvik_model::types as mt;
use proptest::prelude::*;

use super::consumers::{Run, whole_base};
use super::*;
use crate::backend::gates::state_out;
use crate::consume::{DeliveryId, DeliveryKind, ResyncCause, ResyncPart, Select, Start};
use crate::durable::capped::capped;
use crate::durable::repair_copy::COPY_WAIT;
use crate::gate::{Gate, GateState, Input, Level};
use crate::read::Aggregate;
use crate::types::SeriesId;

/// `"low"` confirmed nothing below the holes, `"mid"` about half, `"level"` all.
const NAMES: [&str; 3] = ["low", "mid", "level"];
/// Two definitions, and a route and a gate of each consumer.
const FIRST: u64 = 9;
/// The facts of the base: seven batches, one reading of each series.
const BASE_END: u64 = FIRST + 13;

const LEVELS: [f64; 8] = [0.5, 1.5, 2.5, 3.5, 4.5, 5.5, 6.5, 7.5];
const WIDTH: Duration = Duration::from_secs(172_800);
const CADENCE: Duration = Duration::from_secs(600);

/// [`gate`] as the model takes it.
fn model_gate(series: u32) -> mg::Gate {
    mg::Gate {
        selector: mg::Selector::Series(mt::SeriesId(series)),
        input: mg::Input::Window(mg::Window {
            width: WIDTH.as_nanos() as i64,
            aggregate: kvik_model::summary::Aggregate::Max,
            min_coverage: 0,
            cadence: CADENCE.as_nanos() as i64,
        }),
        kind: mg::Kind::Levels(LEVELS.map(mg::Level::at).to_vec()),
        stale_after: None,
    }
}

/// Over every fact, so that one lost shows in the state.
fn gate(series: u32) -> Gate {
    let all = Input::window(SeriesId(series), WIDTH, Aggregate::Max);
    Gate::levels(
        all.cadence(CADENCE).min_coverage(0),
        LEVELS.map(Level::above),
    )
}

#[derive(Clone, Copy, Debug)]
enum Stop {
    Clean,
    /// The process, after this many file operations more.
    Kill(usize),
    /// The machine.
    Power(usize),
}

#[derive(Clone, Copy, Debug)]
enum Op {
    /// The consumer is dropped and taken, or taken.
    Take(usize),
    /// Everything ready is handed out, and this many of the oldest deliveries are confirmed.
    Drain(usize, usize),
    Emit(u8),
    /// As `Emit`, in a segment of its own, which seals.
    Seal(u8),
    /// A sealed segment, by its place, removed or zeroed.
    Harm(usize, bool),
    /// The newest sealed segment, or with a harm before it the one after or before that.
    Beside(bool),
    /// A lookup, as a query does: it meets the hole.
    Look,
    Pass(u16),
    /// Every harmed file is as it was.
    Back,
    Stop(Stop),
}

fn op() -> impl Strategy<Value = Op> {
    let confirm = || prop_oneof![1 => Just(0usize), 2 => 1usize..6, 3 => Just(usize::MAX)];
    let stop = prop_oneof![
        2 => Just(Stop::Clean),
        3 => (0..24usize).prop_map(Stop::Kill),
        3 => (0..24usize).prop_map(Stop::Power),
    ];
    prop_oneof![
        6 => (0..3usize).prop_map(Op::Take),
        6 => (0..3usize, confirm()).prop_map(|(c, n)| Op::Drain(c, n)),
        2 => (0..10u8).prop_map(Op::Emit),
        2 => (0..10u8).prop_map(Op::Seal),
        2 => (0..12usize, any::<bool>()).prop_map(|(i, z)| Op::Harm(i, z)),
        2 => any::<bool>().prop_map(Op::Beside),
        4 => Just(Op::Look),
        4 => prop_oneof![1..15u16, 15..200u16].prop_map(Op::Pass),
        1 => Just(Op::Back),
        3 => stop.prop_map(Op::Stop),
    ]
}

/// Some steps, a hole, and some more.
fn ops() -> impl Strategy<Value = Vec<Op>> {
    let hole = (0..12usize, any::<bool>()).prop_map(|(i, z)| Op::Harm(i, z));
    (
        prop::collection::vec(op(), 0..5),
        hole,
        prop::collection::vec(op(), 1..10),
    )
        .prop_map(|(a, h, b)| a.into_iter().chain([h]).chain(b).collect())
}

/// What one consumer was handed and told.
#[derive(Clone, Debug, Default)]
struct Told {
    taken: bool,
    /// Up to here it was handed or told of everything, in this take and as confirmed.
    to: u64,
    confirmed: u64,
    /// The last fact of this take.
    last: u64,
    /// Unconfirmed, each with [`Told::to`] after it and whether it is a reset point's resync.
    open: VecDeque<(DeliveryId, u64, bool)>,
    /// The ends of the reset points handed out in this take, and of those confirmed with no kill since.
    resets: BTreeSet<u64>,
    reset_confirmed: BTreeSet<u64>,
    /// Plain resyncs of this run.
    plain: usize,
    gate: Option<GateState>,
    /// Its gate was started in this run with [`World::gap`] met.
    started_by_gap: bool,
    /// A kill came since it was last taken: a confirmation that was not answered may hold, and one that was may not
    /// (Q-13916).
    killed: bool,
    log: Vec<String>,
}

struct World {
    b: Base,
    kept: Kept,
    scrub: bool,
    attached: bool,
    s: Option<Run>,
    /// Sealed segments: positions and bytes.
    segments: BTreeMap<u64, ((u64, u64), Vec<u8>)>,
    /// Harmed and not back, in order.
    harmed: Vec<u64>,
    ever_harmed: BTreeSet<u64>,
    /// When the first was.
    met: i64,
    /// Some file came back after its loss may have been recorded: whether its facts count is open (Q-13991).
    back: bool,
    /// The damaged segments made whole in place, in this run.
    healed: BTreeSet<u64>,
    /// The positions of a segment gone just below a damaged one and of that one, harmed together in this run: a gate
    /// started from then on may leave both out until the next start, though both are back (the limit in Q-7517).
    gap: Option<(u64, u64)>,
    /// Position to series, value and commit time of every fact.
    facts: BTreeMap<u64, (u32, f64, i64)>,
    told: [Told; 3],
    /// The recorded ranges at this run's start.
    lost_before: usize,
}

type Checked = Result<(), String>;

/// How many gates had a state that is right by the limit of [`World::gap`] alone.
static BY_GAP: AtomicUsize = AtomicUsize::new(0);

/// The first fact after `to` and up to `upto`.
fn first_in(facts: &BTreeMap<u64, (u32, f64, i64)>, to: u64, upto: u64) -> Option<u64> {
    facts
        .range(to + 1..)
        .map(|f| *f.0)
        .next()
        .filter(|p| *p <= upto)
}

impl World {
    fn new(kept: Kept, scrub: bool, attached: bool) -> World {
        static BASES: [OnceLock<Base>; 3] = [const { OnceLock::new() }; 3];
        let b = BASES[kept as usize]
            .get_or_init(|| whole_base("whole", kept, NAMES, FIRST + 7, gate))
            .fork();
        let wall = crate::env::Clock::wall(&b.clock).0;
        let facts = (FIRST..=BASE_END).map(|p| {
            let k = p - FIRST;
            let v = if k.is_multiple_of(2) {
                (k / 2) as f64
            } else {
                0.5
            };
            (p, (b.series[(k % 2) as usize], v, wall - 1))
        });
        let told = [FIRST - 1, FIRST + 7, BASE_END].map(|to| Told {
            to,
            confirmed: to,
            last: to,
            ..Told::default()
        });
        let mut w = World {
            facts: facts.collect(),
            b,
            kept,
            scrub,
            attached,
            s: None,
            segments: BTreeMap::new(),
            harmed: Vec::new(),
            ever_harmed: BTreeSet::new(),
            met: 0,
            back: false,
            healed: BTreeSet::new(),
            gap: None,
            told,
            lost_before: 0,
        };
        w.list();
        w.open();
        w
    }

    fn s(&self) -> &Run {
        self.s.as_ref().unwrap()
    }

    fn open(&mut self) {
        self.lost_before = self.b.lost().len();
        self.healed.clear();
        self.gap = self.gap_now();
        let open = || Run::try_open(&self.b, self.kept, self.scrub, self.attached);
        let s = match open() {
            // With a listed segment gone and no seed (Q-13021).
            Err(crate::OpenError::RegistryMissing { .. }) if self.kept != Kept::Unlisted => {
                self.put_back(|_| true);
                Run::try_open(&self.b, self.kept, self.scrub, self.attached)
            }
            s => s,
        };
        self.s = Some(s.unwrap());
        for t in &mut self.told {
            t.taken = false;
            t.started_by_gap = false;
            t.plain = 0;
        }
    }

    fn list(&mut self) {
        let names = self.b.fs.paths().into_iter().filter_map(|p| {
            let n = SegmentName::parse(p.file_name()?.to_str()?)?;
            n.sealed.then_some(n.file_id)
        });
        for f in names {
            if self.segments.contains_key(&f) {
                continue;
            }
            let bytes = self.b.bytes(f).unwrap();
            let s = scan(&bytes, &self.b.id(f), ScanLimit::End).unwrap();
            let Some(seal) = s.seal else { continue };
            let t = seal.trailer;
            self.segments
                .insert(f, ((t.first_sequence, t.last_sequence), bytes));
        }
    }

    /// Of the facts, those that a harmed segment held.
    fn may_be_lost(&self, p: u64) -> bool {
        let mut of = self.ever_harmed.iter().map(|f| self.segments[f].0);
        of.any(|(a, z)| (a..=z).contains(&p))
    }

    /// Whether the compacted files hold a harmed segment.
    fn served(&self, f: u64) -> bool {
        self.kept == Kept::Compacted && self.segments[&f].0.1 <= self.b.segments[2].1.1
    }

    fn take(&mut self, c: usize) {
        let (t, w) = (&mut self.told[c], &self.s.as_ref().unwrap().w);
        if t.taken {
            w.release(NAMES[c]);
        }
        w.take_consumer(NAMES[c], Start::Now, &Select::None)
            .unwrap();
        if std::mem::take(&mut t.killed) {
            let at = w.consumer_stats(NAMES[c]).unwrap().cursor.sequence;
            let handed = t.to.max(t.last).max(t.confirmed);
            assert!(at <= handed, "{at} was not handed out");
            t.confirmed = at;
        }
        t.log.push(format!("taken at {}", t.confirmed));
        (t.taken, t.to, t.last) = (true, t.confirmed, t.confirmed);
        t.open.clear();
        t.resets.clear();
        t.started_by_gap |= self.gap.is_some();
    }

    /// The facts after what `c` was told up to `p` are recorded lost.
    fn skips(&self, c: usize, upto: u64) -> Checked {
        let to = self.told[c].to;
        if to >= upto {
            return Ok(());
        }
        let lost = self.b.lost();
        let gone = |p: &u64| lost.iter().any(|(a, z)| (a..=z).contains(&p));
        let missed: Vec<_> = self.facts.range(to + 1..=upto).map(|f| *f.0).collect();
        match missed.into_iter().find(|p| !gone(p)) {
            Some(p) => Err(format!("{} passes {p}, not lost ({lost:?})", NAMES[c])),
            None => Ok(()),
        }
    }

    fn handed(&mut self, c: usize, at: u64, id: DeliveryId, k: &DeliveryKind) -> Checked {
        let name = NAMES[c];
        let mut reset = false;
        if self.told[c].open.iter().any(|d| d.2) {
            return Err(format!(
                "{name} gets {k:?} before it confirmed a reset point"
            ));
        }
        match k {
            DeliveryKind::Fact(_) => {
                if at <= self.told[c].last {
                    return Err(format!("{name} gets {at} after {}", self.told[c].last));
                }
                self.skips(c, at - 1)?;
                // A lost range is not passed without a word: `to` stands at its reset point's end. Facts of it that
                // memory holds come first, and the reset point withdraws them (Q-13991).
                let to = self.told[c].to;
                self.told[c].last = at;
                match first_in(&self.facts, to, at - 1) {
                    None => self.told[c].to = at,
                    Some(p) if self.b.lost().iter().any(|(a, z)| *a <= p && at <= *z) => {}
                    Some(p) => {
                        return Err(format!(
                            "{name} gets {at} and passes {p} with no reset point"
                        ));
                    }
                }
            }
            DeliveryKind::Transition(t) => self.told[c].gate = t.to.clone(),
            DeliveryKind::Resync(r) => reset = self.resync(c, at, r)?,
            k => return Err(format!("{k:?}")),
        }
        let t = &mut self.told[c];
        t.log.push(match k {
            DeliveryKind::Fact(_) => format!("{at}"),
            DeliveryKind::Transition(t) => format!("{:?}", t.to),
            DeliveryKind::Resync(r) => format!(
                "{:?} {:?} at {at} {:?}",
                r.cause,
                r.forget_above.map(|p| p.sequence),
                r.gates.first().map(|g| &g.state)
            ),
            _ => String::new(),
        });
        t.open.push_back((id, t.to, reset));
        Ok(())
    }

    /// Whether it is one of a reset point.
    fn resync(&mut self, c: usize, at: u64, r: &ResyncPart) -> Result<bool, String> {
        let name = NAMES[c];
        if !r.last || r.part != 1 {
            return Err(format!("a resync in parts: {r:?}"));
        }
        // It carries every gate's state now: with none listed, the gate has none.
        self.told[c].gate = r.gates.first().map(|g| g.state.clone());
        let live = *self.facts.last_key_value().unwrap().0;
        match (r.cause, r.forget_above) {
            (ResyncCause::CursorBehindLog, _) => {
                let mut harmed = self.ever_harmed.iter();
                let now = crate::env::Clock::wall(&self.b.clock).0;
                let waited = Duration::from_nanos((now - self.met) as u64) >= COPY_WAIT;
                if !waited && !harmed.any(|f| self.served(*f)) {
                    return Err(format!("{name} is behind the log at {at}"));
                }
                self.told[c].to = at.max(live);
                self.told[c].last = self.told[c].to;
                Ok(false)
            }
            (_, Some(above)) => {
                self.skips(c, at)?;
                let t = &mut self.told[c];
                if !t.resets.insert(at) || t.reset_confirmed.contains(&at) {
                    return Err(format!("{name} gets the reset point at {at} again"));
                }
                if above.sequence >= at {
                    return Err(format!("{name}: {above:?} at {at}"));
                }
                (t.to, t.last) = (t.to.max(at), t.last.max(at));
                Ok(true)
            }
            (ResyncCause::ResetPoint, None) => {
                self.told[c].plain += 1;
                let new = self.b.lost().len() - self.lost_before;
                if self.told[c].plain > new {
                    return Err(format!("{name}: a plain resync more than {new} losses"));
                }
                Ok(false)
            }
            (ResyncCause::Resume, None) => {
                let to = self.told[c].to;
                match first_in(&self.facts, to, at) {
                    Some(p) => Err(format!("{name} resumes at {at} without {p}")),
                    None => Ok(false),
                }
            }
            k => Err(format!("{k:?}")),
        }
    }

    /// Hands out all that is ready. `Ok(true)` where a kill ended it.
    fn poll(&mut self, c: usize) -> Result<bool, String> {
        for _ in 0..200 {
            match self.s().w.poll_delivery(NAMES[c], None) {
                Ok(None) => return Ok(false),
                Ok(Some(d)) => self.handed(c, d.position.sequence, d.id, &d.kind)?,
                Err(_) if self.b.fs.crashed() => return Ok(true),
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(format!("{} is handed without end", NAMES[c]))
    }

    /// Confirms the oldest `n`. Whether any was.
    fn confirm(&mut self, c: usize, n: usize) -> Result<bool, String> {
        let n = n.min(self.told[c].open.len());
        if n == 0 {
            return Ok(false);
        }
        let (id, to, _) = self.told[c].open[n - 1];
        match self.s().w.confirm(NAMES[c], id) {
            Ok(_) => {}
            Err(_) if self.b.fs.crashed() => return Ok(false),
            Err(e) => return Err(e.to_string()),
        }
        let at = self.s().w.consumer_stats(NAMES[c]).unwrap().cursor.sequence;
        if let Some(p) = first_in(&self.facts, at, to) {
            return Err(format!("{}'s cursor {at} is below {p}", NAMES[c]));
        }
        let t = &mut self.told[c];
        for (_, to, reset) in t.open.drain(..n) {
            if reset {
                t.reset_confirmed.insert(to);
            }
        }
        t.confirmed = t.confirmed.max(to);
        t.log.push(format!("confirmed {to}"));
        Ok(true)
    }

    /// Until nothing comes, everything confirmed.
    fn drain(&mut self, c: usize) -> Checked {
        for _ in 0..200 {
            if self.poll(c)? || !self.confirm(c, usize::MAX)? {
                return Ok(());
            }
        }
        Err(format!("{} is handed without end", NAMES[c]))
    }

    fn step(&self, by: Duration) {
        self.b.clock.advance(by);
        std::thread::sleep(Duration::from_millis(1));
    }

    fn emit(&mut self, v: u8, seal: bool) {
        // At an instant of its own: no duplicate.
        self.step(Duration::from_millis(1));
        let at = if seal {
            self.s().seal_value(f64::from(v))
        } else {
            self.s().emit_value(f64::from(v))
        };
        let wall = crate::env::Clock::wall(&self.b.clock).0;
        self.facts
            .insert(at, (self.b.series[0], f64::from(v), wall - 1));
        self.list();
    }

    fn harm(&mut self, at: usize, zero: bool) {
        self.list();
        let f = *self.segments.keys().nth(at).unwrap();
        if self.harmed.contains(&f) || self.ever_harmed.len() >= 2 {
            return;
        }
        if zero {
            self.b.zero(f);
        } else {
            self.b.remove(f);
        }
        self.harmed.push(f);
        if self.ever_harmed.is_empty() {
            self.met = crate::env::Clock::wall(&self.b.clock).0;
        }
        self.ever_harmed.insert(f);
        self.gap = self.gap.or(self.gap_now());
    }

    /// A gone segment and a damaged one just above it.
    fn gap_now(&self) -> Option<(u64, u64)> {
        let gone = |f: &&u64| self.b.bytes(**f).is_none();
        let (gone, damaged): (Vec<_>, Vec<_>) = self.harmed.iter().partition(gone);
        let (below, above) = (
            self.segments[gone.first()?].0,
            self.segments[damaged.first()?].0,
        );
        (below.1 + 1 == above.0).then_some((below.0, above.1))
    }

    fn put_back(&mut self, which: impl Fn(u64) -> bool) {
        let (back, still) = self.harmed.iter().partition(|f| which(**f));
        self.harmed = still;
        let back: Vec<u64> = back;
        for f in back {
            let bytes = &self.segments[&f].1;
            if self.b.bytes(f).is_some() {
                self.b.fs.poke(&self.b.path(f), 0, bytes);
                self.healed.insert(f);
            } else {
                self.b.put(f, bytes);
            }
            self.back = true;
        }
    }

    fn stop(&mut self, stop: Stop) -> Checked {
        if let Stop::Kill(n) | Stop::Power(n) = stop {
            self.b.fs.crash_after(n);
            for _ in 0..30 {
                for c in 0..3 {
                    if self.told[c].taken {
                        self.drain(c)?;
                    }
                }
                self.s().look();
                self.step(Duration::from_millis(500));
            }
            self.b.fs.crash_after(0);
        }
        let s = self.s.take().unwrap();
        match stop {
            Stop::Clean => s.shut(),
            Stop::Kill(_) | Stop::Power(_) => {
                let _ = s.w.shutdown();
                drop(s);
                if matches!(stop, Stop::Power(_)) {
                    self.b.fs.power_loss();
                    self.b.env.reboot();
                }
                self.b.fs.restart();
                for t in &mut self.told {
                    t.reset_confirmed.clear();
                    t.killed = true;
                }
            }
        }
        // The lowest has the definitions: a start without it knows no series (spec §7 Segments, Series directory).
        let lowest = *self.segments.keys().next().unwrap();
        self.put_back(|f| f == lowest);
        self.open();
        Ok(())
    }

    fn apply(&mut self, op: &Op) -> Checked {
        match *op {
            Op::Take(c) => self.take(c),
            Op::Drain(c, n) => {
                if self.told[c].taken {
                    self.poll(c)?;
                    self.confirm(c, n)?;
                }
            }
            Op::Emit(v) => self.emit(v, false),
            Op::Seal(v) => self.emit(v, true),
            Op::Harm(i, zero) => {
                self.list();
                self.harm(i % self.segments.len(), zero);
            }
            Op::Beside(up) => {
                self.list();
                let last = self.segments.len() - 1;
                let at = self
                    .harmed
                    .last()
                    .and_then(|f| self.segments.keys().position(|k| k == f));
                let at = match at {
                    None => last,
                    Some(at) if up => (at + 1).min(last),
                    Some(at) => at.saturating_sub(1),
                };
                self.harm(at, false);
            }
            Op::Look => self.s().look(),
            Op::Pass(secs) => {
                for _ in 0..20 {
                    self.step(Duration::from_millis(u64::from(secs) * 50));
                }
            }
            Op::Back => self.put_back(|_| true),
            Op::Stop(s) => self.stop(s)?,
        }
        Ok(())
    }

    /// Nothing is owed any more: each hole is recorded, served, or was waited for.
    fn settled(&self) -> bool {
        let lost = self.b.lost();
        self.harmed.iter().all(|f| {
            let range = vec![self.segments[f].0];
            self.attached || self.served(*f) || minus(range, &lost).is_empty()
        })
    }

    /// Everyone takes, confirms and gets the last fact.
    fn settle(&mut self) -> Checked {
        for c in 0..3 {
            if !self.told[c].taken {
                self.take(c);
            }
        }
        self.emit(1, false);
        let live = *self.facts.last_key_value().unwrap().0;
        let by = if self.attached {
            COPY_WAIT / 200
        } else {
            Duration::from_millis(500)
        };
        for i in 0..4_000 {
            for c in 0..3 {
                self.drain(c)?;
            }
            if self.settled() && self.told.iter().all(|t| t.to >= live) {
                return Ok(());
            }
            if i % 4 == 0 {
                self.s().look();
            }
            self.step(by);
        }
        Err(format!("not settled: {:?}", self.b.lost()))
    }

    /// The gate over the facts that `kept` keeps.
    fn judged(&self, kept: impl Fn(u64) -> bool) -> GateState {
        let at = |p| mt::Position::new(0, p);
        let series = self.b.series[0];
        let start = self.facts[&FIRST].2;
        let define = mg::Entry::Define {
            position: at(1),
            commit_time: start,
            series: mt::SeriesId(series),
            names: vec!["a/b/0".into()],
            params: kvik_model::summary::Params::new(mt::Kind::Gauge, None),
        };
        let watch = mg::Entry::Watch {
            position: at(3),
            commit_time: start,
            id: mg::ConditionId(1),
            gate: model_gate(series),
        };
        let facts = self.facts.iter().filter(|(p, _)| kept(**p));
        let facts = facts.map(|(&p, &(s, v, t))| mg::Entry::Fact {
            commit_time: t,
            fact: mt::Fact {
                series: mt::SeriesId(s),
                t,
                position: at(p),
                received_at: t,
                value: mt::Value::Num(v),
                quality: mt::Quality::Good,
                supplied_quality: mt::Quality::Good,
                changed_at: None,
                flags: mt::Flags::default(),
            },
        });
        let history: Vec<_> = [define, watch].into_iter().chain(facts).collect();
        let now = crate::env::Clock::wall(&self.b.clock).0;
        let j = mg::judge(&history, now).unwrap();
        state_out(&j.states.into_values().next().unwrap().0, None)
    }

    /// A lost segment is gone above one that no longer reads: where it began cannot be told, so a log reader that took
    /// facts from it stays incomplete until the store is opened again (Q-13453).
    fn untold(&self) -> bool {
        self.harmed.iter().any(|f| {
            let below = self.segments.range(..f).next_back().map(|b| *b.0);
            let damaged = |b: &u64| self.harmed.contains(b) && self.b.bytes(*b).is_some();
            self.b.bytes(*f).is_none() && !self.served(*f) && below.is_some_and(|b| damaged(&b))
        })
    }

    /// Nothing more comes, and the gates stand as the model has them, whichever of the lost ranges they had judged
    /// (Q-13658): after a restart, none.
    fn ends(&mut self, restarted: bool) -> Checked {
        for _ in 0..40 {
            self.step(Duration::from_secs(30));
            for c in 0..3 {
                self.drain(c)?;
            }
        }
        if self.told.iter().any(|t| !t.open.is_empty()) {
            return Err("a delivery after the end".into());
        }
        // A hole that waits for its copy leaves the window unread (Q-13017).
        if self
            .harmed
            .iter()
            .any(|f| self.attached && !self.served(*f))
        {
            return Ok(());
        }
        let mut lost = self.b.lost();
        // Damage found counts as lost for as long as the store runs, though the file is whole again and nothing is
        // recorded (Q-7790), and damage met but not found keeps a lookup incomplete (Q-1101).
        lost.extend(self.healed.iter().map(|f| self.segments[f].0));
        let gone = |p: u64, n: u32| {
            let mut of = lost.iter().zip(0..);
            of.any(|((a, z), i)| n & (1 << i) != 0 && (*a..=*z).contains(&p))
        };
        let all = (1u32 << lost.len()) - 1;
        let from = if restarted && !self.back { all } else { 0 };
        let may: Vec<_> = (from..=all).map(|n| self.judged(|p| !gone(p, n))).collect();
        let gap = self.gap.filter(|_| self.harmed.is_empty());
        let by_gap = gap.map(|(a, z)| self.judged(|p| !(a..=z).contains(&p)));
        for (n, t) in NAMES.iter().zip(&self.told) {
            if t.gate.is_none() && (!self.healed.is_empty() || !restarted && self.untold()) {
                continue;
            }
            if t.gate.as_ref().is_some_and(|g| may.contains(g)) {
                continue;
            }
            if t.started_by_gap && t.gate.is_some() && t.gate == by_gap {
                BY_GAP.fetch_add(1, Relaxed);
            } else {
                return Err(format!("{n}'s gate is {:?}, not {may:?}", t.gate));
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Checked {
        self.settle()?;
        self.ends(false)?;
        self.stop(Stop::Clean)?;
        self.settle()?;
        self.ends(true)?;
        for (a, z) in self.b.lost() {
            let mut of = self.facts.range(a..=z).map(|f| *f.0);
            if let Some(p) = of.find(|p| !self.may_be_lost(*p)) {
                return Err(format!("{p} is recorded lost and was not harmed"));
            }
        }
        Ok(())
    }

    fn run(&mut self, ops: &[Op]) -> Checked {
        for op in ops {
            for t in &mut self.told {
                t.log.push(format!("{op:?}"));
            }
            self.apply(op)?;
        }
        self.finish()?;
        self.s.take().unwrap().shut();
        Ok(())
    }
}

fn check(kept: Kept, scrub: bool, attached: bool, ops: &[Op]) -> Checked {
    let mut w = World::new(kept, scrub, attached);
    w.run(ops).map_err(|e| {
        let logs = w.told.iter().map(|t| t.log.join(", "));
        let logs: Vec<_> = logs.collect();
        let holes: Vec<_> = w.ever_harmed.iter().map(|f| w.segments[f].0).collect();
        format!(
            "{e}\nholes {holes:?}, recorded {:?}\n{}",
            w.b.lost(),
            logs.join("\n")
        )
    })
}

/// Q-13993: the record of two neighbours gone as one reaches past the last position taken.
#[test]
fn a_loss_recorded_across_the_head_is_told_before_the_resume_ends() {
    for kept in [Kept::Unlisted, Kept::Listed, Kept::Compacted] {
        let ops = [Op::Seal(0), Op::Harm(6, false), Op::Beside(true)];
        check(kept, false, false, &ops).unwrap();
    }
}

/// Q-13991: the deliverer holds the facts of the segment above the damaged one.
#[test]
fn facts_held_of_a_lost_range_come_before_the_reset_point_that_withdraws_them() {
    let ops = [
        Op::Harm(3, true),
        Op::Emit(3),
        Op::Seal(5),
        Op::Beside(true),
    ];
    check(Kept::Unlisted, false, false, &ops).unwrap();
}

/// Q-13917: the gate's transitions come before the resync that passes over the facts.
#[test]
fn a_transition_confirmed_before_a_resync_does_not_pass_the_facts_that_resync_passes() {
    for n in 1..4 {
        let ops = [
            Op::Take(0),
            Op::Harm(0, false),
            Op::Drain(0, n),
            Op::Take(0),
            Op::Back,
            Op::Take(0),
            Op::Drain(0, 16),
        ];
        check(Kept::Compacted, false, false, &ops).unwrap();
    }
}

/// Q-13249: the batch after the harm has the last ones read checked, and none from the gone segment on reads.
#[test]
fn a_resume_does_not_pass_a_gone_segment_once_the_last_one_read_is_damaged() {
    for kept in [Kept::Unlisted, Kept::Listed, Kept::Compacted] {
        let ops = [
            Op::Seal(0),
            Op::Emit(0),
            Op::Seal(0),
            Op::Harm(7, false),
            Op::Take(1),
            // Its resume ends at the last position now, not at the start's.
            Op::Take(1),
            Op::Harm(9, true),
        ];
        check(kept, false, false, &ops).unwrap();
    }
}

/// Q-13249: as above, the store stopped once the consumer confirmed all it was handed.
#[test]
fn a_restart_after_damage_below_a_resume_leaves_no_fact_untold() {
    for kept in [Kept::Unlisted, Kept::Listed, Kept::Compacted] {
        let ops = [
            Op::Seal(0),
            Op::Emit(0),
            Op::Seal(0),
            Op::Harm(7, false),
            Op::Take(1),
            Op::Take(1),
            Op::Harm(9, true),
            Op::Emit(1),
            Op::Drain(1, usize::MAX),
            Op::Drain(1, usize::MAX),
            Op::Stop(Stop::Clean),
            Op::Take(1),
        ];
        check(kept, false, false, &ops).unwrap();
    }
}

/// Q-13249: the batch after the record has the damaged segment, the last one read, checked.
#[test]
fn a_loss_recorded_of_the_last_segment_read_is_told_to_a_consumer_behind_it_after_the_next_batch() {
    // Unlisted, nothing examines it before the next batch.
    for kept in [Kept::Listed, Kept::Compacted] {
        let mut w = World::new(kept, true, false);
        w.take(1);
        w.emit(3, true);
        w.poll(1).unwrap();
        w.harm(7, true);
        for _ in 0..4_000 {
            if !w.b.lost().is_empty() {
                break;
            }
            w.s().look();
            w.step(Duration::from_millis(500));
        }
        assert_eq!(w.b.lost(), [(BASE_END + 1, BASE_END + 1)]);
        w.run(&[Op::Seal(8), Op::Take(0)]).unwrap();
    }
}

/// Q-13249: with the last segment read damaged and one below it gone, for a consumer that has everything.
#[test]
fn a_live_consumer_and_its_gate_take_no_fact_again_once_the_last_one_read_is_damaged() {
    for kept in [Kept::Unlisted, Kept::Listed, Kept::Compacted] {
        let ops = [
            Op::Take(1),
            Op::Seal(0),
            Op::Emit(0),
            Op::Seal(0),
            Op::Drain(1, usize::MAX),
            Op::Harm(7, false),
            Op::Harm(9, true),
        ];
        check(kept, false, false, &ops).unwrap();
    }
}

/// Q-13453: with nothing that serves the damaged segment the gate has no state until the next start, and the resync
/// that ends the catch-up says so, after the transitions judged before the loss.
#[test]
fn a_gate_left_without_a_state_by_a_loss_is_told_so_and_has_one_after_the_next_start() {
    let ops = [
        Op::Take(0),
        Op::Harm(0, true),
        Op::Seal(7),
        Op::Beside(true),
    ];
    check(Kept::Unlisted, false, false, &ops).unwrap();
}

/// The limit in Q-7517: each gate is right again after the next start.
#[test]
fn a_gate_started_over_a_gap_below_a_damaged_segment_is_right_after_the_next_start() {
    let ops = [
        Op::Harm(6, true),
        Op::Beside(false),
        Op::Take(0),
        Op::Back,
        Op::Take(2),
    ];
    let mut w = World::new(Kept::Unlisted, false, false);
    w.run(&ops).unwrap();
    let whole = Some(w.judged(|_| true));
    assert_eq!(
        w.told.map(|t| t.gate),
        [whole.clone(), whole.clone(), whole]
    );
}

/// Q-13994: a segment gone above a damaged one, both below or just above what the compacted files hold.
#[test]
fn a_loss_above_a_damaged_segment_that_is_served_leaves_the_gates_whole() {
    for at in [1, 2] {
        let ops = [Op::Harm(at, true), Op::Beside(true)];
        check(Kept::Compacted, false, false, &ops).unwrap();
    }
}

#[test]
fn holes_found_while_the_store_runs_leave_each_consumer_whole_and_its_gates_as_the_model_has_them()
{
    let kept = prop_oneof![
        Just(Kept::Unlisted),
        Just(Kept::Listed),
        Just(Kept::Compacted)
    ];
    // Each case is a store, its waits and its restarts, about a second.
    let case = (kept, any::<bool>(), prop::bool::weighted(0.3), ops());
    let run = |(kept, scrub, attached, ops): (_, _, _, Vec<Op>)| {
        check(kept, scrub, attached, &ops).map_err(TestCaseError::fail)
    };
    capped(1_024).run(&case, run).unwrap();
    eprintln!("{} gates by the limit in Q-7517", BY_GAP.load(Relaxed));
}
