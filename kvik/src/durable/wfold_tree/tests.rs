//! The deliverer's window folds fed by the tree against the same windows from the facts and from the reference model.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use kvik_model as km;
use kvik_tree as kt;
use kvik_tree::set::{DAY, QUARTER};

use super::{TreeSeat, TreeSource};
use crate::durable::deliver::{Deliverer, IDLE_READ_AT_OPEN};
use crate::durable::tree::Job;
use crate::durable::tree::dirty::{BOUNDS_AT_OPEN, DAYS_MAX, KEYS_MAX, WORK_MAX};
use crate::durable::tree::job::pace::RELEASED_AT_SCAN;
use crate::durable::tree::job::{HAND_STEPPED_AT_OPEN, INTERVAL, STEP_WORK};
use crate::durable::tree::tests::{Store, found_loss, later, open_with, wait};
use crate::fold;
use crate::series::{ChangedAtKind, Kind, SeriesSpec, StateValues, ValueType};
use crate::time::Timestamp;
use crate::types::{Intent, Quality, Reading, SeriesId, Value};
use crate::wfold::{Evaluated, SEED_READ_MAX, Source, Sourced};

mod generated;
mod losses;

const S: i64 = 1_000_000_000;
const HOUR: i64 = 3_600 * S;

const GAUGE: usize = 0;
const VERSIONED: usize = 1;
const SWITCH: usize = 2;

/// A key's facts in order, `(changed_at, value, of good quality)`. Repeats of any of them are not recorded, unless
/// revised (spec §2.4).
type Facts = Vec<(Option<u64>, Value, bool)>;

/// A store whose tree job only the test steps and whose deliverer only the test makes read.
struct Rig {
    st: Store,
    ids: [SeriesId; 3],
    facts: BTreeMap<(u32, i64), Facts>,
    /// `(keys, days, work)` bounds of the dirty set at each open.
    bounds: (usize, usize, usize),
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.st.w.shutdown();
    }
}

fn opening<T>(bounds: (usize, usize, usize), f: impl FnOnce() -> T) -> T {
    IDLE_READ_AT_OPEN.set(Some(Duration::from_secs(86_400)));
    BOUNDS_AT_OPEN.set(Some(bounds));
    let out = f();
    BOUNDS_AT_OPEN.set(None);
    IDLE_READ_AT_OPEN.set(None);
    out
}

const WIDE: (usize, usize, usize) = (KEYS_MAX, DAYS_MAX, WORK_MAX);

impl Rig {
    fn new(name: &str) -> Rig {
        Rig::bounded(name, WIDE)
    }

    fn bounded(name: &str, bounds: (usize, usize, usize)) -> Rig {
        let st = opening(bounds, || Store::new_hand(&format!("wfold-{name}")));
        let each = Duration::from_secs(30);
        let gauge = Kind::Gauge {
            value: ValueType::F64,
        };
        let versioned = SeriesSpec::new("a/b/v", gauge, "W")
            .expected_interval(each)
            .staleness(Duration::from_secs(1_000))
            .versioned(ChangedAtKind::Version);
        let switch = Kind::State {
            values: StateValues::Bool,
        };
        let switch = SeriesSpec::new("a/b/s", switch, "")
            .expected_interval(each)
            .staleness(Duration::from_secs(4_000));
        let ids = [
            st.id,
            st.w.define(&versioned).unwrap(),
            st.w.define(&switch).unwrap(),
        ];
        Rig {
            st,
            ids,
            facts: BTreeMap::new(),
            bounds,
        }
    }

    fn now(&self) -> i64 {
        self.st.clock.wall().0
    }

    fn advance(&self, d: i64) {
        self.st
            .clock
            .advance(Duration::from_nanos(u64::try_from(d).unwrap()));
    }

