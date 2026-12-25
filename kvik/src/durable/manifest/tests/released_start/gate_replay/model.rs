//! What a restart replays to a consumer with gates, against [`kvik_model::gate::judge`] over the whole log, for
//! generated histories of seals, compactions and releases (`spec.md` §6 Gates, Identity and Resume; Q-13406 to
//! Q-13409).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;

use kvik_log::content::Item;
use kvik_log::cursor::{CursorFile, GateCursor};
use kvik_log::entries::{RouteOp, Routing};
use kvik_log::reader::ReadEvent;
use kvik_log::writer::Position as LogPos;
use kvik_model::gate as mg;
use kvik_model::types as mt;
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use super::*;
use crate::backend::convert::mquality;
use crate::backend::gates::transition_out;
use crate::consume::{DeliveryId, Funnel};
use crate::durable::gates::{core_gate, core_value};
use crate::durable::index::{pos, quality_out};
use crate::durable::registry::Registry;
use crate::durable::seed::tests::world::write_directory;
use crate::gate::TransitionId;

mod history;

use history::{Leg, Op, Release, Restart, leg};

const SEAL_AFTER: Duration = Duration::from_secs(30);
/// Twice the longest hold of [`gate`]: how far back a watch or a replay reads (Q-1145).
const LOOK_BACK: i64 = 40_000_000_000;

/// Every timer but a window's, whose reads may reach below the kept log (Q-13410).
fn gate(k: usize, gauges: [SeriesId; 2]) -> Gate {
    let secs = Duration::from_secs;
    let [a, b] = gauges.map(Input::value);
    match k {
        0 => Gate::levels(
            a,
            [
                Level::above(50.0).clear(40.0).hold_up(secs(20)),
                Level::above(80.0).clear(75.0).hold_down(secs(7)),
            ],
        ),
        1 => Gate::levels(b, [Level::above(50.0)]).stale_after(secs(25)),
        2 => Gate::set(a, [Value::F64(0.0), Value::F64(100.0)])
            .hold_on(secs(15))
            .hold_off(secs(5)),
        3 => Gate::change(b).deadband(10.0).stale_after(secs(45)),
        _ => Gate::change(Input::value_each())
            .deadband(20.0)
            .stale_after(secs(60))
            .each("a/*/level"),
    }
}

/// What a history's starts met.
#[derive(Clone, Copy, Debug, Default)]
struct Reach {
    seeded: u32,
    /// Seeded with no batch above the seed.
    none_above: u32,
    /// Timer transitions replayed whose id names a position at or below the seed.
    timers_below: u32,
    /// Timer transitions replayed whose id names a label change that ends its batch.
    after_label: u32,
    compactions: u32,
    /// Over a released prefix, the checkpoint above it.
    released: u32,
    /// With the checkpoint in a released segment.
    past: u32,
    /// Transitions replayed from a gate cursor inside a batch; a checkpoint is always at the end of one.
    inside: u32,
    /// No checkpoint in the cursor file (Q-13409).
    no_checkpoint: u32,
}

impl std::ops::AddAssign for Reach {
    fn add_assign(&mut self, r: Reach) {
        self.seeded += r.seeded;
        self.none_above += r.none_above;
        self.timers_below += r.timers_below;
        self.after_label += r.after_label;
        self.compactions += r.compactions;
        self.released += r.released;
        self.past += r.past;
        self.inside += r.inside;
        self.no_checkpoint += r.no_checkpoint;
    }
}

pub(super) fn model_pos(p: LogPos) -> mt::Position {
    mt::Position::new(p.generation, p.sequence)
}

/// Every entry of the log with its commit time, released ones too, and the batches it still holds.
#[derive(Default)]
pub(super) struct Log {
    pub(super) items: BTreeMap<LogPos, (i64, Item)>,
    pub(super) batches: Vec<LogPos>,
}

