//! Invariant T7 (design 7.1b section 4): a chart through the tree equals the one from facts, for every kind and
//! timing, step and edge, with quarter-hours dirty in the stretch, uncovered, in damaged parts or past the credit
//! limit; at whole-minute steps with and without the minute level (Q-2071).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kvik_log::fs::{Fs, OpenMode};
use kvik_tree::part::Part;
use kvik_tree::read::newest_root;
use kvik_tree::root::{Covered, Root};
use kvik_tree::set::{Policy, merge, next_root, plan};
use kvik_tree::write::{DIR, Identity, Opening, TreeFiles, part_name, root_name};
use proptest::prelude::*;

use super::tests::{open, open_hand, open_with, wait};
use crate::durable::reader::DurableReader;
use crate::durable::windows::nodes::{MINUTES_USED, NODES_USED};
use crate::durable::{Writer, buckets_of, windows};
use crate::env::{ManualClock, MemFs};
use crate::read::{ChartData, Resolution};
use crate::series::{IntervalLength, Kind, SeriesSpec, StateValues, Timing, ValueType};
use crate::time::{TimeRange, Timestamp};
use crate::types::{Intent, Quality, Reading, SeriesId, Value};

mod blocks;
mod calendar_reads;
mod generated;
mod job_levels;
mod levels;
mod limits;
mod minutes;
mod window_reads;

const S: i64 = 1_000_000_000;
const MIN: i64 = 60 * S;
const HOUR: i64 = 60 * MIN;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shape {
    Gauge,
    Counter,
    Named,
    Bool,
    Text,
    Observed,
    Scheduled,
}

const SHAPES: [Shape; 7] = [
    Shape::Gauge,
    Shape::Counter,
    Shape::Named,
    Shape::Bool,
    Shape::Text,
    Shape::Observed,
    Shape::Scheduled,
];

/// An expected interval that stores the 15-minute level only (spec §5.1 density rule).
const QUARTERS_ONLY: Duration = Duration::from_secs(30);
/// One that stores the minute level as well.
const WITH_MINUTES: Duration = Duration::from_secs(5);

fn spec(shape: Shape, every: Duration) -> SeriesSpec {
    let f64 = ValueType::F64;
    let interval = Kind::Interval {
        value: f64,
        length: IntervalLength::Fixed {
            d: Duration::from_secs(60),
            phase: Duration::ZERO,
        },
    };
    let (kind, name) = match shape {
        Shape::Gauge => (Kind::Gauge { value: f64 }, "g"),
        Shape::Counter => (Kind::Counter { value: f64 }, "c"),
        Shape::Named => (
            Kind::State {
                values: StateValues::Named(vec!["a".into(), "b".into(), "c".into()]),
            },
            "n",
        ),
        Shape::Bool => (
            Kind::State {
                values: StateValues::Bool,
            },
            "b",
        ),
        Shape::Text => (Kind::Text, "t"),
        Shape::Observed => (interval.clone(), "o"),
        Shape::Scheduled => (interval, "s"),
    };
    let s = SeriesSpec::new(format!("x/y/{name}"), kind, "u")
        .expected_interval(every)
        .staleness(Duration::from_secs(150));
    if shape == Shape::Scheduled {
        s.timing(Timing::Scheduled)
    } else {
        s
    }
}

fn value(shape: Shape, code: u8, at: i64) -> Value {
    match shape {
        Shape::Gauge | Shape::Observed | Shape::Scheduled => {
            Value::F64(f64::from(code % 40) * 0.25)
        }
        // Rises with time, and falls back for some codes: a reset.
        Shape::Counter if code.is_multiple_of(11) => Value::F64(f64::from(code % 5)),
        Shape::Counter => Value::F64((at / MIN) as f64 * 0.5 + f64::from(code % 3)),
        Shape::Named => Value::State(u16::from(code % 3)),
        Shape::Bool => Value::Bool(code.is_multiple_of(2)),
        Shape::Text => Value::Text(format!("v{}", code % 4)),
    }
}