    /// Emits readings of series `k` at `(ago, code)`; a code above 230 is of bad quality, and gives a versioned fact
    /// its rank.
    fn emit(&mut self, k: usize, intent: Intent, readings: &[(i64, u8)]) {
        let (now, id) = (self.now(), self.ids[k]);
        let mut rs = Vec::new();
        for &(ago, code) in readings {
            let v = match k {
                SWITCH => Value::Bool(code.is_multiple_of(2)),
                _ => Value::F64(f64::from(code) / 4.0),
            };
            let mut r = Reading::new(id, Timestamp(now - ago), v.clone());
            let mut rank = None;
            if k == VERSIONED {
                rank = Some(u64::from(code) + 1);
                r = r.changed_at(u64::from(code) + 1);
            }
            if code > 230 {
                r.quality = Quality::Bad;
            }
            rs.push(r);
            let fact = (rank, v, code <= 230);
            let held = self.facts.entry((id.0, now - ago)).or_default();
            if intent == Intent::Revise || !held.contains(&fact) {
                held.push(fact);
            }
        }
        wait(self.st.w.emit(&rs, intent, true).unwrap());
    }

    /// A reading in every `every`th quarter-hour of the days that began `days` ago, a call a day, oldest first.
    fn late(&mut self, k: usize, days: std::ops::RangeInclusive<i64>, every: usize, code: u8) {
        for d in days.rev() {
            let rs: Vec<(i64, u8)> = (1..=96i64)
                .rev()
                .step_by(every)
                .map(|i| ((d - 1) * DAY + i * QUARTER - 7 * S, code ^ (i % 16) as u8))
                .collect();
            self.emit(k, Intent::Normal, &rs);
        }
    }

    fn job(&self) -> Arc<Job> {
        self.st.w.tree.clone().expect("a tree job")
    }

    /// Steps the job until it rests, a checkpoint and its maintenance being due.
    fn checkpoint(&self) {
        assert_eq!(self.checkpointed(), None);
    }

    /// [`Rig::checkpoint`], or why it failed.
    fn checkpointed(&self) -> Option<String> {
        self.st.w.reader().unwrap();
        self.job()
            .step(self.st.synced(), later(2 * INTERVAL), false);
        self.job().behind()
    }

    fn reopen(&mut self) {
        let _ = self.st.w.shutdown();
        opening(self.bounds, || {
            HAND_STEPPED_AT_OPEN.set(true);
            self.st.w = open_with(&self.st.fs, &self.st.clock, &self.st.dir, true);
            HAND_STEPPED_AT_OPEN.set(false);
        });
    }

    /// The first step after an open: the files started and the log above K scanned.
    fn start(&self) {
        self.job()
            .step(self.st.synced(), later(Duration::ZERO), false);
    }

    /// The deliverer, once it has taken every batch acknowledged: the first of a segment waits for the mark (Q-630).
    fn on<R>(&self, f: impl FnOnce(&mut Deliverer) -> R) -> R {
        self.st.synced();
        self.untaken(|d| f(d), true)
    }

    fn untaken<R>(&self, f: impl FnOnce(&mut Deliverer) -> R, pump: bool) -> R {
        self.st.w.hub.as_ref().unwrap().run(|d, c| {
            if pump {
                d.pump(c);
            }
            f(d)
        })
    }

    fn model(&self, k: usize, width: i64, now: i64) -> km::summary::Node {
        let id = self.ids[k].0;
        let p = {
            let d = crate::durable::lock(&self.st.w.decider);
            crate::durable::windows::params(&d.registry.get(id).unwrap().def)
        };
        let all: Vec<(i64, km::types::Value)> = self
            .facts
            .range((id, i64::MIN)..=(id, i64::MAX))
            .filter_map(|((_, t), facts)| {
                // The last of the highest rank.
                let (_, v, good) = facts.iter().max_by_key(|f| f.0)?;
                let v = match v {
                    Value::F64(x) => km::types::Value::Num(*x),
                    Value::Bool(b) => km::types::Value::Bool(*b),
                    v => unreachable!("{v:?}"),
                };
                good.then_some((*t, v))
            })
            .collect();
        km::oracle::window(&p, &all, now - width, now, now)
    }

