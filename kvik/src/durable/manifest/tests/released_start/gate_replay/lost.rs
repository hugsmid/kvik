//! What a start over losses recorded at random points gives a consumer with gates, against [`kvik_model::gate::judge`]
//! over what is left (`spec.md` §6 Gates, Resume; §4 Resync; `format.md` A.15 `lost`; Q-13653 to Q-13655, Q-13660).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::AtomicU64;

use kvik_log::content::Item;
use kvik_log::cursor::CURSORS_DIR;
use kvik_log::manifest::LostRange;
use kvik_log::reader::ReadEvent;
use kvik_log::writer::Position as LogPos;
use kvik_model::gate as mg;
use kvik_model::types as mt;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::model::{From, Log, cursor_file, from, judged, model_pos};
use super::*;
use crate::backend::gates::{id_out, state_out, transition_out};
use crate::consume::{Delivery, DeliveryId, Funnel, ResyncCause};
use crate::durable::index::log_pos;
use crate::durable::saved::describes;
use crate::durable::seed::tests::world::write_directory;
use crate::env::FixedBootId;
use crate::gate::{GateId, GateInstanceState, TransitionId};
use crate::read::Aggregate;

mod book;
mod histories;
mod tail;

use book::{Book, Bound, Seen, before, bounds};

/// Longer than most legs: a start records only damage above the last sealed segment (Q-13658).
const SEAL_AFTER: Duration = Duration::from_secs(600);
const KINDS: usize = 5;

fn gate(k: usize, gauges: [SeriesId; 2]) -> Gate {
    let secs = Duration::from_secs;
    let [a, b] = gauges.map(Input::value);
    match k {
        0 => Gate::levels(
            a,
            [
                Level::above(50.0).clear(40.0),
                Level::above(80.0).clear(75.0),
            ],
        ),
        1 => Gate::levels(b, [Level::above(50.0).hold_up(secs(15)).hold_down(secs(7))]),
        2 => Gate::change(a).deadband(10.0).stale_after(secs(20)),
        3 => {
            let w = Input::window(gauges[0], secs(40), Aggregate::Max).min_coverage(0);
            Gate::levels(w, [Level::above(50.0)])
        }
        _ => Gate::levels(
            b,
            [
                Level::above(30.0).clear(25.0).hold_up(secs(5)),
                Level::above(70.0),
            ],
        )
        .stale_after(secs(45)),
    }
}