struct Rig {
    fs: MemFs,
    clock: ManualClock,
    dir: PathBuf,
    w: Arc<Writer>,
    ids: Vec<(SeriesId, Shape)>,
    /// Whether every open gives the tree job to the test to step (Q-2880), so that no root `kvik-maint` publishes
    /// races the roots the test writes (Q-3185).
    hand: bool,
    /// The model store, fed every emit, when a test compares against it.
    model: Option<crate::Store>,
}

impl Drop for Rig {
    /// Q-2132: a failing generated case drops its rig at every shrink step, and a writer left running holds its
    /// threads and its in-memory files.
    fn drop(&mut self) {
        let _ = self.w.shutdown();
    }
}

impl Rig {
    fn new(name: &str) -> Self {
        Rig::new_in(name, false, QUARTERS_ONLY)
    }

    /// A rig for a test that writes roots or parts itself ([`Rig::narrow`], [`Rig::publish`], [`Rig::damage`]).
    fn new_hand(name: &str) -> Self {
        Rig::new_in(name, true, QUARTERS_ONLY)
    }

    fn new_in(name: &str, hand: bool, every: Duration) -> Self {
        Rig::new_at(name, hand, every, "2026-01-05T12:00:00Z")
    }

    fn new_at(name: &str, hand: bool, every: Duration, start: &str) -> Self {
        let fs = MemFs::new();
        let clock = ManualClock::new(start.parse().unwrap());
        let dir = PathBuf::from(format!("tree-reads/{name}"));
        let w = if hand {
            open_hand(&fs, &clock, &dir)
        } else {
            open(&fs, &clock, &dir)
        };
        let ids = SHAPES
            .iter()
            .map(|&s| (w.define(&spec(s, every)).unwrap(), s))
            .collect();
        Rig {
            fs,
            clock,
            dir,
            w,
            ids,
            hand,
            model: None,
        }
    }

    fn now(&self) -> i64 {
        self.clock.wall().0
    }

    /// Emits, per series, readings at `(nanoseconds before now, code)`; codes above 230 are of bad quality, and
    /// interval readings are moved onto their minute.
    fn emit(&self, intent: Intent, readings: &[(i64, u8)]) {
        let now = self.now();
        let mut rs = Vec::new();
        for &(id, shape) in &self.ids {
            for &(ago, code) in readings {
                let mut t = now - ago;
                if matches!(shape, Shape::Observed | Shape::Scheduled) {
                    t -= t.rem_euclid(MIN);
                }
                let mut r = Reading::new(id, Timestamp(t), value(shape, code, t));
                if code > 230 {
                    r.quality = Quality::Bad;
                }
                rs.push(r);
            }
        }
        rs.sort_by_key(|r| (r.t, r.series));
        rs.dedup_by_key(|r| (r.t, r.series));
        if let Some(m) = &self.model {
            crate::durable::tests::block_on(m.emit_with(&rs, intent)).unwrap();
        }
        wait(self.w.emit(&rs, intent, true).unwrap());
    }

    fn advance(&self, d: i64) {
        self.clock.advance(Duration::from_nanos(d as u64));
    }

    /// A clean shutdown once the reader has read up to the mark, so that it checkpoints (Q-2580), then a start.
    fn checkpoint(&mut self) {
        self.restart(true);
    }

    /// A clean shutdown once the reader has read up to the mark, then a start with the tree on or off.
    fn restart(&mut self, tree: bool) {
        self.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
        self.w.shutdown().unwrap();
        self.w = if self.hand && tree {
            open_hand(&self.fs, &self.clock, &self.dir)
        } else {
            open_with(&self.fs, &self.clock, &self.dir, tree)
        };
    }

    fn reader(&self) -> Arc<DurableReader> {
        self.w.reader().unwrap()
    }