    /// Evaluates the window of series `k` as a funnel does. An evaluation not deferred is the fold of the facts and the
    /// model's window; a deferred one asked for no reading and left the evaluation marked.
    fn eval(&self, k: usize, width: i64) -> Evaluated {
        let (id, now) = (self.ids[k].0, self.now());
        let (ev, states, facts) = self.on(|d| {
            let (ev, states) = d.window_node(id, width, now);
            (ev, states, d.window_from_facts(id, width, now))
        });
        let facts = facts.expect("the facts are read");
        assert_eq!(
            fold::model_node(facts.clone(), &states),
            self.model(k, width, now)
        );
        if ev.deferred {
            assert!(width > SEED_READ_MAX);
            assert_eq!((ev.complete, ev.reopened), (false, 0));
        } else {
            assert!(ev.complete);
            assert_eq!(ev.node, facts, "series {k} width {width}");
        }
        ev
    }

    /// [`Rig::eval`] by a fold of its own.
    fn fresh(&self, k: usize, width: i64) -> Evaluated {
        self.on(|d| d.drop_folds());
        self.eval(k, width)
    }

    /// The tree's answer for `[from, to)` of series `k`.
    fn node(&self, k: usize, from: i64, to: i64) -> Option<kt::Node> {
        let (id, now) = (self.ids[k].0, self.now());
        self.on(|d| source(d, id, now).node(id, from, to))
    }
}

/// Has no facts to give.
struct NoFacts;

impl Source for NoFacts {
    fn readings(&mut self, _: u32, from: i64, to: i64) -> Sourced {
        panic!("read [{from}, {to})")
    }
}

fn source(d: &Deliverer, id: u32, now: i64) -> TreeSource<'_, NoFacts> {
    let p = km::summary::Params::new(km::types::Kind::Gauge, None);
    let p = km::summary::Params {
        expected_interval: Some(S),
        ..p
    };
    TreeSource::new(
        NoFacts,
        d.tree_seat(),
        (id, &p),
        (now - 400 * DAY, now),
        d.head(),
    )
}

fn asked(r: &Rig) -> (u64, u64) {
    r.on(|d| {
        let s: &TreeSeat = d.tree_seat().unwrap();
        (s.asked.load(Relaxed), s.cuts.load(Relaxed))
    })
}

#[test]
fn a_wide_operator_reads_stored_nodes_for_its_clean_middle() {
    let mut r = Rig::new("clean-middle");
    r.late(GAUGE, 1..=4, 1, 3);
    r.checkpoint();
    let before = asked(&r);
    let e = r.eval(GAUGE, 2 * DAY);
    // Noon to noon: three quarters, 47 hours, and reads of the first quarter, the last minute and what is ahead.
    assert_eq!((e.nodes, e.reopened), (50, 3));
    let after = asked(&r);
    assert_eq!((after.0 - before.0, after.1 - before.1), (50, 1), "one cut");
    // A held fold asks for nothing more.
    r.advance(S);
    let e = r.eval(GAUGE, 2 * DAY);
    assert_eq!((e.nodes, e.reopened), (0, 0));
    assert_eq!(asked(&r), after);
    let e = r.eval(GAUGE, 400 * DAY);
    assert!(!e.deferred && e.reopened <= 3);
    assert_eq!(asked(&r).1, after.1 + 1);
}