impl Log {
    /// Adds what the files of a stopped store hold, the positions up to `released` gone.
    fn read(&mut self, r: &Rig, released: Option<LogPos>) {
        let mut reader = log_reader(&r.dir, &r.config.env).unwrap();
        let events = reader.refresh().unwrap().events;
        let _ = reader.close();
        self.batches.clear();
        for e in events {
            let b = match e {
                ReadEvent::Batch(b) => b,
                ReadEvent::Hole { last, .. } if Some(last) == released => continue,
                e => panic!("no part of the log is lost: {e:?}"),
            };
            self.batches.push(b.last);
            let mut p = b.first;
            for item in b.content.items {
                self.items.insert(p, (b.commit_time, item));
                p.sequence += 1;
            }
        }
    }

    /// Whether `p` is in a batch the log still holds and is not its last position.
    fn inside(&self, p: mt::Position) -> bool {
        let ends = &self.batches;
        ends.first().is_some_and(|b| model_pos(*b) < p) && ends.iter().all(|b| model_pos(*b) != p)
    }

    pub(super) fn watches(&self) -> impl Iterator<Item = (LogPos, i64, &Routing)> {
        self.items.iter().filter_map(|(p, (commit, i))| match i {
            Item::Entry(e) => match &**e {
                Entry::Routing(r) if r.consumer == "c" && r.op == RouteOp::Watch => {
                    Some((*p, *commit, &**r))
                }
                _ => None,
            },
            Item::Fact(_) => None,
        })
    }

    /// The log as the gates of `c` read it (Q-1582).
    fn history(&self) -> Vec<mg::Entry> {
        self.items
            .iter()
            .map(|(p, (commit, i))| judged(*p, *commit, i))
            .collect()
    }

    /// Whether the gates read the same from `start` on with the positions up to `end` gone: for each gauge the kept
    /// log has a fact, known and in effect by the start of the longest look-back, newer than every fact gone (Q-13410).
    fn enough_above(&self, end: LogPos, start: mg::Frontier, gauges: [SeriesId; 2]) -> bool {
        let by = start.now.saturating_sub(LOOK_BACK);
        model_pos(end) <= start.at
            && gauges.iter().all(|g| {
                let facts = self.items.iter().filter_map(|(p, (commit, i))| match i {
                    Item::Fact(f) if f.series_id == g.0 => Some((*p, *commit, f.t)),
                    _ => None,
                });
                let (gone, kept): (Vec<_>, Vec<_>) = facts.partition(|(p, ..)| *p <= end);
                let gone = gone.into_iter().map(|(_, _, t)| t).max();
                kept.into_iter()
                    .any(|(_, commit, t)| commit <= by && t <= by && Some(t) > gone)
            })
    }
}

/// A log item as the judgement reads it.
pub(super) fn judged(p: LogPos, commit_time: i64, i: &Item) -> mg::Entry {
    let f = match i {
        Item::Fact(f) => f,
        Item::Entry(e) => return entry(model_pos(p), commit_time, e),
    };
    let quality = mquality(quality_out(f.quality));
    mg::Entry::Fact {
        commit_time,
        fact: mt::Fact {
            series: mt::SeriesId(f.series_id),
            t: f.t,
            position: model_pos(p),
            received_at: commit_time,
            value: core_value(&f.value, None),
            quality,
            supplied_quality: quality,
            changed_at: f.changed_at,
            flags: mt::Flags::default(),
        },
    }
}

fn entry(position: mt::Position, commit_time: i64, e: &Entry) -> mg::Entry {
    match e {
        Entry::Definition(d) => mg::Entry::Define {
            position,
            commit_time,
            series: mt::SeriesId(d.id),
            names: vec![d.name.clone()],
            params: kvik_model::summary::Params::new(mt::Kind::Gauge, None),
        },
        Entry::Routing(r) if r.consumer == "c" && r.gate.is_some() => {
            let g = r.gate.as_ref().unwrap();
            let id = mg::ConditionId(g.id);
            match &g.spec {
                Some(spec) => mg::Entry::Watch {
                    position,
                    commit_time,
                    id,
                    gate: core_gate(spec, &Registry::default()),
                },
                None => mg::Entry::Unwatch {
                    position,
                    commit_time,
                    id,
                },
            }
        }
        Entry::Recovery(_) => panic!("no reset point in these histories"),
        _ => mg::Entry::Other {
            position,
            commit_time,
        },
    }
}

