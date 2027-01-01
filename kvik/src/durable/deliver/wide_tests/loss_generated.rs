//! Wide windows over generated histories in which batches of facts are damaged (spec §5.6, Q-13287). The reference model
//! has no damaged bytes, so the store's own reads of facts are the measure: once a process knows of every loss, a
//! window it gives over 25 hours to 400 days equals the one from facts, or is deferred and flagged.

use std::ops::Range;

use kvik_log::directory::{Family, generations};
use kvik_log::fs::Fs;
use kvik_log::manifest::LostRange;
use kvik_log::writer::Position as LogPos;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::TestRunner;

use super::generated::{AGGREGATES, Shape, cases, shape};
use super::*;
use crate::durable::loss::{Latch, Served};
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::facts_of;
use crate::durable::tree::loss_tests::found::{Region, fact_batches, read_all};
use crate::durable::windows::nodes::NODES_USED;
use crate::durable::{buckets_of, window_of};
use crate::error::QueryError;
use crate::read::{Resolution, View};
use crate::time::TimeRange;
use crate::{SettleError, Window};

mod again;

/// `(ago, code)` into a series, each older than what the deliverer keeps in memory, where a loss would not reach it
/// (Q-13580).
type Late = (usize, Vec<(i64, u8)>);

#[derive(Clone, Debug)]
enum Op {
    Emit(usize, Vec<(i64, u8)>, bool),
    Late(Late),
    /// Days, one in how many quarter-hours, and a code.
    Storm(usize, i64, usize, u8),
    Advance(i64),
    Tick,
    Checkpoint,
    Settle,
    /// `.0`: the start's scan has run before the consumer is taken.
    Restart(bool),
    /// A reader process opened anew.
    Open,
    /// A window over everything, then its facts, by the writer's own reader and the reader process.
    Query,
}

/// How a loss is met, if it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Met {
    /// By a read of the writer's process, by one of the reader process, or by both.
    Found {
        writer: bool,
        outside: bool,
    },
    /// By a start, which records it.
    Recorded,
    /// By none, though the store starts again: a start seeded above the damage.
    Restarted,
    Not,
}

/// A checkpoint placed before, between or after the losses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Empty,
    Checkpoint,
    Settle,
}

#[derive(Clone, Debug)]
struct Loss {
    /// Among the late batches not yet damaged.
    which: Index,
    /// Between the damage and its being met.
    unmet: Vec<Op>,
    met: Met,
    then: Vec<Op>,
    place: Place,
}

#[derive(Clone, Debug)]
struct History {
    bounds: Bounds,
    /// The least window memory, under which folds are shed.
    small: bool,
    /// Each late batch is two, side by side, damaged under one record.
    twin: bool,
    shapes: Vec<Shape>,
    /// As many late batches as there may be losses.
    before: Vec<(Late, Vec<Op>)>,
    place: Place,
    losses: Vec<Loss>,
    again: Option<again::Again>,
}

const LOSSES: usize = 3;

fn late() -> impl Strategy<Value = Late> {
    let ago = prop_oneof![
        4 => 2 * HOUR..30 * HOUR,
        4 => DAY..5 * DAY,
        2 => (8i64..500).prop_map(|q| q * QUARTER),
        1 => 5 * DAY..60 * DAY,
        1 => 60 * DAY..400 * DAY,
    ];
    let readings = prop::collection::vec((ago, any::<u8>()), 1..12);
    (prop_oneof![2 => Just(GAUGE), 1 => 1usize..3], readings)
}

fn op() -> impl Strategy<Value = Op> {
    let recent = prop::collection::vec((0..3 * HOUR, any::<u8>()), 1..12);
    prop_oneof![
        3 => (0usize..3, recent, any::<bool>()).prop_map(|(k, r, revise)| Op::Emit(k, r, revise)),
        4 => late().prop_map(Op::Late),
        1 => (0usize..3, 1i64..4, 1usize..9, any::<u8>())
            .prop_map(|(k, d, e, c)| Op::Storm(k, d, e, c)),
        2 => prop_oneof![3 => S..HOUR, 2 => HOUR..DAY, 1 => DAY..3 * DAY].prop_map(Op::Advance),
        2 => Just(Op::Tick),
        2 => Just(Op::Checkpoint),
        1 => Just(Op::Settle),
        1 => prop::bool::weighted(0.7).prop_map(Op::Restart),
        1 => Just(Op::Open),
        4 => Just(Op::Query),
    ]
}

fn ops(n: Range<usize>) -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(op(), n)
}