#[test]
fn a_dirty_quarter_hour_is_never_served_from_a_node() {
    let mut r = Rig::bounded("dirty", (4, DAYS_MAX, WORK_MAX));
    r.late(GAUGE, 1..=5, 1, 3);
    r.checkpoint();
    let day = r.now() - r.now().rem_euclid(DAY) - 2 * DAY;
    let q = day + 5 * HOUR + QUARTER;
    let ago = |r: &Rig, t: i64| r.now() - t;
    assert!(r.node(GAUGE, q, q + QUARTER).is_some());
    assert!(r.node(GAUGE, day + 5 * HOUR, day + 6 * HOUR).is_some());

    // Its own mark: it and its hour, no other.
    let at = [(ago(&r, q + 5), 99)];
    r.emit(GAUGE, Intent::Normal, &at);
    assert!(r.node(GAUGE, q, q + QUARTER).is_none());
    assert!(r.node(GAUGE, day + 5 * HOUR, day + 6 * HOUR).is_none());
    assert!(r.node(GAUGE, q - QUARTER, q).is_some());
    assert!(r.node(GAUGE, q + QUARTER, q + 2 * QUARTER).is_some());
    assert!(r.node(GAUGE, day + 6 * HOUR, day + 7 * HOUR).is_some());
    let e = r.fresh(GAUGE, 4 * DAY);
    assert!(!e.deferred);

    // Its day's: every quarter-hour of the day, one no fact named included.
    let more: Vec<(i64, u8)> = (0..5)
        .map(|i| (ago(&r, day + 10 * HOUR + i * QUARTER + 5), 98))
        .collect();
    r.emit(GAUGE, Intent::Normal, &more);
    assert!(r.st.w.dirty.sizes().0.1 > 0, "folded into a day");
    assert!(r.node(GAUGE, day, day + QUARTER).is_none());
    assert!(r.node(GAUGE, day + DAY - HOUR, day + DAY).is_none());
    assert!(r.node(GAUGE, day - HOUR, day).is_some());
    assert!(r.node(GAUGE, day + DAY, day + DAY + HOUR).is_some());
    let e = r.fresh(GAUGE, 4 * DAY);
    assert!(!e.deferred, "one day is within the bound");

    // Its series'.
    r.checkpoint();
    assert!(r.node(GAUGE, q, q + QUARTER).is_some());
    let (id, at) = (r.ids[GAUGE].0, r.st.synced());
    r.st.w.dirty.rebuild(id);
    r.st.w.dirty.settle_rebuild(id, Ok(Some(at)));
    assert!(r.node(GAUGE, q, q + QUARTER).is_none());
    assert!(r.node(SWITCH, q, q + QUARTER).is_some(), "its own only");
    assert!(r.fresh(GAUGE, 4 * DAY).deferred);
}

/// The deliverer is held for an evaluation, the tree job is not: a checkpoint may clear a mark, and publish a root above
/// what the deliverer has taken, before, between and after the calls of one evaluation.
#[test]
fn a_fact_committed_or_checkpointed_around_the_cut_is_folded_once() {
    let mut r = Rig::new("around");
    r.late(GAUGE, 1..=4, 1, 3);
    r.checkpoint();
    let held = r.eval(GAUGE, 2 * DAY);
    assert!(held.nodes > 0);
    let q = r.now() - DAY;
    let id = r.ids[GAUGE].0;

    // Taken, and checkpointed once the evaluation has its cut: the cut's mark stands with the cut's root.
    r.emit(GAUGE, Intent::Normal, &[(DAY - 5 * S, 200)]);
    let now = r.now();
    r.on(|d| {
        let mut s = source(d, id, now);
        assert!(s.node(id, q + QUARTER, q + 2 * QUARTER).is_some());
        r.checkpoint();
        assert!(s.node(id, q, q + QUARTER).is_none());
        let later = source(d, id, now).node(id, q, q + QUARTER);
        assert_eq!(later.expect("clean over the new root").count, 2);
    });
    // The held fold was told of the fact, the new one has it from the node.
    assert!(!r.eval(GAUGE, 2 * DAY).deferred);
    let e = r.fresh(GAUGE, 2 * DAY);
    assert_eq!((e.nodes, e.reopened), (50, 3));

    // Committed and checkpointed, but not yet taken: the root is above the deliverer's position.
    r.emit(GAUGE, Intent::Normal, &[(DAY - 9 * S, 201)]);
    r.checkpoint();
    r.untaken(
        |d| {
            assert!(source(d, id, now).node(id, q, q + QUARTER).is_none());
            let other = source(d, id, now).node(id, q - HOUR, q);
            assert!(other.is_none(), "nor any other from that root");
            d.drop_folds();
            let (e, _) = d.window_node(id, 2 * DAY, now);
            assert!(e.deferred && e.reopened == 0);
        },
        false,
    );
    let e = r.eval(GAUGE, 2 * DAY);
    assert_eq!((e.nodes, e.reopened), (50, 3), "taken, the root serves");
}