/// Where a replay starts, and the gate cursor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct From {
    pub(super) start: mg::Frontier,
    pub(super) cursor: Option<mg::GatePoint>,
    /// Whether the cursor file has the checkpoint.
    pub(super) checkpoint: bool,
}

/// The cursor file of `c`.
pub(super) fn cursor_file(r: &Rig) -> CursorFile {
    let store_id = descriptor_id_of(r);
    let files = kvik_log::cursor::read_all_cursors(&*r.config.env.fs, &r.dir, &store_id).unwrap();
    let (_, file) = files.into_iter().find(|(n, _)| n == "c").unwrap();
    file.unwrap()
}

fn from_file(r: &Rig, log: &Log) -> From {
    from(&cursor_file(r), log)
}

/// What the replay of the next start begins from: the cursor file's checkpoint, or the first watch after its cursor
/// (Q-13409).
pub(super) fn from(file: &CursorFile, log: &Log) -> From {
    let cursor = match file.state.gate {
        None | Some(GateCursor::Nothing) => None,
        Some(GateCursor::Transition(id)) => {
            Some(mg::GatePoint::Transition(crate::gates::id_in(&id)))
        }
        Some(GateCursor::Frontier { at, now }) => Some(mg::GatePoint::Frontier(mg::Frontier {
            at: model_pos(at),
            now,
        })),
    };
    let checkpoint = file.checkpoint.is_some();
    let start = match &file.checkpoint {
        Some(c) => mg::Frontier {
            at: model_pos(c.through),
            now: c.now,
        },
        None => {
            assert_eq!(file.state.gate, None, "a gate cursor with no checkpoint");
            let (p, now, _) = log
                .watches()
                .find(|(p, ..)| *p > file.state.position)
                .expect("a watch after the cursor");
            mg::Frontier {
                at: mt::Position::new(p.generation, p.sequence - 1),
                now,
            }
        }
    };
    From {
        start,
        cursor,
        checkpoint,
    }
}

/// A history beside its store: what the oracle knows of it.
struct Book {
    gauges: [SeriesId; 2],
    log: Log,
    /// Compacted segments not yet released; `None` before the compaction.
    compacted: Option<Vec<FileDescription>>,
    /// The last position released.
    released: Option<LogPos>,
    /// Handed out in this run, in order, each with whether it was flagged `replayed`.
    got: Vec<(Transition, bool)>,
    /// Every id handed out in an earlier run.
    handed: BTreeSet<TransitionId>,
    from: From,
    /// The log and clock at an unconfirmed resync: nothing after it is handed out until it is confirmed.
    paused: Option<mg::Frontier>,
    reach: Reach,
}

impl Book {
    /// What the run handed out by `until` is what the judgement of the whole log gives after where the run started.
    fn check(&mut self, until: i64) -> Result<(), TestCaseError> {
        let bound = mg::ReplayBound {
            span: WEEK.as_nanos() as i64,
            facts: 1_000_000,
        };
        let From { start, cursor, .. } = self.from;
        let want = mg::resume(&self.log.history(), until, start, cursor, bound).unwrap();
        prop_assert!(!want.not_replayed);
        let names: BTreeMap<u32, String> = self
            .log
            .watches()
            .filter_map(|(_, _, r)| {
                let g = r.gate.as_ref()?;
                Some((g.id, g.spec.as_ref()?.name.clone()))
            })
            .collect();
        let want: Vec<Transition> = want
            .replayed
            .iter()
            .filter(|t| self.paused.is_none_or(|f| f.covers(&t.id)))
            .map(|t| transition_out(t, names[&t.id.condition.0].clone(), None))
            .collect();
        let got = std::mem::take(&mut self.got);
        for (t, replayed) in &got {
            prop_assert!(*replayed || !self.handed.contains(&t.id), "again: {t:?}");
        }
        let got: Vec<Transition> = got.into_iter().map(|(t, _)| t).collect();
        prop_assert_eq!(&got, &want, "from {:?}", self.from);
        self.handed.extend(got.iter().map(|t| t.id));
        Ok(())
    }