fn place() -> impl Strategy<Value = Place> {
    prop_oneof![
        2 => Just(Place::Empty),
        3 => Just(Place::Checkpoint),
        3 => Just(Place::Settle),
    ]
}

fn loss() -> impl Strategy<Value = Loss> {
    let found = |writer, outside| Just(Met::Found { writer, outside });
    let met = prop_oneof![
        3 => found(true, false),
        2 => found(false, true),
        2 => found(true, true),
        3 => Just(Met::Recorded),
        1 => Just(Met::Restarted),
        1 => Just(Met::Not),
    ];
    let unmet = prop_oneof![3 => ops(0..1), 1 => ops(1..3)];
    (any::<Index>(), unmet, met, ops(0..4), place()).prop_map(|(which, unmet, met, then, place)| {
        Loss {
            which,
            unmet,
            met,
            then,
            place,
        }
    })
}

fn histories() -> impl Strategy<Value = History> {
    let bounds = prop_oneof![
        3 => Just(WIDE),
        1 => (4usize..64, 2usize..24, 100usize..3_000),
    ];
    (
        bounds,
        prop::bool::weighted(0.25),
        prop::collection::vec(shape(), 1..3),
        prop::collection::vec((late(), ops(0..3)), LOSSES),
        place(),
        prop::collection::vec(loss(), 1..=LOSSES),
    )
        .prop_map(|(bounds, small, shapes, before, place, losses)| History {
            bounds,
            small,
            twin: false,
            shapes,
            before,
            place,
            losses,
            again: None,
        })
}

/// What the histories met.
#[derive(Debug, Default)]
struct Seen {
    /// Evaluations given nodes before any loss, and after one was found, or all were recorded.
    whole: u32,
    again_found: u32,
    again_recorded: u32,
    /// Evaluations deferred over a loss found, and with every loss recorded.
    refused_found: u32,
    refused_recorded: u32,
    /// Windows and charts of a reader compared after a loss, in the writer's process and in another; and nodes used.
    reads: [u32; 2],
    read_nodes: [u64; 2],
    /// [`Run::queried`].
    queried: [u32; 2],
    /// Windows from facts that a loss changed.
    changed: u32,
    /// Checkpoints before, between and after the losses.
    places: [u32; 3],
    again: again::Seen,
}

/// A late batch that was damaged.
#[derive(Clone)]
struct Damaged {
    first: LogPos,
    last: LogPos,
    file_id: u64,
    region: Region,
}

struct Run {
    r: Side,
    shapes: Vec<Shape>,
    twin: bool,
    /// Late batches not yet damaged, by last position, those damaged together as one.
    whole: Vec<Vec<LogPos>>,
    damaged: Vec<Damaged>,
    /// Those of `damaged` whose bytes were put back, and perhaps lost again.
    moved: Option<again::Moved>,
    outside: Option<Arc<DurableReader>>,
    /// Queries of the writer's own reader, and of the reader process, over a batch lost.
    queried: [u32; 2],
    /// Batches a process first knew to read whole from one.
    told: u32,
}

fn records(recorded: &[LostRange], d: &Damaged) -> bool {
    let pair = |p: LogPos| (p.generation, p.sequence);
    recorded
        .iter()
        .any(|l| l.first <= pair(d.first) && pair(d.last) <= l.last)
}

fn finds(latch: &Latch, d: &Damaged) -> bool {
    let found = latch.found_ranges();
    found
        .iter()
        .any(|&(first, last)| first <= d.first && d.last <= last)
}

impl Run {
    fn new(h: &History) -> Run {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = format!("loss-generated-{}", N.fetch_add(1, Relaxed));
        let mut r = Side::of(Backend::Durable, &name, h.bounds);
        if h.small {
            r.config.limits.window_memory = 4 << 10;
            r.restart(true);
        }
        Run {
            r,
            shapes: h.shapes.clone(),
            twin: h.twin,
            whole: Vec::new(),
            damaged: Vec::new(),
            moved: None,
            outside: None,
            queried: [0; 2],
            told: 0,
        }
    }

    fn writer(&self) -> Arc<crate::durable::Writer> {
        self.r.store().writer().unwrap().clone()
    }

    /// Whether every batch that is lost now is in the manifest's `recorded`.
    fn all_recorded(&self, recorded: &[LostRange]) -> bool {
        let mut all = self.damaged.iter().enumerate();
        all.all(|(i, d)| self.reads_whole(i) || records(recorded, d))
    }