#[test]
fn a_damaged_part_is_declined_and_the_window_still_equals_the_facts() {
    let mut r = Rig::new("damaged");
    r.late(GAUGE, 1..=6, 1, 3);
    r.checkpoint();
    let whole = r.fresh(GAUGE, 5 * DAY);
    let root = {
        let d = r.st.w.dirty.dirty_in(r.ids[GAUGE].0, 0, 1).unwrap();
        d.root
    };
    let day = r.now() - r.now().rem_euclid(DAY) - 2 * DAY;
    let part = root
        .parts
        .iter()
        .find(|p| p.period_start == day && p.period_len == DAY as u64)
        .expect("a part of the day");
    let path =
        r.st.dir
            .join(kvik_tree::write::DIR)
            .join(kvik_tree::write::part_name(
                root.header.generation,
                part.file_id,
            ));
    // Reopened, since the part is held open and its blocks are kept.
    r.reopen();
    let fs = r.st.fs.clone();
    let f = kvik_log::fs::Fs::open(&fs, &path, kvik_log::fs::OpenMode::ReadWrite).unwrap();
    let mut b = [0u8];
    f.read_at(&mut b, part.byte_len / 2).unwrap();
    f.write_at(&[b[0] ^ 0x5a], part.byte_len / 2).unwrap();
    r.start();
    let e = r.fresh(GAUGE, 5 * DAY);
    assert!(!e.deferred, "one day is within the bound");
    assert_eq!(e.nodes + 24, whole.nodes, "the day's hours are read");
    assert!(r.node(GAUGE, day, day + HOUR).is_none());
    assert!(r.node(GAUGE, day - HOUR, day).is_some());
}

#[test]
fn a_wide_operator_on_a_new_store_is_served_before_its_first_checkpoint() {
    let mut r = Rig::new("new-store");
    r.emit(
        GAUGE,
        Intent::Normal,
        &[(3 * HOUR, 5), (2 * HOUR, 6), (S, 7)],
    );
    for width in [30 * DAY, 400 * DAY] {
        let e = r.eval(GAUGE, width);
        assert!(!e.deferred && e.nodes > 0, "{width}");
    }
}

#[test]
fn a_window_is_deferred_while_the_tree_is_missing_and_served_once_it_is_back() {
    let wide = 3 * DAY;
    let mut r = Rig::bounded("missing", (32, DAYS_MAX, WORK_MAX));
    r.late(GAUGE, 1..=4, 1, 3);
    r.checkpoint();
    assert!(!r.eval(GAUGE, wide).deferred);

    // A start whose scan has not run.
    r.emit(GAUGE, Intent::Normal, &[(30 * HOUR, 9)]);
    r.reopen();
    assert!(r.eval(GAUGE, wide).deferred);
    assert!(!r.eval(GAUGE, DAY).deferred, "a day is read");
    r.start();
    assert!(!r.eval(GAUGE, wide).deferred);

    // A start that discards the tree, until the backfill has come back over the window.
    r.reopen();
    RELEASED_AT_SCAN.set(true);
    r.start();
    RELEASED_AT_SCAN.set(false);
    assert!(r.eval(GAUGE, wide).deferred);
    r.checkpoint();
    assert!(!r.eval(GAUGE, wide).deferred);

    // The series marked for a rebuild, then under an open floor, a unit a step.
    let (id, at) = (r.ids[GAUGE].0, r.st.synced());
    r.st.w.dirty.rebuild(id);
    r.st.w.dirty.settle_rebuild(id, Ok(Some(at)));
    assert!(r.fresh(GAUGE, wide).deferred);
    r.job().unit_cost(Some(STEP_WORK));
    later(2 * INTERVAL);
    let mut open = 0;
    for _ in 0..200 {
        r.job()
            .step(r.st.synced(), later(Duration::from_secs(1)), false);
        let root = r.st.w.dirty.dirty_in(id, 0, 1).unwrap().root;
        if root.floors.iter().any(|f| f.rebuilding) {
            open += 1;
            assert!(r.fresh(GAUGE, wide).deferred);
        }
        if r.job().in_hand().is_none() {
            break;
        }
    }
    r.job().unit_cost(None);
    assert!(open > 0, "the open floor was seen");
    assert!(!r.eval(GAUGE, wide).deferred);

    // A storm over the window, folded to day marks: the held fold keeps its place.
    r.late(GAUGE, 1..=4, 1, 40);
    assert!(r.st.w.dirty.sizes().0.1 >= 2);
    assert!(r.eval(GAUGE, wide).deferred);
    r.checkpoint();
    let e = r.eval(GAUGE, wide);
    assert!(!e.deferred && e.nodes > 0);
}