    fn newest_root(&self) -> Root {
        newest_root(&self.fs, &self.dir, |_| true).expect("a root")
    }

    /// Publishes a copy of the newest root covering only `covered`, as a later root.
    fn narrow(&self, mut covered: Vec<Covered>) {
        let mut r = self.newest_root();
        covered.sort_by_key(|c| (c.level, c.from));
        r.covered = covered;
        self.publish(r);
    }

    /// Publishes `r` as the root after the newest on disk.
    fn publish(&self, mut r: Root) {
        r.seq = self.newest_root().seq + 1;
        r.header.file_id = r.seq;
        self.write(&root_name(r.seq), &r.encode().unwrap());
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let f = self
            .fs
            .open(&self.dir.join(DIR).join(name), OpenMode::CreateNew)
            .unwrap();
        f.write_at(bytes, 0).unwrap();
    }

    /// Flips one byte in the middle of a part the newest root lists.
    fn damage(&self, k: usize) {
        let r = self.newest_root();
        let p = r.parts[k % r.parts.len()];
        let path = self
            .dir
            .join(DIR)
            .join(part_name(r.header.generation, p.file_id));
        let f = self.fs.open(&path, OpenMode::ReadWrite).unwrap();
        let at = p.byte_len / 2;
        let mut b = [0u8];
        f.read_at(&mut b, at).unwrap();
        f.write_at(&[b[0] ^ 0x5a], at).unwrap();
    }
}

fn resolutions() -> Vec<Resolution> {
    let step = |m: u64| Resolution::Step(Duration::from_secs(m * 60));
    vec![
        Resolution::Auto { max_points: 40 },
        Resolution::Auto { max_points: 700 },
        Resolution::Auto {
            max_points: 100_000,
        },
        step(15),
        step(45),
        step(60),
        step(240),
        step(1_440),
        step(7),
        step(1),
        step(2),
        step(5),
        step(10),
        step(20),
    ]
}

/// The step `res` gives over `[a, b)`.
fn step_of(res: Resolution, a: i64, b: i64) -> i64 {
    match res {
        Resolution::Auto { max_points } => crate::rules::auto_step(a, b, max_points),
        Resolution::Step(d) => d.as_nanos() as i64,
    }
}

/// Charts of every series over `ranges` at every resolution, through the tree and from facts, compared; returns the
/// stored nodes the tree reads used.
fn assert_t7(rig: &Rig, ranges: &[(i64, i64)]) -> u64 {
    assert_t7_on(&rig.reader(), rig, ranges)
}

fn assert_t7_on(r: &Arc<DurableReader>, rig: &Rig, ranges: &[(i64, i64)]) -> u64 {
    assert_t7_at(r, rig, ranges, &resolutions())
}

/// [`assert_t7_on`] at `resolutions`; T-min-2: a step on the quarter-hours uses no minute node.
fn assert_t7_at(
    r: &Arc<DurableReader>,
    rig: &Rig,
    ranges: &[(i64, i64)],
    resolutions: &[Resolution],
) -> u64 {
    let ids: Vec<SeriesId> = rig.ids.iter().map(|(id, _)| *id).collect();
    let before = NODES_USED.with(std::cell::Cell::get);
    for &(a, b) in ranges {
        let range = TimeRange::new(Timestamp(a), Timestamp(b));
        for &res in resolutions {
            r.no_tree.store(true, std::sync::atomic::Ordering::Relaxed);
            let want = buckets_of(r, &ids, range, res);
            r.no_tree.store(false, std::sync::atomic::Ordering::Relaxed);
            let minutes = MINUTES_USED.with(std::cell::Cell::get);
            let got = buckets_of(r, &ids, range, res);
            if step_of(res, a, b) % (15 * MIN) == 0 {
                assert_eq!(
                    MINUTES_USED.with(std::cell::Cell::get),
                    minutes,
                    "{range:?} {res:?}"
                );
            }
            match (&got, &want) {
                (Ok(g), Ok(w)) => {
                    for ((g, w), (_, shape)) in g.iter().zip(w).zip(&rig.ids) {
                        assert_charts(g, w, *shape, (a, b), res);
                    }
                }
                _ => assert_eq!(format!("{got:?}"), format!("{want:?}"), "{range:?} {res:?}"),
            }
        }
    }
    NODES_USED.with(std::cell::Cell::get) - before
}