    /// Whether the writer's process (0) or the reader's (1), of `latch`, knows what the disk holds of every batch
    /// damaged. Only then are its windows those of the facts, which each lookup reads from the disk. A batch damaged
    /// once is known when found or recorded; for one put back or lost again neither says which it is now, so it is
    /// known once that process has read it since ([`again::Moved`]).
    fn knows(&self, process: usize, latch: &Latch, recorded: &[LostRange]) -> bool {
        self.moved
            .as_ref()
            .is_none_or(|m| m.unmet[process].is_empty())
            && self.damaged.iter().enumerate().all(|(i, d)| {
                self.moved
                    .as_ref()
                    .is_some_and(|m| m.whole.contains_key(&i))
                    || finds(latch, d)
                    || records(recorded, d)
            })
    }

    fn emit(&self, k: usize, readings: &[(i64, u8)], intent: Intent) {
        let mut rs = readings.to_vec();
        rs.sort_unstable();
        rs.dedup_by_key(|x| x.0);
        self.r.advance(S);
        self.r.emit(k, intent, &rs);
    }

    /// The late readings between two of now: the first keeps the late ones out of the deliverer's memory, the second
    /// keeps them from the log's tail.
    fn late(&mut self, (k, readings): &Late) {
        self.emit(*k, &[(0, 1)], Intent::Normal);
        let half = if self.twin { readings.len() / 2 } else { 0 };
        let mut batches = Vec::new();
        for part in [&readings[..half], &readings[half..]] {
            let before = self.r.synced();
            self.emit(*k, part, Intent::Normal);
            let at = self.r.synced();
            if at > before {
                batches.push(at);
            }
        }
        if !batches.is_empty() {
            self.whole.push(batches);
        }
        self.emit(*k, &[(0, 2)], Intent::Normal);
    }

    fn open(&mut self) {
        let env = &self.r.config.env;
        let r = DurableReader::open(&self.r.config.dir, env, secs(HOUR), secs(HOUR)).unwrap();
        self.outside = Some(Arc::new(r));
        self.opened();
    }

    fn settle(&mut self) {
        // With nothing new to write no checkpoint is due (Q-13291).
        self.emit(GAUGE, &[(0, 3)], Intent::Normal);
        let w = self.writer();
        // Before the call: a loss a start's scan finds during it is answered by the next checkpoint alone.
        let known = self.knows(0, &w.latch, &w.latch.recorded());
        let store = self.r.store();
        let mut settled = store.settle();
        // A unit in hand over an advance of the clock past its cut's greatest age fails once (Q-2553).
        let expired = QueryError::CutExpired.to_string();
        if matches!(&settled, Err(SettleError::Failed { cause }) if *cause == expired) {
            settled = store.settle();
        }
        // The tree's own reads fail over damage no reader of the process has reported.
        if known {
            settled.unwrap();
            let now = self.r.now();
            for s in &self.shapes {
                let id = self.r.ids[s.0].0;
                let (ev, _) = self.r.on(|d| d.window_node(id, s.2, now));
                assert!(!ev.deferred && ev.complete, "settled: {s:?}");
            }
        }
    }

    fn op(&mut self, o: &Op) {
        match o {
            Op::Emit(k, readings, revise) => {
                let intent = if *revise {
                    Intent::Revise
                } else {
                    Intent::Normal
                };
                self.emit(*k, readings, intent);
            }
            Op::Late(l) => self.late(l),
            Op::Storm(k, days, every, code) => self.r.late(*k, *days, *every, *code),
            Op::Advance(d) => self.r.advance(*d),
            Op::Tick => self.r.tick(),
            Op::Checkpoint => self.r.checkpoint(),
            Op::Settle => self.settle(),
            Op::Restart(scan) => {
                self.r.restart(*scan);
                self.restarted();
            }
            Op::Open => self.open(),
            Op::Query => self.query(),
        }
    }

    fn place(&mut self, p: Place) {
        match p {
            Place::Empty => {}
            Place::Checkpoint => self.r.checkpoint(),
            Place::Settle => self.settle(),
        }
    }

    fn damage(&mut self, which: Index) {
        if self.whole.is_empty() {
            return;
        }
        let these = self.whole.swap_remove(which.index(self.whole.len()));
        let (fs, dir) = (&self.r.fs, &self.r.config.dir);
        let batches = fact_batches(fs, dir);
        for at in these {
            let b = batches.iter().find(|b| b.last == at).expect("the batch");
            let region = Region::of(fs, dir, b);
            region.lost(fs, dir);
            self.damaged.push(Damaged {
                first: b.first,
                last: b.last,
                file_id: b.file_id,
                region,
            });
        }
    }