/// Steps the job a unit a time from a step that puts `task` in hand until it is done, `during` called after each step
/// that leaves it so.
fn through(r: &Rig, task: &str, first: Duration, mut during: impl FnMut()) -> u32 {
    r.job().unit_cost(Some(STEP_WORK));
    later(first);
    let mut steps = 0;
    for _ in 0..500 {
        r.job()
            .step(r.st.synced(), later(Duration::from_secs(1)), false);
        if r.job().in_hand() == Some(task) {
            steps += 1;
            during();
        } else if steps > 0 {
            break;
        }
    }
    r.job().unit_cost(None);
    steps
}

/// Q-12932: until its last piece the set lacks marks for facts above K, and a node without them would be served.
#[test]
fn a_wide_window_is_deferred_until_the_start_scan_has_read_its_last_piece() {
    let mut r = Rig::new("scan-in-hand");
    r.late(GAUGE, 1..=4, 1, 3);
    r.checkpoint();
    let q = r.now() - DAY;
    // Several pieces, the marked fact in the last.
    r.late(SWITCH, 1..=4, 1, 1);
    r.emit(GAUGE, Intent::Normal, &[(DAY - 5 * S, 200)]);
    // Too dear for the stop to checkpoint them.
    r.job().unit_cost(Some(Duration::from_secs(1)));
    r.reopen();
    let steps = through(&r, "scan", Duration::ZERO, || {
        assert!(r.node(GAUGE, q, q + QUARTER).is_none());
        assert!(r.eval(GAUGE, 3 * DAY).deferred);
    });
    assert!(steps > 0, "the scan was seen in hand");
    assert!(r.node(GAUGE, q, q + QUARTER).is_none(), "marked");
    assert!(r.node(GAUGE, q - QUARTER, q).is_some());
    assert!(!r.eval(GAUGE, 3 * DAY).deferred);
}

/// Q-12932: the checkpoint that answers a loss discards the tree in its first step.
#[test]
fn a_tree_discarded_for_a_loss_answers_nothing_until_it_is_written_again() {
    let mut r = Rig::new("loss");
    r.late(GAUGE, 1..=4, 1, 3);
    r.checkpoint();
    assert!(!r.fresh(GAUGE, 3 * DAY).deferred);
    found_loss(&r.st, 1, 1);
    r.emit(GAUGE, Intent::Normal, &[(5 * S, 9)]);
    let steps = through(&r, "checkpoint", 2 * INTERVAL, || {
        assert!(r.fresh(GAUGE, 3 * DAY).deferred);
    });
    assert!(steps > 0, "the checkpoint was seen in hand");
    r.checkpoint();
    assert!(!r.fresh(GAUGE, 3 * DAY).deferred);
}