fn assert_charts(g: &ChartData, w: &ChartData, shape: Shape, range: (i64, i64), res: Resolution) {
    if let (ChartData::Buckets { buckets: gb, .. }, ChartData::Buckets { buckets: wb, .. }) = (g, w)
    {
        for (x, y) in gb.iter().zip(wb) {
            assert_eq!(x, y, "{shape:?} {range:?} {res:?}");
        }
    }
    assert_eq!(g, w, "{shape:?} {range:?} {res:?}");
}

fn ranges(now: i64) -> Vec<(i64, i64)> {
    vec![
        (now - 50 * HOUR, now + 30 * MIN),
        (now - 26 * HOUR + 7 * MIN + 3 * S, now - 2 * HOUR - 11 * S),
        (now - 3 * HOUR - 29 * MIN, now - 20 * MIN + S),
        (now - 72 * HOUR, now - 24 * HOUR),
        (now - 10 * 24 * HOUR, now + 24 * HOUR),
        (now - 50 * MIN, now),
    ]
}

/// A history over two days: readings, a checkpoint, late readings, revisions and new ones; a second checkpoint when
/// `twice`; then readings the stretch holds.
fn history(rig: &mut Rig, first: &[(i64, u8)], late: &[(i64, u8)], twice: bool) {
    rig.emit(Intent::Normal, first);
    rig.checkpoint();
    rig.advance(HOUR);
    rig.emit(Intent::Normal, late);
    let revised: Vec<(i64, u8)> = first
        .iter()
        .step_by(41)
        .map(|&(ago, c)| (ago + HOUR, c.wrapping_add(7)))
        .collect();
    rig.emit(Intent::Revise, &revised);
    if twice {
        rig.checkpoint();
    }
    rig.advance(7 * MIN + 13 * S);
    rig.emit(Intent::Normal, &[(2 * MIN, 3), (40 * S, 250), (5 * S, 9)]);
    let stretch: Vec<(i64, u8)> = late
        .iter()
        .map(|&(ago, c)| (ago + 9 * MIN, c ^ 1))
        .collect();
    rig.emit(Intent::Normal, &stretch);
}

/// Readings at gaps of 1 s to 10 minutes back from now, `n` of them.
fn spaced(gaps: &[(u16, u8)]) -> Vec<(i64, u8)> {
    let mut ago = 0;
    gaps.iter()
        .map(|&(g, c)| {
            ago += i64::from(g % 600 + 1) * S;
            (ago, c)
        })
        .collect()
}

#[test]
fn charts_through_the_tree_equal_the_fact_path_for_every_kind_step_and_edge() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        charts_through_the_tree_equal_the_fact_path_for_every_kind_step_and_edge_at(every);
    }
}

fn charts_through_the_tree_equal_the_fact_path_for_every_kind_step_and_edge_at(every: Duration) {
    let mut rig = Rig::new_in("every-kind", false, every);
    let first: Vec<(i64, u8)> = (0..2_000i64)
        .map(|k| (k * 83 * S + (k % 7) * S, (k * 37 % 251) as u8))
        .collect();
    let late: Vec<(i64, u8)> = (0..60i64)
        .map(|k| (HOUR + k * 1_931 * S, (k * 13) as u8))
        .collect();
    history(&mut rig, &first, &late, false);
    let used = assert_t7(&rig, &ranges(rig.now()));
    assert!(used > 1_000, "the tree served whole quarter-hours: {used}");
    assert!(rig.reader().tree_counts().served > 0);
}