#[derive(Clone, Debug)]
enum Op {
    /// A value of a gauge after `dt` seconds, with one of the other gauge in its batch.
    Emit {
        gauge: usize,
        dt: u64,
        v: f64,
        with: Option<f64>,
    },
    Note(u64),
    Label(u64),
    Tick(u64),
    Watch(usize),
    /// Not the last gate in force (Q-13412).
    Unwatch(usize),
    /// Everything ready is taken and this many of the oldest unconfirmed deliveries are confirmed.
    Take(usize),
    Seal,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stopped {
    Clean,
    Kill,
    /// Between a write of the cursor file and its sync: the next start reads it, and a power loss may take it.
    KillUnsynced,
    /// Another boot, with everything written kept.
    Reboot,
    Power,
}

impl Stopped {
    fn new_boot(self) -> bool {
        matches!(self, Stopped::Reboot | Stopped::Power)
    }
}

#[derive(Clone, Debug)]
struct Leg {
    ops: Vec<Op>,
    confirm: usize,
    stop: Stopped,
    /// Seconds the store is down.
    down: u64,
    /// A series directory as of this many batches before the last, written before the damage.
    directory: Option<usize>,
    /// Which batches with a fact are damaged, of those a start records.
    damage: Vec<u64>,
}

fn leg() -> impl Strategy<Value = Leg> {
    let value = || prop_oneof![Just(0.0), Just(100.0), 0f64..100.0];
    let confirm = || prop_oneof![1 => Just(0usize), 2 => 1usize..6, 3 => Just(usize::MAX)];
    let op = prop_oneof![
        24 => (0usize..2, 0u64..12, value(), prop::option::of(value()))
            .prop_map(|(gauge, dt, v, with)| Op::Emit { gauge, dt, v, with }),
        6 => (0u64..12).prop_map(Op::Note),
        3 => (0u64..12).prop_map(Op::Label),
        9 => (1u64..40).prop_map(Op::Tick),
        6 => (0..KINDS).prop_map(Op::Watch),
        3 => (0..KINDS).prop_map(Op::Unwatch),
        12 => confirm().prop_map(Op::Take),
        1 => Just(Op::Seal),
    ];
    let stop = prop_oneof![
        Just(Stopped::Clean),
        Just(Stopped::Kill),
        Just(Stopped::KillUnsynced),
        Just(Stopped::Reboot),
        Just(Stopped::Power)
    ];
    (
        prop::collection::vec(op, 2..12),
        confirm(),
        stop,
        prop_oneof![Just(0u64), 1u64..60],
        prop::option::of(0usize..8),
        prop::collection::vec(any::<u64>(), 0..3),
    )
        .prop_map(|(ops, confirm, stop, down, directory, damage)| Leg {
            ops,
            confirm,
            stop,
            down,
            directory,
            damage,
        })
}

/// What a history's starts met.
#[derive(Clone, Copy, Debug, Default)]
struct Reach {
    starts: u32,
    seeded: u32,
    /// With a loss recorded by the start that the checkpoint is above, or that it is below.
    below: u32,
    above: u32,
    both: u32,
    /// The checkpoint is above a loss an earlier start recorded and told of.
    told: u32,
    /// The reset point owed for a loss below the checkpoint was not confirmed by the stop.
    unconfirmed: u32,
    /// Of those, the power loss at the stop took the checkpoint the start had read.
    taken: u32,
    /// Replays that gave transitions over a recorded loss.
    replayed: u32,
    /// Starts below a loss with each kind of gate in force.
    kinds: [u32; KINDS],
}

impl std::ops::AddAssign for Reach {
    fn add_assign(&mut self, r: Reach) {
        self.starts += r.starts;
        self.seeded += r.seeded;
        self.below += r.below;
        self.above += r.above;
        self.both += r.both;
        self.told += r.told;
        self.unconfirmed += r.unconfirmed;
        self.taken += r.taken;
        self.replayed += r.replayed;
        for (a, b) in self.kinds.iter_mut().zip(r.kinds) {
            *a += b;
        }
    }
}

/// A delivery handed out and not confirmed.
struct Out {
    id: DeliveryId,
    resync: Option<Told>,
}

#[derive(Clone, Copy)]
struct Told {
    forget: Option<LogPos>,
    ends: bool,
}

struct Run {
    b: Bench,
    c: Consumer,
    unconfirmed: VecDeque<Out>,
    book: Book,
}

impl Run {
    fn new() -> Run {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let b = Bench::sealing_after(&format!("gate-replay-lost/{n}"), SEAL_AFTER);
        let kind = Kind::Gauge {
            value: ValueType::F64,
        };
        let second =
            b.w.define(&SeriesSpec::new("a/c/level", kind, "%"))
                .unwrap();
        let c = b.consumer();
        let book = Book {
            gauges: [b.gauge, second],
            log: Log::default(),
            places: Vec::new(),
            lost: Vec::new(),
            resets: BTreeMap::new(),
            met: BTreeMap::new(),
            passed_by: BTreeSet::new(),
            stalled: None,
            taken: None,
            from: From {
                start: mg::Frontier {
                    at: mt::Position::ORIGIN,
                    now: b.r.clock.wall().0,
                },
                cursor: None,
                checkpoint: false,
            },
            start: LogPos::default(),
            got: Vec::new(),
            seen: Vec::new(),
            handed: BTreeSet::new(),
            paused: None,
            owed: None,
            untold: VecDeque::new(),
            settled: None,
            reach: Reach::default(),
        };
        Run {
            b,
            c,
            unconfirmed: VecDeque::new(),
            book,
        }
    }

    fn head(&self) -> LogPos {
        log_pos(self.b.w.stats().log.durable)
    }

    /// The instant gate timers have fired by.
    fn now(&self) -> i64 {
        match self.book.stalled {
            Some((p, commit)) if p == self.head() => commit,
            _ => self.b.r.clock.wall().0,
        }
    }