    /// Compacts and releases as `how` says, in a run of the store that takes no consumer, and gives the segments to
    /// remove.
    fn release(&mut self, r: &Rig, how: &Restart) -> Vec<FileDescription> {
        let store_id = descriptor_id_of(r);
        let sealed = sealed_names(r);
        let compact = how.compact && self.compacted.is_none() && !sealed.is_empty();
        if compact {
            let all = sealed.iter().map(|n| describe(r, store_id, n)).collect();
            self.compacted = Some(all);
            self.reach.compactions += 1;
        }
        // What a release waits for (`spec.md` §7 Release): the registry file covers it. The log keeps a batch.
        let registry = kvik_log::registry::read_latest(&*r.config.env.fs, &r.dir, &store_id);
        let covered = registry.unwrap().map_or(0, |(_, f)| f.through);
        let last = *self.log.batches.last().unwrap();
        let Some(ready) = &mut self.compacted else {
            return Vec::new();
        };
        let end = |d: &FileDescription| {
            let (generation, sequence) = d.range.unwrap().1;
            LogPos {
                generation,
                sequence,
            }
        };
        let start = self.from.start;
        let may = ready
            .iter()
            .take_while(|d| end(d).sequence <= covered && end(d) < last);
        let n = match how.release {
            Release::Nothing => 0,
            Release::Past
                if may
                    .clone()
                    .last()
                    .is_some_and(|d| model_pos(end(d)) > start.at) =>
            {
                may.count()
            }
            _ => may
                .take_while(|d| self.log.enough_above(end(d), start, self.gauges))
                .count(),
        };
        let gone: Vec<FileDescription> = ready.drain(..n).collect();
        self.released = gone.last().map(end).or(self.released);
        let w = Writer::open(&r.config).unwrap();
        if compact {
            compact_and_release(r, &w, sealed.len(), false);
        }
        if !gone.is_empty() {
            let residence = Residence {
                segments: gone.clone(),
                residence: RELEASED_NO_COPY,
            };
            let mut d = slot(&w).wait().unwrap();
            d.append(residence.to_body(), 12).unwrap();
        }
        w.shutdown().unwrap();
        gone
    }

    /// Writes the directory `how` names while the log has every batch, and one that covers what is released.
    fn directory(&self, r: &Rig, how: &Restart, whole: bool) {
        let end = self.released.map(pos);
        let back = match how.directory {
            None if seed_through(r) < end => Some(0),
            back => back,
        };
        if let Some(back) = back.filter(|_| whole) {
            let b = &self.log.batches;
            let lowest = b.partition_point(|p| Some(*p) < self.released);
            let k = (b.len() - 1).saturating_sub(back).max(lowest);
            write_directory(&r.config.env, &r.dir, k);
        }
    }

    /// Notes what the replay of a start seeded through `seed` met.
    fn met(&mut self, seed: Option<crate::types::Position>) {
        let last = *self.log.batches.last().unwrap();
        self.reach.seeded += u32::from(seed.is_some());
        self.reach.none_above += u32::from(seed == Some(pos(last)));
        self.reach.released += u32::from(self.released.is_some());
        self.reach.no_checkpoint += u32::from(!self.from.checkpoint);
        let cursor = self.from.cursor.map(|c| match c {
            mg::GatePoint::Transition(id) => id.at,
            mg::GatePoint::Frontier(f) => f.at,
        });
        let inside = cursor.is_some_and(|p| self.log.inside(p));
        self.reach.inside += u32::from(inside && !self.got.is_empty());
        let timers = self.got.iter().filter(|(t, _)| t.id.due.is_some());
        for (t, _) in timers {
            self.reach.timers_below += u32::from(Some(t.id.at) <= seed);
            let label = self.log.batches.iter().any(|p| {
                pos(*p) == t.id.at
                    && matches!(&self.log.items[p].1, Item::Entry(e) if matches!(**e, Entry::Label(_)))
            });
            self.reach.after_label += u32::from(label);
        }
    }
}