#[test]
fn a_chart_from_inside_the_first_partial_quarter_hour_equals_the_fact_path() {
    let mut rig = Rig::new_in("least-chart", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..50i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let now = rig.now();
    assert_t7(
        &rig,
        &[(i64::MIN + 1, now), (i64::MIN + 1, i64::MIN + 2 * HOUR)],
    );
}

#[test]
fn charts_equal_the_fact_path_where_the_tree_covers_only_part_of_the_range() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        charts_equal_the_fact_path_where_the_tree_covers_only_part_of_the_range_at(every);
    }
}

fn charts_equal_the_fact_path_where_the_tree_covers_only_part_of_the_range_at(every: Duration) {
    let mut rig = Rig::new_in("uncovered", true, every);
    let first: Vec<(i64, u8)> = (0..1_500i64)
        .map(|k| (k * 101 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[(3 * HOUR, 4)], true);
    let now = rig.now();
    let q = 15 * MIN;
    let at = |t: i64| t - t.rem_euclid(q);
    rig.narrow(vec![
        Covered {
            level: 2,
            from: at(now - 40 * HOUR),
            to: at(now - 30 * HOUR),
        },
        Covered {
            level: 2,
            from: at(now - 20 * HOUR) + q,
            to: at(now - 3 * HOUR),
        },
    ]);
    let used = assert_t7(&rig, &ranges(now));
    assert!(used > 100, "covered spans served: {used}");
}

#[test]
fn a_damaged_part_sends_its_period_to_facts_and_charts_still_equal_the_fact_path() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        a_damaged_part_sends_its_period_to_facts_and_charts_still_equal_the_fact_path_at(every);
    }
}

fn a_damaged_part_sends_its_period_to_facts_and_charts_still_equal_the_fact_path_at(
    every: Duration,
) {
    let mut rig = Rig::new_in("damaged", true, every);
    let first: Vec<(i64, u8)> = (0..1_500i64)
        .map(|k| (k * 97 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.damage(0);
    assert_t7(&rig, &ranges(rig.now()));
    assert!(rig.reader().tree_counts().damaged > 0);
}

#[test]
fn a_reader_in_a_second_process_reads_the_tree_with_no_writer() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        a_reader_in_a_second_process_reads_the_tree_with_no_writer_at(every);
    }
}