    fn advance(&self, secs: u64) {
        self.b.r.clock.advance(Duration::from_secs(secs));
    }

    fn emit(&self, gauge: usize, v: f64, with: Option<f64>) {
        let now = self.b.r.clock.wall();
        let read = |g: usize, v| Reading::new(self.book.gauges[g], now, Value::F64(v));
        let mut batch = vec![read(gauge, v)];
        batch.extend(with.map(|v| read(1 - gauge, v)));
        wait(self.b.w.emit(&batch, Intent::Normal, true).unwrap());
    }

    fn watch(&self, k: usize) {
        block_on(self.c.watch(&format!("g{k}"), gate(k, self.book.gauges))).unwrap();
    }

    fn op(&mut self, op: &Op) -> Result<(), TestCaseError> {
        match *op {
            Op::Emit { gauge, dt, v, with } => {
                self.advance(dt);
                self.emit(gauge, v, with);
            }
            Op::Note(dt) => self.b.note_after(dt),
            Op::Label(dt) => self.b.label_after(dt),
            Op::Tick(dt) => {
                self.advance(dt);
                // Writes the cursor files due, too.
                self.b.s.tick().unwrap();
            }
            Op::Watch(k) => self.watch(k),
            Op::Unwatch(k) => {
                let name = format!("g{k}");
                let gates = self.c.gates().unwrap();
                if gates.len() > 1 && gates.iter().any(|(_, n, _)| *n == name) {
                    block_on(self.c.unwatch(&name)).unwrap();
                }
            }
            Op::Take(confirm) => self.take(confirm)?,
            Op::Seal => {
                let sealed = |b: &Bench| b.w.log().as_ref().unwrap().stats().sealed_segments;
                let before = sealed(&self.b);
                self.b.note_after(SEAL_AFTER.as_secs() + 1);
                until("a segment sealed", || {
                    self.b.r.clock.advance(Duration::from_millis(100));
                    sealed(&self.b) > before
                });
            }
        }
        Ok(())
    }

    /// Takes everything ready and confirms the `confirm` oldest unconfirmed, taking again after each resync.
    fn take(&mut self, confirm: usize) -> Result<(), TestCaseError> {
        self.ready()?;
        for _ in 0..confirm {
            let Some(o) = self.unconfirmed.pop_front() else {
                break;
            };
            block_on(self.c.confirm(o.id)).unwrap();
            let Some(told) = o.resync else { continue };
            self.book.paused = None;
            if let Some(fa) = told.forget {
                self.book.owed = None;
                self.book.handed.retain(|id| log_pos(id.at) <= fa);
            }
            if told.ends && self.book.stalled.is_none() {
                self.book.settled = Some(self.book.lost.len());
            }
            self.ready()?;
        }
        Ok(())
    }

    fn ready(&mut self) -> Result<(), TestCaseError> {
        self.b.w.run_timers();
        while let Some(d) = self.c.try_next().unwrap() {
            let resync = self.handed(&d)?;
            self.unconfirmed.push_back(Out { id: d.id, resync });
            if let DeliveryKind::Transition(t) = d.kind {
                self.book.got.push((t, d.flags.replayed));
            }
        }
        Ok(())
    }

    /// The last [`Run::take`] of a run killed between the cursor file's next write and its sync. Nothing is taken after.
    fn take_unsynced(&mut self, confirm: usize) -> Result<(), TestCaseError> {
        self.ready()?;
        let r = &self.b.r;
        r.fs.crash_after_in(&[r.dir.join(CURSORS_DIR)], 1);
        for o in self.unconfirmed.drain(..).take(confirm) {
            let refused = block_on(self.c.confirm(o.id)).is_err();
            if let Some(told) = o.resync {
                if let Some(fa) = told.forget {
                    self.book.owed = None;
                    self.book.handed.retain(|id| log_pos(id.at) <= fa);
                }
                break;
            }
            if refused {
                break;
            }
        }
        Ok(())
    }