/// The format lets a stale entry hold a node (T.9), though no writer here makes one.
#[test]
fn a_stale_entry_is_not_answered_with_or_without_a_node() {
    use kvik_tree::part::{Class, Entry, Part, Run, write_part};
    use kvik_tree::root::{Covered, Root};
    use kvik_tree::write::part_name;

    let kind = kt::Kind::Gauge;
    let np = kt::Params::new(kind, None);
    let node = |i: i64| {
        let q = i * QUARTER;
        kt::fold(&np, q, q + QUARTER, &[(q + 1, kt::Value::F64(1.0))])
    };
    let entry = |i, stale, node| Entry {
        start: i * QUARTER,
        stale,
        as_of: Default::default(),
        node,
    };
    let header = |kind| kvik_log::header::FileHeader::new(kind, 1, 1, 0, [7; 16]);
    let part = Part {
        header: header(kvik_tree::part::KIND),
        seq: 1,
        class: Class::Delta,
        period_start: 0,
        period_len: DAY as u64,
        through: Default::default(),
        levels: kvik_tree::LEVELS.to_vec(),
        runs: vec![Run {
            series: 1,
            level: super::LEVEL,
            entries: vec![
                entry(0, false, Some(node(0))),
                entry(1, true, Some(node(1))),
                entry(2, true, None),
                entry(3, false, None),
            ],
        }],
    };
    let (listed, bytes) = write_part(&part, Vec::new()).unwrap();
    let fs = Arc::new(crate::env::MemFs::new());
    let dir = std::path::Path::new("tree-unit/stale-entry");
    let tree = dir.join(kvik_tree::write::DIR);
    {
        use kvik_log::fs::{Fs, OpenMode};
        fs.create_dir_all(&tree).unwrap();
        let f = fs
            .open(
                &tree.join(part_name(1, listed.file_id)),
                OpenMode::CreateNew,
            )
            .unwrap();
        f.write_at(&bytes, 0).unwrap();
    }
    let root = Arc::new(Root {
        header: header(kvik_tree::root::KIND),
        seq: 1,
        checkpoint: Default::default(),
        lost: 0,
        reset: Default::default(),
        next_file_id: listed.file_id + 1,
        floor: 0,
        levels: kvik_tree::LEVELS.to_vec(),
        parts: vec![listed],
        covered: vec![Covered {
            level: super::LEVEL,
            from: 0,
            to: DAY,
        }],
        floors: Vec::new(),
        retired: Vec::new(),
    });
    let parts = Arc::new(std::sync::Mutex::new(super::Parts::new(1 << 20)));
    let cut = super::Cut {
        tree: super::TreeAt::of(root.clone(), fs, dir, parts),
        dirty: super::DirtyIn {
            root,
            whole: false,
            days: Vec::new(),
            quarters: Vec::new(),
        },
    };
    let day = cut.day(1, 0, kind).unwrap();
    let empty = kt::Node::empty(kind, 3 * QUARTER, 4 * QUARTER);
    assert_eq!(day[..4], [Some(node(0)), None, None, Some(empty)]);
    assert_eq!(day.iter().filter(|q| q.is_some()).count(), 94);
}

/// A value a key has returned to is a repeat, and dropped, unless it is revised (spec §2.4).
#[test]
fn a_return_to_an_earlier_value_counts_only_when_it_is_revised() {
    let mut r = Rig::new("returned-to");
    for (intent, code) in [
        (Intent::Normal, 2),
        (Intent::Normal, 3),
        (Intent::Normal, 2),
        (Intent::Revise, 2),
    ] {
        r.emit(SWITCH, intent, &[(30 * HOUR, code)]);
        r.eval(SWITCH, 2 * DAY);
        r.checkpoint();
        assert!(!r.fresh(SWITCH, 2 * DAY).deferred);
    }
}