fn a_reader_in_a_second_process_reads_the_tree_with_no_writer_at(every: Duration) {
    let mut rig = Rig::new_in("second", false, every);
    let first: Vec<(i64, u8)> = (0..1_500i64)
        .map(|k| (k * 89 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let charts = |r: &Arc<DurableReader>| {
        let ids: Vec<SeriesId> = rig.ids.iter().map(|(id, _)| *id).collect();
        let now = rig.now();
        buckets_of(
            r,
            &ids,
            TimeRange::new(Timestamp(now - 40 * HOUR), Timestamp(now)),
            Resolution::Auto { max_points: 200 },
        )
        .unwrap()
    };
    let want = charts(&rig.reader());
    rig.w.shutdown().unwrap();
    let mut env = crate::env::Env::test(rig.clock.clone());
    env.fs = Arc::new(rig.fs.clone());
    env.background_timers = false;
    let hour = Duration::from_secs(3_600);
    let other = Arc::new(DurableReader::open(&rig.dir, &env, hour, hour).unwrap());
    let before = NODES_USED.with(std::cell::Cell::get);
    assert_eq!(charts(&other), want);
    assert!(NODES_USED.with(std::cell::Cell::get) > before);
}

impl Rig {
    /// Every series' node parameters, from the writer's registry.
    fn node_params(&self) -> BTreeMap<u64, kvik_tree::Params> {
        let d = crate::durable::lock(&self.w.decider);
        self.ids
            .iter()
            .map(|(id, _)| {
                let s = d.registry.get(id.0).unwrap();
                (
                    u64::from(id.0),
                    crate::fold::node_params(&windows::params(&s.def)),
                )
            })
            .collect()
    }

    /// Runs every merge the planner gives at `now`, roll-ups included, as the writer's merges publish them.
    fn merge_all(&self, params: &BTreeMap<u64, kvik_tree::Params>, now: i64) -> usize {
        let root = self.newest_root();
        let id = Identity {
            generation: root.header.generation,
            reset: root.reset,
            store_id: root.header.store_id,
        };
        let at = Opening {
            mark: root.checkpoint,
            fresh: false,
            wall: now,
            now: Duration::ZERO,
        };
        let (mut files, _) =
            TreeFiles::start(Arc::new(self.fs.clone()), &self.dir, id, at, |_| false).unwrap();
        let policy = Policy {
            late_window: 0,
            minute_keep: i64::MAX / 4,
        };
        let mut merged = 0;
        for _ in 0..16 {
            let Some(plan) = plan(files.root(), now, &policy).into_iter().next() else {
                break;
            };
            let parts: Vec<Part> = files
                .read_parts()
                .into_iter()
                .map(|(_, p)| p.unwrap())
                .collect();
            let root = files.root().clone();
            let mut out = merge(&root, &parts, &plan, &root.header, |s| {
                params.get(&s).copied()
            })
            .unwrap();
            for p in &mut out {
                p.header.file_id = files.take_file_id();
            }
            let written = files.write_parts(&out).unwrap();
            files
                .publish(
                    next_root(&root, &plan, &[], now),
                    written,
                    now,
                    Duration::ZERO,
                )
                .unwrap();
            merged += 1;
        }
        merged
    }
}

#[test]
fn a_second_process_reads_through_merges_and_roll_ups_and_equals_the_fact_path() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        a_second_process_reads_through_merges_and_roll_ups_and_equals_the_fact_path_at(every);
    }
}

fn a_second_process_reads_through_merges_and_roll_ups_and_equals_the_fact_path_at(every: Duration) {
    let mut rig = Rig::new_in("merges", false, every);
    let first: Vec<(i64, u8)> = (0..3_000i64)
        .map(|k| (k * 71 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[(5 * HOUR, 1)], true);
    rig.checkpoint();
    let params = rig.node_params();
    let now = rig.now();
    rig.w.shutdown().unwrap();
    let mut env = crate::env::Env::test(rig.clock.clone());
    env.fs = Arc::new(rig.fs.clone());
    env.background_timers = false;
    let hour = Duration::from_secs(3_600);
    let other = Arc::new(DurableReader::open(&rig.dir, &env, hour, hour).unwrap());
    assert!(assert_t7_on(&other, &rig, &ranges(now)) > 0);
    let before = rig.newest_root().parts.len();
    assert!(rig.merge_all(&params, now + 30 * 24 * HOUR) > 0);
    let root = rig.newest_root();
    assert!(
        root.parts.len() < before,
        "{before} parts merged to {}",
        root.parts.len()
    );
    assert!(
        root.covered.iter().any(|c| c.level == 4),
        "day roll-ups covered"
    );
    let used = assert_t7_on(&other, &rig, &ranges(now));
    assert!(used > 0);
    assert_eq!(other.tree_counts().damaged, 0);
}

#[test]
fn a_reader_whose_cut_moves_takes_readings_since_its_last_read_as_dirty() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        a_reader_whose_cut_moves_takes_readings_since_its_last_read_as_dirty_at(every);
    }
}