    /// Checks a delivery's place among the reset points.
    fn handed(&mut self, d: &Delivery) -> Result<Option<Told>, TestCaseError> {
        let head = self.head();
        let now = self.now();
        let at = log_pos(d.position);
        let untold = &mut self.book.untold;
        let p = match &d.kind {
            DeliveryKind::Resync(p) => p,
            DeliveryKind::Fact(_) => {
                prop_assert!(
                    self.book.owed.is_none() && untold.iter().all(|(p, _)| *p > at),
                    "a fact at {at:?} before {untold:?}"
                );
                return Ok(None);
            }
            _ => {
                prop_assert!(self.book.owed.is_none(), "{d:?}");
                return Ok(None);
            }
        };
        let told: Vec<_> = untold
            .iter()
            .take_while(|(p, _)| *p <= at)
            .copied()
            .collect();
        untold.drain(..told.len());
        let forget = p.forget_above.map(log_pos);
        let want = told.iter().map(|(_, fa)| *fa).min();
        // A loss at the end of the log is told of only by a catch-up that comes to a later batch (Q-13661).
        let late = self
            .book
            .passed_by
            .iter()
            .filter(|p| **p <= at && **p > self.book.start);
        let with_late = late.map(|p| self.book.resets[p]).chain(want).min();
        prop_assert!(forget == want || forget == with_late, "{want:?}: {d:?}");
        let ends = p.cause == ResyncCause::Resume;
        prop_assert!(ends || p.cause == ResyncCause::ResetPoint, "{d:?}");
        prop_assert!(!ends || untold.is_empty(), "{d:?}: {untold:?}");
        self.book.seen.push(Seen {
            head,
            now,
            gates: p.gates.clone(),
        });
        let at = model_pos(at);
        self.book.paused = Some(if ends {
            Bound::Through(mg::Frontier { at, now })
        } else {
            Bound::Below(at)
        });
        Ok(Some(Told { forget, ends }))
    }

    /// Stops the store and checks the run.
    fn stop(self, how: Stopped) -> Result<(Down, Book), TestCaseError> {
        let until = self.now();
        if how == Stopped::KillUnsynced {
            // A write is due a second after the one before.
            self.advance(2);
            let _ = self.b.s.tick();
        }
        let Run { b, c, mut book, .. } = self;
        if how != Stopped::Clean {
            b.r.fs.crash_after(0);
        }
        drop(c);
        let mut down = b.stop(match how {
            Stopped::Clean => Stop::Clean,
            _ => Stop::Kill(None),
        });
        // Before the power is lost: a reader in another boot stops at the mark.
        book.read(&down.r);
        book.check(until)?;
        let checkpoint = |r: &Rig| cursor_file(r).checkpoint.map(|c| (c.through, c.lost));
        if let Some(owed) = book.owed {
            prop_assert_eq!(checkpoint(&down.r), Some(owed), "before the confirm");
            book.reach.unconfirmed += 1;
        }
        if how == Stopped::Power {
            down.r.fs.power_loss();
            // It may take a record the start read that a killed run had not synced, and leave an earlier one (Q-13916).
            if let Some(owed) = book.owed {
                let left = checkpoint(&down.r);
                prop_assert!(left.is_none_or(|c| c.0 <= owed.0), "{left:?}, {owed:?}");
                book.reach.taken += u32::from(left != Some(owed));
            }
        }
        if how.new_boot() {
            let boot = 2 + book.reach.starts as u8;
            down.r.config.env.boot = Arc::new(FixedBootId::new(Some([boot; 16])));
        }
        Ok((down, book))
    }