struct Run {
    b: Bench,
    c: Consumer,
    /// Of the thread that writes the cursor files due.
    hold: Option<Hold>,
    unconfirmed: Vec<DeliveryId>,
    book: Book,
}

impl Run {
    fn new() -> Run {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let b = Bench::sealing_after(&format!("gate-replay-model/{n}"), SEAL_AFTER);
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
            compacted: None,
            released: None,
            got: Vec::new(),
            handed: BTreeSet::new(),
            from: From {
                start: mg::Frontier {
                    at: mt::Position::ORIGIN,
                    now: b.r.clock.wall().0,
                },
                cursor: None,
                checkpoint: false,
            },
            paused: None,
            reach: Reach::default(),
        };
        Run {
            b,
            c,
            hold: None,
            unconfirmed: Vec::new(),
            book,
        }
    }

    fn advance(&self, secs: u64) {
        self.b.r.clock.advance(Duration::from_secs(secs));
    }

    fn emit(&mut self, gauge: usize, v: f64, ahead: u64, more: &[Option<f64>]) {
        let now = self.b.r.clock.wall();
        let t = Timestamp(now.0 + ahead as i64 * 1_000_000_000);
        let mut batch = vec![Reading::new(self.book.gauges[gauge], t, Value::F64(v))];
        for m in more {
            batch.push(match m {
                Some(v) => Reading::new(self.book.gauges[1 - gauge], now, Value::F64(*v)),
                None => {
                    self.b.next += 1;
                    let note = Value::Text("NOTE".into());
                    Reading::new(self.b.note, Timestamp(self.b.next), note)
                }
            });
        }
        wait(self.b.w.emit(&batch, Intent::Normal, true).unwrap());
    }

    fn watch(&self, k: usize) {
        block_on(self.c.watch(&format!("g{k}"), gate(k, self.book.gauges))).unwrap();
    }

    fn op(&mut self, op: &Op) {
        match *op {
            Op::Emit {
                gauge,
                dt,
                v,
                ahead,
                ref more,
            } => {
                self.advance(dt);
                self.emit(gauge, v, ahead, more);
            }
            Op::Note(dt) => self.b.note_after(dt),
            Op::Tick(dt) => {
                self.advance(dt);
                self.b.w.run_timers();
            }
            Op::Label(dt) => self.b.label_after(dt),
            Op::Route(all) => {
                let d = block_on(self.b.s.consumer("d", Start::Now, Select::None)).unwrap();
                let series = if all {
                    Select::All
                } else {
                    Select::Ids(vec![self.b.note])
                };
                block_on(d.route(Funnel::facts(series))).unwrap();
            }
            Op::Watch(k) => self.watch(k),
            Op::Unwatch(k) => {
                let name = format!("g{k}");
                let gates = self.c.gates().unwrap();
                if gates.len() > 1 && gates.iter().any(|(_, n, _)| *n == name) {
                    block_on(self.c.unwatch(&name)).unwrap();
                }
            }
            Op::Take(confirm) => {
                self.take(confirm);
            }
        }
    }

    /// Takes everything ready, confirms the `confirm` oldest unconfirmed, and gives the resyncs taken.
    fn take(&mut self, confirm: usize) -> Vec<ResyncPart> {
        let resyncs = self.ready();
        // A confirmation writes the cursor file.
        let confirm = if self.hold.is_some() { 0 } else { confirm };
        let n = confirm.min(self.unconfirmed.len());
        let mut resumed = false;
        for id in self.unconfirmed.drain(..n) {
            block_on(self.c.confirm(id)).unwrap();
            resumed |= matches!(id, DeliveryId::Resync { .. });
        }
        if resumed {
            self.book.paused = None;
            assert_eq!(self.ready().len(), 0);
        }
        resyncs
    }

    fn ready(&mut self) -> Vec<ResyncPart> {
        self.b.w.run_timers();
        let mut resyncs = Vec::new();
        while let Some(d) = self.c.try_next().unwrap() {
            self.unconfirmed.push(d.id);
            match d.kind {
                DeliveryKind::Transition(t) => self.book.got.push((t, d.flags.replayed)),
                DeliveryKind::Resync(p) => {
                    resyncs.push(p);
                    self.book.paused = Some(mg::Frontier {
                        at: model_pos(crate::durable::index::log_pos(self.b.w.stats().log.durable)),
                        now: self.b.r.clock.wall().0,
                    });
                }
                _ => {}
            }
        }
        resyncs
    }

    fn seal(&mut self) {
        let sealed = |b: &Bench| b.w.log().as_ref().unwrap().stats().sealed_segments;
        let before = sealed(&self.b);
        self.b.note_after(SEAL_AFTER.as_secs() + 1);
        until("a segment sealed", || {
            self.b.r.clock.advance(Duration::from_millis(100));
            sealed(&self.b) > before
        });
    }

    fn values(&mut self, [a, b]: [f64; 2]) {
        self.emit(0, a, 0, &[Some(b)]);
    }

    /// Runs a leg; `None` where its start had the checkpoint in a released segment, which ends the history.
    fn leg(mut self, leg: &Leg) -> Result<(Option<Run>, Reach), TestCaseError> {
        for (i, (vs, ops)) in leg.blocks.iter().enumerate() {
            if i > 0 {
                self.seal();
                // A routing change writes the registry file.
                self.op(&Op::Route(i % 2 == 0));
            }
            self.values(*vs);
            for o in ops {
                self.op(o);
            }
        }
        self.take(leg.confirm);
        self.restart(&leg.restart)
    }

    /// Stops the store and checks the run.
    fn stop(self, kill: bool) -> Result<(Down, Book), TestCaseError> {
        let Run {
            b,
            c,
            hold,
            mut book,
            ..
        } = self;
        let until = b.r.clock.wall().0;
        if kill {
            b.r.fs.crash_after(0);
        }
        drop(c);
        let down = b.stop(if kill { Stop::Kill(hold) } else { Stop::Clean });
        book.log.read(&down.r, book.released);
        book.check(until)?;
        Ok((down, book))
    }

    fn restart(self, how: &Restart) -> Result<(Option<Run>, Reach), TestCaseError> {
        let (down, mut book) = self.stop(how.kill)?;
        let whole = book.released.is_none();
        book.from = from_file(&down.r, &book.log);
        let gone = book.release(&down.r, how);
        book.directory(&down.r, how, whole);
        unlink(&down.r, &gone);
        prop_assert_eq!(from_file(&down.r, &book.log), book.from);
        down.r.clock.advance(Duration::from_secs(how.down));
        let seed = seed_through(&down.r);
        let b = down.start(false);
        let seed = seed.filter(|_| b.w.stats().ingest.start_seeded);
        let mut run = Run {
            c: b.consumer(),
            b,
            hold: None,
            unconfirmed: Vec::new(),
            book,
        };
        run.book.paused = None;
        let resyncs = run.take(0);
        let d = run.b.s.stats().delivery;
        prop_assert_eq!(d.refresh_errors, 0);
        if run
            .book
            .released
            .is_some_and(|p| model_pos(p) > run.book.from.start.at)
        {
            prop_assert_eq!(&run.book.got, &[]);
            prop_assert_eq!(d.transitions_not_replayed, 1);
            let mut states = resyncs.iter().flat_map(|r| &r.gates);
            prop_assert!(states.all(|g| g.set_by.is_none()), "{:?}", resyncs);
            run.book.reach.past += 1;
            let reach = run.book.reach;
            drop(run.c);
            block_on(run.b.s.shutdown()).unwrap();
            return Ok((None, reach));
        }
        prop_assert_eq!((d.transitions_not_replayed, d.gates_reseeded), (0, 0));
        prop_assert_eq!(d.checkpoint_mismatch, 0);
        run.book.met(seed);
        let reach = run.book.reach;
        Ok((Some(run), reach))
    }
}