fn a_reader_whose_cut_moves_takes_readings_since_its_last_read_as_dirty_at(every: Duration) {
    let mut rig = Rig::new_in("moving-cut", false, every);
    let first: Vec<(i64, u8)> = (0..1_500i64)
        .map(|k| (k * 97 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    assert!(assert_t7(&rig, &ranges(rig.now())) > 0);
    let late: Vec<(i64, u8)> = (0..40i64)
        .map(|k| (2 * HOUR + k * 1_777 * S, 200))
        .collect();
    rig.emit(Intent::Normal, &late);
    assert_t7(&rig, &ranges(rig.now()));
}

#[test]
fn charts_equal_the_fact_path_throughout_a_store_written_with_the_tree_on_then_off_then_on() {
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        charts_equal_the_fact_path_throughout_a_store_written_with_the_tree_on_then_off_then_on_at(
            every,
        );
    }
}

fn charts_equal_the_fact_path_throughout_a_store_written_with_the_tree_on_then_off_then_on_at(
    every: Duration,
) {
    let mut rig = Rig::new_in("on-off-on", false, every);
    let first: Vec<(i64, u8)> = (0..1_500i64)
        .map(|k| (k * 89 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    assert!(assert_t7(&rig, &ranges(rig.now())) > 0);
    rig.restart(false);
    assert!(rig.w.tree.is_none());
    let late: Vec<(i64, u8)> = (0..40i64)
        .map(|k| (2 * HOUR + k * 1_777 * S, 200))
        .collect();
    rig.emit(Intent::Normal, &late);
    rig.emit(Intent::Revise, &[(first[7].0, 9), (first[300].0, 240)]);
    assert!(
        assert_t7(&rig, &ranges(rig.now())) > 0,
        "the old tree still serves"
    );
    rig.restart(false);
    rig.advance(5 * MIN);
    rig.emit(Intent::Normal, &[(MIN, 4), (3 * HOUR + 11 * S, 17)]);
    assert_t7(&rig, &ranges(rig.now()));
    rig.restart(true);
    assert_t7(&rig, &ranges(rig.now()));
    rig.emit(Intent::Revise, &[(late[3].0 + 5 * MIN, 31)]);
    rig.checkpoint();
    assert!(assert_t7(&rig, &ranges(rig.now())) > 0);
}

#[test]
fn a_roll_up_with_a_dirty_or_uncovered_quarter_hour_serves_its_clean_ones_and_equals_the_fact_path()
{
    for every in [QUARTERS_ONLY, WITH_MINUTES] {
        a_roll_up_with_a_dirty_or_uncovered_quarter_hour_serves_its_clean_ones_and_equals_the_fact_path_at(every);
    }
}

fn a_roll_up_with_a_dirty_or_uncovered_quarter_hour_serves_its_clean_ones_and_equals_the_fact_path_at(
    every: Duration,
) {
    let mut rig = Rig::new_in("rollup-dirty", true, every);
    let first: Vec<(i64, u8)> = (0..3_000i64)
        .map(|k| (k * 71 * S, (k % 251) as u8))
        .collect();
    history(&mut rig, &first, &[], true);
    rig.checkpoint();
    let params = rig.node_params();
    let now = rig.now();
    rig.w.shutdown().unwrap();
    assert!(rig.merge_all(&params, now + 30 * 24 * HOUR) > 0);
    // A quarter-hour of a rolled-up day not covered at 15 minutes, its day and two hours still covered.
    let day = (now - 30 * HOUR) - (now - 30 * HOUR).rem_euclid(24 * HOUR);
    let hole = day + 10 * HOUR + 15 * MIN;
    let mut covered = Vec::new();
    for c in rig.newest_root().covered {
        if c.level == 2 && c.from <= hole && hole < c.to {
            covered.push(Covered { to: hole, ..c });
            covered.push(Covered {
                from: hole + 15 * MIN,
                ..c
            });
        } else {
            covered.push(c);
        }
    }
    rig.narrow(covered);
    rig.w = open_hand(&rig.fs, &rig.clock, &rig.dir);
    let mut env = crate::env::Env::test(rig.clock.clone());
    env.fs = Arc::new(rig.fs.clone());
    env.background_timers = false;
    let hour = Duration::from_secs(3_600);
    let other = Arc::new(DurableReader::open(&rig.dir, &env, hour, hour).unwrap());
    // Readings in the stretch inside that day, not in the hole.
    rig.emit(
        Intent::Normal,
        &[
            (now - (day + 3 * HOUR + 7 * S), 9),
            (now - (day + 17 * HOUR), 231),
        ],
    );
    let range = [
        (day - 24 * HOUR, day + 48 * HOUR),
        (day + 7 * MIN, day + 24 * HOUR - 3 * S),
    ];
    assert!(assert_t7_on(&other, &rig, &range) > 0);
}

#[test]
fn repeated_reads_with_no_new_root_decode_the_root_once() {
    let mut rig = Rig::new_in("root-once", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let after_first = r.tree_counts();
    assert!(after_first.served > 1);
    assert_eq!(after_first.decoded, 1);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().decoded, 1);
}

#[test]
fn a_newly_published_root_is_read_at_the_next_cut() {
    let mut rig = Rig::new_in("root-new", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let old = rig.newest_root();
    assert_eq!(r.tree_counts().root_seq, Some(old.seq));
    rig.publish(old.clone());
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    let c = r.tree_counts();
    assert_eq!(c.root_seq, Some(old.seq + 1));
    assert_eq!(c.decoded, 2);
}

#[test]
fn a_held_root_that_fits_is_served_without_listing_until_list_every_has_passed() {
    let mut rig = Rig::new_in("root-list-every", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let old = rig.newest_root();
    rig.publish(old.clone());
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    let c = r.tree_counts();
    assert_eq!(c.root_seq, Some(old.seq));
    assert_eq!(c.decoded, 1);
    r.set_tree_list_every(std::time::Duration::ZERO);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(old.seq + 1));
}

#[test]
fn a_held_root_that_does_not_fit_the_cut_is_replaced_by_the_one_that_does() {
    let mut rig = Rig::new_in("root-held-unfit", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let fit = rig.newest_root();
    let mut other_stamp = fit.clone();
    other_stamp.seq += 5;
    other_stamp.reset.nonce ^= 1;
    r.hold_tree_root(other_stamp);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(fit.seq));
}

#[test]
fn the_writers_reader_serves_the_rebuilt_root_once_rebuild_returns_while_holding_its_root() {
    let mut rig = Rig::new_in("root-rebuild", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let before = rig.newest_root().seq;
    rig.w.rebuild_derived().unwrap();
    let rebuilt = rig.newest_root().seq;
    assert!(rebuilt > before);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(rebuilt));
}

#[test]
fn a_read_during_the_rebuild_does_not_keep_the_old_root_once_rebuild_returns() {
    let mut rig = Rig::new_in("root-rebuild-mid", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let before = rig.newest_root().seq;
    let gate =
        crate::durable::pause::Gate::new(&rig.dir, crate::durable::pause::Point::SettleBatch);
    let w = rig.w.clone();
    let t = std::thread::spawn(move || w.rebuild_derived());
    gate.reached();
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    gate.release();
    t.join().unwrap().unwrap();
    let rebuilt = rig.newest_root().seq;
    assert!(rebuilt > before);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(rebuilt));
}

#[test]
fn the_writers_reader_serves_the_rebuilt_root_once_settle_ends_a_rebuild_owed_from_start() {
    let mut rig = Rig::new_in("root-settle-owed", true, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    rig.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
    rig.w.shutdown().unwrap();
    let f = rig
        .fs
        .open(&rig.dir.join("REBUILD"), OpenMode::CreateNew)
        .unwrap();
    f.write_at(b"0 0\n", 0).unwrap();
    drop(f);
    rig.w = open_hand(&rig.fs, &rig.clock, &rig.dir);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    rig.w.settle_store().unwrap();
    let rebuilt = rig.newest_root().seq;
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(rebuilt));
}