    fn meet(&mut self, met: Met) {
        match met {
            Met::Found { writer, outside } => {
                let (fs, dir) = (self.r.fs.clone(), self.r.config.dir.clone());
                if writer {
                    read_all(&fs, &dir, &self.writer().latch);
                    self.found(0);
                }
                if outside {
                    if self.outside.is_none() {
                        self.open();
                    }
                    read_all(&fs, &dir, self.outside.as_ref().unwrap().latch());
                    self.found(1);
                }
            }
            Met::Recorded => {
                self.r.close();
                // A start seeded above the damage would not meet it (Q-1002).
                let (fs, dir) = (&self.r.fs, &self.r.config.dir);
                for (_, p) in generations(fs, dir, Family::Series) {
                    fs.remove_file(&p).unwrap();
                }
                self.r.restart(true);
                self.restarted();
                assert!(
                    self.all_recorded(&self.writer().latch.recorded()),
                    "the start records every loss"
                );
            }
            Met::Restarted => {
                self.r.restart(true);
                self.restarted();
            }
            Met::Not => {}
        }
    }

    fn query(&mut self) {
        let now = Timestamp(self.r.now());
        let ids = self.r.ids.clone();
        let w = Window::rolling(secs(500 * DAY));
        let own = self.writer().reader().unwrap();
        let readers = [Some(own), self.outside.clone()];
        for (process, r) in readers.into_iter().enumerate() {
            let Some(r) = r else { continue };
            self.queried[process] += u32::from(!self.damaged.is_empty());
            let range = TimeRange::new(Timestamp(now.0 - 500 * DAY), Timestamp(now.0 + 1));
            // Over damage it has not met the lookups fail.
            let _ = window_of(&r, &ids, &w, &Aggregate::Count);
            for id in &ids {
                let facts = facts_of(r.clone(), &[*id], range, View::Current);
                if let Ok(facts) = facts {
                    let _ = facts.count();
                }
            }
            self.looked_up(process, &r);
        }
    }

    fn facts(&self) -> Vec<Option<kvik_tree::Node>> {
        let now = self.r.now();
        let one = |s: &Shape| {
            let id = self.r.ids[s.0].0;
            self.r.on(|d| d.window_from_facts(id, s.2, now))
        };
        self.shapes.iter().map(one).collect()
    }

    /// Every window as the deliverer and the readers give it now, beside the same from facts.
    fn check(&self, seen: &mut Seen) {
        let (w, now) = (self.writer(), self.r.now());
        let recorded = w.latch.recorded();
        let all_recorded = self.all_recorded(&recorded);
        // Taken first: a scan of the start may find a loss at any time.
        let known = self.knows(0, &w.latch, &recorded);
        for s in &self.shapes {
            let id = self.r.ids[s.0].0;
            // The fold held since the last check, then one of its own.
            for fresh in [false, true] {
                let (ev, doubt, facts) = self.r.on(|d| {
                    if fresh {
                        d.drop_folds();
                    }
                    d.take_doubt();
                    let (ev, _) = d.window_node(id, s.2, now);
                    (ev, d.take_doubt(), d.window_from_facts(id, s.2, now))
                });
                assert_eq!(doubt.deferred, ev.deferred);
                if !known {
                    continue;
                }
                assert!(!doubt.incomplete, "{s:?}");
                let (nodes, refused) = match (self.damaged.is_empty(), all_recorded) {
                    _ if self.moved.is_some() => (self.nodes_again(&mut seen.again), None),
                    (true, _) => (&mut seen.whole, None),
                    (_, true) => (&mut seen.again_recorded, Some(&mut seen.refused_recorded)),
                    _ => (&mut seen.again_found, Some(&mut seen.refused_found)),
                };
                if ev.deferred {
                    if let Some(n) = refused {
                        *n += 1;
                    }
                    continue;
                }
                assert_eq!(Some(&ev.node), facts.as_ref(), "{s:?}, fresh {fresh}");
                *nodes += u32::from(ev.nodes > 0);
            }
        }
        if known || self.meets_by_lookup(0, &w.latch, &recorded) {
            self.check_reader(&w.reader().unwrap(), 0, seen);
        }
        if let Some(r) = &self.outside {
            let v = r.snapshot().unwrap();
            let known = self.knows(1, r.latch(), v.lost_ranges())
                || self.meets_by_lookup(1, r.latch(), v.lost_ranges());
            r.end(v).unwrap();
            if known {
                self.check_reader(r, 1, seen);
            }
        }
    }