/// A deferred evaluation has no value and marks the evaluation unchecked, at the seam the funnels call.
#[test]
fn a_deferred_window_has_no_value_and_marks_the_evaluation() {
    let mut r = Rig::new("no-value");
    r.late(GAUGE, 1..=3, 1, 3);
    r.checkpoint();
    r.reopen();
    let (id, now) = (r.ids[GAUGE].0, r.now());
    let of = |aggregate| {
        let op = kvik_log::entries::RouteOperator {
            aggregate,
            state: (aggregate == 10).then_some(kvik_log::entries::StateArg::Bool(true)),
            width: 2 * DAY,
        };
        r.on(|d| d.marked_window_value(id, &op, now))
    };
    // Every aggregate: a count of nothing would be 0, a value that moves a condition.
    for aggregate in 1..=10 {
        let (v, unchecked) = of(aggregate);
        assert_eq!((v.value, v.coverage, unchecked), (None, 0, true));
    }
    r.start();
    for aggregate in [1, 6] {
        let (v, unchecked) = of(aggregate);
        assert!(v.value.is_some() && v.coverage > 0 && !unchecked);
    }
}

/// No source but the funnels' own is given the tree: a gate's window is judged and replayed from facts, and so is one
/// whose fold was shed.
#[test]
fn a_replay_never_asks_the_tree() {
    use crate::consume::{Select, Start};
    use crate::durable::tests::block_on;
    let clock = crate::env::ManualClock::new("2026-01-05T12:00:00Z".parse().unwrap());
    let mut env = crate::env::Env::test(clock.clone());
    env.fs = Arc::new(crate::env::MemFs::new());
    env.background_timers = false;
    let config = crate::config::StoreConfig::new("tree-unit/wfold-replay", "Etc/UTC")
        .create_if_missing(true)
        .env(env);
    let s = block_on(crate::Store::open(config.clone())).unwrap();
    let spec = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .expected_interval(Duration::from_secs(5));
    let id = block_on(s.define_series(spec)).unwrap();
    let c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let input = crate::Input::window(id, Duration::from_secs(6 * 3_600), crate::Aggregate::Avg)
        .min_coverage(0);
    let gate = crate::Gate::levels(input, [crate::Level::above(70.0).clear(65.0)]);
    block_on(c.watch("g", gate)).unwrap();
    let put = |s: &crate::Store, v: f64| {
        let r = Reading::new(id, clock.wall(), Value::F64(v));
        block_on(s.emit(&[r])).unwrap();
    };
    let seat = |s: &crate::Store, f: &dyn Fn(&mut Deliverer)| {
        s.writer().unwrap().hub.as_ref().unwrap().run(|d, _| {
            f(d);
            let folds = d.gate_fold_counts().0;
            let asked = d.tree_seat().expect("a tree").asked.load(Relaxed);
            (folds, asked)
        })
    };
    for v in 0..20 {
        clock.advance(Duration::from_secs(1_800));
        put(&s, f64::from(v) * 10.0);
        s.tick().unwrap();
    }
    assert_eq!(seat(&s, &|_| ()), (1, 0));
    seat(&s, &|d| assert!(d.shed_largest(), "a fold to shed"));
    for v in 0..4 {
        clock.advance(Duration::from_secs(60));
        put(&s, f64::from(v));
        s.tick().unwrap();
    }
    assert_eq!(seat(&s, &|_| ()).1, 0, "judged after its fold was shed");
    // Nothing was confirmed: the next start judges the kept log again.
    drop(c);
    block_on(s.shutdown()).unwrap();
    drop(s);
    let s = block_on(crate::Store::open(config)).unwrap();
    let mut c = block_on(s.consumer("c", Start::Now, Select::None)).unwrap();
    let mut replayed = 0;
    while let Some(d) = c.try_next().unwrap() {
        replayed += u32::from(d.flags.replayed);
        block_on(c.confirm(d.id)).unwrap();
    }
    assert!(replayed > 0, "a transition was replayed");
    assert_eq!(seat(&s, &|_| ()), (1, 0));
    // The same seat does answer the funnels.
    let now = clock.wall().0;
    let (_, asked) = seat(&s, &|d| {
        d.window_node(id.0, 6 * HOUR, now);
    });
    assert!(asked > 0);
}