/// Runs a history of two gates watched from the start, each leg's run checked against the model, and the last start's.
/// `unwritten`: nothing is confirmed and no cursor file written from the first watch to the first stop, where that is
/// a kill.
fn follow(
    watched: [usize; 2],
    facts: bool,
    unwritten: bool,
    legs: &[Leg],
) -> Result<Reach, TestCaseError> {
    let mut run = Run::new();
    if facts {
        let gauges = Select::Ids(run.book.gauges.to_vec());
        block_on(run.c.route(Funnel::facts(gauges))).unwrap();
    }
    run.values([20.0, 20.0]);
    if unwritten && legs[0].restart.kill {
        run.hold = Some(Hold::new(&run.b.r.dir, Point::DeliverThread));
    }
    for k in watched {
        run.watch(k);
    }
    let mut reach = Reach::default();
    for l in legs {
        let (next, met) = run.leg(l)?;
        reach = met;
        match next {
            Some(r) => run = r,
            None => return Ok(reach),
        }
    }
    run.take(usize::MAX);
    run.values([60.0, 60.0]);
    run.op(&Op::Tick(61));
    run.take(0);
    run.stop(false)?;
    Ok(reach)
}

#[test]
fn replayed_transitions_have_the_ids_and_order_the_model_judges_over_a_restart_a_seal_a_release_and_a_compaction()
 {
    // At most 2,000 histories: the deep job's 30-minute limit. 1,024 take over four minutes unoptimised.
    let cases = ProptestConfig::default().cases.min(2_000);
    let mut runner = TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let total = RefCell::new(Reach::default());
    let histories = (
        [0usize..5, 0usize..5],
        any::<bool>(),
        prop::bool::weighted(0.4),
        prop::collection::vec(leg(), 1..4),
    );
    let ran = runner.run(&histories, |(watched, facts, unwritten, legs)| {
        *total.borrow_mut() += follow(watched, facts, unwritten, &legs)?;
        Ok(())
    });
    ran.unwrap_or_else(|e| panic!("{e}"));
    let t = total.into_inner();
    eprintln!("{t:?} over {cases} histories");
    if cases >= 64 {
        // Too few of the rarer starts in a short run to ask more of it.
        let rare = |least, short| if cases >= 512 { least } else { short };
        for (met, least) in [
            (t.seeded, cases / 2),
            (t.none_above, cases / 8),
            (t.timers_below, cases / 4),
            (t.after_label, cases / 8),
            (t.compactions, cases / 4),
            (t.released, rare(cases / 8, cases / 64)),
            (t.past, rare(cases / 8, cases / 64)),
            (t.inside, rare(cases / 32, 0)),
            (t.no_checkpoint, rare(cases / 16, cases / 64)),
        ] {
            assert!(met >= least, "{t:?} over {cases} histories");
        }
    }
}

/// Q-13655: with every sealed segment released, a start from the log records the prefix as a lost range.
#[test]
fn a_released_prefix_recorded_lost_while_its_copy_is_live_reseeds_no_gate() {
    let emit = Op::Emit {
        gauge: 0,
        dt: 0,
        v: 0.0,
        ahead: 0,
        more: vec![],
    };
    let quiet = vec![Op::Tick(21), Op::Route(true), Op::Note(5), Op::Tick(14)];
    let leg = Leg {
        blocks: vec![([0.0, 0.0], vec![emit]), ([0.0, 0.0], quiet)],
        confirm: 1,
        restart: Restart {
            kill: true,
            down: 0,
            compact: true,
            release: Release::Below,
            directory: Some(0),
        },
    };
    let reach = follow([0, 0], false, false, &[leg]).unwrap();
    assert_eq!((reach.released, reach.seeded), (1, 0));
}