    /// Whether the process of `r` leaves each damaged batch out of its answers.
    fn left_out(&self, r: &DurableReader) -> Vec<bool> {
        let v = r.snapshot().unwrap();
        let of = r.latch().left_out(v.lost_ranges(), Served::By(v.chunks()));
        r.end(v).unwrap();
        let reaches = |d: &Damaged| of.log().reaches(d.first, d.last);
        self.damaged.iter().map(reaches).collect()
    }

    fn check_reader(&self, r: &Arc<DurableReader>, which: usize, seen: &mut Seen) {
        let now = self.r.now();
        for s in &self.shapes {
            let id = [self.r.ids[s.0]];
            let range = TimeRange::new(Timestamp(now - s.2), Timestamp(now));
            let read = || {
                let w = Window::rolling(secs(s.2));
                let points = Resolution::Auto { max_points: 60 };
                (
                    format!("{:?}", window_of(r, &id, &w, &AGGREGATES[s.1])),
                    format!("{:?}", buckets_of(r, &id, range, points)),
                )
            };
            // The facts first: their lookups may be the first of the process to meet a batch lost again. One that meets it
            // may end before it finds another whole again, so they are read until they tell the process nothing new.
            r.no_tree.store(true, Relaxed);
            let mut left_out = self.left_out(r);
            let want = loop {
                let want = read();
                let before = std::mem::replace(&mut left_out, self.left_out(r));
                if left_out == before {
                    break want;
                }
            };
            r.no_tree.store(false, Relaxed);
            let used = NODES_USED.get();
            let got = read();
            let used = NODES_USED.get() - used;
            assert_eq!(got, want, "reader {which}: {s:?}");
            if !self.damaged.is_empty() {
                seen.reads[which] += 1;
                seen.read_nodes[which] += used;
                if self.moved.is_some() {
                    self.reads_again(which, used, &mut seen.again);
                }
            }
        }
    }
}

fn run(h: &History, seen: &mut Seen) {
    let mut x = Run::new(h);
    for (late, ops) in &h.before {
        x.late(late);
        for o in ops {
            x.op(o);
            x.check(seen);
        }
    }
    x.place(h.place);
    x.check(seen);
    seen.places[0] += u32::from(h.place != Place::Empty);
    for (i, l) in h.losses.iter().enumerate() {
        let before = x.facts();
        x.damage(l.which);
        x.check(seen);
        for o in &l.unmet {
            x.op(o);
            x.check(seen);
        }
        x.meet(l.met);
        if l.unmet.is_empty() && matches!(l.met, Met::Found { writer: true, .. }) {
            seen.changed += u32::from(x.facts() != before);
        }
        x.check(seen);
        for o in &l.then {
            x.op(o);
            x.check(seen);
        }
        x.place(l.place);
        x.check(seen);
        let last = i + 1 == h.losses.len();
        seen.places[1 + usize::from(last)] += u32::from(l.place != Place::Empty);
    }
    if let Some(a) = &h.again {
        x.again(a, seen);
    }
    for (n, more) in seen.queried.iter_mut().zip(x.queried) {
        *n += more;
    }
}

#[test]
fn wide_windows_over_losses_give_what_the_facts_give_or_are_deferred() {
    let config = ProptestConfig {
        cases: cases(),
        max_shrink_iters: 256,
        ..ProptestConfig::default()
    };
    TestRunner::new(config)
        .run(&histories(), |h| {
            run(&h, &mut Seen::default());
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_drawn_loss_histories_reach_nodes_refusals_and_rebuilds() {
    use proptest::strategy::ValueTree;
    let mut runner = TestRunner::deterministic();
    let mut seen = Seen::default();
    for _ in 0..24 {
        run(
            &histories().new_tree(&mut runner).unwrap().current(),
            &mut seen,
        );
    }
    assert!(
        seen.whole >= 100
            && seen.again_found >= 30
            && seen.again_recorded >= 25
            && seen.refused_found >= 50
            && seen.refused_recorded >= 50
            && seen.reads.iter().all(|n| *n >= 60)
            && seen.read_nodes[0] >= 800
            && seen.read_nodes[1] >= 40
            && seen.changed >= 5
            && seen.queried.iter().all(|n| *n >= 5)
            && seen.places.iter().all(|n| *n >= 10),
        "{seen:?}"
    );
}