    fn restart(self, leg: &Leg) -> Result<Run, TestCaseError> {
        let (down, mut book) = self.stop(leg.stop)?;
        if let Some(back) = leg.directory {
            let k = book.log.batches.len().saturating_sub(1 + back);
            write_directory(&down.r.config.env, &down.r.dir, k);
        }
        book.damage(&down.r, &leg.damage);
        down.r.clock.advance(Duration::from_secs(leg.down));
        let was: HashSet<LostRange> = book.lost.iter().cloned().collect();
        let b = down.start(false);
        book.read(&b.r);
        let settled = book.settled.take();
        let file = cursor_file(&b.r);
        let cursor = file.state.position;
        // Not the durable position, which a loss at the end of the log leaves above the last batch.
        let head = *book.log.batches.last().unwrap();
        book.start = head;
        let durable = log_pos(b.w.stats().log.durable);
        let commit = book.log.items[&head].0;
        book.stalled = (durable > head).then_some((durable, commit));
        let now = book
            .stalled
            .map_or(b.r.clock.wall().0, |(_, commit)| commit);
        let checkpoint = file.checkpoint.as_ref().map(|c| (c.through, c.lost));
        let stale = checkpoint.is_some_and(|(k, n)| book.lost_at(k).count() != n as usize);
        book.owed = None;
        book.untold.clear();
        let after = book.resets.range(cursor..).filter(|(p, _)| **p > cursor);
        let after: Vec<_> = after
            .map(|(p, fa)| (*p, *fa))
            .filter(|(p, _)| *p <= head)
            .collect();
        if stale {
            let (k, n) = checkpoint.unwrap();
            let passed = book
                .lost_at(k)
                .filter(|l| l.1 <= cursor)
                .map(|l| before(l.0));
            if let Some(fa) = passed.min() {
                book.untold.push_back((cursor.min(head), fa));
                book.owed = Some((k, n));
            }
            book.taken = Some((head, now));
            book.from = From {
                start: mg::Frontier {
                    at: model_pos(head),
                    now,
                },
                cursor: None,
                checkpoint: true,
            };
        } else {
            book.from = from(&file, &book.log);
        }
        if let Some((_, by)) = &mut book.stalled {
            *by = (*by).max(book.from.start.now);
            // The timers that fired since that instant fire again, not flagged as replayed (Q-13662).
            book.handed.retain(|id| id.due.is_none_or(|d| d.0 <= *by));
        }
        book.untold.extend(after);
        let mg::Frontier { at, now } = book.from.start;
        let replayed_from = at;
        let met = book.resets.keys().filter(|p| model_pos(**p) > at);
        book.met.extend(met.map(|p| (*p, now)));
        book.passed_by
            .retain(|p| *p > head || model_pos(*p) <= replayed_from);
        let end = book.resets.range(head..).map(|(p, _)| *p);
        book.passed_by.extend(end.filter(|p| *p > head));
        if settled == Some(book.lost.len()) && !leg.stop.new_boot() {
            prop_assert!(
                !stale && book.untold.is_empty(),
                "told again: {:?}",
                book.untold
            );
        }
        book.paused = None;
        let fresh: Vec<_> = book
            .lost
            .iter()
            .filter(|l| !was.contains(l))
            .map(bounds)
            .collect();
        let k = checkpoint.map(|c| c.0);
        let below = fresh.iter().any(|l| Some(l.0) <= k);
        let above = fresh.iter().any(|l| Some(l.0) > k);
        book.reach.starts += 1;
        book.reach.seeded += u32::from(b.w.stats().ingest.start_seeded);
        book.reach.below += u32::from(below);
        book.reach.above += u32::from(above);
        book.reach.both += u32::from(below && above);
        book.reach.told += u32::from(!stale && checkpoint.is_some_and(|c| c.1 > 0));
        if below {
            for k in book.kinds() {
                book.reach.kinds[k] += 1;
            }
        }
        let mut run = Run {
            c: b.consumer(),
            b,
            unconfirmed: VecDeque::new(),
            book,
        };
        run.ready()?;
        let replayed = run
            .book
            .got
            .iter()
            .filter(|(_, replayed)| *replayed)
            .count();
        prop_assert!(!stale || replayed == 0, "{:?}", run.book.got);
        run.book.reach.replayed += u32::from(replayed > 0 && !run.book.lost.is_empty());
        let d = run.b.s.stats().delivery;
        prop_assert_eq!(d.transitions_not_replayed, 0);
        prop_assert_eq!((d.refresh_errors, d.checkpoint_mismatch), (0, 0));
        let start = run.book.from.start.at;
        let reset = run
            .book
            .resets
            .keys()
            .any(|p| model_pos(*p) > start && *p <= head);
        if stale || !reset {
            prop_assert_eq!(d.gates_reseeded, u64::from(stale));
        }
        Ok(run)
    }
}

impl Book {
    /// Turns over a byte of each batch picked among those that hold a fact in the segment not yet sealed.
    fn damage(&self, r: &Rig, picks: &[u64]) {
        let with_fact = self.places.iter().filter(|b| {
            let mut items = self.log.items.range(b.first..=b.last);
            items.any(|(_, (_, i))| matches!(i, Item::Fact(_)))
        });
        let open: Vec<_> = with_fact
            .filter_map(|b| Some((open_segment(r, b.file_id)?, b.offset)))
            .collect();
        if open.is_empty() {
            return;
        }
        // As `prop::sample::Index` picks.
        let index = |k: &u64| ((u128::from(*k) * open.len() as u128) >> 64) as usize;
        let picked: BTreeSet<usize> = picks.iter().map(index).collect();
        for i in picked {
            let (path, offset) = &open[i];
            turn_over(r, path, *offset);
        }
    }
}

/// The path of the segment `id` while it is not sealed.
fn open_segment(r: &Rig, id: u64) -> Option<PathBuf> {
    r.fs.paths().into_iter().find(|p| {
        let n = p.file_name().map(|n| n.to_string_lossy());
        let n = n.and_then(|n| SegmentName::parse(&n));
        n.is_some_and(|n| n.file_id == id && !n.sealed)
    })
}

/// Turns over a byte of the batch at `offset`.
fn turn_over(r: &Rig, path: &Path, offset: u64) {
    let at = offset as usize + 40;
    let b = r.fs.read(path).unwrap();
    r.fs.poke(path, at, &[!b[at]]);
}

/// Runs a history of the gates `watched` from the start, each leg's run checked against the model, and the last start's.
fn follow(watched: &BTreeSet<usize>, facts: bool, legs: &[Leg]) -> Result<Reach, TestCaseError> {
    let mut run = Run::new();
    if facts {
        let gauges = Select::Ids(run.book.gauges.to_vec());
        block_on(run.c.route(Funnel::facts(gauges))).unwrap();
    }
    run.emit(0, 20.0, Some(20.0));
    for k in watched {
        run.watch(*k);
    }
    for l in legs {
        for o in &l.ops {
            run.op(o)?;
        }
        match l.stop {
            Stopped::KillUnsynced => run.take_unsynced(l.confirm)?,
            _ => run.take(l.confirm)?,
        }
        run = run.restart(l)?;
    }
    run.take(usize::MAX)?;
    run.emit(0, 60.0, Some(60.0));
    run.op(&Op::Tick(61))?;
    run.take(0)?;
    let (_, book) = run.stop(Stopped::Clean)?;
    Ok(book.reach)
}

#[test]
fn gates_resumed_over_losses_recorded_at_random_points_have_the_states_the_model_judges_from_what_is_left()
 {
    // At most 2,000 histories: the deep job's 30-minute limit.
    let cases = ProptestConfig::default().cases.min(2_000);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let total = RefCell::new(Reach::default());
    let histories = (
        prop::collection::btree_set(0..KINDS, 1..4),
        any::<bool>(),
        prop::collection::vec(leg(), 2..5),
    );
    let ran = runner.run(&histories, |(watched, facts, legs)| {
        *total.borrow_mut() += follow(&watched, facts, &legs)?;
        Ok(())
    });
    ran.unwrap_or_else(|e| panic!("{e}"));
    let t = total.into_inner();
    eprintln!("{t:?} over {cases} histories");
    if cases >= 64 {
        // Too few of the rarer starts in a short run to ask more of it.
        let rare = |least, short| if cases >= 512 { least } else { short };
        let kinds = t.kinds.map(|n| (n, cases / 4));
        for (met, least) in [
            (t.seeded, cases / 2),
            (t.below, cases),
            (t.above, rare(cases / 8, cases / 64)),
            (t.both, rare(cases / 32, 0)),
            (t.told, rare(cases / 4, cases / 16)),
            (t.unconfirmed, rare(cases / 64, 0)),
            (t.replayed, rare(cases / 8, cases / 64)),
        ]
        .into_iter()
        .chain(kinds)
        {
            assert!(met >= least, "{t:?} over {cases} histories");
        }
    }
}
